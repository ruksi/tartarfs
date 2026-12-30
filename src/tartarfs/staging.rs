use super::disk::{self, ReadAt};
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::Mutex;

const NOT_POISONED: &str = "nothing panics while holding it";

/// A file without a name, so that it goes away with the program.
pub struct StagingFile {
    file: File,
    has_lost: Mutex<bool>, // some of what was written to it
}

impl StagingFile {
    pub fn new(directory: &File) -> io::Result<Self> {
        let directory = format!("/proc/self/fd/{}", directory.as_raw_fd());
        Ok(StagingFile {
            file: tempfile::tempfile_in(directory).or_else(|_| tempfile::tempfile())?,
            has_lost: Mutex::default(),
        })
    }

    pub fn write(&self, data: &[u8], offset: u64) -> io::Result<()> {
        self.file.write_all_at(data, offset)
    }

    pub fn read(&self, range: Range<u64>, read_at: ReadAt) -> io::Result<Vec<u8>> {
        read_with_zeros(&self.file, range, read_at).inspect_err(|e| {
            if disk::has_lost_unnamed(&self.file, e) {
                *self.has_lost.lock().expect(NOT_POISONED) = true;
            }
        })
    }

    /// Fail if what was read before this can be something else than what was written.
    pub fn check(&self) -> io::Result<()> {
        // others wait for what the kernel says, as it doesn't say it again
        let mut has_lost = self.has_lost.lock().expect(NOT_POISONED);
        let checked = match *has_lost {
            true => Err(io::Error::from_raw_os_error(libc::EIO)),
            false => disk::check_written(&self.file),
        };
        *has_lost = checked.is_err();
        checked
    }

    pub fn has_lost(&self) -> bool {
        *self.has_lost.lock().expect(NOT_POISONED)
    }
}

/// Read a range of a file as if it went on with zeros after its end.
fn read_with_zeros(file: &File, range: Range<u64>, read_at: ReadAt) -> io::Result<Vec<u8>> {
    let mut data = vec![0; (range.end - range.start) as usize];
    let end = file.metadata()?.len().clamp(range.start, range.end);
    let available = (end - range.start) as usize;
    read_at(file, &mut data[..available], range.start)?;
    Ok(data)
}
