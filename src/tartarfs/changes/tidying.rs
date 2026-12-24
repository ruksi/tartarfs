use super::archive_writer::ArchiveWriter;
use super::state::{Item, State};
use super::Changes;
use crate::inode::Inode;
use crate::tartarfs::index::Location;
use crate::tartarfs::item::{Content, Piece};
use std::io;
use std::mem;

impl Changes {
    /// Move what programs would otherwise extract wrong to the end.
    pub(super) fn move_misplaced(&self, archive: &mut ArchiveWriter) -> io::Result<()> {
        let mut state = self.state_mut();
        let mut entries = Vec::new();
        for inode in state.misplaced_items() {
            if let Some(item) = state.item_mut(inode) {
                entries.extend(item.entries().map(|entry| (inode, entry.clone())));
            }
        }
        drop(state);
        self.move_to_end(archive, &entries)
    }

    /// Move entries as they are, in an order where links come after the content.
    fn move_to_end(
        &self,
        archive: &mut ArchiveWriter,
        entries: &[(Inode, Location)],
    ) -> io::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut starts = Vec::with_capacity(entries.len());
        archive.append(|writer| {
            for (_, entry) in entries {
                starts.push(writer.position());
                writer.copy_from(&self.archive_file, entry.range())?;
            }
            Ok(())
        })?;

        let mut state = self.state_mut();
        let mut hidden = Vec::new();
        for ((inode, entry), start) in entries.iter().zip(starts) {
            hidden.extend(state.mark_moved_to(*inode, entry, start));
        }
        drop(state);
        let outdated = entries.iter().map(|(_, entry)| entry.clone()).collect();
        self.discard_in_order(archive, hidden, outdated)
    }
}

impl State {
    /// Note that an entry is somewhere else now. Return what only the old one kept out of sight.
    fn mark_moved_to(&mut self, inode: Inode, old: &Location, start: u64) -> Vec<Location> {
        let Some(item) = self.item_mut(inode) else {
            return Vec::new();
        };
        let entry = Location {
            start,
            content: old.content - old.start + start,
            end: old.end - old.start + start,
            is_hard_link: old.is_hard_link,
        };
        if !old.is_hard_link {
            item.replace_entry(entry);
            return mem::take(&mut item.hidden);
        }
        let mut links = item.names.iter_mut().filter_map(|name| name.link.as_mut());
        if let Some(link) = links.find(|link| link.start == old.start) {
            *link = entry;
        }
        Vec::new()
    }
}

impl Item {
    /// The entries that the archive has for the item, starting with the content.
    fn entries(&self) -> impl Iterator<Item = &Location> {
        let links = self.names.iter().filter_map(|name| name.link.as_ref());
        self.entry.iter().chain(links)
    }

    /// Note that the archive has the content in another entry now, and return the old one.
    pub fn replace_entry(&mut self, entry: Location) -> Option<Location> {
        match (&mut self.attributes.content, &self.entry) {
            (Content::File { offset, .. }, _) => *offset = entry.content,
            (Content::SparseFile { pieces, .. }, Some(old)) => {
                let moved = pieces.iter().map(|piece| Piece {
                    offset: piece.offset - old.content + entry.content,
                    ..*piece
                });
                *pieces = moved.collect();
            }
            _ => {}
        }
        self.move_count += 1;
        self.entry.replace(entry)
    }
}
