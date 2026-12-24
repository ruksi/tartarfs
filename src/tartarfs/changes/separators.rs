use super::blanks::{is_inside, Blanks, Ranges};
use super::entry::{encode_older_version, BLOCK_SIZE};
use crate::tartarfs::index::{names_inside_archive, VOLUME_LABEL};
use crate::tartarfs::item::link_target;
use crate::tartarfs::skipping_reader::SkippingReader;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use tar::Archive;

/// How many entries to look at, as the next one is almost always right.
const MOST_ENTRIES: usize = 1000;

/// An entry to put between comments, which has no effect as long as a later one stays as it is.
pub struct Separator {
    pub entry: Vec<u8>,
    pub header_of_later: u64,
    /// Whether there are only entries of the same directory in between. GNU tar would otherwise
    /// set the time of that too early.
    pub is_beside: bool,
}

impl Separator {
    /// Make an older version of one of the next entries after a position that aren't about to
    /// change.
    pub fn before(
        position: u64,
        archive_file: &File,
        blanks: &Blanks,
        changing: &Ranges,
    ) -> io::Result<Option<Self>> {
        let reader = SkippingReader::starting_at(archive_file, position)?;
        let mut for_link = None;
        let mut skipped: Vec<PathBuf> = Vec::new();
        let mut targets = Vec::new();
        for entry in Archive::new(reader).entries_with_seek()?.take(MOST_ENTRIES) {
            let entry = entry?;
            let header = position + entry.raw_file_position() - BLOCK_SIZE as u64;
            let entry_type = entry.header().entry_type();
            if entry_type.is_pax_global_extensions()
                || entry_type.as_byte() == VOLUME_LABEL
                || blanks.is_in_separator(header)
            {
                continue;
            }

            let path = normalized(&entry.path()?);
            let is_beside = skipped.iter().all(|other| other.parent() == path.parent());
            let is_apart = |other: &PathBuf| !path.starts_with(other) && !other.starts_with(&path);
            if !is_inside(changing, header)
                && skipped.iter().chain(&targets).all(is_apart)
                && let Some(entry) = encode_older_version(&entry)
            {
                let separator = Separator {
                    entry,
                    header_of_later: header,
                    is_beside,
                };
                if !entry_type.is_hard_link() {
                    return Ok(for_link.filter(|_| !is_beside).or(Some(separator)));
                }
                // older versions of Python make a copy of the file if something has its name
                for_link = for_link.or(Some(separator));
            }
            if entry_type.is_hard_link() {
                targets.push(normalized(&link_target(&entry)?));
            }
            skipped.push(path);
        }
        Ok(for_link)
    }

    pub fn size(&self) -> u64 {
        self.entry.len() as u64
    }
}

fn normalized(path: &Path) -> PathBuf {
    names_inside_archive(path).into_iter().collect()
}
