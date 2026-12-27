use super::moves::read_path_and_header;
use super::state::State;
use super::unsaved::Unsaved;
use super::Changes;
use crate::inode::Inode;
use crate::tartarfs::index::Location;
use crate::tartarfs::item::Content;
use crate::tartarfs::source::MEMORY_LIMIT;
use std::fs::File;
use std::mem;
use tar::{EntryType, Header};

/// How many older versions can wait to be erased, and how much space they can take.
const MOST_POSTPONED: usize = 100;
const MOST_POSTPONED_SPACE: u64 = 4 * 1024 * 1024;

/// What older versions have in the fields for device numbers while they wait to be erased. Programs
/// only read those for devices and pipes, and Linux has no numbers that large.
const MARK: [[u8; 8]; 2] = [*b"3777777\0", *b"7777777\0"];

/// An entry that isn't needed anymore, as the archive has a newer one for the same item.
pub struct Outdated<'a> {
    pub entry: Location,
    pub newest_start: u64,
    pub saved: &'a Unsaved,
}

impl Outdated<'_> {
    /// Whether the newest entry keeps this one out of sight, also from programs that only know the
    /// path and extract one after the other. Python would write to what an older symlink points to,
    /// and can't write over a file that is read-only.
    fn is_hidden(&self, archive_file: &File) -> bool {
        self.entry.end <= self.newest_start
            && self.entry.size() <= MEMORY_LIMIT
            && self.saved.has_one_name()
            && matches!(self.saved.version.attributes.content, Content::File { .. })
            && read_path_and_header(archive_file, &self.entry).is_ok_and(|(path, header)| {
                path == self.saved.path
                    && header.entry_type() == EntryType::Regular
                    && header.mode().is_ok_and(|mode| mode & 0o200 != 0)
                    && device_fields(&header).is_some()
            })
    }
}

impl Changes {
    /// Leave older versions for when nobody waits, as erasing them takes longer than saving a small
    /// file. Return the ones that were left, and the ones that can't be.
    pub(super) fn postpone(&self, outdated: Vec<Outdated>) -> (Vec<Location>, Vec<Location>) {
        let (hidden, others): (Vec<_>, Vec<_>) = outdated
            .into_iter()
            .partition(|outdated| outdated.is_hidden(&self.archive_file));
        let mut others: Vec<_> = others.into_iter().map(|outdated| outdated.entry).collect();
        let mut postponed = Vec::with_capacity(hidden.len());
        let mut state = self.state_mut();
        for outdated in hidden {
            let entry = outdated.entry.clone();
            match state.postpone(outdated) {
                true => postponed.push(entry),
                false => others.push(entry),
            }
        }
        if state.has_postponed_too_much() {
            postponed.clear();
            others.extend(state.take_postponed());
        }
        (postponed, others)
    }
}

impl State {
    /// Leave an older version of a file for later, unless the file has got another path or name
    /// since, as the newest version won't hide it for long then. Return whether it was left.
    fn postpone(&mut self, outdated: Outdated) -> bool {
        let Outdated { entry, saved, .. } = outdated;
        let item = self.items.get_mut(&saved.inode);
        match item.filter(|item| item.names_version == saved.names_version) {
            Some(item) => {
                item.hidden.push(entry);
                self.postponed.insert(saved.inode);
                true
            }
            None => false,
        }
    }

    /// Leave the older versions of something that a new file has replaced for later as well, unless
    /// the new one wouldn't hide them.
    pub fn keep_postponed(&mut self, older: Vec<Location>, new_inode: Inode) {
        let new = self.items.get_mut(&new_inode).filter(|new| {
            new.names.len() == 1 && matches!(new.attributes.content, Content::File { .. })
        });
        match new {
            Some(new) if !older.is_empty() => {
                new.hidden.extend(older);
                self.postponed.insert(new_inode);
            }
            _ => self.uncovered.extend(older),
        }
    }

    pub fn has_postponed(&self) -> bool {
        !self.postponed.is_empty()
    }

    fn has_postponed_too_much(&self) -> bool {
        let items = self.postponed.iter().filter_map(|i| self.items.get(i));
        let sizes = items.flat_map(|item| &item.hidden).map(Location::size);
        let (count, space) = sizes.fold((0, 0), |(count, sum), size| (count + 1, sum + size));
        count > MOST_POSTPONED || space > MOST_POSTPONED_SPACE
    }

    pub fn take_postponed(&mut self) -> Vec<Location> {
        let inodes: Vec<_> = self.postponed.iter().copied().collect();
        let entries = inodes.into_iter().flat_map(|i| self.take_postponed_of(i));
        entries.collect()
    }

    pub fn take_postponed_of(&mut self, inode: Inode) -> Vec<Location> {
        let is_postponed = self.postponed.remove(&inode);
        let item = self.items.get_mut(&inode).filter(|_| is_postponed);
        item.map_or(Vec::new(), |item| mem::take(&mut item.hidden))
    }
}

/// Mark the header of an older version that waits to be erased, so that it can still be told from
/// others if this process is killed.
pub fn mark_postponed(header: &mut Header) {
    if let Some(gnu) = header.as_gnu_mut() {
        [gnu.dev_major, gnu.dev_minor] = MARK;
    } else if let Some(ustar) = header.as_ustar_mut() {
        [ustar.dev_major, ustar.dev_minor] = MARK;
    }
    header.set_cksum();
}

/// Whether tartarfs was going to erase an entry, as there's a newer version of it. Other programs
/// can also add those, but they don't mark the older ones.
pub fn is_postponed(header: &Header) -> bool {
    device_fields(header) == Some(MARK)
}

/// The fields for device numbers, which the oldest format doesn't have.
fn device_fields(header: &Header) -> Option<[[u8; 8]; 2]> {
    let ustar = header.as_ustar().map(|h| [h.dev_major, h.dev_minor]);
    ustar.or_else(|| header.as_gnu().map(|h| [h.dev_major, h.dev_minor]))
}
