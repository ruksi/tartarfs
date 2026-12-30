use super::disk;
use super::pax_records::hide_line_breaks;
use super::read_ahead::{self, ReadAhead};
use std::fs::File;
use std::io::{self, BufReader, Cursor, Read, Seek, SeekFrom};
use std::mem;
use std::os::unix::fs::FileExt;
use tar::{EntryType, Header};

// small files are faster to read past than to seek over, and large ones the other way around
const BUFFER_SIZE: usize = 64 * 1024;
const SMALL_BUFFER_SIZE: usize = 2 * 1024;

/// Reads an archive for the tar crate, and keeps what it has read ahead when it skips to a position
/// inside that.
pub struct SkippingReader<'a> {
    reader: BufReader<PositionedReader<'a>>,
    records: Cursor<Vec<u8>>, // the part before what the reader reads next, after their header
    position: u64,
    is_at_end: bool,
}

/// Has a position of its own, as the one of the file is the same for everything that reads it.
struct PositionedReader<'a> {
    file: &'a File,
    position: u64,
    ahead: Option<ReadAhead>,
}

impl<'a> SkippingReader<'a> {
    pub fn new(file: &'a File) -> Self {
        Self::with_buffer(file, 0, BUFFER_SIZE, Some(ReadAhead::default()))
    }

    /// Read a few entries as if the archive started at a position.
    pub fn starting_at(file: &'a File, position: u64) -> Self {
        Self::with_buffer(file, position, SMALL_BUFFER_SIZE, None)
    }

    fn with_buffer(file: &'a File, position: u64, size: usize, ahead: Option<ReadAhead>) -> Self {
        let reader = PositionedReader {
            file,
            position,
            ahead,
        };
        SkippingReader {
            reader: BufReader::with_capacity(size, reader),
            records: Cursor::default(),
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
        if let Some(ahead) = &mut self.ahead {
            let range = self.position..self.position + buffer.len() as u64;
            read_ahead::load(self.file, ahead.advance(range));
        }
        let read = self.file.read_at(buffer, self.position);
        let count = read.map_err(|e| disk::at_position(self.file, e, self.position))?;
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
        let mut count = self.records.read(buffer)?;
        if count == 0 {
            count = read_all(&mut self.reader, buffer)?;
            if let Ok(header) = <&mut [u8; 512]>::try_from(&mut buffer[..count]) {
                fill_in_size(header);
                self.records = read_records(header, &mut self.reader)?;
            }
        }
        self.position += count as u64;
        self.is_at_end = count == 0;
        Ok(count)
    }
}

impl Seek for SkippingReader<'_> {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        let records = mem::take(&mut self.records);
        if let SeekFrom::Current(distance) = target {
            let unread = records.get_ref().len() as u64 - records.position();
            self.reader.seek_relative(distance - unread as i64)?;
            self.position = self.position.saturating_add_signed(distance);
        } else {
            self.position = self.reader.seek(target)?;
        }
        Ok(self.position)
    }
}

/// Fill a buffer unless there isn't enough left, so that headers are always read at once.
fn read_all(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut count = 0;
    while count < buffer.len() {
        match reader.read(&mut buffer[count..])? {
            0 => break,
            more => count += more,
        }
    }
    Ok(count)
}

/// Read the pax records that follow a header, if it's one for them.
fn read_records(header: &[u8; 512], reader: &mut impl Read) -> io::Result<Cursor<Vec<u8>>> {
    let header = Header::from_byte_slice(header);
    let mut records = Vec::new();
    if header.entry_type() == EntryType::XHeader
        && let Ok(size) = header.entry_size()
    {
        reader.take(size).read_to_end(&mut records)?;
        hide_line_breaks(&mut records);
    }
    Ok(Cursor::new(records))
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
