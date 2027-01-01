use super::archive_writer::ArchiveWriter;
use super::gaps::Gaps;
use super::state::{Item, State};
use super::Changes;
use crate::inode::Inode;
use crate::tartarfs::index::Location;
use crate::tartarfs::item::{Content, Piece};
use std::collections::HashSet;
use std::io;
use std::mem;
use std::ops::Range;
use tracing::debug;

/// How much is moved at most to make an archive smaller, as unmounting takes that much longer.
const MOST_MOVED: u64 = 4 * 1024 * 1024 * 1024;

/// How much is moved to get rid of any gaps, as that takes hardly any time.
pub const CHEAP_TO_MOVE: u64 = 4 * 1024 * 1024;

/// How much is copied before the old entries are erased, as the disk has to have room for both.
const MOST_AT_A_TIME: u64 = 64 * 1024 * 1024;

/// An entry to move as it is.
struct Moving {
    inode: Inode,
    entry: Location,
}

impl Changes {
    /// Make the archive smaller by moving the last entries to gaps, which are only a few unless a large
    /// part of it is gaps. If those are too large, copying them to the end first leaves one gap that
    /// has room for all, which also gets rid of the last small gaps.
    pub(super) fn shrink(&self, archive: &mut ArchiveWriter) -> io::Result<()> {
        if self.state().items.is_empty() || !archive.has_gaps() {
            return Ok(()); // since nothing has changed, or there's nothing to fill
        }
        let mut most = CHEAP_TO_MOVE;
        if has_large_gaps(archive) {
            let moved = self.fill_from_end(archive, MOST_MOVED)?;
            if has_large_gaps(archive) {
                most = most.max((MOST_MOVED - moved) / 2);
            }
        } else {
            self.fill_from_end(archive, CHEAP_TO_MOVE)?;
        }
        let last = self.last_with_gaps(archive, most);
        let Some(first) = last.first().map(|moving| moving.entry.start) else {
            return Ok(());
        };
        self.move_to_end(archive, &last)?;
        self.fill_in_order(archive, first)
    }

    /// Move the last entries to gaps until one of them doesn't fit. Return how much was moved.
    fn fill_from_end(&self, archive: &mut ArchiveWriter, most: u64) -> io::Result<u64> {
        let mut entries = self.state().entries_to_move();
        let mut taken = HashSet::new();
        let mut total = 0;
        loop {
            let mut state = self.state_mut();
            let mut gaps = archive.gaps();
            let mut batch = Vec::new();
            let mut size = 0;
            while size < MOST_AT_A_TIME
                && let Some(last) = entries.pop()
            {
                if taken.contains(&last.entry.start) {
                    continue;
                }
                let group = state.take_gap_for(&last, &mut gaps, &taken);
                let group_size: u64 = group.iter().map(|(_, moving)| moving.entry.size()).sum();
                if group.is_empty() || total + size + group_size > most {
                    entries.push(last);
                    break;
                }
                size += group_size;
                taken.extend(group.iter().map(|(_, moving)| moving.entry.start));
                batch.extend(group);
            }
            drop(state);
            if batch.is_empty() {
                return Ok(total);
            }

            batch.sort_unstable_by_key(|(place, _)| place.start);
            self.move_to_gaps(archive, &batch)?;
            total += size;
        }
    }

    /// Move entries to the gaps before them that end after a position, and keep their order.
    fn fill_in_order(&self, archive: &mut ArchiveWriter, first: u64) -> io::Result<()> {
        let mut entries = self.state().entries_to_move();
        entries.retain(|moving| moving.entry.start >= first);
        let mut entries = entries.into_iter().peekable();
        loop {
            let gaps = archive.gaps_in_order().into_iter();
            let mut gaps = gaps.filter(|gap| gap.end > first).peekable();
            let mut batch = Vec::new();
            let mut size = 0;
            while size < MOST_AT_A_TIME
                && let (Some(moving), Some(gap)) = (entries.peek(), gaps.peek_mut())
                && gap.start < moving.entry.start
            {
                let end = gap.start + moving.entry.size();
                if end > gap.end {
                    gaps.next();
                    continue;
                }
                let place = gap.start..end;
                gap.start = end;
                size += moving.entry.size();
                batch.extend(entries.next().map(|moving| (place, moving)));
            }
            if batch.is_empty() {
                return Ok(());
            }
            self.move_to_gaps(archive, &batch)?;
        }
    }

    /// Move entries to places that are in order.
    fn move_to_gaps(
        &self,
        archive: &mut ArchiveWriter,
        batch: &[(Range<u64>, Moving)],
    ) -> io::Result<()> {
        debug!("Moving {} entries to gaps", batch.len());
        archive.fill(batch, |moving, writer| {
            writer.copy_from(&self.archive_file, moving.entry.range())
        })?;
        let moved = batch.iter().map(|(place, moving)| (moving, place.start));
        self.discard_moved(archive, moved)
    }

    /// Find the most entries at the end that have a large part of gaps among them, or any gaps if
    /// moving them is cheap.
    fn last_with_gaps(&self, archive: &ArchiveWriter, most: u64) -> Vec<Moving> {
        let mut entries = self.state().entries_to_move();
        let mut first = entries.len();
        let mut found = entries.len();
        let (mut size, mut gaps_size) = (0, 0);
        for gap in archive.gaps_in_order().into_iter().rev() {
            while first > 0 && entries[first - 1].entry.start >= gap.end {
                first -= 1;
                size += entries[first].entry.size();
            }
            gaps_size += gap.end - gap.start;
            if size > most {
                break;
            }
            if size <= CHEAP_TO_MOVE || is_large_part(gaps_size, size + gaps_size) {
                found = first;
            }
        }
        entries.split_off(found)
    }

    /// Move what programs would otherwise extract wrong to the end.
    pub(super) fn move_misplaced(&self, archive: &mut ArchiveWriter) -> io::Result<()> {
        let mut state = self.state_mut();
        let mut misplaced = Vec::new();
        for inode in state.misplaced_items() {
            if let Some(item) = state.item_mut(inode) {
                let entries = item.entries().cloned();
                let entries = entries.filter(|entry| archive.is_movable(entry.start));
                misplaced.extend(entries.map(|entry| Moving { inode, entry }));
            }
        }
        drop(state);
        self.move_to_end(archive, &misplaced)
    }

    /// Move entries that are in an order where links come after the content.
    fn move_to_end(&self, archive: &mut ArchiveWriter, entries: &[Moving]) -> io::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut starts = Vec::with_capacity(entries.len());
        archive.append(|writer| {
            for moving in entries {
                starts.push(writer.position());
                writer.copy_from(&self.archive_file, moving.entry.range())?;
            }
            Ok(())
        })?;
        self.discard_moved(archive, entries.iter().zip(starts))
    }

    /// Erase entries that have a copy somewhere else now.
    fn discard_moved<'a>(
        &self,
        archive: &mut ArchiveWriter,
        moved: impl Iterator<Item = (&'a Moving, u64)>,
    ) -> io::Result<()> {
        let mut state = self.state_mut();
        let mut hidden = Vec::new();
        let mut hiding = Vec::new();
        let mut others = Vec::new();
        for (moving, start) in moved {
            hidden.extend(state.mark_moved_to(moving, start));
            // the new links aren't links to an old entry that comes later than the new one
            match !moving.entry.is_hard_link && start < moving.entry.start {
                true => hiding.push(moving.entry.clone()),
                false => others.push(moving.entry.clone()),
            }
        }
        drop(state);
        self.discard_in_order(archive, [hidden, hiding, others])
    }
}

impl State {
    fn entries_to_move(&self) -> Vec<Moving> {
        let entries = self.entries_in_order().into_iter();
        let moving = entries.map(|(entry, inode, _)| Moving {
            inode,
            entry: entry.clone(),
        });
        moving.collect()
    }

    /// Find a place for an entry in the gaps before it. A link has to stay after the content, or
    /// everything that the archive has for the item moves with it.
    fn take_gap_for(
        &mut self,
        last: &Moving,
        gaps: &mut Gaps,
        taken: &HashSet<u64>,
    ) -> Vec<(Range<u64>, Moving)> {
        let entry = &last.entry;
        let entries: Vec<_> = match self.item_mut(last.inode) {
            Some(item) => item.entries().cloned().collect(),
            None => return Vec::new(),
        };
        let first = self.end_of_hidden_above(last.inode);
        let content = entries.iter().find(|entry| !entry.is_hard_link);
        let first_for_link = content.map_or(0, |content| content.end);
        let (first_place, content_start) = match entry.is_hard_link {
            true => (first.max(first_for_link), content.map(|c| c.start)),
            false => (first, None),
        };

        let mut group = vec![entry.clone()];
        let mut place = gaps.take(entry.size(), first_place..entry.start);
        if let (None, Some(content_start)) = (&place, content_start) {
            group = entries;
            group.retain(|entry| !taken.contains(&entry.start));
            let size = group.iter().map(Location::size).sum();
            place = gaps.take(size, first..content_start);
        }
        let Some(Range { mut start, .. }) = place else {
            return Vec::new();
        };
        let mut places = Vec::with_capacity(group.len());
        for entry in group {
            let end = start + entry.size();
            let inode = last.inode;
            places.push((start..end, Moving { inode, entry }));
            start = end;
        }
        places
    }

    /// Note that an entry is somewhere else now. Return what only the old one kept out of sight.
    fn mark_moved_to(&mut self, moving: &Moving, start: u64) -> Vec<Location> {
        let old = &moving.entry;
        let Some(item) = self.item_mut(moving.inode) else {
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

fn has_large_gaps(archive: &ArchiveWriter) -> bool {
    is_large_part(archive.gaps().size(), archive.end())
}

/// Whether gaps are worth the time that it takes to get rid of them.
fn is_large_part(gaps_size: u64, size: u64) -> bool {
    gaps_size > 0 && gaps_size * 4 >= size
}
