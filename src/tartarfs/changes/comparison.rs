use super::entry::BLOCK_SIZE;
use super::state::State;
use crate::inode::Inode;
use crate::tartarfs::index::{path_inside_archive, Index, Location, ROOT};
use crate::tartarfs::item::{mtime_of, ArchiveItem, Content};
use crate::tartarfs::pax_sparse::path_of;
use crate::tartarfs::skipping_reader::SkippingReader;
use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};
use tar::Archive;

/// How many paths are told about.
const MOST_NAMED: usize = 10;

impl State {
    /// Whether an archive that another program has written to still has every entry where it was, so
    /// that the content can still come from it. That's so if it only got more entries or a new time.
    pub fn has_every_entry(&self, archive_file: &File) -> io::Result<bool> {
        for (entry, inode, _) in self.entries_in_order() {
            if !self.has_entry(entry, inode, archive_file)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn has_entry(&self, entry: &Location, inode: Inode, archive_file: &File) -> io::Result<bool> {
        let mut archive = Archive::new(SkippingReader::starting_at(archive_file, entry.start));
        let Some(found) = archive.entries()?.next() else {
            return Ok(false);
        };
        let mut found = found?;
        let global_records = self.original.global_records();
        let global = global_records.attributes_for(&mut found, entry.start)?;
        let mtime = global.mtime().or(mtime_of(&mut found)?);
        let header = found.header();
        let content = entry.start + found.raw_file_position();
        let end = content + found.size().next_multiple_of(BLOCK_SIZE as u64);
        let is_sparse = header.entry_type().is_gnu_sparse(); // where the size is that of the file
        let is_same = content == entry.content
            && header.entry_type().is_hard_link() == entry.is_hard_link
            && (is_sparse || entry.is_hard_link || end == entry.end)
            && self
                .saved_attributes(inode)
                .is_none_or(|item| has_mtime(mtime, item));
        if !is_same || self.moved.contains(&inode) {
            return Ok(is_same); // it had another path
        }
        let path = path_inside_archive(&path_of(&mut found)?);
        Ok(self.paths(inode).contains(&path))
    }

    /// The attributes that the archive has for a file, if they are still known.
    fn saved_attributes(&self, inode: Inode) -> Option<&ArchiveItem> {
        let item = self.items.get(&inode);
        let before_edits = item.and_then(|item| item.before_edits.as_ref());
        let is_touched = self.unsaved.contains(&inode) && !self.moved.contains(&inode);
        let saved = match before_edits {
            Some(version) => Some(&version.attributes),
            None => self.attributes(inode).filter(|_| !is_touched),
        };
        saved.filter(|item| {
            matches!(
                item.content,
                Content::File { .. } | Content::SparseFile { .. }
            )
        })
    }

    fn paths(&self, inode: Inode) -> Vec<PathBuf> {
        if inode == ROOT {
            return vec![PathBuf::new()];
        }
        let names: Vec<_> = match self.items.get(&inode) {
            Some(item) => {
                let names = item.names.iter();
                names.map(|name| (name.parent, &*name.name)).collect()
            }
            None => self.original.names(inode).collect(),
        };
        let paths = names.into_iter();
        paths
            .filter_map(|(parent, name)| self.path_in(parent, name))
            .collect()
    }

    /// Say what the archive still has up to a position although it was moved or deleted, without
    /// what is in moved or deleted directories.
    pub fn describe_outdated(&self, archive_file: &File, end: u64) -> io::Result<Option<String>> {
        let index = Index::from_archive(archive_file)?;
        let mut paths = Vec::new();
        let mut directories = vec![(ROOT, ROOT, PathBuf::new())];
        while let Some((old, new, path)) = directories.pop() {
            for (name, old_child) in index.children(old).into_iter().flatten() {
                let path = path.join(name);
                let is_ours = index
                    .entry(*old_child)
                    .is_none_or(|entry| entry.start < end);
                match self.child(new, name) {
                    Some(child) => directories.push((*old_child, child, path)),
                    None if is_ours => paths.push(path.display().to_string()),
                    None => {}
                }
            }
        }
        paths.sort_unstable();
        let others = paths.len().saturating_sub(MOST_NAMED);
        paths.truncate(MOST_NAMED);
        let named = paths.join(", ");
        Ok(match (paths.is_empty(), others) {
            (true, _) => None,
            (_, 0) => Some(named),
            _ => Some(format!("{named} and {others} more")),
        })
    }
}

/// Whether a file has the time of an entry, which some programs round up.
fn has_mtime(mtime: Option<SystemTime>, item: &ArchiveItem) -> bool {
    mtime.is_none_or(|found| {
        let rest = found.duration_since(item.mtime);
        rest.unwrap_or_else(|error| error.duration()) <= Duration::from_secs(1)
    })
}
