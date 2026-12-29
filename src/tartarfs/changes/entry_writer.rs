use super::archive_file::ArchiveFile;
use super::claim::Claim;
use super::entry::BLOCK_SIZE;
use crate::tartarfs::disk;
use std::fs::File;
use std::io::{self, Write};
use std::ops::Range;

const BUFFER_SIZE: usize = 1024 * 1024;

/// Writes everything except the first block, which is left for last.
pub struct EntryWriter<'a> {
    archive_file: &'a ArchiveFile,
    claim: Option<&'a mut Claim>, // for what comes after the end
    start: u64,
    first_block: Vec<u8>,
    buffer: Vec<u8>,
    position: u64, // where the buffer ends in the archive
}

impl<'a> EntryWriter<'a> {
    pub fn new(archive_file: &'a ArchiveFile, position: u64) -> Self {
        EntryWriter {
            archive_file,
            claim: None,
            start: position,
            first_block: Vec::with_capacity(BLOCK_SIZE),
            buffer: Vec::new(),
            position,
        }
    }

    /// Write after the end of the archive, so that it shows if that's never finished.
    pub fn after_end(archive_file: &'a ArchiveFile, end: u64, claim: &'a mut Claim) -> Self {
        EntryWriter {
            claim: Some(claim),
            ..Self::new(archive_file, end)
        }
    }
}

impl EntryWriter<'_> {
    pub fn first_block(&self) -> &[u8] {
        &self.first_block
    }

    pub fn position(&self) -> u64 {
        self.position
    }

    pub fn copy_from(&mut self, file: &File, range: Range<u64>) -> io::Result<()> {
        let missing = (BLOCK_SIZE - self.first_block.len()) as u64;
        let start = range.end.min(range.start + missing);
        let mut first = vec![0; (start - range.start) as usize];
        disk::read_archive(file, &mut first, range.start)?;
        self.write_all(&first)?;

        for start in (start..range.end).step_by(BUFFER_SIZE) {
            let count = (range.end - start).min(BUFFER_SIZE as u64);
            let filled = self.buffer.len();
            self.buffer.resize(filled + count as usize, 0);
            disk::read_archive(file, &mut self.buffer[filled..], start)?;
            self.position += count;
            self.flush_if_full()?;
        }
        Ok(())
    }

    fn flush_if_full(&mut self) -> io::Result<()> {
        match self.buffer.len() >= BUFFER_SIZE {
            true => self.flush(),
            false => Ok(()),
        }
    }

    /// Have something on the disk that tells what the buffer has from another archive.
    fn claim_space(&mut self, buffer_start: u64) -> io::Result<()> {
        let Some(claim) = &mut self.claim else {
            return Ok(());
        };
        let is_first = buffer_start == self.start + BLOCK_SIZE as u64;
        let second_block_size = match is_first {
            true => BLOCK_SIZE.min(self.buffer.len()),
            false => 0,
        };
        let (second_block, others) = self.buffer.split_at(second_block_size);
        if !has_content(others) && !claim.is_held() {
            return Ok(());
        }
        if self.buffer.len() >= BUFFER_SIZE && has_content(second_block) {
            // another archive would have two empty blocks before it, so this is enough for any size
            self.archive_file.write(second_block, buffer_start)?;
            self.archive_file.sync()?;
            self.claim = None;
            return Ok(());
        }
        claim.extend(self.archive_file, self.start, self.position)
    }

    /// Fill the last block, as every entry starts at a new one.
    pub fn finish_block(&mut self) -> io::Result<()> {
        let missing = self.position.next_multiple_of(BLOCK_SIZE as u64) - self.position;
        self.write_all(&[0; BLOCK_SIZE][..missing as usize])
    }
}

impl Write for EntryWriter<'_> {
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
        self.flush_if_full()?;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        let start = self.position - self.buffer.len() as u64;
        self.claim_space(start)?;
        self.archive_file.write(&self.buffer, start)?;
        self.buffer.clear();
        Ok(())
    }
}

fn has_content(data: &[u8]) -> bool {
    data.iter().any(|byte| *byte != 0)
}
