use super::entry::{encode_header, BLOCK_SIZE};
use super::state::State;
use super::tail::TailWriter;
use crate::inode::Inode;
use crate::tartarfs::index::Location;
use crate::tartarfs::item::{ArchiveItem, Content};
use crate::tartarfs::source::Staged;
use std::fs::File;
use std::io::{self, Write};
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use tar::Header;

/// An item as it was when saving it started.
pub struct Unsaved {
    pub inode: Inode,
    pub version: u64,
    pub path: PathBuf,
    pub entry: Option<Location>,   // the version that the archive has
    pub replaced: Vec<Range<u64>>, // what it was renamed over
    attributes: ArchiveItem,
    staged: Option<Staged>,
}

impl State {
    pub fn unsaved(&self, inode: Inode) -> Option<Unsaved> {
        let item = self.items.get(&inode)?;
        Some(Unsaved {
            inode,
            version: item.version,
            path: self.path(inode)?,
            entry: item.entry.clone(),
            replaced: item.replaced.clone(),
            attributes: item.attributes.without_children(),
            staged: item.staged.clone(),
        })
    }
}

impl Unsaved {
    /// Where the archive has the entry, if a new header is enough to save the item.
    pub fn entry_to_keep(&self) -> Option<&Location> {
        self.entry.as_ref().filter(|entry| {
            let has_right_size = self.has_content() || entry.content == entry.end;
            let is_after_replaced = self.replaced.iter().all(|range| range.start < entry.start);
            self.staged.is_none() && has_right_size && is_after_replaced
        })
    }

    pub fn encode_header(&self, archive_file: &File) -> io::Result<Vec<u8>> {
        let mut old_header = None;
        if let Some(entry) = &self.entry {
            let mut block = Header::new_old();
            let start = entry.content - BLOCK_SIZE as u64;
            archive_file.read_exact_at(block.as_mut_bytes(), start)?;
            old_header = Some(block);
        }
        encode_header(&self.path, &self.attributes, old_header.as_ref())
    }

    pub fn write_to(&self, archive: &mut TailWriter, archive_file: &File) -> io::Result<Location> {
        let start = archive.position();
        archive.write_all(&self.encode_header(archive_file)?)?;
        let content = archive.position();
        match (&self.staged, &self.entry) {
            (Some(Staged::InMemory(content)), _) => archive.write_all(content)?,
            (Some(Staged::OnDisk(file)), _) => archive.copy_from(file, 0..self.size())?,
            (None, Some(entry)) if self.has_content() => {
                archive.copy_from(archive_file, entry.content..entry.end)?
            }
            _ => {}
        }
        archive.finish_block()?;
        let end = archive.position();
        Ok(Location {
            start,
            content,
            end,
        })
    }

    fn has_content(&self) -> bool {
        matches!(
            self.attributes.content,
            Content::File { .. } | Content::SparseFile { .. }
        )
    }

    fn size(&self) -> u64 {
        match self.attributes.content {
            Content::File { size, .. } | Content::SparseFile { size, .. } => size,
            _ => 0,
        }
    }
}
