use super::archive_writer::ArchiveWriter;
use super::entry::{encode_hard_link, encode_header, BLOCK_SIZE};
use super::entry_writer::EntryWriter;
use super::state::{State, Version};
use crate::inode::Inode;
use crate::tartarfs::index::Location;
use crate::tartarfs::item::Content;
use crate::tartarfs::source::Staged;
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use tar::Header;

/// An item as it was when saving it started.
pub struct Unsaved {
    pub inode: Inode,
    pub version: Version,
    pub names_version: u64,
    pub path: PathBuf,
    pub entry: Option<Location>, // the version that the archive has
    links: Vec<HardLink>,
    pub needs_new_entry: bool,
    staged: Option<Staged>,
}

struct HardLink {
    path: PathBuf,
    entry: Option<Location>,
}

/// The new entries that an item got.
#[derive(Default)]
pub struct Written {
    pub content: Option<Location>,
    pub links: Vec<Option<Location>>,
}

impl State {
    /// Get an item to save, but only its new names if somebody is editing it.
    pub fn unsaved_without_edits(&self, inode: Inode) -> Option<Unsaved> {
        let unsaved = self.unsaved(inode)?;
        let before_edits = self.items.get(&inode)?.before_edits.clone();
        match before_edits.filter(|_| self.is_open_for_writing(inode)) {
            Some(version) => Some(Unsaved {
                version,
                staged: None,
                ..unsaved
            }),
            None => Some(unsaved),
        }
    }

    pub fn unsaved(&self, inode: Inode) -> Option<Unsaved> {
        let item = self.items.get(&inode)?;
        let links = item.names.iter().skip(1).map(|name| {
            Some(HardLink {
                path: self.path_in(name.parent, &name.name)?,
                entry: name.link.clone(),
            })
        });
        Some(Unsaved {
            inode,
            version: item.current_version(),
            names_version: item.names_version,
            path: self.path(inode)?,
            entry: item.entry.clone(),
            links: links.collect::<Option<_>>()?,
            needs_new_entry: item.needs_new_entry,
            staged: item.staged.clone(),
        })
    }
}

impl Unsaved {
    /// Save the item without writing its content again, if a new header is enough. Return whether
    /// it was.
    pub fn replace_header(
        &mut self,
        archive: &ArchiveWriter,
        archive_file: &File,
    ) -> io::Result<bool> {
        let has_right_size = |entry: &Location| self.has_content() || entry.content == entry.end;
        let is_enough = self.staged.is_none() && !self.needs_new_entry;
        let Some(entry) = self
            .entry
            .as_ref()
            .filter(|entry| is_enough && has_right_size(entry))
        else {
            self.needs_new_entry = true;
            return Ok(false);
        };

        let old_header = self.old_header(archive_file)?;
        let header = encode_header(&self.path, &self.version.attributes, old_header.as_ref())?;
        let mut is_replaced = archive.replace_header(entry, &header)?;
        for link in &self.links {
            if let Some(entry) = link.entry.as_ref().filter(|_| is_replaced) {
                let header = self.encode_link(link, old_header.as_ref())?;
                is_replaced = archive.replace_header(entry, &header)?;
            }
        }
        self.needs_new_entry = !is_replaced;
        Ok(is_replaced)
    }

    pub fn needs_new_entries(&self) -> bool {
        self.needs_new_entry || self.links.iter().any(|link| link.entry.is_none())
    }

    /// Write what the archive doesn't have yet.
    pub fn write_to(&self, writer: &mut EntryWriter, archive_file: &File) -> io::Result<Written> {
        let old_header = self.old_header(archive_file)?;
        let mut content = None;
        if self.needs_new_entry {
            let header = encode_header(&self.path, &self.version.attributes, old_header.as_ref())?;
            let start = writer.position();
            writer.write_all(&header)?;
            let content_start = writer.position();
            self.write_content(writer, archive_file)?;
            writer.finish_block()?;
            content = Some(Location {
                start,
                content: content_start,
                end: writer.position(),
                is_hard_link: false,
            });
        }

        let mut links = Vec::with_capacity(self.links.len());
        for link in &self.links {
            if link.entry.is_some() && !self.needs_new_entry {
                links.push(None);
                continue;
            }
            let start = writer.position();
            writer.write_all(&self.encode_link(link, old_header.as_ref())?)?;
            let end = writer.position();
            links.push(Some(Location {
                start,
                content: end,
                end,
                is_hard_link: true,
            }));
        }
        Ok(Written { content, links })
    }

    fn write_content(&self, writer: &mut EntryWriter, archive_file: &File) -> io::Result<()> {
        match (&self.staged, &self.entry) {
            (Some(Staged::InMemory(content)), _) => writer.write_all(content),
            (Some(Staged::OnDisk(file)), _) => writer.copy_from(file, 0..self.size()),
            (None, Some(entry)) if self.has_content() => {
                writer.copy_from(archive_file, entry.content..entry.end)
            }
            _ => Ok(()),
        }
    }

    fn encode_link(&self, link: &HardLink, old_header: Option<&Header>) -> io::Result<Vec<u8>> {
        encode_hard_link(&link.path, &self.path, &self.version.attributes, old_header)
    }

    fn old_header(&self, archive_file: &File) -> io::Result<Option<Header>> {
        let Some(entry) = &self.entry else {
            return Ok(None);
        };
        let mut block = Header::new_old();
        let start = entry.content - BLOCK_SIZE as u64;
        archive_file.read_exact_at(block.as_mut_bytes(), start)?;
        Ok(Some(block))
    }

    fn has_content(&self) -> bool {
        matches!(
            self.version.attributes.content,
            Content::File { .. } | Content::SparseFile { .. }
        )
    }

    fn size(&self) -> u64 {
        match self.version.attributes.content {
            Content::File { size, .. } | Content::SparseFile { size, .. } => size,
            _ => 0,
        }
    }
}
