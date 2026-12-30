use super::disk::{self, ReadAt};
use super::item::{ArchiveItem, Content, Piece};
use super::ranges::Ranges;
use fuser::Errno;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex};

/// Files larger than this don't stay in memory.
pub const MEMORY_LIMIT: u64 = 1024 * 1024;

const COPY_SIZE: usize = 1024 * 1024;

const NOT_POISONED: &str = "nothing panics while holding it";

/// The content of a file that has been edited, as long as the archive doesn't have it.
#[derive(Clone)]
pub struct Staged {
    store: Store,
    edited: Arc<Ranges>, // what the archive doesn't have
    recent: Arc<Ranges>, // the part of it from after the last time that saving it started
}

/// Clones stay as they were when the content changes only if it's in memory.
#[derive(Clone)]
enum Store {
    InMemory(Arc<Vec<u8>>),
    OnDisk(Arc<StagingFile>), // has only what has been edited
}

/// A file without a name, so that it goes away with the program.
struct StagingFile {
    file: File,
    has_lost: Mutex<bool>, // some of what was written to it
}

/// Where the content of a file was when somebody looked.
pub struct Source {
    pub size: u64,
    pub staged: Option<Staged>,
    pub version: u64,
    pub move_count: u64, // tells apart what the archive has had at the same place
    archived: Archived,
}

enum Archived {
    Whole { offset: u64 },
    Pieces(Arc<[Piece]>),
}

/// A change to the content of a file.
pub enum Edit<'a> {
    Write { offset: u64, data: &'a [u8] },
    Resize { size: u64 },
}

impl Source {
    pub fn new(item: &ArchiveItem) -> Result<Self, Errno> {
        let (size, archived) = match &item.content {
            Content::File { size, offset } => (*size, Archived::Whole { offset: *offset }),
            Content::SparseFile { size, pieces } => (*size, Archived::Pieces(Arc::clone(pieces))),
            Content::Directory(_) => return Err(Errno::EISDIR),
            _ => return Err(Errno::EINVAL),
        };
        Ok(Source {
            size,
            staged: None,
            version: 0,
            move_count: 0,
            archived,
        })
    }

    /// Read as much of a range as there is.
    pub fn read(
        &self,
        archive_file: &File,
        range: Range<u64>,
        read_at: ReadAt,
    ) -> io::Result<Vec<u8>> {
        let range = range.start.min(self.size)..range.end.min(self.size);
        let Some(staged) = &self.staged else {
            return self.archived.read(archive_file, range, read_at);
        };
        match &staged.store {
            Store::InMemory(content) => {
                Ok(content[range.start as usize..range.end as usize].to_vec())
            }
            Store::OnDisk(staging) => {
                let mut data = Vec::with_capacity((range.end - range.start) as usize);
                for (part, is_edited) in staged.edited.split(range) {
                    data.extend(match is_edited {
                        true => staging.read(part, read_at)?,
                        false => self.archived.read(archive_file, part, read_at)?,
                    });
                }
                Ok(data)
            }
        }
    }

    /// Whether an edit can go to what is staged already, without changing what others see of it.
    pub fn can_share(&self, edit: &Edit) -> bool {
        let new_size = edit.new_size(self.size);
        match self.staged.as_ref().map(|staged| &staged.store) {
            Some(Store::InMemory(_)) => new_size <= MEMORY_LIMIT,
            Some(Store::OnDisk(_)) => new_size >= self.size,
            None => false,
        }
    }

    /// How much of the content the archive wouldn't have once it's staged.
    pub fn edited_size(&self) -> u64 {
        match (&self.staged, &self.archived) {
            (Some(staged), _) => staged.edited.size(),
            (None, Archived::Whole { .. }) => 0,
            (None, Archived::Pieces(_)) => self.size,
        }
    }

    /// How much an edit writes to the disk without saving anything yet.
    pub fn size_to_stage(&self, edit: &Edit) -> u64 {
        let new_size = edit.new_size(self.size);
        if new_size <= MEMORY_LIMIT {
            return 0;
        }
        let copied = match self.can_share(edit) {
            true => 0,
            false => self.edited_size().min(new_size),
        };
        match edit {
            Edit::Write { data, .. } => copied + data.len() as u64,
            Edit::Resize { .. } => copied,
        }
    }

    /// Copy what is needed of the content to where it can be edited, as far as the new size goes.
    pub fn stage(
        &self,
        archive_file: &File,
        directory: &File,
        new_size: u64,
    ) -> io::Result<Staged> {
        let size = self.size.min(new_size);
        let (mut edited, mut recent) = match (&self.staged, &self.archived) {
            (Some(staged), _) => (Ranges::clone(&staged.edited), Ranges::clone(&staged.recent)),
            (None, Archived::Whole { .. }) => Default::default(),
            // since new entries have all of it
            (None, Archived::Pieces(_)) => (Ranges::from(0..size), Ranges::from(0..size)),
        };
        edited.cut(size);
        recent.cut(size);
        let store = match new_size <= MEMORY_LIMIT {
            true => Store::InMemory(Arc::new(self.read(archive_file, 0..size, disk::read)?)),
            false => Store::OnDisk(self.copy(&edited, archive_file, directory)?),
        };
        if let Some(Store::OnDisk(copied)) = self.staged.as_ref().map(|staged| &staged.store)
            && edited.size() > 0
        {
            copied.check()?;
        }
        Ok(Staged {
            store,
            edited: Arc::new(edited),
            recent: Arc::new(recent),
        })
    }

    /// Copy everything to where it can be edited, so that nothing needs the archive to have it.
    pub fn stage_everything(&self, archive_file: &File, directory: &File) -> io::Result<Staged> {
        let everything = Arc::new(Ranges::from(0..self.size));
        let store = match self.size <= MEMORY_LIMIT {
            true => Store::InMemory(Arc::new(self.read(
                archive_file,
                0..self.size,
                disk::read,
            )?)),
            false => Store::OnDisk(self.copy(&everything, archive_file, directory)?),
        };
        Ok(Staged {
            store,
            edited: Arc::clone(&everything),
            recent: everything,
        })
    }

    /// Copy parts to the same places in a new file.
    fn copy(
        &self,
        parts: &Ranges,
        archive_file: &File,
        directory: &File,
    ) -> io::Result<Arc<StagingFile>> {
        let directory = format!("/proc/self/fd/{}", directory.as_raw_fd());
        let file = tempfile::tempfile_in(directory).or_else(|_| tempfile::tempfile())?;
        for part in parts.iter() {
            for start in part.clone().step_by(COPY_SIZE) {
                let end = part.end.min(start + COPY_SIZE as u64);
                let content = self.read(archive_file, start..end, disk::read)?;
                file.write_all_at(&content, start)?;
            }
        }
        Ok(Arc::new(StagingFile {
            file,
            has_lost: Mutex::default(),
        }))
    }

    /// Whether nothing has happened to the file between two looks at it.
    pub fn is_same_as(&self, other: &Self) -> bool {
        self.version == other.version && self.move_count == other.move_count
    }

    /// Whether the content is still staged where a copy of it is.
    pub fn has_file_of(&self, copy: &Staged) -> bool {
        match (
            self.staged.as_ref().map(|staged| &staged.store),
            &copy.store,
        ) {
            (Some(Store::OnDisk(one)), Store::OnDisk(another)) => Arc::ptr_eq(one, another),
            _ => false,
        }
    }
}

impl Archived {
    fn read(&self, archive_file: &File, range: Range<u64>, read_at: ReadAt) -> io::Result<Vec<u8>> {
        match self {
            Archived::Whole { offset } => {
                let mut data = vec![0; (range.end - range.start) as usize];
                read_at(archive_file, &mut data, offset + range.start)?;
                Ok(data)
            }
            Archived::Pieces(pieces) => read_pieces(archive_file, pieces, range, read_at),
        }
    }
}

impl StagingFile {
    fn read(&self, range: Range<u64>, read_at: ReadAt) -> io::Result<Vec<u8>> {
        read_with_zeros(&self.file, range, read_at).inspect_err(|e| {
            if disk::has_lost_unnamed(&self.file, e) {
                *self.has_lost.lock().expect(NOT_POISONED) = true;
            }
        })
    }

    /// Fail if what was read before this can be something else than what was written.
    fn check(&self) -> io::Result<()> {
        // others wait for what the kernel says, as it doesn't say it again
        let mut has_lost = self.has_lost.lock().expect(NOT_POISONED);
        let checked = match *has_lost {
            true => Err(io::Error::from_raw_os_error(libc::EIO)),
            false => disk::check_written(&self.file),
        };
        *has_lost = checked.is_err();
        checked
    }
}

impl Staged {
    pub fn is_in_memory(&self) -> bool {
        matches!(self.store, Store::InMemory(_))
    }

    /// Whether the disk is known to have lost some of the content.
    pub fn has_lost_edits(&self) -> bool {
        match &self.store {
            Store::InMemory(_) => false,
            Store::OnDisk(staging) => *staging.has_lost.lock().expect(NOT_POISONED),
        }
    }

    /// Get the whole content of a file, unless some of it is only in the archive.
    pub fn whole(&self, size: u64) -> Option<Self> {
        let is_whole = self.is_in_memory() || self.edited.part(0..size).size() == size;
        is_whole.then(|| Staged {
            store: self.store.clone(),
            edited: Arc::new(Ranges::from(0..size)),
            recent: Arc::default(),
        })
    }

    /// Get a copy that only knows of the edits in a range.
    pub fn part(&self, range: Range<u64>) -> Self {
        Staged {
            store: self.store.clone(),
            edited: Arc::new(self.edited.part(range)),
            recent: Arc::default(),
        }
    }

    /// Put the data of an edit in its place. It isn't a part of the content before it's recorded.
    pub fn write(&mut self, edit: &Edit) -> io::Result<()> {
        match (&mut self.store, edit) {
            (Store::InMemory(content), Edit::Write { offset, data }) => {
                let content = Arc::make_mut(content);
                let start = *offset as usize;
                let end = start + data.len();
                if content.len() < end {
                    content.resize(end, 0);
                }
                content[start..end].copy_from_slice(data);
                Ok(())
            }
            (Store::InMemory(content), Edit::Resize { size }) => {
                Arc::make_mut(content).resize(*size as usize, 0);
                Ok(())
            }
            (Store::OnDisk(staging), Edit::Write { offset, data }) => {
                staging.file.write_all_at(data, *offset)
            }
            (Store::OnDisk(_), Edit::Resize { .. }) => Ok(()), // reading past the end gives zeros
        }
    }

    pub fn record(&mut self, edit: &Edit, old_size: u64) {
        for ranges in [&mut self.edited, &mut self.recent] {
            let ranges = Arc::make_mut(ranges);
            ranges.cut(edit.new_size(old_size));
            ranges.add(edit.range(old_size));
        }
    }

    /// Get a copy to save, and note what is edited from now on.
    pub fn start_saving(&mut self) -> Self {
        self.recent = Arc::default();
        self.clone()
    }

    /// Note that the archive has the last copy.
    pub fn finish_saving(&mut self) {
        self.edited = Arc::clone(&self.recent);
    }

    pub fn edited(&self) -> &Ranges {
        &self.edited
    }

    /// Go through a range that has been edited, unless the disk has lost something.
    pub fn read_edited(
        &self,
        range: Range<u64>,
        mut write: impl FnMut(&[u8], u64) -> io::Result<()>,
    ) -> io::Result<()> {
        match &self.store {
            Store::InMemory(content) => write(
                &content[range.start as usize..range.end as usize],
                range.start,
            ),
            Store::OnDisk(staging) => range.clone().step_by(COPY_SIZE).try_for_each(|start| {
                let end = range.end.min(start + COPY_SIZE as u64);
                let content = staging.read(start..end, disk::read)?;
                staging.check()?;
                write(&content, start)
            }),
        }
    }
}

impl Edit<'_> {
    pub fn new_size(&self, old_size: u64) -> u64 {
        match self {
            Edit::Write { offset, data } => old_size.max(offset + data.len() as u64),
            Edit::Resize { size } => *size,
        }
    }

    pub fn size(&self, old_size: u64) -> u64 {
        let range = self.range(old_size);
        range.end - range.start
    }

    /// What it changes, with everything between the old end and the new one.
    fn range(&self, old_size: u64) -> Range<u64> {
        match self {
            Edit::Write { offset, data } => old_size.min(*offset)..offset + data.len() as u64,
            Edit::Resize { size } => old_size.min(*size)..*size,
        }
    }
}

/// Read a range of a file as if it went on with zeros after its end.
fn read_with_zeros(file: &File, range: Range<u64>, read_at: ReadAt) -> io::Result<Vec<u8>> {
    let mut data = vec![0; (range.end - range.start) as usize];
    let end = file.metadata()?.len().clamp(range.start, range.end);
    let available = (end - range.start) as usize;
    read_at(file, &mut data[..available], range.start)?;
    Ok(data)
}

/// Read a range of a file, with zeros where it has no pieces.
fn read_pieces(
    archive_file: &File,
    pieces: &[Piece],
    range: Range<u64>,
    read_at: ReadAt,
) -> io::Result<Vec<u8>> {
    let mut data = vec![0; (range.end - range.start) as usize];
    let first = pieces.partition_point(|piece| piece.start + piece.length <= range.start);
    for piece in &pieces[first..] {
        if piece.start >= range.end {
            break;
        }
        let start = piece.start.max(range.start);
        let end = range.end.min(piece.start + piece.length);
        let target = (start - range.start) as usize..(end - range.start) as usize;
        let position = piece.offset + (start - piece.start);
        read_at(archive_file, &mut data[target], position)?;
    }
    Ok(data)
}
