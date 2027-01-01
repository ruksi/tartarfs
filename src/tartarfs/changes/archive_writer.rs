use super::archive_file::ArchiveFile;
use super::blanks::{
    divide, has_room_for_comment, is_inside, join_adjacent, start_of_last, Blanks, Later, Ranges,
    MIN_COMMENT_SIZE,
};
use super::claim::{is_claimed, Claim};
use super::entry::{
    can_come_twice, encode_comment, encode_label, update_other_version, BLOCK_SIZE,
    MAX_RECORDS_SIZE,
};
use super::entry_writer::EntryWriter;
use super::gaps::Gaps;
use super::postponed::{is_postponed, mark_postponed};
use super::separators::{Search, Separator};
use crate::tartarfs::disk;
use crate::tartarfs::global_records::GlobalRecords;
use crate::tartarfs::index::{Location, ERASED_LABEL};
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{self, Write};
use std::mem;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;
use tar::Header;
use tracing::warn;

const BUFFER_SIZE: usize = 1024 * 1024;

/// How much is written over instead of giving the space back right away, as the disk takes longer for
/// that than for this.
const CHEAP_TO_EMPTY: u64 = 256 * 1024;

/// The smallest hole that most filesystems can have.
const PAGE_SIZE: u64 = 4096;

/// Two empty blocks, which mark the end of an archive.
const END_MARKER: [u8; 2 * BLOCK_SIZE] = [0; 2 * BLOCK_SIZE];

/// How many separators are changed together with the directory that they repeat. More of them are
/// better off as versions of a file, which don't change with it.
const MOST_CHANGED_TOGETHER: usize = 16;

type PositionedBlock<'a> = (u64, &'a [u8]);

/// Writes to an archive so that it stays valid even if the computer stops halfway.
pub struct ArchiveWriter {
    archive_file: ArchiveFile,
    end: u64,
    outdated: Ranges,       // entries that nothing needs, but that are still there
    outdated_links: Ranges, // that nothing hides yet
    comments: Ranges,       // that others have written
    global_records: Arc<GlobalRecords>, // in some of those
    blanks: Blanks,
    emptied: Ranges,          // in the blanks, that still take space on the disk
    grown: HashMap<u64, u64>, // where entries end now by where they start
    has_unsynced_changes: bool,
    claim: Claim,
    has_unfinished_entries: bool, // after the end, when it was opened
    has_half_erased: bool,        // entries, when it was opened
    is_changed: bool,
    has_leftovers: bool, // that the disk couldn't write over
}

impl ArchiveWriter {
    pub fn new(
        archive_file: Arc<File>,
        end: u64,
        comments: impl Iterator<Item = Range<u64>>,
        global_records: Arc<GlobalRecords>,
        separators: impl Iterator<Item = (u64, u64)>,
        has_half_erased: bool,
    ) -> io::Result<Self> {
        let has_unfinished_entries = has_unfinished_entries(&archive_file, end)?;
        if global_records.longest_content() > MAX_RECORDS_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "it has too many pax records for the whole archive, which changes could lose",
            ));
        }
        let mut blanks = Blanks::default();
        for (start, header) in separators {
            let is_temporary = false;
            blanks.add_separator(
                start,
                Later {
                    header,
                    is_temporary,
                },
            );
        }
        let mut others = Ranges::new();
        for comment in comments {
            if is_blank(
                &archive_file,
                &comment,
                &global_records.content_before(comment.start),
            )? {
                blanks.add_comment(comment);
            } else {
                others.insert(comment.start, comment.end);
            }
        }
        let outdated = blanks.adjacent_comments();
        blanks.replace(&outdated, Blanks::default());
        let is_new = archive_file.metadata()?.len() == 0;
        let mut archive = ArchiveWriter {
            claim: Claim::default(),
            archive_file: ArchiveFile::new(archive_file)?,
            end,
            outdated,
            outdated_links: Ranges::new(),
            comments: others,
            global_records,
            blanks,
            emptied: Ranges::new(),
            grown: HashMap::new(),
            has_unsynced_changes: false,
            has_unfinished_entries,
            has_half_erased,
            is_changed: false,
            has_leftovers: false,
        };
        if is_new {
            archive.cut(end)?;
        }
        Ok(archive)
    }

    /// Add entries, either all of them or none.
    pub fn append(
        &mut self,
        write_entries: impl FnOnce(&mut EntryWriter) -> io::Result<()>,
    ) -> io::Result<()> {
        let result = self.try_append(write_entries);
        if result.is_err() {
            // frees the space, but the archive is valid even without this
            let _ = self.cut(self.end);
        }
        result
    }

    fn try_append(
        &mut self,
        write_entries: impl FnOnce(&mut EntryWriter) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut writer = EntryWriter::after_end(&self.archive_file, self.end, &mut self.claim);
        write_entries(&mut writer)?;
        let end = writer.position();
        writer.write_all(&END_MARKER)?;
        writer.flush()?;
        let first_block = writer.first_block().to_vec();
        self.claim
            .cut_unclaimed(&self.archive_file, end + END_MARKER.len() as u64)?;
        self.archive_file.sync()?;

        // until this block is written, the archive ends at the empty block that it replaces
        self.archive_file.write(&first_block, self.end)?;
        self.sync()?;
        self.end = end;
        self.is_changed = true;
        Ok(())
    }

    /// Have the archive on the disk as it should be, if the disk has failed since it last was.
    pub fn recover(&mut self) -> io::Result<()> {
        if self.archive_file.has_failed() {
            // an entry that was longer for a moment needs its old header before the rest is gone
            self.sync()?;
            self.cut(self.end)?;
        }
        Ok(())
    }

    /// Remove what was left when adding entries stopped halfway, unless nothing else has changed.
    pub fn remove_unfinished_entries(&mut self) -> io::Result<()> {
        match self.has_unfinished_entries && self.is_changed {
            true => self.cut(self.end),
            false => Ok(()),
        }
    }

    /// Have nothing after the end marker until something is added again.
    pub fn release_claim(&mut self) -> io::Result<()> {
        self.sync_changes()?;
        self.free_emptied()?;
        self.claim
            .release(&self.archive_file, self.end + END_MARKER.len() as u64)
    }

    /// Give back the space of what was written over in the gaps.
    fn free_emptied(&mut self) -> io::Result<()> {
        for (start, end) in mem::take(&mut self.emptied) {
            for (part_start, part_end) in self.blanks.parts_in(start..end) {
                let empty = start.max(part_start + MIN_COMMENT_SIZE)..end.min(part_end - 1);
                if self.archive_file.can_have_holes() && has_whole_page(&empty) {
                    unless_failed_at_position(self.archive_file.erase(empty))?;
                }
            }
        }
        Ok(())
    }

    pub fn end(&self) -> u64 {
        self.end
    }

    /// Note that nothing is saved for now.
    pub fn leave(&self) {
        self.archive_file.leave();
    }

    pub fn check_left_alone(&self) -> io::Result<()> {
        self.archive_file.check_left_alone()
    }

    /// Whether anything has been saved to it.
    pub fn is_changed(&self) -> bool {
        self.is_changed
    }

    pub fn has_gaps(&self) -> bool {
        !self.blanks.parts().is_empty()
    }

    pub fn gaps(&self) -> Gaps {
        Gaps::new(self.gaps_in_order().into_iter())
    }

    pub fn gaps_in_order(&self) -> Vec<Range<u64>> {
        let gaps = self.blanks.gaps().into_iter();
        let gaps = gaps.filter(|(start, _)| self.is_movable(*start));
        gaps.map(|(start, end)| start..end).collect()
    }

    /// Whether an entry is the same anywhere after the position where it starts, as there are no
    /// more records for the whole archive.
    pub fn is_movable(&self, start: u64) -> bool {
        self.global_records.last_start() < Some(start)
    }

    /// The size of the largest gap that an entry can fill on a full disk.
    pub fn largest_gap_on_disk(&self) -> u64 {
        if self.global_records.last_start().is_some() {
            return 0; // as entries also need room for records
        }
        let gaps = self.gaps_in_order().into_iter();
        let on_disk =
            gaps.filter(|gap| !self.archive_file.can_have_holes() || !has_whole_page(gap));
        on_disk.map(|gap| gap.end - gap.start).max().unwrap_or(0)
    }

    /// Write entries to places in the gaps, which have to be in order. Those that are next to each
    /// other are added together or not at all.
    pub fn fill<T>(
        &mut self,
        entries: &[(Range<u64>, T)],
        write_entry: impl FnMut(&T, &mut EntryWriter) -> io::Result<()>,
    ) -> io::Result<()> {
        let result = self.try_fill(entries, write_entry);
        if result.is_err() {
            // erases them, but the archive is valid even without this
            let _ = self.discard(Vec::new());
        }
        result
    }

    fn try_fill<T>(
        &mut self,
        entries: &[(Range<u64>, T)],
        mut write_entry: impl FnMut(&T, &mut EntryWriter) -> io::Result<()>,
    ) -> io::Result<()> {
        let groups: Vec<_> = entries
            .chunk_by(|(place, _), (next, _)| place.end == next.start)
            .collect();
        let ranges = groups.iter().map(|group| {
            let (start, end) = (group[0].0.start, group[group.len() - 1].0.end);
            (start, self.blanks.end_of_parts(start, end))
        });
        let filled: Ranges = ranges.collect();
        self.open_gaps(&filled)?;

        let mut first_blocks = Vec::with_capacity(filled.len());
        let mut rests = Blanks::default();
        for (group, (start, end)) in groups.iter().zip(&filled) {
            let mut writer = EntryWriter::new(&self.archive_file, *start);
            for (place, entry) in *group {
                write_entry(entry, &mut writer)?;
                assert_eq!(writer.position(), place.end, "the size is wrong");
            }
            writer.flush()?;
            self.cover_rest(writer.position()..*end, &mut rests)?;
            first_blocks.push((*start, writer.first_block().to_vec()));
        }
        self.write_first_blocks(first_blocks)?;

        self.close_gaps(&filled, rests);
        Ok(())
    }

    /// Write over a part of the content of an entry.
    pub fn write_content(&self, data: &[u8], position: u64) -> io::Result<()> {
        self.archive_file.write(data, position)
    }

    /// Whether an entry can be longer without moving anything.
    pub fn has_space_after(&self, entry: &Location, new_end: u64) -> bool {
        entry.end == self.end || self.blanks.end_of_parts(entry.end, new_end) >= new_end
    }

    /// Make an entry longer that has space after it.
    ///
    /// If this stops halfway, the entry can already have its new size, with a block that isn't its
    /// own where the old one ended.
    pub fn grow(
        &mut self,
        entry: &Location,
        new_end: u64,
        header: &[u8],
        write_rest: impl FnOnce(&mut EntryWriter) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut old_header = vec![0; header.len()];
        disk::read_archive(self.archive_file.as_file(), &mut old_header, entry.start)?;
        let is_last = entry.end == self.end;
        let result = self.try_grow(entry, new_end, header, write_rest);
        if result.is_err() {
            self.grown.insert(entry.start, entry.end);
            if is_last {
                self.end = entry.end;
            }
            // the archive isn't valid without what comes after the new end
            self.replace_header(entry, &old_header)?;
            self.sync()?;
            let _ = match is_last {
                true => self.cut(self.end),
                false => self.discard(Vec::new()),
            };
        }
        result
    }

    fn try_grow(
        &mut self,
        entry: &Location,
        new_end: u64,
        header: &[u8],
        write_rest: impl FnOnce(&mut EntryWriter) -> io::Result<()>,
    ) -> io::Result<()> {
        let is_last = entry.end == self.end;
        let space_end = match is_last {
            true => new_end,
            false => self.blanks.end_of_parts(entry.end, new_end),
        };
        let space = Ranges::from([(entry.end, space_end)]);
        if !is_last {
            self.open_gaps(&space)?;
        }

        let mut writer = match is_last {
            true => EntryWriter::after_end(&self.archive_file, entry.end, &mut self.claim),
            false => EntryWriter::new(&self.archive_file, entry.end),
        };
        write_rest(&mut writer)?;
        assert_eq!(writer.position(), new_end, "the size is wrong");
        if is_last {
            writer.write_all(&END_MARKER)?;
        }
        writer.flush()?;
        let first_block = writer.first_block().to_vec();
        let mut rest = Blanks::default();
        self.cover_rest(new_end..space_end, &mut rest)?;
        if is_last {
            self.claim
                .cut_unclaimed(&self.archive_file, new_end + END_MARKER.len() as u64)?;
        }
        self.sync()?;

        self.replace_header(entry, header)?;
        self.grown.insert(entry.start, new_end);
        if is_last {
            self.end = new_end;
        }
        self.write_first_blocks(vec![(entry.end, first_block)])?;
        if !is_last {
            self.close_gaps(&space, rest);
        }
        Ok(())
    }

    /// Change a header that differs in one block at most, as only that is safe to do in place.
    /// Return whether the archive has the new header now.
    pub fn replace_header(&mut self, entry: &Location, header: &[u8]) -> io::Result<bool> {
        let Some(changed) = self.changed_blocks(entry, header)? else {
            return Ok(false);
        };
        if let [(position, block)] = changed[..] {
            if self.needs_other_separators(entry, header)? {
                self.free(&[entry.range()])?;
            }
            self.update_separators(entry, block)?;
            self.archive_file.replace(block, position)?;
            self.mark_changed();
        }
        Ok(changed.len() <= 1)
    }

    /// Change the records before a header if they differ in one block. Return whether they did.
    pub fn replace_records(&mut self, entry: &Location, records: &[u8]) -> io::Result<bool> {
        let changed = self.changed_blocks_from(entry.start, records)?;
        let [(position, block)] = changed[..] else {
            return Ok(false);
        };
        self.archive_file.replace(block, position)?;
        self.mark_changed();
        Ok(true)
    }

    /// Have it in the archive that an entry is only waiting to be erased.
    pub fn mark_postponed(&mut self, entry: &Location) -> io::Result<()> {
        let position = entry.content - BLOCK_SIZE as u64;
        let mut header = self.header_at(position)?;
        if !is_postponed(&header) {
            mark_postponed(&mut header);
            self.archive_file.replace(header.as_bytes(), position)?;
            self.mark_changed();
        }
        Ok(())
    }

    pub fn has_separators_for(&self, entry: &Location) -> bool {
        self.separators_for(entry).next().is_some()
    }

    fn separators_for(&self, entry: &Location) -> impl Iterator<Item = u64> {
        self.blanks.separators_for(entry.range())
    }

    /// Whether the separators for an entry can't stay as they are if one block of its header
    /// changes.
    pub fn needs_other_separators(&self, entry: &Location, header: &[u8]) -> io::Result<bool> {
        if !self.has_separators_for(entry) {
            return Ok(false);
        }
        let changed = self.changed_blocks(entry, header)?.unwrap_or_default();
        let [(position, block)] = changed[..] else {
            return Ok(false);
        };
        if position != entry.content - BLOCK_SIZE as u64 {
            return Ok(true); // a part of a long path
        }
        let header = header_from(block);
        let is_same_path = self.header_at(position)?.path_bytes() == header.path_bytes();
        let is_directory = header.entry_type().is_dir();
        let has_many = self
            .separators_for(entry)
            .nth(MOST_CHANGED_TOGETHER)
            .is_some();
        Ok(!is_same_path || is_directory && (has_many || !can_come_twice(&header)))
    }

    /// Have separators that repeat a directory with the attributes of its new header.
    fn update_separators(&self, entry: &Location, block: &[u8]) -> io::Result<()> {
        let header = header_from(block);
        if !header.entry_type().is_dir() {
            return Ok(());
        }
        for position in self.separators_for(entry) {
            let updated = self.header_at(position).and_then(|mut other| {
                update_other_version(&mut other, &header);
                self.archive_file.replace(other.as_bytes(), position)
            });
            unless_failed_at_position(updated)?;
        }
        Ok(())
    }

    /// Have no separators for entries that are about to change.
    pub fn free(&mut self, entries: &[Range<u64>]) -> io::Result<()> {
        let mut changing = self.outdated.clone();
        changing.extend(entries.iter().map(|range| (range.start, range.end)));
        let changing = join_adjacent(&changing);
        let separators = self.blanks.separators_for_all(&changing).collect();
        self.replace_separators(separators, &changing)
    }

    fn header_at(&self, position: u64) -> io::Result<Header> {
        let mut block = [0; BLOCK_SIZE];
        disk::read_archive(self.archive_file.as_file(), &mut block, position)?;
        Ok(header_from(&block))
    }

    pub fn can_replace_header(&self, entry: &Location, header: &[u8]) -> io::Result<bool> {
        let changed = self.changed_blocks(entry, header)?;
        Ok(changed.is_some_and(|changed| changed.len() <= 1))
    }

    /// Compare a header to the old one, which there's no point to if it isn't as long.
    fn changed_blocks<'a>(
        &self,
        entry: &Location,
        header: &'a [u8],
    ) -> io::Result<Option<Vec<PositionedBlock<'a>>>> {
        match entry.content - entry.start == header.len() as u64 {
            true => self.changed_blocks_from(entry.start, header).map(Some),
            false => Ok(None),
        }
    }

    fn changed_blocks_from<'a>(
        &self,
        start: u64,
        blocks: &'a [u8],
    ) -> io::Result<Vec<PositionedBlock<'a>>> {
        let mut old_blocks = vec![0; blocks.len()];
        disk::read_archive(self.archive_file.as_file(), &mut old_blocks, start)?;
        let blocks = old_blocks.chunks(BLOCK_SIZE).zip(blocks.chunks(BLOCK_SIZE));
        let positions = (start..).step_by(BLOCK_SIZE);
        let changed = positions
            .zip(blocks)
            .filter(|(_, (old, new))| old != new)
            .map(|(position, (_, new))| (position, new));
        Ok(changed.collect())
    }

    pub fn sync(&mut self) -> io::Result<()> {
        self.archive_file.sync()?;
        self.has_unsynced_changes = false;
        Ok(())
    }

    /// Note that a part of an entry has been written over, which the disk may not have yet.
    pub fn mark_changed(&mut self) {
        self.has_unsynced_changes = true;
        self.is_changed = true;
    }

    /// Have the headers on the disk that separators could be versions of, and everything else that
    /// was written over.
    pub fn sync_changes(&mut self) -> io::Result<()> {
        match self.has_unsynced_changes {
            true => self.sync(),
            false => Ok(()),
        }
    }

    /// Remove entries from the end, and turn the others into comments, which programs skip.
    pub fn discard(&mut self, outdated: Vec<Location>) -> io::Result<()> {
        for entry in outdated {
            let end = self.grown.remove(&entry.start).unwrap_or(entry.end);
            self.outdated.insert(entry.start, end);
            if entry.is_hard_link {
                self.outdated_links.insert(entry.start, end);
            }
        }

        self.outdated = join_adjacent(&self.outdated);

        // Python can't read an archive that has a comment last, so remove those too
        let mut end = self.end;
        let unneeded = [&self.outdated, self.blanks.parts(), &self.comments];
        while let Some(start) = unneeded
            .iter()
            .find_map(|ranges| start_of_last(ranges, end))
        {
            end = start;
        }
        self.shorten(end)?;
        while !self.outdated.is_empty()
            && let Err(e) = self.erase_outdated()
        {
            self.leave_over(e)?;
        }
        self.finish_separators()
    }

    /// Leave entries as they are if the disk can't write over them, so that the rest can be erased.
    fn leave_over(&mut self, error: io::Error) -> io::Result<()> {
        let position = disk::failed_position(&error);
        let range = position.and_then(|position| {
            let (start, end) = self.outdated.range(..=position).next_back()?;
            (position < *end).then_some(*start..*end)
        });
        let Some(range) = range else {
            return Err(error);
        };
        warn!("Failed to erase an entry: {}", error);
        self.outdated.remove(&range.start);
        self.outdated_links
            .retain(|start, _| !range.contains(start));
        self.has_leftovers |= position == Some(range.start) || !self.hide(&range)?;
        Ok(())
    }

    /// Have programs skip a range for good, without the name of a file that could be deleted later.
    /// Return whether the disk can do that.
    fn hide(&mut self, range: &Range<u64>) -> io::Result<bool> {
        let label = encode_label(ERASED_LABEL, range.end - range.start)?;
        match self.archive_file.write(&label, range.start) {
            Err(e) if disk::failed_position(&e).is_some() => return Ok(false),
            result => result?,
        }
        let hidden = Ranges::from([(range.start, range.end)]);
        self.blanks.replace(&hidden, Blanks::default());
        self.sync()?;
        Ok(true)
    }

    /// Whether the archive still has something that should be erased.
    pub fn has_leftovers(&self) -> bool {
        self.has_leftovers
    }

    /// Remove everything after a position at once.
    fn shorten(&mut self, end: u64) -> io::Result<()> {
        if end == self.end {
            return Ok(());
        }
        let mut changing = self.outdated.clone();
        changing.insert(end, self.end);
        let separators = self.blanks.separators_for_all(&changing);
        let separators = separators.filter(|start| *start < end).collect();
        self.replace_separators(separators, &join_adjacent(&changing))?;

        let old_end = mem::replace(&mut self.end, end);
        self.is_changed = true;
        self.outdated.split_off(&end);
        self.outdated_links.split_off(&end);
        self.comments.split_off(&end);
        self.blanks.cut(end);
        let can_stay = self.claim.is_held() && self.can_write_over(old_end - end);
        match can_stay && self.empty(end..old_end).is_ok() {
            true => Ok(()),
            false => self.cut(end),
        }
    }

    /// Whether zeros are a good way to erase something. If writing to new blocks fails, ext4 (seen on
    /// Linux 6.8) loses whatever is written to them later without an error, until they are given back.
    /// Entries can be half erased because of such a failure.
    fn can_write_over(&self, size: u64) -> bool {
        size <= CHEAP_TO_EMPTY && !self.has_half_erased && !self.archive_file.has_ever_failed()
    }

    /// Have nothing in the last entries, and keep their space for the next ones. Until that's done,
    /// it looks like adding them had stopped halfway.
    fn empty(&mut self, range: Range<u64>) -> io::Result<()> {
        self.archive_file.replace(&[0; BLOCK_SIZE], range.start)?;
        self.archive_file.sync()?;
        let second_block = range.start + BLOCK_SIZE as u64;
        let others = vec![0; (range.end - second_block) as usize];
        self.archive_file.write(&others, second_block)?;
        self.has_unsynced_changes = true;
        Ok(())
    }

    fn erase_outdated(&mut self) -> io::Result<()> {
        // an archive with hard links to something that's missing can't be extracted, so links are
        // gone before everything else, and the separators that need them before that
        let outdated = self.outdated.clone();
        let gaps = self.blanks.widen(&outdated);
        let gaps = self.blanks.widen_to_separators(gaps, &outdated);
        let separators = outdated.iter().flat_map(|(start, end)| {
            let gap = gaps.range(..=start).next_back();
            let gap = gap.map_or(0..0, |(start, end)| *start..*end);
            let is_link = is_inside(&self.outdated_links, *start);
            let separators = self.blanks.separators_for(*start..*end);
            separators.filter(move |start| is_link || !gap.contains(start))
        });
        self.replace_separators(separators.collect(), &outdated)?;
        self.write_labels(&self.outdated_links.clone())?;

        let used = self.used_parts(&gaps);
        self.open_gaps(&gaps)?;
        let blanks = self.write_blanks(&gaps, &used)?;
        self.blanks.replace(&gaps, blanks);
        self.outdated.clear();
        Ok(())
    }

    /// Everything in some ranges that isn't empty already.
    fn used_parts(&self, ranges: &Ranges) -> Ranges {
        let mut used = Ranges::new();
        for (start, end) in ranges {
            used.extend(self.outdated.range(start..end));
            for (start, end) in self.blanks.parts().range(start..end) {
                insert_longer(&mut used, *start..(*end).min(start + MIN_COMMENT_SIZE));
                insert_longer(&mut used, end - 1..*end);
            }
        }
        join_adjacent(&used)
    }

    /// Have programs skip gaps while they are written to, as every comment has to be valid text.
    /// The gaps count as outdated until that's done.
    fn open_gaps(&mut self, gaps: &Ranges) -> io::Result<()> {
        self.outdated.extend(gaps);
        self.outdated = join_adjacent(&self.outdated);
        self.write_labels(gaps)?;
        self.outdated_links
            .retain(|start, _| !is_inside(gaps, *start));
        self.blanks.replace(gaps, Blanks::default());
        self.is_changed = true;
        Ok(())
    }

    fn close_gaps(&mut self, gaps: &Ranges, blanks: Blanks) {
        self.blanks.replace(gaps, blanks);
        self.outdated.retain(|start, _| !gaps.contains_key(start));
    }

    /// Hide everything in some ranges at once, behind headers that have it as their content.
    fn write_labels(&mut self, ranges: &Ranges) -> io::Result<()> {
        if ranges.is_empty() {
            return Ok(());
        }
        self.sync_changes()?;
        for (start, end) in ranges {
            let content_size = end - start - BLOCK_SIZE as u64;
            let separator = self
                .search(&self.outdated)
                .older_version(*end, content_size)?;
            let label = match separator {
                Some(separator) => separator.header,
                None => encode_label(ERASED_LABEL, end - start)?,
            };
            self.archive_file.write(&label, *start)?;
        }
        self.sync()
    }

    fn search<'a>(&'a self, changing: &'a Ranges) -> Search<'a> {
        Search {
            archive_file: self.archive_file.as_file(),
            blanks: &self.blanks,
            changing,
            global_records: &self.global_records,
        }
    }

    /// Have separators in some blocks that don't need entries which are about to change.
    fn replace_separators(&mut self, starts: BTreeSet<u64>, changing: &Ranges) -> io::Result<()> {
        let separators = self.find_separators(&starts, |archive, gap_end| {
            archive.search(changing).older_version(gap_end, 0)
        })?;
        self.write_separators(separators)
    }

    /// Have better separators where the best one couldn't be used before.
    fn finish_separators(&mut self) -> io::Result<()> {
        let starts = self.blanks.take_unchecked();
        let nothing = Ranges::new();
        let mut separators = self.find_separators(&starts, |archive, gap_end| {
            archive.search(&nothing).older_version(gap_end, 0)
        })?;
        separators.retain(|(start, separator)| {
            let is_beside = separator
                .as_ref()
                .is_some_and(|separator| separator.is_beside);
            is_beside || separator.is_some() && self.blanks.separator_at(*start).is_none()
        });
        self.write_separators(separators)
    }

    /// Have the separators that an archive should stay with. Those are directories if it has any, as
    /// an older version of a file is the one that programs keep if they are told not to replace
    /// files.
    pub fn finish_all_separators(
        &mut self,
        directory_entry: impl Fn(&Path) -> Option<Location>,
        directories: impl Fn() -> Vec<Location>,
    ) -> io::Result<()> {
        let blocks = self.blanks.blocks();
        if !self.is_changed || blocks.is_empty() {
            return Ok(());
        }
        let nothing = Ranges::new();
        let search = self.search(&nothing);
        let any_directory = search.repeated_directory(directories())?;
        let separators = self.find_separators(&blocks, |archive, gap_end| {
            let search = archive.search(&nothing);
            let closest = search.repeated_directory_of_next(gap_end, &directory_entry)?;
            let other = any_directory
                .as_ref()
                .filter(|_| archive.is_movable(gap_end));
            match closest.or_else(|| other.cloned()) {
                Some(separator) => Ok(Some(separator)),
                None => search.older_version(gap_end, 0),
            }
        })?;
        self.write_separators(separators)
    }

    /// Find separators for blocks, which are the same in all of a gap.
    fn find_separators(
        &self,
        starts: &BTreeSet<u64>,
        find: impl Fn(&Self, u64) -> io::Result<Option<Separator>>,
    ) -> io::Result<Vec<(u64, Option<Separator>)>> {
        let mut found = Vec::with_capacity(starts.len());
        let mut gap = 0..0;
        let mut separator = None;
        for start in starts {
            if !gap.contains(start) {
                gap = self.blanks.gap_around(*start);
                separator = find(self, gap.end)?;
            }
            found.push((*start, separator.clone()));
        }
        Ok(found)
    }

    /// Write separators, or comments without any text where there's none.
    fn write_separators(&mut self, separators: Vec<(u64, Option<Separator>)>) -> io::Result<()> {
        let mut is_written = false;
        for (start, separator) in separators {
            let old_header = self.blanks.separator_at(start).map(|later| later.header);
            let new_header = separator
                .as_ref()
                .map(|separator| separator.header_of_later);
            if !is_written {
                self.sync_changes()?;
            }
            if old_header != new_header {
                let header = match &separator {
                    Some(separator) => &separator.header,
                    None => &encode_comment(BLOCK_SIZE as u64, b"")?,
                };
                unless_failed_at_position(self.archive_file.replace(header, start))?;
                is_written = true;
            }
            add_block(&mut self.blanks, start, separator.as_ref());
        }
        if is_written {
            self.is_changed = true;
            self.sync()?;
        }
        Ok(())
    }

    /// Write over ranges that have labels so that the archive is valid at every step, and none of
    /// the entries that were there can be seen half erased.
    fn write_blanks(&mut self, ranges: &Ranges, used: &Ranges) -> io::Result<Blanks> {
        let can_write_over = self.can_write_over(used.iter().map(|(start, end)| end - start).sum());
        let mut blanks = Blanks::default();
        let mut first_blocks = Vec::with_capacity(ranges.len());
        for (start, end) in ranges {
            let content_start = start + BLOCK_SIZE as u64;
            if can_write_over {
                for (start, end) in used.range(start..end) {
                    let start = content_start.max(*start);
                    let zeros = vec![0; end.saturating_sub(start) as usize];
                    self.archive_file.write(&zeros, start)?;
                    insert_longer(&mut self.emptied, start..*end);
                }
            } else {
                self.archive_file.erase(content_start..*end)?;
            }
            let is_after_comment = self.blanks.has_comment_until(*start)
                || start_of_last(&self.comments, *start).is_some();
            let is_before_comment =
                self.blanks.has_comment_from(*end) || self.comments.contains_key(end);
            let parts = divide(*start..*end, is_after_comment, is_before_comment);
            let first_block = self.write_parts(parts, *end, &mut blanks)?;
            first_blocks.push((*start, first_block));
        }
        self.write_first_blocks(first_blocks)?;
        Ok(blanks)
    }

    /// Write comments and separators to where there's nothing but the text of comments already.
    /// Return the first block, which is left for last.
    fn write_parts(
        &self,
        parts: Vec<Range<u64>>,
        end: u64,
        blanks: &mut Blanks,
    ) -> io::Result<Vec<u8>> {
        let separator = match parts.iter().all(has_room_for_comment) {
            true => None,
            false => self.search(&self.outdated).older_version(end, 0)?,
        };
        let records = self.global_records.content_before(end);
        let mut first_block = Vec::new();
        for part in parts {
            let mut blocks = match &separator {
                Some(separator) if !has_room_for_comment(&part) => separator.header.clone(),
                _ => encode_comment(part.end - part.start, &records)?,
            };
            if has_room_for_comment(&part) {
                self.archive_file.write(b"\n", part.end - 1)?;
                blanks.add_comment(part.clone());
            } else {
                add_block(blanks, part.start, separator.as_ref());
            }
            let mut start = part.start;
            if first_block.is_empty() {
                let others = blocks.split_off(BLOCK_SIZE);
                first_block = mem::replace(&mut blocks, others);
                start += BLOCK_SIZE as u64;
            }
            self.archive_file.write(&blocks, start)?;
        }
        Ok(first_block)
    }

    /// Have a comment on what new entries have left of an old one, which nothing shows until they
    /// are finished.
    fn cover_rest(&self, rest: Range<u64>, blanks: &mut Blanks) -> io::Result<()> {
        if rest.is_empty() {
            return Ok(());
        }
        let first_block = self.write_parts(vec![rest.clone()], rest.end, blanks)?;
        self.archive_file.write(&first_block, rest.start)
    }

    /// Show what has been written, which has to be on the disk before.
    fn write_first_blocks(&mut self, first_blocks: Vec<(u64, Vec<u8>)>) -> io::Result<()> {
        self.sync()?;
        for (start, block) in first_blocks {
            self.archive_file.write(&block, start)?;
        }
        self.sync()
    }

    /// Let others write to the archive, which would otherwise wait for every copy of the file to
    /// be closed.
    pub fn unlock(self) {
        self.archive_file.unlock();
    }

    /// Leave only the end marker after a position. The disk can get the new size of the file without
    /// the empty blocks at its end, so it needs the first of them before that.
    fn cut(&mut self, end: u64) -> io::Result<()> {
        let file = self.archive_file.as_file();
        let is_shorter = end + BLOCK_SIZE as u64 <= file.metadata()?.len();
        if is_shorter && !has_empty_block(file, end) {
            // without it, more empty blocks would look like the end of one of several archives
            if has_empty_block(file, end + BLOCK_SIZE as u64) {
                self.claim.claim_rest(&self.archive_file, end)?;
            }
            unless_failed_at_position(self.archive_file.replace(&[0; BLOCK_SIZE], end))?;
            self.archive_file.sync()?;
        }
        self.claim.cut(&self.archive_file, end)?;
        self.archive_file.set_len(end + END_MARKER.len() as u64)?;
        self.archive_file.sync()
    }
}

fn has_empty_block(file: &File, position: u64) -> bool {
    let mut block = [1; BLOCK_SIZE];
    file.read_exact_at(&mut block, position).is_ok() && block == [0; BLOCK_SIZE]
}

/// Go on if the disk can't have better separators, as only some programs need them.
fn unless_failed_at_position(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e) if disk::failed_position(&e).is_some() => Ok(()),
        result => result,
    }
}

fn add_block(blanks: &mut Blanks, start: u64, separator: Option<&Separator>) {
    match separator {
        Some(separator) => {
            let later = Later {
                header: separator.header_of_later,
                is_temporary: !separator.is_beside,
            };
            blanks.add_separator(start, later);
        }
        None => blanks.add_comment(start..start + BLOCK_SIZE as u64),
    }
}

/// Add a range, unless a longer one with the same start is there already.
fn insert_longer(ranges: &mut Ranges, range: Range<u64>) {
    let end = ranges.entry(range.start).or_default();
    *end = range.end.max(*end);
}

fn has_whole_page(range: &Range<u64>) -> bool {
    range.start.next_multiple_of(PAGE_SIZE) + PAGE_SIZE <= range.end
}

fn header_from(block: &[u8]) -> Header {
    let mut header = Header::new_old();
    header.as_mut_bytes().copy_from_slice(block);
    header
}

/// Whether a comment is one that an erased entry has become, given the records that it has to have.
pub fn is_blank(archive_file: &File, comment: &Range<u64>, records: &[u8]) -> io::Result<bool> {
    let size = comment.end - comment.start;
    let mut expected = encode_comment(size, records)?;
    if size > expected.len() as u64 {
        expected.push(0);
    }
    let mut start = vec![0; expected.len()];
    archive_file.read_exact_at(&mut start, comment.start)?;
    Ok(start == expected)
}

/// Whether adding entries stopped halfway. Refuse everything else after the end, as another archive
/// can follow the first one, and adding entries would write over it.
fn has_unfinished_entries(archive_file: &File, end: u64) -> io::Result<bool> {
    let second_block = end + BLOCK_SIZE as u64;
    let mut position = second_block;
    let mut buffer = vec![0; BUFFER_SIZE];
    loop {
        let count = archive_file.read_at(&mut buffer, position)?;
        if count == 0 {
            return Ok(false);
        }
        if let Some(found) = buffer[..count].iter().position(|byte| *byte != 0) {
            // other archives come after two empty blocks and don't end with a claim
            let has_one_empty_block = position == second_block && found < BLOCK_SIZE;
            return match has_one_empty_block || is_claimed(archive_file, end)? {
                true => Ok(true),
                false => Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "it has something after its end, which saving changes would write over",
                )),
            };
        }
        position += count as u64;
    }
}
