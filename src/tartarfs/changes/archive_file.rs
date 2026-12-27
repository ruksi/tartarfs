use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

const BUFFER_SIZE: usize = 1024 * 1024;

/// How many replaced blocks are kept in memory until the disk has them.
const MOST_REPLACED: usize = 16 * 1024;

/// The file of an archive, which everything that is saved goes through.
pub struct ArchiveFile {
    file: Arc<File>,
    can_have_holes: Cell<bool>, // so that large gaps take hardly any space on the disk
    replaced: RefCell<BTreeMap<u64, Vec<u8>>>, // by position, since the last sync
    has_failed: Cell<bool>,     // so that the disk can lack anything since the last sync
}

impl ArchiveFile {
    pub fn new(file: Arc<File>) -> Self {
        ArchiveFile {
            file,
            can_have_holes: Cell::new(true),
            replaced: RefCell::default(),
            has_failed: Cell::new(false),
        }
    }

    /// The file to read from.
    pub fn as_file(&self) -> &File {
        &self.file
    }

    pub fn can_have_holes(&self) -> bool {
        self.can_have_holes.get()
    }

    /// Write something that is written again if saving fails, as nothing counts on it before that.
    pub fn write(&self, data: &[u8], position: u64) -> io::Result<()> {
        self.forget_replaced(position..position + data.len() as u64);
        self.file.write_all_at(data, position)
    }

    /// Write a block that isn't written again if saving fails, as the archive seems to have it.
    pub fn replace(&self, block: &[u8], position: u64) -> io::Result<()> {
        if self.replaced.borrow().len() >= MOST_REPLACED {
            self.sync()?;
        }
        let replaced = block.to_vec();
        self.replaced.borrow_mut().insert(position, replaced);
        self.file.write_all_at(block, position)
    }

    fn forget_replaced(&self, range: Range<u64>) {
        let mut replaced = self.replaced.borrow_mut();
        replaced.extract_if(range, |_, _| true).for_each(drop);
    }

    /// Leave only empty bytes in a range, which don't take any space if the filesystem has holes.
    pub fn erase(&self, range: Range<u64>) -> io::Result<()> {
        if range.is_empty() {
            return Ok(());
        }
        self.forget_replaced(range.clone());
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
        self.forget_replaced(size..u64::MAX);
        let result = self.file.set_len(size);
        if result.is_err() {
            self.has_failed.set(true);
        }
        result
    }

    /// Have everything on the disk that was written.
    ///
    /// If the disk fails, Linux doesn't write the same again, even if reading the file still gives
    /// what the disk lacks. The next sync would then succeed without it.
    pub fn sync(&self) -> io::Result<()> {
        if self.has_failed() {
            for (position, block) in self.replaced.borrow().iter() {
                self.file.write_all_at(block, *position)?;
            }
        }
        let result = self.file.sync_data();
        self.has_failed.set(result.is_err());
        if result.is_ok() {
            self.replaced.borrow_mut().clear();
        }
        result
    }

    pub fn has_failed(&self) -> bool {
        self.has_failed.get()
    }

    /// Let others write to the archive, which would otherwise wait for every copy of the file to
    /// be closed.
    pub fn unlock(self) {
        let _ = self.file.unlock();
    }
}
