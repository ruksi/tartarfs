use std::fs::File;
use std::io::{self, Write};
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

const BLOCK_SIZE: usize = 512;
const BUFFER_SIZE: usize = 1024 * 1024;

/// Two empty blocks, which mark the end of an archive.
const END_MARKER: [u8; 2 * BLOCK_SIZE] = [0; 2 * BLOCK_SIZE];

/// The end of an archive, where entries are added so that the archive stays valid even if the
/// computer stops halfway.
pub struct Tail {
    archive_file: Arc<File>,
    end: u64,
}

impl Tail {
    pub fn new(archive_file: Arc<File>, end: u64) -> io::Result<Self> {
        refuse_data_after_end(&archive_file, end)?;
        Ok(Tail { archive_file, end })
    }

    /// Add entries, either all of them or none.
    pub fn append(
        &mut self,
        write_entries: impl FnOnce(&mut TailWriter) -> io::Result<()>,
    ) -> io::Result<()> {
        let result = self.try_append(write_entries);
        if result.is_err() {
            // frees the space, but the archive is valid even without this
            let _ = self.cut();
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

    /// Let others write to the archive, which would otherwise wait for every copy of the file to
    /// be closed.
    pub fn unlock(self) {
        let _ = self.archive_file.unlock();
    }

    /// Remove everything after the end.
    fn cut(&self) -> io::Result<()> {
        self.archive_file.set_len(self.end)?;
        self.archive_file
            .set_len(self.end + END_MARKER.len() as u64)?;
        self.archive_file.sync_data()
    }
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
                    "it has something after its end, which adding files would write over",
                )),
            };
        }
        position += count as u64;
    }
}
