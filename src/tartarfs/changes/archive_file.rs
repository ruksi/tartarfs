use std::cell::Cell;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

const BUFFER_SIZE: usize = 1024 * 1024;

/// The file of an archive, which everything that is saved goes through.
pub struct ArchiveFile {
    file: Arc<File>,
    can_have_holes: Cell<bool>, // so that large gaps take hardly any space on the disk
}

impl ArchiveFile {
    pub fn new(file: Arc<File>) -> Self {
        ArchiveFile {
            file,
            can_have_holes: Cell::new(true),
        }
    }

    /// The file to read from.
    pub fn as_file(&self) -> &File {
        &self.file
    }

    pub fn can_have_holes(&self) -> bool {
        self.can_have_holes.get()
    }

    pub fn write(&self, data: &[u8], position: u64) -> io::Result<()> {
        self.file.write_all_at(data, position)
    }

    /// Leave only empty bytes in a range, which don't take any space if the filesystem has holes.
    pub fn erase(&self, range: Range<u64>) -> io::Result<()> {
        if range.is_empty() {
            return Ok(());
        }
        let mode = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
        let size = range.end - range.start;
        let descriptor = self.file.as_raw_fd();
        // SAFETY: the file stays open for the call, which uses no memory of the program
        let result =
            unsafe { libc::fallocate64(descriptor, mode, range.start as i64, size as i64) };
        self.can_have_holes.set(result == 0);
        if result == 0 {
            return Ok(());
        }
        for start in range.clone().step_by(BUFFER_SIZE) {
            let size = (range.end - start).min(BUFFER_SIZE as u64) as usize;
            self.write(&vec![0; size], start)?;
        }
        Ok(())
    }

    pub fn set_len(&self, size: u64) -> io::Result<()> {
        self.file.set_len(size)
    }

    /// Have everything on the disk that was written.
    pub fn sync(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    /// Let others write to the archive, which would otherwise wait for every copy of the file to
    /// be closed.
    pub fn unlock(self) {
        let _ = self.file.unlock();
    }
}
