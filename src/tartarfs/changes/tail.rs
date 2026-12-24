use super::entry::{encode_comment, encode_label, BLOCK_SIZE, MAX_COMMENT_SIZE};
use crate::tartarfs::index::Location;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Write};
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

const BUFFER_SIZE: usize = 1024 * 1024;

/// Two empty blocks, which mark the end of an archive.
const END_MARKER: [u8; 2 * BLOCK_SIZE] = [0; 2 * BLOCK_SIZE];

/// Where ranges end by where they start.
type Ranges = BTreeMap<u64, u64>;

/// The end of an archive, where entries are added so that the archive stays valid even if the
/// computer stops halfway.
pub struct Tail {
    archive_file: Arc<File>,
    end: u64,
    outdated: Ranges, // entries that nothing needs, but that are still there
    outdated_links: Ranges,
    comments: Ranges,
}

impl Tail {
    pub fn new(
        archive_file: Arc<File>,
        end: u64,
        comments: impl Iterator<Item = Range<u64>>,
    ) -> io::Result<Self> {
        refuse_data_after_end(&archive_file, end)?;
        let is_new = archive_file.metadata()?.len() == 0;
        let tail = Tail {
            archive_file,
            end,
            outdated: Ranges::new(),
            outdated_links: Ranges::new(),
            comments: comments.map(|range| (range.start, range.end)).collect(),
        };
        if is_new {
            tail.cut(end)?;
        }
        Ok(tail)
    }

    /// Add entries, either all of them or none.
    pub fn append(
        &mut self,
        write_entries: impl FnOnce(&mut TailWriter) -> io::Result<()>,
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
        write_entries: impl FnOnce(&mut TailWriter) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut writer = TailWriter::new(&self.archive_file, self.end);
        write_entries(&mut writer)?;
        let end = writer.position;
        writer.write_all(&END_MARKER)?;
        writer.flush()?;
        self.archive_file.set_len(writer.position)?;
        self.archive_file.sync_data()?;

        // until this block is written, the archive ends at the empty block that it replaces
        self.archive_file
            .write_all_at(&writer.first_block, self.end)?;
        self.archive_file.sync_data()?;
        self.end = end;
        Ok(())
    }

    /// Change a header that differs in one block at most, as only that is safe to do in place.
    /// Return whether the archive has the new header now.
    pub fn replace_header(&self, entry: &Location, header: &[u8]) -> io::Result<bool> {
        if entry.content - entry.start != header.len() as u64 {
            return Ok(false);
        }
        let mut old_header = vec![0; header.len()];
        self.archive_file
            .read_exact_at(&mut old_header, entry.start)?;
        let blocks = old_header.chunks(BLOCK_SIZE).zip(header.chunks(BLOCK_SIZE));
        let mut changed = blocks.enumerate().filter(|(_, (old, new))| old != new);
        match (changed.next(), changed.next()) {
            (None, _) => Ok(true),
            (Some((number, (_, block))), None) => {
                let position = entry.start + (number * BLOCK_SIZE) as u64;
                self.archive_file.write_all_at(block, position)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub fn sync(&self) -> io::Result<()> {
        self.archive_file.sync_data()
    }

    /// Remove entries from the end, and turn the others into comments, which programs skip.
    pub fn discard(&mut self, outdated: Vec<Location>) -> io::Result<()> {
        for entry in outdated {
            self.outdated.insert(entry.start, entry.end);
            if entry.is_hard_link {
                self.outdated_links.insert(entry.start, entry.end);
            }
        }

        // Python can't read an archive that has a comment last, so remove those too
        let mut end = self.end;
        while let Some(start) =
            start_of_last(&self.outdated, end).or_else(|| start_of_last(&self.comments, end))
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
        self.comments.extend(joined);
        Ok(())
    }

    /// Write over entries so that the archive is valid at every step, and none of them can be seen
    /// half erased.
    fn write_comments(&self, ranges: &Ranges) -> io::Result<()> {
        self.write_labels(ranges)?;

        let mut first_blocks = Vec::with_capacity(ranges.len());
        for (first_start, range_end) in ranges {
            self.erase(first_start + BLOCK_SIZE as u64..*range_end)?;
            for start in (*first_start..*range_end).step_by(MAX_COMMENT_SIZE as usize) {
                let end = (start + MAX_COMMENT_SIZE).min(*range_end);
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

/// Writes everything except the first block, which is left for last.
pub struct TailWriter<'a> {
    archive_file: &'a File,
    first_block: Vec<u8>,
    buffer: Vec<u8>,
    position: u64, // where the buffer ends in the archive
}

impl<'a> TailWriter<'a> {
    fn new(archive_file: &'a File, position: u64) -> Self {
        TailWriter {
            archive_file,
            first_block: Vec::with_capacity(BLOCK_SIZE),
            buffer: Vec::new(),
            position,
        }
    }
}

impl TailWriter<'_> {
    pub fn position(&self) -> u64 {
        self.position
    }

    pub fn copy_from(&mut self, file: &File, range: Range<u64>) -> io::Result<()> {
        self.flush()?;
        let mut data = vec![0; BUFFER_SIZE];
        for start in range.clone().step_by(BUFFER_SIZE) {
            let count = (range.end - start).min(BUFFER_SIZE as u64) as usize;
            file.read_exact_at(&mut data[..count], start)?;
            self.write_all(&data[..count])?;
        }
        Ok(())
    }

    /// Fill the last block, as every entry starts at a new one.
    pub fn finish_block(&mut self) -> io::Result<()> {
        let missing = self.position.next_multiple_of(BLOCK_SIZE as u64) - self.position;
        self.write_all(&[0; BLOCK_SIZE][..missing as usize])
    }
}

impl Write for TailWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let missing = BLOCK_SIZE - self.first_block.len();
        let count = if missing > 0 {
            let count = missing.min(data.len());
            self.first_block.extend_from_slice(&data[..count]);
            count
        } else {
            self.buffer.extend_from_slice(data);
            data.len()
        };
        self.position += count as u64;
        if self.buffer.len() >= BUFFER_SIZE {
            self.flush()?;
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        let start = self.position - self.buffer.len() as u64;
        self.archive_file.write_all_at(&self.buffer, start)?;
        self.buffer.clear();
        Ok(())
    }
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
