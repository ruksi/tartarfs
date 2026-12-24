use super::blanks::{divide, is_inside, join_adjacent, needs_separators, Blanks, Later, Ranges};
use super::entry::{encode_comment, encode_label, BLOCK_SIZE};
use super::entry_writer::EntryWriter;
use super::gaps::Gaps;
use super::separators::Separator;
use crate::tartarfs::index::Location;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use tar::Header;

const BUFFER_SIZE: usize = 1024 * 1024;

/// Two empty blocks, which mark the end of an archive.
const END_MARKER: [u8; 2 * BLOCK_SIZE] = [0; 2 * BLOCK_SIZE];

/// Writes to an archive so that it stays valid even if the computer stops halfway.
pub struct ArchiveWriter {
    archive_file: Arc<File>,
    end: u64,
    outdated: Ranges, // entries that nothing needs, but that are still there
    outdated_links: Ranges,
    comments: Ranges, // that others have written
    blanks: Blanks,
    grown: HashMap<u64, u64>, // where entries end now by where they start
}

impl ArchiveWriter {
    pub fn new(
        archive_file: Arc<File>,
        end: u64,
        comments: impl Iterator<Item = Range<u64>>,
    ) -> io::Result<Self> {
        refuse_data_after_end(&archive_file, end)?;
        let mut blanks = Blanks::default();
        let mut others = Ranges::new();
        for comment in comments {
            if is_blank(&archive_file, &comment)? {
                blanks.add_comment(comment);
            } else {
                others.insert(comment.start, comment.end);
            }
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
        let gaps = self.blanks.gaps().into_iter();
        gaps.map(|(start, end)| start..end).collect()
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
        let old_blanks = self.open_gaps(&filled)?;

        let mut first_blocks = Vec::with_capacity(filled.len());
        let mut rests = Blanks::default();
        for (group, (start, end)) in groups.iter().zip(&filled) {
            let mut writer = EntryWriter::new(&self.archive_file, *start);
            for (place, entry) in *group {
                write_entry(entry, &mut writer)?;
                assert_eq!(writer.position(), place.end, "the size is wrong");
            }
            if writer.position() < *end {
                rests.add_comment(writer.position()..*end);
                cover_rest(&mut writer, *end, &old_blanks)?;
            }
            writer.flush()?;
            first_blocks.push((*start, writer.first_block().to_vec()));
        }
        self.write_first_blocks(first_blocks)?;

        self.close_gaps(&filled, rests);
        Ok(())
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
            false => self.blanks.end_of_parts(entry.end, new_end),
        };
        let space = Ranges::from([(entry.end, space_end)]);
        let old_blanks = match is_last {
            true => Blanks::default(),
            false => self.open_gaps(&space)?,
        };

        let mut writer = EntryWriter::new(&self.archive_file, entry.end);
        write_rest(&mut writer)?;
        assert_eq!(writer.position(), new_end, "the size is wrong");
        if is_last {
            writer.write_all(&END_MARKER)?;
        } else if new_end < space_end {
            cover_rest(&mut writer, space_end, &old_blanks)?;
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
        if !is_last {
            let mut rest = Blanks::default();
            if new_end < space_end {
                rest.add_comment(new_end..space_end);
            }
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
            if !self.can_stay_later(position, block)? {
                let changing = Ranges::from([(entry.start, entry.end)]);
                self.write_gaps_again(&self.blanks.gaps_before(&changing), &changing)?;
            }
            self.archive_file.write_all_at(block, position)?;
        }
        Ok(changed.len() <= 1)
    }

    /// Whether separators still have no effect if an entry that comes later gets another block.
    /// Python uses the attributes of a directory that come first, so those have to be the same.
    fn can_stay_later(&self, position: u64, block: &[u8]) -> io::Result<bool> {
        if !self.blanks.has_separators() {
            return Ok(true);
        }
        let mut old_block = Header::new_old();
        self.archive_file
            .read_exact_at(old_block.as_mut_bytes(), position)?;
        let mut header = Header::new_old();
        header.as_mut_bytes().copy_from_slice(block);
        let is_directory = old_block.entry_type().is_dir();
        Ok(!is_directory && old_block.path_bytes() == header.path_bytes())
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
        let unneeded = [&self.outdated, self.blanks.parts(), &self.comments];
        while let Some(start) = unneeded
            .iter()
            .find_map(|ranges| start_of_last(ranges, end))
        {
            end = start;
        }
        self.shorten(end)?;
        if !self.outdated.is_empty() {
            self.erase_outdated()?;
        }
        self.split_long_gaps()
    }

    /// Remove everything after a position at once.
    fn shorten(&mut self, end: u64) -> io::Result<()> {
        if end == self.end {
            return Ok(());
        }
        self.cut(end)?;
        self.end = end;
        self.outdated.split_off(&end);
        self.outdated_links.split_off(&end);
        self.comments.split_off(&end);
        self.blanks.cut(end);
        Ok(())
    }

    fn erase_outdated(&mut self) -> io::Result<()> {
        // an archive with hard links to something that's missing can't be extracted, so links are
        // gone before everything else, and the separators that need them before that
        let outdated = self.outdated.clone();
        let gaps = self.blanks.widen(join_adjacent(outdated.iter()));
        let before_links = self.blanks.gaps_before(&self.outdated_links);
        let mut others = self.blanks.gaps_before(&outdated);
        others.retain(|start, _| !is_inside(&gaps, *start) || before_links.contains_key(start));
        self.write_gaps_again(&others, &outdated)?;
        self.write_labels(&self.outdated_links)?;
        self.open_gaps(&gaps)?;
        let blanks = self.write_blanks(&gaps, &outdated)?;
        self.blanks.replace(&gaps, blanks);
        self.outdated.clear();
        self.outdated_links.clear();
        Ok(())
    }

    /// Keep the archive readable with Python, by merging comments and putting separators between
    /// them.
    pub fn split_long_gaps(&mut self) -> io::Result<()> {
        let nothing = Ranges::new();
        let mut gaps = Ranges::new();
        for unfinished in self.blanks.unfinished_gaps() {
            let gap = unfinished.gap;
            let separator = self.separator_before(gap.end, &nothing)?;
            let is_better = separator.is_some_and(|new| new.is_beside || unfinished.is_long);
            if unfinished.can_merge || is_better {
                gaps.insert(gap.start, gap.end);
            }
        }
        self.write_gaps_again(&gaps, &nothing)
    }

    /// Write gaps again whose separators are older versions of something that is about to change, as
    /// they would show without that.
    fn write_gaps_again(&mut self, gaps: &Ranges, changing: &Ranges) -> io::Result<()> {
        if gaps.is_empty() {
            return Ok(());
        }
        self.open_gaps(gaps)?;
        let blanks = self.write_blanks(gaps, changing)?;
        self.close_gaps(gaps, blanks);
        Ok(())
    }

    /// Have programs skip gaps while they are written to, as every comment has to be valid text.
    /// The gaps count as outdated until that's done. Return what they consisted of.
    fn open_gaps(&mut self, gaps: &Ranges) -> io::Result<Blanks> {
        self.outdated.extend(gaps);
        self.write_labels(gaps)?;
        Ok(self.blanks.replace(gaps, Blanks::default()))
    }

    fn close_gaps(&mut self, gaps: &Ranges, blanks: Blanks) {
        self.blanks.replace(gaps, blanks);
        self.outdated.retain(|start, _| !gaps.contains_key(start));
    }

    fn separator_before(&self, position: u64, changing: &Ranges) -> io::Result<Option<Separator>> {
        Separator::before(position, &self.archive_file, &self.blanks, changing)
    }

    /// Write over ranges that have labels so that the archive is valid at every step, and none of
    /// the entries that were there can be seen half erased.
    fn write_blanks(&self, ranges: &Ranges, changing: &Ranges) -> io::Result<Blanks> {
        let mut blanks = Blanks::default();
        let mut first_blocks = Vec::with_capacity(ranges.len());
        for (range_start, range_end) in ranges {
            let range = *range_start..*range_end;
            let separator = match needs_separators(&range) {
                true => self.separator_before(range.end, changing)?,
                false => None,
            };
            self.erase(range.start + BLOCK_SIZE as u64..range.end)?;
            let separator_size = separator.as_ref().map(Separator::size);
            for (part, is_separator) in divide(range.clone(), separator_size) {
                if let Some(separator) = separator.as_ref().filter(|_| is_separator) {
                    self.archive_file
                        .write_all_at(&separator.entry, part.start)?;
                    let later = Later {
                        header: separator.header_of_later,
                        is_temporary: !separator.is_beside,
                    };
                    blanks.add_separator(part, later);
                    continue;
                }
                let comment = encode_comment(part.end - part.start)?;
                let (header, text) = comment.split_at(BLOCK_SIZE);
                if !text.is_empty() {
                    self.archive_file
                        .write_all_at(text, part.start + BLOCK_SIZE as u64)?;
                    self.archive_file.write_all_at(b"\n", part.end - 1)?;
                }
                match part.start == range.start {
                    true => first_blocks.push((part.start, header.to_owned())),
                    false => self.archive_file.write_all_at(header, part.start)?,
                }
                blanks.add_comment(part);
            }
        }
        self.write_first_blocks(first_blocks)?;
        Ok(blanks)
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

/// Write a comment over what new entries have left of the last part of a gap.
fn cover_rest(writer: &mut EntryWriter, end: u64, old_blanks: &Blanks) -> io::Result<()> {
    let is_in_separator = old_blanks.is_in_separator(writer.position());
    let comment = encode_comment(end - writer.position())?;
    writer.write_all(&comment)?;
    if is_in_separator && comment.len() > BLOCK_SIZE {
        // otherwise the rest and the end of the comment that was there are right for this one
        writer.write_all(&vec![0; (end - writer.position() - 1) as usize])?;
        writer.write_all(b"\n")?;
    }
    Ok(())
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
