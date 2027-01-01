use super::entry::BLOCK_SIZE;
use super::state::{Item, State};
use super::unsaved::{is_mostly_kept, Unsaved};
use super::writer::Request;
use super::{Changes, NOT_POISONED};
use crate::inode::Inode;
use crate::tartarfs::disk;
use crate::tartarfs::index::Location;
use crate::tartarfs::item::{ArchiveItem, Content};
use crate::tartarfs::source::{Edit, MEMORY_LIMIT};
use fuser::Errno;
use std::cmp::Ordering;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::mem;
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

/// How much of the disk is left alone, for what isn't counted, like what the filesystem itself needs
/// and what makes an archive smaller when unmounting.
const LEFT_FREE: u64 = 4 * 1024 * 1024;

/// The most that an entry usually takes in addition to its content, with a long name and records.
const LARGEST_ENTRY_SIZE: u64 = 3 * 1024;

/// How long a path can be so that a header has room for it, also with a slash at the end.
const LONGEST_SHORT_PATH: usize = 99;

/// How often to save everything for a change that there's no space for, as others can take what this
/// frees.
const MOST_ATTEMPTS: usize = 8;

/// How to find out how much the disk of an archive has room for.
pub type MeasureFreeSpace = fn(&File) -> io::Result<u64>;

/// What a disk has room for, for all the archives that are on it.
#[derive(Default)]
pub struct DiskSpace {
    known: Mutex<Known>,
}

#[derive(Default)]
struct Known {
    free: u64,        // when it was last measured, in bytes
    needed: u64,      // to save what the archives don't have yet
    largest_gap: u64, // that is on the disk, in the archive that was last saved for lack of space
    measured_at: Option<Instant>,
}

/// The space that a change takes.
pub struct Need {
    most: u64,
    in_gap: u64, // or this much in one of the gaps of the archive
}

/// Space that nothing else can take until this is dropped.
pub struct Reserved<'a> {
    disk_space: &'a DiskSpace,
    size: u64,
    is_certain: bool,
}

impl DiskSpace {
    pub fn measure(&self, measure: MeasureFreeSpace, archive_file: &File) {
        // if there's no telling, only saving finds out that the disk is full
        let free = measure(archive_file).unwrap_or(u64::MAX);
        let mut known = self.known.lock().expect(NOT_POISONED);
        known.free = free.saturating_sub(LEFT_FREE);
        known.measured_at = Some(Instant::now());
    }

    pub fn was_measured_within(&self, time: Duration) -> bool {
        let measured_at = self.known.lock().expect(NOT_POISONED).measured_at;
        measured_at.is_some_and(|measured_at| measured_at.elapsed() < time)
    }

    pub fn note_largest_gap(&self, size: u64) {
        self.known.lock().expect(NOT_POISONED).largest_gap = size;
    }

    /// Take space for a change that isn't counted yet, if there is enough.
    fn reserve(&self, size: u64) -> Option<Reserved<'_>> {
        let mut known = self.known.lock().expect(NOT_POISONED);
        let needed = known.needed.saturating_add(size);
        if needed > known.free {
            return None;
        }
        known.needed = needed;
        Some(Reserved {
            disk_space: self,
            size,
            is_certain: true,
        })
    }

    /// Whether there's more space than what is needed.
    pub fn has_spare(&self, size: u64) -> bool {
        let known = self.known.lock().expect(NOT_POISONED);
        known.free.saturating_sub(known.needed) >= size
    }

    /// Take a gap for a change instead, if it could fit in one.
    fn try_gap(&self, size: u64) -> Option<Reserved<'_>> {
        let largest_gap = self.known.lock().expect(NOT_POISONED).largest_gap;
        (size <= largest_gap).then_some(Reserved {
            disk_space: self,
            size: 0,
            is_certain: false,
        })
    }

    /// Note that saving an item takes another amount of space now.
    pub fn count(&self, old_size: u64, size: u64) {
        let mut known = self.known.lock().expect(NOT_POISONED);
        known.needed = (known.needed - old_size).saturating_add(size);
    }

    /// Note that something is on the disk already, but not in the archive.
    pub fn use_up(&self, size: u64) {
        let mut known = self.known.lock().expect(NOT_POISONED);
        known.free = known.free.saturating_sub(size);
    }
}

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        self.disk_space.count(self.size, 0);
    }
}

impl Need {
    /// Space for a new entry, and one for the directory that it's in.
    pub const FOR_ENTRY: Self = Need {
        most: 2 * LARGEST_ENTRY_SIZE,
        in_gap: BLOCK_SIZE as u64,
    };

    /// For a change that also works on a full disk, as it's usually made in place.
    pub const NOTHING: Self = Need { most: 0, in_gap: 0 };

    fn add(&mut self, other: Need) {
        self.most += other.most;
        self.in_gap += other.in_gap;
    }
}

impl Changes {
    /// Take space for a change. If there isn't enough, the archive gets everything else first, as
    /// that can take less than expected, and erasing something frees some.
    pub fn reserve(
        &self,
        need: impl Fn(&State) -> Result<Need, Errno>,
    ) -> Result<Reserved<'_>, Errno> {
        for attempt in 0..MOST_ATTEMPTS {
            let Need { most, in_gap } = need(&self.state())?;
            let reserved = self.disk_space.reserve(most);
            let is_everything_saved = attempt > 0;
            if let Some(reserved) = reserved.or_else(|| {
                self.disk_space
                    .try_gap(in_gap)
                    .filter(|_| is_everything_saved)
            }) {
                return Ok(reserved);
            }
            self.save_everything()?;
        }
        Err(Errno::ENOSPC)
    }

    /// Finish a change. If it wasn't certain that it fits, find out.
    pub fn use_reserved(&self, reserved: Reserved) -> Result<(), Errno> {
        match reserved.is_certain {
            true => Ok(()),
            false => self.save_everything(),
        }
    }

    /// Wait until the archive has everything, also what is open for writing.
    pub fn save_everything(&self) -> Result<(), Errno> {
        let (sender, result) = mpsc::channel();
        let reply = move |saved| {
            let _ = sender.send(saved);
        };
        let request = Request::ReplyWhenSaved(None, Box::new(reply));
        let _ = self.requests.send(request);
        result.recv().unwrap_or(Err(Errno::EROFS)) // as nothing is saved anymore
    }
}

impl State {
    /// Count the space that saving an item takes now.
    pub fn count_space(&mut self, inode: Inode) {
        let size = self.space_to_save(inode);
        if let Some(item) = self.items.get_mut(&inode) {
            let old_size = mem::replace(&mut item.counted_space, size);
            self.disk_space.count(old_size, size);
        }
    }

    pub fn count_all_space(&mut self) {
        let unsaved: Vec<_> = self.unsaved.iter().copied().collect();
        unsaved
            .into_iter()
            .for_each(|inode| self.count_space(inode));
    }

    /// Leave the space for what is saved now to the caller. Changes to it need their own space from now
    /// on, as they are saved after it.
    pub fn take_counted_space(&mut self, batch: &[Unsaved]) -> u64 {
        let items = batch.iter().map(|unsaved| {
            let item = self.items.get_mut(&unsaved.inode);
            item.map_or(0, |item| mem::take(&mut item.counted_space))
        });
        items.sum()
    }

    fn space_to_save(&self, inode: Inode) -> u64 {
        let item = self.items.get(&inode);
        let Some(item) = item.filter(|_| self.unsaved.contains(&inode)) else {
            return 0;
        };
        let size = content_size(&item.attributes.content);
        let can_stay = !self.moved.contains(&inode) && !self.detached.contains(&inode);
        let content = match can_stay {
            true => self.space_for_content(inode, size, item.edited_size()),
            false => size,
        };
        LARGEST_ENTRY_SIZE * item.names.len() as u64 + content
    }

    /// How much has to be written to save a file, without its header, and how much of it is edited.
    pub fn size_to_save(&self, inode: Inode) -> (u64, u64) {
        let size = self.attributes(inode);
        let size = size.map_or(0, |attributes| content_size(&attributes.content));
        let edited = self.items.get(&inode).map_or(0, Item::edited_size);
        match self.space_for_content(inode, size, edited) {
            0 => (edited, edited),
            size => (size, edited),
        }
    }

    /// The most that the archive grows by for the content of a file, before the old entry is erased.
    fn space_for_content(&self, inode: Inode, size: u64, edited: u64) -> u64 {
        let entry = self.entry_to_change(inode);
        let Some(entry) = entry.filter(|_| is_mostly_kept(edited, size)) else {
            return size;
        };
        match end_with_content(entry, size).cmp(&entry.end) {
            Ordering::Equal => 0,
            Ordering::Greater if self.can_grow(entry) => edited,
            _ => size,
        }
    }

    /// Whether a file only has space to grow until something is added after it. It would have to be
    /// written again as a whole then.
    pub fn is_growing_at_end(&self, inode: Inode) -> bool {
        let attributes = self.attributes(inode);
        let size = attributes.map_or(0, |attributes| content_size(&attributes.content));
        let entry = self.entry_to_change(inode);
        entry.is_some_and(|entry| end_with_content(entry, size) > entry.end && self.can_grow(entry))
    }

    fn can_grow(&self, entry: &Location) -> bool {
        self.archive_end == Some(entry.end)
    }

    fn entry_to_change(&self, inode: Inode) -> Option<&Location> {
        match self.items.get(&inode) {
            Some(item) => item.entry.as_ref().filter(|_| !item.needs_new_entry),
            None => self.original.entry(inode),
        }
    }

    /// The space that an edit takes in addition to what is counted already.
    pub fn space_for_edit(&self, inode: Inode, edit: &Edit) -> Result<Need, Errno> {
        let source = self.source(inode)?;
        let size = edit.new_size(source.size);
        let edited = source.edited_size() + edit.size(source.size);
        let content = self.space_for_content(inode, size, edited);
        let item = self.items.get(&inode);
        let counted = item.map_or(0, |item| item.counted_space);
        let is_shrinking = size < source.size && size <= MEMORY_LIMIT;
        Ok(Need {
            most: (LARGEST_ENTRY_SIZE + content).saturating_sub(counted)
                + source.size_to_stage(edit),
            in_gap: match content == 0 || is_shrinking {
                true => 0,
                false => entry_size(size),
            },
        })
    }

    /// The space that moving an item takes, with everything that is in it.
    pub fn space_for_move(
        &self,
        (parent, name): (Inode, &OsStr),
        (new_parent, new_name): (Inode, &OsStr),
    ) -> Result<Need, Errno> {
        let inode = self.child(parent, name).ok_or(Errno::ENOENT)?;
        let replaced = self.child(new_parent, new_name).filter(|i| *i != inode);
        let replaced = replaced.and_then(|replaced| self.attributes(replaced));
        let is_directory = |item: &ArchiveItem| matches!(item.content, Content::Directory(_));
        if let Some(replaced) = replaced.filter(|item| item.links > 1 && !is_directory(item)) {
            // both get new entries after all others
            let attributes = self.attributes(inode).ok_or(Errno::ENOENT)?;
            let size = content_size(&attributes.content) + content_size(&replaced.content);
            return Ok(Need {
                most: 2 * LARGEST_ENTRY_SIZE + size,
                in_gap: u64::MAX,
            });
        }
        let length = |parent, name| {
            let path = self.path_in(parent, name).ok_or(Errno::ENOENT)?;
            let start = self.original.path_start(&path);
            Ok::<_, Errno>(start.len() + path.as_os_str().len())
        };
        let longest = length(parent, name)?.max(length(new_parent, new_name)?);
        let mut need = Need::NOTHING;
        let mut moving = vec![(inode, parent, name, longest)];
        while let Some((inode, parent, name, longest)) = moving.pop() {
            need.add(self.space_for_new_path(inode, (parent, name), longest));
            let children = self.children(inode);
            moving.extend(children.map(|(name, child)| {
                let longest = longest + 1 + name.len();
                (child, inode, name, longest)
            }));
        }
        Ok(need)
    }

    /// The space that giving an item another path takes, which is none unless its header has another
    /// size then, it has hard links, or it's just being saved with the old path.
    fn space_for_new_path(
        &self,
        inode: Inode,
        name: (Inode, &OsStr),
        longest: usize, // of the old and the new path
    ) -> Need {
        let Some(attributes) = self.attributes(inode) else {
            return Need::NOTHING;
        };
        let is_being_saved = self.archive_end.is_none() && self.unsaved.contains(&inode);
        if longest <= LONGEST_SHORT_PATH && attributes.links == 1 && !is_being_saved {
            return Need::NOTHING;
        }
        // the links point to the name that the archive has the content with
        let size = match self.first_name(inode) == Some(name) || is_being_saved {
            true => content_size(&attributes.content),
            false => 0,
        };
        Need {
            most: LARGEST_ENTRY_SIZE * u64::from(attributes.links) + size,
            in_gap: entry_size(size),
        }
    }
}

impl Item {
    fn edited_size(&self) -> u64 {
        let staged = self.staged.as_ref();
        staged.map_or(0, |staged| staged.edited().size())
    }
}

fn end_with_content(entry: &Location, size: u64) -> u64 {
    entry.content + size.next_multiple_of(BLOCK_SIZE as u64)
}

/// How large the smallest entry for a file is.
fn entry_size(size: u64) -> u64 {
    size.next_multiple_of(BLOCK_SIZE as u64) + BLOCK_SIZE as u64
}

fn content_size(content: &Content) -> u64 {
    match content {
        Content::File { size, .. } | Content::SparseFile { size, .. } => *size,
        _ => 0,
    }
}

pub fn measure_free_space(archive_file: &File) -> io::Result<u64> {
    disk::free_space(archive_file)
}
