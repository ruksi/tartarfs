use super::entry::{
    encode_comment, encode_label, encode_older_version, BLOCK_SIZE, MAX_COMMENT_SIZE,
};
use super::entry_writer::EntryWriter;
use super::gaps::Gaps;
use crate::tartarfs::index::Location;
use crate::tartarfs::skipping_reader::SkippingReader;
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, Write};
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use tar::Archive;

const BUFFER_SIZE: usize = 1024 * 1024;

/// How many comments can follow each other. Python calls itself for every one of them, and gives up
/// at about 330, or earlier if the program is deep in calls already.
const MOST_COMMENTS: usize = 128;

/// Two empty blocks, which mark the end of an archive.
const END_MARKER: [u8; 2 * BLOCK_SIZE] = [0; 2 * BLOCK_SIZE];

/// Where ranges end by where they start.
type Ranges = BTreeMap<u64, u64>;

/// Writes to an archive so that it stays valid even if the computer stops halfway.
pub struct ArchiveWriter {
    archive_file: Arc<File>,
    end: u64,
    outdated: Ranges, // entries that nothing needs, but that are still there
    outdated_links: Ranges,
    comments: Ranges,         // that others have written
    blanks: Ranges,           // comments that erased entries have become
    grown: HashMap<u64, u64>, // where entries end now by where they start
}

impl ArchiveWriter {
    pub fn new(
        archive_file: Arc<File>,
        end: u64,
        comments: impl Iterator<Item = Range<u64>>,
    ) -> io::Result<Self> {
        refuse_data_after_end(&archive_file, end)?;
        let mut blanks = Ranges::new();
        let mut others = Ranges::new();
        for comment in comments {
            match is_blank(&archive_file, &comment)? {
                true => blanks.insert(comment.start, comment.end),
                false => others.insert(comment.start, comment.end),
            };
        }
        let is_new = archive_file.metadata()?.len() == 0;
        let archive = ArchiveWriter {
            archive_file,
            end,
            outdated: Ranges::new(),
            outdated_links: Ranges::new(),
            comments: others,
            blanks,
            grown: HashMap::new(),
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
        let mut writer = EntryWriter::new(&self.archive_file, self.end);
        write_entries(&mut writer)?;
        let end = writer.position();
        writer.write_all(&END_MARKER)?;
        writer.flush()?;
        self.archive_file.set_len(writer.position())?;
        self.archive_file.sync_data()?;

        // until this block is written, the archive ends at the empty block that it replaces
        self.archive_file
            .write_all_at(writer.first_block(), self.end)?;
        self.archive_file.sync_data()?;
        self.end = end;
        Ok(())
    }

    pub fn end(&self) -> u64 {
        self.end
    }

    pub fn gaps(&self) -> Gaps {
        Gaps::new(self.gaps_in_order().into_iter())
    }

    pub fn gaps_in_order(&self) -> Vec<Range<u64>> {
        let joined = join_adjacent(self.blanks.iter()).into_iter();
        joined.map(|(start, end)| start..end).collect()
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
        let mut filled = Ranges::new();
        for group in &groups {
            let (start, end) = (group[0].0.start, group[group.len() - 1].0.end);
            let blanks = self.blanks.extract_if(start..end, |_, _| true);
            filled.extend(blanks.last().map(|(_, end)| (start, end)));
        }
        self.outdated.extend(&filled); // until it's done
        self.write_labels(&filled)?; // comments have to be valid text

        let mut first_blocks = Vec::with_capacity(filled.len());
        let mut rests = Ranges::new();
        for (group, (start, end)) in groups.iter().zip(&filled) {
            let mut writer = EntryWriter::new(&self.archive_file, *start);
            for (place, entry) in *group {
                write_entry(entry, &mut writer)?;
                assert_eq!(writer.position(), place.end, "the size is wrong");
            }
            let rest = writer.position()..*end;
            if !rest.is_empty() {
                // the end of the comment that was there is right for this one
                writer.write_all(&encode_comment(rest.end - rest.start)?)?;
                rests.insert(rest.start, rest.end);
            }
            writer.flush()?;
            first_blocks.push((*start, writer.first_block().to_vec()));
        }
        self.write_first_blocks(first_blocks)?;

        self.outdated.retain(|start, _| !filled.contains_key(start));
        self.blanks.extend(rests);
        Ok(())
    }

    /// Whether an entry can be longer without moving anything.
    pub fn has_space_after(&self, entry: &Location, new_end: u64) -> bool {
        entry.end == self.end || self.end_of_blanks(entry.end, new_end) >= new_end
    }

    /// Where the blanks end that it takes to get from one position to another, as far as they go.
    fn end_of_blanks(&self, start: u64, needed: u64) -> u64 {
        let mut position = start;
        while position < needed
            && let Some(end) = self.blanks.get(&position)
        {
            position = *end;
        }
        position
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
        self.archive_file
            .read_exact_at(&mut old_header, entry.start)?;
        let is_last = entry.end == self.end;
        let result = self.try_grow(entry, new_end, header, write_rest);
        if result.is_err() {
            // the archive isn't valid without what comes after the new end
            self.replace_header(entry, &old_header)?;
            self.sync()?;
            self.grown.insert(entry.start, entry.end);
            if is_last {
                self.end = entry.end;
            }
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
            false => self.end_of_blanks(entry.end, new_end),
        };
        if !is_last {
            self.blanks
                .retain(|start, _| !(entry.end..space_end).contains(start));
            self.outdated.insert(entry.end, space_end); // until it's done
            self.write_labels(&Ranges::from([(entry.end, space_end)]))?;
        }

        let mut writer = EntryWriter::new(&self.archive_file, entry.end);
        write_rest(&mut writer)?;
        assert_eq!(writer.position(), new_end, "the size is wrong");
        if is_last {
            writer.write_all(&END_MARKER)?;
        } else if new_end < space_end {
            // the end of the comment that was there is right for this one
            writer.write_all(&encode_comment(space_end - new_end)?)?;
        }
        writer.flush()?;
        let first_block = writer.first_block().to_vec();
        if is_last {
            self.archive_file.set_len(writer.position())?;
        }
        self.sync()?;

        self.replace_header(entry, header)?;
        self.grown.insert(entry.start, new_end);
        if is_last {
            self.end = new_end;
        }
        self.write_first_blocks(vec![(entry.end, first_block)])?;
        self.outdated.remove(&entry.end);
        if new_end < space_end {
            self.blanks.insert(new_end, space_end);
        }
        Ok(())
    }

    /// Change a header that differs in one block at most, as only that is safe to do in place.
    /// Return whether the archive has the new header now.
    pub fn replace_header(&self, entry: &Location, header: &[u8]) -> io::Result<bool> {
        let Some(changed) = self.changed_blocks(entry, header)? else {
            return Ok(false);
        };
        if let [(position, block)] = changed[..] {
            self.archive_file.write_all_at(block, position)?;
        }
        Ok(changed.len() <= 1)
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
    ) -> io::Result<Option<Vec<(u64, &'a [u8])>>> {
        if entry.content - entry.start != header.len() as u64 {
            return Ok(None);
        }
        let mut old_header = vec![0; header.len()];
        self.archive_file
            .read_exact_at(&mut old_header, entry.start)?;
        let blocks = old_header.chunks(BLOCK_SIZE).zip(header.chunks(BLOCK_SIZE));
        let positions = (entry.start..).step_by(BLOCK_SIZE);
        let changed = positions
            .zip(blocks)
            .filter(|(_, (old, new))| old != new)
            .map(|(position, (_, new))| (position, new));
        Ok(Some(changed.collect()))
    }

    pub fn sync(&self) -> io::Result<()> {
        self.archive_file.sync_data()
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

        // Python can't read an archive that has a comment last, so remove those too
        let mut end = self.end;
        let unneeded = [&self.outdated, &self.blanks, &self.comments];
        while let Some(start) = unneeded
            .iter()
            .find_map(|ranges| start_of_last(ranges, end))
        {
            end = start;
        }
        let joined = join_adjacent(self.outdated.range(..end));
        if !joined.is_empty() {
            // an archive with hard links to something that's missing can't be extracted
            self.write_labels(&self.outdated_links)?;
            self.write_comments(&joined)?;
        }
        if end < self.end {
            self.cut(end)?;
            self.end = end;
        }
        self.outdated.clear();
        self.outdated_links.clear();
        self.comments.split_off(&end);
        self.blanks.split_off(&end);
        let blanks = joined.iter().flat_map(|(start, end)| pieces(*start..*end));
        self.blanks
            .extend(blanks.map(|piece| (piece.start, piece.end)));
        Ok(())
    }

    /// Keep the archive readable with Python, by merging comments and writing entries between them.
    pub fn split_long_gaps(&mut self) -> io::Result<()> {
        let mut gaps = join_adjacent(self.blanks.iter());
        gaps.retain(|start, end| self.blanks.range(start..end).count() > MOST_COMMENTS);
        if gaps.is_empty() {
            return Ok(());
        }
        for (start, end) in &gaps {
            let count = self.blanks.range(start..end).count();
            if count > pieces(*start..*end).count() {
                self.blanks
                    .retain(|blank, _| !(start..end).contains(&blank));
                self.outdated.insert(*start, *end);
            }
        }
        self.discard(Vec::new())?;

        let mut entries = Vec::new();
        for (start, end) in gaps {
            let Some(entry) = self.older_version_of_next(end)? else {
                continue;
            };
            // one less, as the last entry has no place if there's only a small comment left
            let comments = self.blanks.range(start..end).step_by(MOST_COMMENTS - 1);
            for (start, _) in comments.skip(1) {
                let place = *start..start + entry.len() as u64;
                if place.end <= end {
                    entries.push((place, entry.clone()));
                }
            }
        }
        self.fill(&entries, |entry, writer| writer.write_all(entry))
    }

    /// Get an entry that has no effect in the gap before a position.
    fn older_version_of_next(&self, position: u64) -> io::Result<Option<Vec<u8>>> {
        let reader = SkippingReader::starting_at(&self.archive_file, position)?;
        let mut for_link = None;
        for entry in Archive::new(reader).entries_with_seek()? {
            let entry = entry?;
            let older = encode_older_version(&entry);
            if entry.header().entry_type().is_hard_link() {
                // older versions of Python make a copy of the file if something has its name
                for_link = for_link.or(older);
            } else if older.is_some() {
                return Ok(older);
            }
        }
        Ok(for_link)
    }

    /// Write over entries so that the archive is valid at every step, and none of them can be seen
    /// half erased.
    fn write_comments(&self, ranges: &Ranges) -> io::Result<()> {
        self.write_labels(ranges)?;

        let mut first_blocks = Vec::with_capacity(ranges.len());
        for (first_start, range_end) in ranges {
            self.erase(first_start + BLOCK_SIZE as u64..*range_end)?;
            for Range { start, end } in pieces(*first_start..*range_end) {
                let comment = encode_comment(end - start)?;
                let (header, text) = comment.split_at(BLOCK_SIZE);
                if !text.is_empty() {
                    self.archive_file
                        .write_all_at(text, start + BLOCK_SIZE as u64)?;
                    self.archive_file.write_all_at(b"\n", end - 1)?;
                }
                match start == *first_start {
                    true => first_blocks.push((start, header.to_owned())),
                    false => self.archive_file.write_all_at(header, start)?,
                }
            }
        }
        self.write_first_blocks(first_blocks)
    }

    /// Show what has been written, which has to be on the disk before.
    fn write_first_blocks(&self, first_blocks: Vec<(u64, Vec<u8>)>) -> io::Result<()> {
        self.archive_file.sync_data()?;
        for (start, block) in first_blocks {
            self.archive_file.write_all_at(&block, start)?;
        }
        self.archive_file.sync_data()
    }

    fn write_labels(&self, ranges: &Ranges) -> io::Result<()> {
        if ranges.is_empty() {
            return Ok(());
        }
        for (start, end) in ranges {
            let label = encode_label(end - start)?;
            self.archive_file.write_all_at(&label, *start)?;
        }
        self.archive_file.sync_data()
    }

    /// Leave only empty bytes in a range, which don't take any space if the filesystem has holes.
    fn erase(&self, range: Range<u64>) -> io::Result<()> {
        if range.is_empty() {
            return Ok(());
        }
        let mode = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
        let size = range.end - range.start;
        let descriptor = self.archive_file.as_raw_fd();
        // SAFETY: the file stays open for the call, which uses no memory of the program
        let result =
            unsafe { libc::fallocate64(descriptor, mode, range.start as i64, size as i64) };
        if result == 0 {
            return Ok(());
        }
        for start in range.clone().step_by(BUFFER_SIZE) {
            let size = (range.end - start).min(BUFFER_SIZE as u64) as usize;
            self.archive_file.write_all_at(&vec![0; size], start)?;
        }
        Ok(())
    }

    /// Let others write to the archive, which would otherwise wait for every copy of the file to
    /// be closed.
    pub fn unlock(self) {
        let _ = self.archive_file.unlock();
    }

    /// Leave only the end marker after a position.
    fn cut(&self, end: u64) -> io::Result<()> {
        self.archive_file.set_len(end)?;
        self.archive_file.set_len(end + END_MARKER.len() as u64)?;
        self.archive_file.sync_data()
    }
}

/// The comments that it takes to cover a range.
fn pieces(range: Range<u64>) -> impl Iterator<Item = Range<u64>> {
    let starts = range.clone().step_by(MAX_COMMENT_SIZE as usize);
    starts.map(move |start| start..range.end.min(start + MAX_COMMENT_SIZE))
}

/// Whether a comment is one that an erased entry has become.
fn is_blank(archive_file: &File, comment: &Range<u64>) -> io::Result<bool> {
    let size = comment.end - comment.start;
    let mut expected = encode_comment(size)?;
    if size > expected.len() as u64 {
        expected.push(0);
    }
    let mut start = vec![0; expected.len()];
    archive_file.read_exact_at(&mut start, comment.start)?;
    Ok(start == expected)
}

fn start_of_last(ranges: &Ranges, end: u64) -> Option<u64> {
    let (start, range_end) = ranges.range(..end).next_back()?;
    (*range_end == end).then_some(*start)
}

fn join_adjacent<'a>(ranges: impl Iterator<Item = (&'a u64, &'a u64)>) -> Ranges {
    let mut joined = Ranges::new();
    for (start, end) in ranges {
        match joined.last_entry() {
            Some(mut last) if last.get() == start => {
                last.insert(*end);
            }
            _ => {
                joined.insert(*start, *end);
            }
        }
    }
    joined
}

/// Another archive can follow the end of the first one, and adding entries would write over it.
fn refuse_data_after_end(archive_file: &File, end: u64) -> io::Result<()> {
    let second_block = end + BLOCK_SIZE as u64;
    let mut position = second_block;
    let mut buffer = vec![0; BUFFER_SIZE];
    loop {
        let count = archive_file.read_at(&mut buffer, position)?;
        if count == 0 {
            return Ok(());
        }
        if let Some(found) = buffer[..count].iter().position(|byte| *byte != 0) {
            // entries that were never finished have only one empty block before them
            let is_unfinished = position == second_block && found < BLOCK_SIZE;
            return match is_unfinished {
                true => Ok(()),
                false => Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "it has something after its end, which saving changes would write over",
                )),
            };
        }
        position += count as u64;
    }
}
