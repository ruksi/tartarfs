use super::blanks::{is_inside, Blanks, Ranges};
use super::entry::{encode_other_version, is_placeholder, repeat_directory, BLOCK_SIZE};
use crate::tartarfs::disk;
use crate::tartarfs::global_records::GlobalRecords;
use crate::tartarfs::index::{path_inside_archive, Location, VOLUME_LABEL};
use crate::tartarfs::item::link_target;
use crate::tartarfs::pax_sparse::path_of;
use crate::tartarfs::skipping_reader::SkippingReader;
use std::fs::File;
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use tar::{Archive, Entry};

/// How many entries to look at, as the next one is almost always right.
const MOST_ENTRIES: usize = 100;

/// A header that has no effect as long as another entry stays as it is. It's either an older
/// version of one that comes later, or the same directory again.
#[derive(Clone)]
pub struct Separator {
    pub header: Vec<u8>,
    pub header_of_later: u64,
    /// Whether there are only entries of the same directory in between. GNU tar would otherwise
    /// set the time of that too early.
    pub is_beside: bool,
}

/// An entry between a separator and the one that it's a version of.
struct Skipped {
    path: PathBuf,
    is_directory: bool,
    target: Option<PathBuf>, // of a hard link
}

/// Looks for entries to make separators of.
pub struct Search<'a> {
    pub archive_file: &'a File,
    pub blanks: &'a Blanks,
    pub changing: &'a Ranges, // where entries are that won't stay
    pub global_records: &'a GlobalRecords,
}

impl Skipped {
    /// Whether extracting the entry does the same after a separator with some path.
    fn is_same_after(&self, separator: &Path, is_directory: bool) -> bool {
        let is_same_path = match self.path == separator {
            true => self.is_directory == is_directory,
            false => {
                (self.is_directory || !separator.starts_with(&self.path))
                    && (is_directory || !self.path.starts_with(separator))
            }
        };
        let is_same_target = self.target.as_ref().is_none_or(|target| {
            !separator.starts_with(target) && (is_directory || !target.starts_with(separator))
        });
        is_same_path && is_same_target
    }
}

impl Search<'_> {
    /// Make an older version of one of the next entries after a position, which can have any
    /// content.
    pub fn older_version(&self, position: u64, content_size: u64) -> io::Result<Option<Separator>> {
        let mut for_link = None;
        let mut skipped: Vec<Skipped> = Vec::new();
        let found = self.find_entry(position, |entry, header_of_later| {
            let path = path_inside_archive(&path_of(entry)?);
            let is_beside = skipped
                .iter()
                .all(|other| other.path.parent() == path.parent());
            if !is_beside && for_link.is_some() {
                return Ok(ControlFlow::Break(None));
            }
            let entry_type = entry.header().entry_type();
            let is_link = entry_type.is_hard_link();
            let is_directory = entry_type.is_dir();
            if (!is_directory || self.can_repeat(position))
                && !is_inside(self.changing, header_of_later)
                && skipped
                    .iter()
                    .all(|other| other.is_same_after(&path, is_directory))
                && let Some(header) = encode_other_version(entry, content_size, self.global_records)
            {
                let separator = Separator {
                    header,
                    header_of_later,
                    is_beside,
                };
                if !is_link {
                    return Ok(ControlFlow::Break(Some(separator)));
                }
                // older versions of Python make a copy of the file if something has its name
                for_link.get_or_insert(separator);
            }
            let target = match is_link {
                true => Some(path_inside_archive(&link_target(entry)?)),
                false => None,
            };
            skipped.push(Skipped {
                path,
                is_directory,
                target,
            });
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(found.flatten().or(for_link))
    }

    /// Repeat a directory that the next entry after a position is in, or the next entry itself if
    /// that's a directory.
    pub fn repeated_directory_of_next(
        &self,
        position: u64,
        entry_of: impl Fn(&Path) -> Option<Location>,
    ) -> io::Result<Option<Separator>> {
        if !self.can_repeat(position) {
            return Ok(None);
        }
        let found = self.find_entry(position, |entry, header_of_later| {
            if entry.header().entry_type().is_dir()
                && let Some(header) = encode_other_version(entry, 0, self.global_records)
            {
                return Ok(ControlFlow::Break(Some(Separator {
                    header,
                    header_of_later,
                    is_beside: true,
                })));
            }
            let path = path_inside_archive(&path_of(entry)?);
            let above = path.ancestors().skip(1).filter_map(&entry_of);
            Ok(ControlFlow::Break(self.repeated_directory(above)?))
        })?;
        Ok(found.flatten())
    }

    /// Whether the header of a directory says the same anywhere after a position, as there are no more
    /// records for the whole archive.
    fn can_repeat(&self, position: u64) -> bool {
        self.global_records.last_start() < Some(position)
    }

    /// Repeat the first of some directories that has a path which isn't too long.
    pub fn repeated_directory(
        &self,
        directories: impl IntoIterator<Item = Location>,
    ) -> io::Result<Option<Separator>> {
        let directories = directories.into_iter();
        for directory in directories.filter(|entry| self.can_repeat(entry.start)) {
            if let Some(header) = unless_unreadable(repeat_directory(
                &directory,
                self.archive_file,
                self.global_records,
            ))? {
                return Ok(Some(Separator {
                    header,
                    header_of_later: directory.content - BLOCK_SIZE as u64,
                    is_beside: true,
                }));
            }
        }
        Ok(None)
    }

    /// Go through the next entries after a position that have something for programs, and where
    /// their headers are, until one of them is right or the disk can't read one.
    fn find_entry<T>(
        &self,
        position: u64,
        check: impl FnMut(&mut Entry<SkippingReader>, u64) -> io::Result<ControlFlow<T>>,
    ) -> io::Result<Option<T>> {
        unless_unreadable(self.try_find_entry(position, check))
    }

    fn try_find_entry<T>(
        &self,
        position: u64,
        mut check: impl FnMut(&mut Entry<SkippingReader>, u64) -> io::Result<ControlFlow<T>>,
    ) -> io::Result<Option<T>> {
        let mut start = position;
        let mut count = 0;
        'parts: loop {
            start = self.blanks.end_of_parts(start, u64::MAX);
            let reader = SkippingReader::starting_at(self.archive_file, start);
            for entry in Archive::new(reader).entries_with_seek()? {
                let mut entry = entry?;
                let header = start + entry.raw_file_position() - BLOCK_SIZE as u64;
                if self.blanks.parts().contains_key(&header) {
                    start = header;
                    continue 'parts;
                }
                if count == MOST_ENTRIES {
                    return Ok(None);
                }
                count += 1;
                if self.is_skipped(&entry, header) {
                    continue;
                }
                if let ControlFlow::Break(found) = check(&mut entry, header)? {
                    return Ok(Some(found));
                }
            }
            return Ok(None);
        }
    }

    /// Whether an entry is about the whole archive, or hides what is being erased.
    fn is_skipped(&self, entry: &Entry<impl io::Read>, header: u64) -> bool {
        let entry_type = entry.header().entry_type();
        entry_type.is_pax_global_extensions()
            || entry_type.as_byte() == VOLUME_LABEL
            || is_inside(self.changing, header) && is_placeholder(entry.header())
    }
}

fn unless_unreadable<T>(found: io::Result<Option<T>>) -> io::Result<Option<T>> {
    match found {
        Err(e) if disk::failed_position(&e).is_some() => Ok(None),
        found => found,
    }
}
