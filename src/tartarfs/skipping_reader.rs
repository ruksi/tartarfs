use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use tar::Header;

// small files are faster to read past than to seek over, and large ones the other way around
const BUFFER_SIZE: usize = 64 * 1024;
const SMALL_BUFFER_SIZE: usize = 2 * 1024;

/// Reads an archive for the tar crate, and keeps what it has read ahead when it skips to a position
/// inside that.
pub struct SkippingReader<'a> {
    reader: BufReader<PositionedReader<'a>>,
    position: u64,
    is_at_end: bool,
}

/// Has a position of its own, as the one of the file is the same for everything that reads it.
struct PositionedReader<'a> {
    file: &'a File,
    position: u64,
}

impl<'a> SkippingReader<'a> {
    pub fn new(file: &'a File) -> Self {
        Self::with_buffer(file, 0, BUFFER_SIZE)
    }

    /// Read a few entries as if the archive started at a position.
    pub fn starting_at(file: &'a File, position: u64) -> Self {
        Self::with_buffer(file, position, SMALL_BUFFER_SIZE)
    }

    fn with_buffer(file: &'a File, position: u64, size: usize) -> Self {
        SkippingReader {
            reader: BufReader::with_capacity(size, PositionedReader { file, position }),
            position: 0,
            is_at_end: false,
        }
    }

    /// Whether the last read found nothing more.
    pub fn is_at_end(&self) -> bool {
        self.is_at_end
    }
}

impl Read for PositionedReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.file.read_at(buffer, self.position)?;
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for PositionedReader<'_> {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        let position = match target {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(distance) => self.position.checked_add_signed(distance),
            SeekFrom::End(distance) => self.file.metadata()?.len().checked_add_signed(distance),
        };
        self.position = position.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

impl Read for SkippingReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.reader.read(buffer)?;
        self.position += count as u64;
        self.is_at_end = count == 0;
        if let Some(header) = buffer[..count].first_chunk_mut()
            && count == header.len()
        {
            fill_in_size(header);
        }
        Ok(count)
    }
}

impl Seek for SkippingReader<'_> {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        if let SeekFrom::Current(distance) = target {
            self.reader.seek_relative(distance)?;
            self.position = self.position.saturating_add_signed(distance);
        } else {
            self.position = self.reader.seek(target)?;
        }
        Ok(self.position)
    }
}

/// GNU tar leaves the size of a label empty and reads that as zero, but the tar crate doesn't.
fn fill_in_size(block: &mut [u8; 512]) {
    let header = Header::from_byte_slice(block);
    if header.as_old().size != [0; 12] {
        return;
    }
    let mut filled_in = header.clone();
    filled_in.set_cksum();
    if filled_in.cksum().ok() == header.cksum().ok() {
        filled_in.set_size(0);
        filled_in.set_cksum();
        *block = *filled_in.as_bytes();
    }
}
