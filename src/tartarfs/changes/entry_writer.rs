use super::entry::BLOCK_SIZE;
use std::fs::File;
use std::io::{self, Write};
use std::ops::Range;
use std::os::unix::fs::FileExt;

const BUFFER_SIZE: usize = 1024 * 1024;

/// Writes everything except the first block, which is left for last.
pub struct EntryWriter<'a> {
    archive_file: &'a File,
    first_block: Vec<u8>,
    buffer: Vec<u8>,
    position: u64, // where the buffer ends in the archive
}

impl<'a> EntryWriter<'a> {
    pub fn new(archive_file: &'a File, position: u64) -> Self {
        EntryWriter {
            archive_file,
            first_block: Vec::with_capacity(BLOCK_SIZE),
            buffer: Vec::new(),
            position,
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
