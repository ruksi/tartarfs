use super::archive_writer::ArchiveWriter;
use super::entry::{encode_hard_link, encode_header, OldHeader, BLOCK_SIZE};
use super::entry_writer::EntryWriter;
use super::gaps::Gaps;
use super::moves::TakenPaths;
use super::state::{State, Version};
use crate::inode::Inode;
use crate::tartarfs::disk;
use crate::tartarfs::global_records::GlobalRecords;
use crate::tartarfs::index::Location;
use crate::tartarfs::item::Content;
use crate::tartarfs::source::{Staged, MEMORY_LIMIT};
use std::fs::File;
use std::io::{self, Write};
use std::iter;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// An item as it was when saving it started.
pub struct Unsaved {
    pub inode: Inode,
    pub version: Version,
    pub names_version: u64,
    pub path: PathBuf,
    path_start: Arc<[u8]>, // in the archive, like the ones of the links
    global_records: Arc<GlobalRecords>,
    pub entry: Option<Location>, // the version that the archive has
    hidden: Vec<Location>,
    hidden_above: u64, // where the last older version of a directory that it's in ends
    replaced: Vec<Location>,
    links: Vec<HardLink>,
    pub needs_new_entry: bool,
    has_bad_place: bool,
    is_covered: bool, // so that older entries would show without something else in the archive
    pub staged: Option<Staged>,
    has_grown: bool,    // so that the archive has the content already
    is_exchanged: bool, // so that the archive has to get it at once with another
}

struct HardLink {
    path: PathBuf,
    path_start: Arc<[u8]>,
    entry: Option<Location>,
}

/// The new entries that an item got.
#[derive(Default)]
pub struct Written {
    pub content: Option<Location>,
    pub links: Vec<Option<Location>>,
}

impl State {
    /// Get an item to save, but only its new names if somebody is editing it, or if edits are lost.
    pub fn unsaved_without_edits(&mut self, inode: Inode) -> Option<Unsaved> {
        let unsaved = self.unsaved(inode)?;
        let before_edits = self.items.get(&inode)?.before_edits.clone();
        let can_save_edits = !self.is_open_for_writing(inode) && !self.has_lost_edits(inode);
        match before_edits.filter(|_| !can_save_edits) {
            Some(version) => Some(Unsaved {
                version,
                staged: None,
                ..unsaved
            }),
            None => Some(unsaved),
        }
    }

    pub fn unsaved(&mut self, inode: Inode) -> Option<Unsaved> {
        let staged = self.items.get_mut(&inode)?.staged.as_mut();
        let staged = staged.map(Staged::start_saving);
        let item = self.items.get(&inode)?;
        let is_covered = self.detached.contains(&inode);
        let links = item.names.iter().skip(1).map(|name| {
            let path = self.path_in(name.parent, &name.name)?;
            Some(HardLink {
                path_start: self.original.path_start(&path),
                path,
                entry: name.link.clone(),
            })
        });
        let path = self.path(inode)?;
        Some(Unsaved {
            inode,
            version: item.current_version(),
            names_version: item.names_version,
            path_start: self.original.path_start(&path),
            global_records: self.original.global_records(),
            path,
            entry: item.entry.clone(),
            hidden: item.hidden.clone(),
            hidden_above: self.end_of_hidden_above(inode),
            replaced: item.replaced.clone(),
            links: links.collect::<Option<_>>()?,
            needs_new_entry: item.needs_new_entry || is_covered,
            has_bad_place: item.has_bad_place,
            is_covered,
            staged,
            has_grown: false,
            is_exchanged: item.exchanged_with.is_some(),
        })
    }
}

impl Unsaved {
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        let links = self.links.iter().map(|link| link.path.as_path());
        iter::once(self.path.as_path()).chain(links)
    }

    /// Whether the archive can have the item where the entry is, without another version of it.
    /// That's only worth it as long as most of the content stays the same.
    fn fits_in(&self, entry: &Location) -> bool {
        let end = entry.content + self.size().next_multiple_of(BLOCK_SIZE as u64);
        !self.needs_new_entry
            && match &self.staged {
                Some(_) if self.has_grown => true,
                Some(staged) => {
                    end == entry.end && is_mostly_kept(staged.edited().size(), self.size())
                }
                None => self.has_content() || entry.content == entry.end,
            }
    }

    /// Whether the entry of a file can be longer, as most of the content is there already and
    /// there's space after it.
    fn can_grow(&self, entry: &Location, archive: &ArchiveWriter) -> bool {
        let new_end = entry.content + self.size().next_multiple_of(BLOCK_SIZE as u64);
        let is_growing = new_end > entry.end;
        let staged = self.staged.as_ref();
        !self.needs_new_entry
            && is_growing
            && staged.is_some_and(|staged| is_mostly_kept(staged.edited().size(), self.size()))
            && archive.has_space_after(entry, new_end)
    }

    /// Leave an outdated time only in the header, where the new one can take its place in the same
    /// step as everything else. Return whether the archive has to be synced before that.
    pub fn remove_old_mtime(
        &self,
        archive: &mut ArchiveWriter,
        archive_file: &File,
    ) -> io::Result<bool> {
        let entry = self.entry.as_ref();
        let Some(entry) = entry.filter(|e| self.fits_in(e) || self.can_grow(e, archive)) else {
            return Ok(false);
        };
        let mut is_changed = false;
        let links = self.links.iter().filter_map(|link| link.entry.as_ref());
        for entry in links.chain([entry]) {
            let old_header = OldHeader::read(entry, archive_file, &self.global_records)?;
            let item = &self.version.attributes;
            if let Some(records) = old_header.records_without_old_mtime(item) {
                is_changed |= archive.replace_records(entry, &records)?;
            }
        }
        Ok(is_changed)
    }

    /// Make the entry of a file longer if that's possible. Return whether it was.
    ///
    /// If it stops halfway, what hasn't been synced of the file can be damaged. That can't happen
    /// with a new entry, but writing one takes longer the more of the content stays the same.
    pub fn grow(&mut self, archive: &mut ArchiveWriter, archive_file: &File) -> io::Result<bool> {
        let (Some(entry), Some(staged)) = (&self.entry, &self.staged) else {
            return Ok(false);
        };
        if !self.can_grow(entry, archive) {
            return Ok(false);
        }
        let old_size = entry.end - entry.content;
        let new_end = entry.content + self.size().next_multiple_of(BLOCK_SIZE as u64);
        let old_header = self.old_header(archive_file)?;
        let header = self.encode_header(old_header.as_ref())?;
        if !archive.can_replace_header(entry, &header)? {
            return Ok(false);
        }

        write_over(entry, staged, archive)?;
        archive.grow(entry, new_end, &header, |writer| {
            staged.read_edited(old_size..self.size(), |data, _| writer.write_all(data))?;
            writer.finish_block()
        })?;
        self.has_grown = true;
        self.entry = Some(Location {
            end: new_end,
            ..entry.clone()
        });
        Ok(true)
    }

    /// Write what has been edited over the old content, if a new header is enough for the rest.
    /// Return whether the content has to be on the disk before the header, as it's longer now.
    pub fn replace_content(
        &self,
        archive: &mut ArchiveWriter,
        archive_file: &File,
    ) -> io::Result<bool> {
        let (Some(entry), Some(staged)) = (&self.entry, &self.staged) else {
            return Ok(false);
        };
        if self.has_grown {
            return Ok(false);
        }
        let old_header = self.old_header(archive_file)?;
        let header = self.encode_header(old_header.as_ref())?;
        if !self.fits_in(entry) || !archive.can_replace_header(entry, &header)? {
            return Ok(false);
        }

        archive.mark_changed();
        write_over(entry, staged, archive)?;
        let end = entry.content + self.size();
        archive.write_content(&vec![0; (entry.end - end) as usize], end)?;
        let old_size = old_header.and_then(|header| header.size());
        Ok(old_size < Some(self.size()))
    }

    /// The entries that will get a header which separators before them don't go with.
    pub fn entries_to_free(
        &self,
        archive: &ArchiveWriter,
        archive_file: &File,
    ) -> io::Result<Vec<Range<u64>>> {
        let Some(entry) = self.entry.as_ref().filter(|entry| self.fits_in(entry)) else {
            return Ok(Vec::new());
        };
        let links = self.links.iter().filter_map(|link| link.entry.as_ref());
        if !links.chain([entry]).any(|e| archive.has_separators_for(e)) {
            return Ok(Vec::new());
        }

        let old_header = self.old_header(archive_file)?;
        let mut found = Vec::new();
        if archive.needs_other_separators(entry, &self.encode_header(old_header.as_ref())?)? {
            found.push(entry.range());
        }
        for link in &self.links {
            if let Some(entry) = link.entry.as_ref()
                && let header = self.encode_link(link, old_header.as_ref(), archive_file)?
                && archive.needs_other_separators(entry, &header)?
            {
                found.push(entry.range());
            }
        }
        Ok(found)
    }

    /// Save the item without writing all of its content again, if that's enough. Return whether it
    /// was.
    pub fn replace_header(
        &mut self,
        archive: &mut ArchiveWriter,
        archive_file: &File,
    ) -> io::Result<bool> {
        let entry = self.entry.as_ref().filter(|entry| self.fits_in(entry));
        let Some(entry) = entry else {
            self.needs_new_entry = true;
            return Ok(false);
        };

        let old_header = self.old_header(archive_file)?;
        let header = self.encode_header(old_header.as_ref())?;
        let mut is_replaced = archive.replace_header(entry, &header)?;
        for link in &self.links {
            if let Some(entry) = link.entry.as_ref().filter(|_| is_replaced) {
                let header = self.encode_link(link, old_header.as_ref(), archive_file)?;
                is_replaced = archive.replace_header(entry, &header)?;
            }
        }
        self.needs_new_entry = !is_replaced;
        Ok(is_replaced)
    }

    /// Get what goes to another archive, unless that's nothing worth it, or a part of the content is
    /// only in this one and can't be read.
    pub fn for_other_archive(self, is_readable: bool, is_moved: bool) -> Option<Self> {
        let has_new_path = is_moved || self.links.iter().any(|link| link.entry.is_none());
        let (staged, entry) = match &self.staged {
            Some(staged) => match staged.whole(self.size()) {
                Some(whole) => (Some(whole), None),
                None if is_readable => (self.staged, self.entry),
                None => return None,
            },
            None if self.entry.is_some() && has_new_path && is_readable => (None, self.entry),
            None if self.entry.is_some() => return None,
            None => (None, None),
        };
        let links = self.links.into_iter().map(|link| HardLink {
            entry: None,
            ..link
        });
        Some(Unsaved {
            entry,
            links: links.collect(),
            needs_new_entry: true,
            staged,
            ..self
        })
    }

    pub fn is_small(&self) -> bool {
        self.size() <= MEMORY_LIMIT
    }

    pub fn has_one_name(&self) -> bool {
        self.links.is_empty()
    }

    pub fn needs_new_entries(&self) -> bool {
        self.needs_new_entry || self.links.iter().any(|link| link.entry.is_none())
    }

    /// Take a gap for the new entries, if one is large enough and in the right place.
    pub fn take_gap(
        &self,
        gaps: &mut Gaps,
        taken: &TakenPaths,
        archive_file: &File,
    ) -> io::Result<Option<Range<u64>>> {
        let new_links = self.links.iter().filter(|link| self.needs_new_link(link));
        let content = self.needs_new_entry.then_some(&self.path);
        let mut paths = content.into_iter().chain(new_links.map(|link| &link.path));
        let first_place = paths.try_fold(self.first_place(), |first, path| {
            Some(first.max(taken.first_place_for(path, self.inode)?))
        });
        // entries that can't be erased have to stay hidden, so the new ones come after them, and only
        // the ones at the end show all at once
        let can_fill_gap = self.needs_new_entries() && !self.has_bad_place && !self.is_exchanged;
        let Some(first_place) = first_place.filter(|_| can_fill_gap) else {
            return Ok(None);
        };

        let old_header = self.old_header(archive_file)?;
        let mut size = 0;
        if self.needs_new_entry {
            let header = self.encode_header(old_header.as_ref())?;
            size += header.len() as u64 + self.content_size().next_multiple_of(BLOCK_SIZE as u64);
        }
        for link in self.links.iter().filter(|link| self.needs_new_link(link)) {
            let header = self.encode_link(link, old_header.as_ref(), archive_file)?;
            size += header.len() as u64;
        }
        Ok(gaps.take(size, first_place..))
    }

    /// Where the new entries could be at the earliest, so that erasing one of the older entries is
    /// enough to show them, and nothing older shows meanwhile.
    fn first_place(&self) -> u64 {
        let hidden = self.hidden.iter();
        let others = self.replaced.iter().chain(&self.entry);
        let links = self.links.iter().filter_map(|link| link.entry.as_ref());
        let before: Vec<_> = match self.shown_next() {
            Some(_) => hidden.collect(),
            None => hidden.chain(others).chain(links).collect(),
        };
        let ends = before.iter().map(|entry| entry.end);
        ends.max().unwrap_or(0).max(self.hidden_above)
    }

    /// The older entry that new ones can come before, as they show once it's erased. There's none if
    /// they have to come after all of them.
    fn shown_next(&self) -> Option<&Location> {
        match &self.replaced[..] {
            _ if !self.needs_new_entry => None, // links have to come after the content
            [] => self.entry.as_ref(),
            [replaced] if self.links.is_empty() => Some(replaced),
            _ => None,
        }
    }

    /// Where the older entries start that have to be erased before the others: the one that the new
    /// ones came before, or the ones that something else covers for now.
    pub fn erased_first(&self, written: &Written) -> Vec<u64> {
        let Some(content) = &written.content else {
            return Vec::new();
        };
        let replaced = self.replaced.iter().map(|entry| entry.start);
        if self.is_covered {
            let last = replaced.clone().max();
            let entry = self.entry.iter().map(|entry| entry.start);
            return replaced
                .chain(entry.filter(|start| Some(*start) < last))
                .collect();
        }
        let next = self.shown_next().map(|entry| entry.start);
        next.into_iter()
            .filter(|start| *start > content.start)
            .collect()
    }

    fn needs_new_link(&self, link: &HardLink) -> bool {
        self.needs_new_entry || link.entry.is_none()
    }

    /// Write what the archive doesn't have yet.
    pub fn write_to(&self, writer: &mut EntryWriter, archive_file: &File) -> io::Result<Written> {
        let old_header = self.old_header(archive_file)?;
        let mut content = None;
        if self.needs_new_entry {
            let header = self.encode_header(old_header.as_ref())?;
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
            if !self.needs_new_link(link) {
                links.push(None);
                continue;
            }
            let start = writer.position();
            writer.write_all(&self.encode_link(link, old_header.as_ref(), archive_file)?)?;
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
        let old_content = self.entry.as_ref().filter(|_| self.has_content());
        let old_content = old_content.map(|entry| entry.content..entry.end);
        let Some(staged) = &self.staged else {
            return old_content.map_or(Ok(()), |range| writer.copy_from(archive_file, range));
        };
        for (part, is_edited) in staged.edited().split(0..self.size()) {
            if is_edited {
                staged.read_edited(part, |data, _| writer.write_all(data))?;
            } else {
                let content = old_content.as_ref().ok_or(io::ErrorKind::NotFound)?;
                let part = content.start + part.start..content.start + part.end;
                writer.copy_from(archive_file, part)?;
            }
        }
        Ok(())
    }

    fn encode_link(
        &self,
        link: &HardLink,
        old_header: Option<&OldHeader>,
        archive_file: &File,
    ) -> io::Result<Vec<u8>> {
        let path = archived(&link.path_start, &link.path);
        let target = archived(&self.path_start, &self.path);
        let old = self.read_old_header(link.entry.as_ref(), archive_file)?;
        let item = &self.version.attributes;
        Ok(encode_hard_link(
            &path,
            &target,
            item,
            old_header,
            old.as_ref(),
            &self.global_records,
        ))
    }

    fn encode_header(&self, old_header: Option<&OldHeader>) -> io::Result<Vec<u8>> {
        let path = archived(&self.path_start, &self.path);
        let is_content_new = self.staged.is_some();
        let item = &self.version.attributes;
        encode_header(path, item, old_header, is_content_new, &self.global_records)
    }

    fn old_header(&self, archive_file: &File) -> io::Result<Option<OldHeader>> {
        self.read_old_header(self.entry.as_ref(), archive_file)
    }

    fn read_old_header(
        &self,
        entry: Option<&Location>,
        archive_file: &File,
    ) -> io::Result<Option<OldHeader>> {
        let read = match self.needs_new_entry {
            true => OldHeader::read_for_new_entry,
            false => OldHeader::read,
        };
        let read = |entry| read(entry, archive_file, &self.global_records);
        match entry.map(read).transpose() {
            // new ones only lose what tartarfs doesn't show, like ACLs
            Err(e) if self.needs_new_entry && disk::failed_position(&e).is_some() => Ok(None),
            header => header,
        }
    }

    /// How much the archive will have of the content, which is less than all for sparse files.
    fn content_size(&self) -> u64 {
        match (&self.staged, &self.entry) {
            (None, Some(entry)) if self.has_content() => entry.end - entry.content,
            _ => self.size(),
        }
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

/// A path as the archive has it.
fn archived(path_start: &[u8], path: &Path) -> Vec<u8> {
    [path_start, path.as_os_str().as_bytes()].concat()
}

/// Whether at least half of a file stays as it was.
pub fn is_mostly_kept(edited: u64, size: u64) -> bool {
    edited.saturating_mul(2) <= size
}

/// Write the edited parts to an entry, as far as it goes.
fn write_over(entry: &Location, staged: &Staged, archive: &ArchiveWriter) -> io::Result<()> {
    let parts = staged.edited().split(0..entry.end - entry.content);
    for (part, _) in parts.into_iter().filter(|(_, is_edited)| *is_edited) {
        staged.read_edited(part, |data, start| {
            archive.write_content(data, entry.content + start)
        })?;
    }
    Ok(())
}
