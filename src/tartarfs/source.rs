use super::item::{ArchiveItem, Content, Piece};
use fuser::Errno;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;

/// Files larger than this don't stay in memory.
pub const MEMORY_LIMIT: u64 = 1024 * 1024;

const COPY_SIZE: usize = 1024 * 1024;

/// The content of a file that the archive doesn't have yet. When it changes, clones of it stay
/// as they were only if it's in memory.
#[derive(Clone)]
pub enum Staged {
    InMemory(Arc<Vec<u8>>),
    OnDisk(Arc<File>),
}

/// Where the content of a file was when somebody looked.
pub struct Source {
    pub size: u64,
    pub data: Data,
    pub move_count: u64, // tells apart what the archive has had at the same place
}

pub enum Data {
    Staged(Staged),
    Archived { offset: u64 },
    ArchivedPieces(Arc<[Piece]>),
}

impl Source {
    pub fn new(item: &ArchiveItem, staged: Option<Staged>) -> Result<Self, Errno> {
        let (size, archived) = match &item.content {
            Content::File { size, offset } => (*size, Data::Archived { offset: *offset }),
            Content::SparseFile { size, pieces } => {
                (*size, Data::ArchivedPieces(Arc::clone(pieces)))
            }
            Content::Directory(_) => return Err(Errno::EISDIR),
            _ => return Err(Errno::EINVAL),
        };
        Ok(Source {
            size,
            data: staged.map_or(archived, Data::Staged),
            move_count: 0,
        })
    }

    /// Read as much of a range as there is.
    pub fn read(&self, archive_file: &File, range: Range<u64>) -> io::Result<Vec<u8>> {
        let range = range.start.min(self.size)..range.end.min(self.size);
        match &self.data {
            Data::Staged(Staged::InMemory(content)) => {
                Ok(content[range.start as usize..range.end as usize].to_vec())
            }
            Data::Staged(Staged::OnDisk(file)) => read_range(file, range),
            Data::Archived { offset } => {
                read_range(archive_file, offset + range.start..offset + range.end)
            }
            Data::ArchivedPieces(pieces) => read_pieces(archive_file, pieces, range),
        }
    }

    /// Copy the content to where it can be edited, as far as the new size goes.
    pub fn stage(
        &self,
        archive_file: &File,
        directory: &Path,
        new_size: u64,
    ) -> io::Result<Staged> {
        let size = self.size.min(new_size);
        if new_size <= MEMORY_LIMIT {
            let content = self.read(archive_file, 0..size)?;
            return Ok(Staged::InMemory(Arc::new(content)));
        }

        // without a name, so that it goes away with the program
        let file = tempfile::tempfile_in(directory).or_else(|_| tempfile::tempfile())?;
        for start in (0..size).step_by(COPY_SIZE) {
            let end = size.min(start + COPY_SIZE as u64);
            file.write_all_at(&self.read(archive_file, start..end)?, start)?;
        }
        Ok(Staged::OnDisk(Arc::new(file)))
    }

    pub fn is_same_as(&self, other: &Self) -> bool {
        use Staged::{InMemory, OnDisk};
        match (&self.data, &other.data) {
            (Data::Archived { offset: one }, Data::Archived { offset: another }) => {
                one == another && self.size == other.size && self.move_count == other.move_count
            }
            (Data::ArchivedPieces(one), Data::ArchivedPieces(another)) => Arc::ptr_eq(one, another),
            (Data::Staged(InMemory(one)), Data::Staged(InMemory(another))) => {
                Arc::ptr_eq(one, another)
            }
            (Data::Staged(OnDisk(one)), Data::Staged(OnDisk(another))) => Arc::ptr_eq(one, another),
            _ => false,
        }
    }
}

fn read_range(file: &File, range: Range<u64>) -> io::Result<Vec<u8>> {
    let mut data = vec![0; (range.end - range.start) as usize];
    file.read_exact_at(&mut data, range.start)?;
    Ok(data)
}

/// Read a range of a file, with zeros where it has no pieces.
fn read_pieces(archive_file: &File, pieces: &[Piece], range: Range<u64>) -> io::Result<Vec<u8>> {
    let mut data = vec![0; (range.end - range.start) as usize];
    let first = pieces.partition_point(|piece| piece.start + piece.length <= range.start);
    for piece in &pieces[first..] {
        if piece.start >= range.end {
            break;
        }
        let start = piece.start.max(range.start);
        let end = range.end.min(piece.start + piece.length);
        let target = (start - range.start) as usize..(end - range.start) as usize;
        archive_file.read_exact_at(&mut data[target], piece.offset + (start - piece.start))?;
    }
    Ok(data)
}
