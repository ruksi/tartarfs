use super::disk::{self, ReadAt};
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tracing::warn;

const NOT_POISONED: &str = "nothing panics while holding it";

/// Where large files can be on this computer, unlike `/tmp`, which can be in memory.
const LOCAL_DIRECTORY: &str = "/var/tmp";

/// How much of the local disk is left alone, as other programs need it too.
const LEFT_FREE: u64 = 1024 * 1024 * 1024;

/// How much has to be free to start another file there, as it would be full again right away
/// otherwise.
const FREE_FOR_NEW: u64 = 2 * LEFT_FREE;

/// Where large files that have been edited are until the archive has them.
pub struct StagingArea {
    directory: File, // of the archive
    local_disk: Option<Arc<LocalDisk>>,
}

struct LocalDisk {
    directory: File,
    has_failed: AtomicBool,
}

/// A file without a name, so that it goes away with the program.
pub struct StagingFile {
    file: File,
    local_disk: Option<Arc<LocalDisk>>, // if it's there
    is_full: AtomicBool,
    has_lost: Mutex<bool>, // some of what was written to it
}

impl StagingArea {
    /// Files are next to the archive, as they end up on the same disk. An SMB server deletes the ones
    /// without a name when the network is gone, so they are on this computer then if they can.
    pub fn new(archive_file: &File, directory: &File) -> io::Result<Self> {
        let local_disk = match disk::is_on_smb(archive_file) {
            Ok(true) => LocalDisk::find().ok(),
            _ => None,
        };
        Ok(StagingArea {
            directory: directory.try_clone()?,
            local_disk: local_disk.flatten().map(Arc::new),
        })
    }

    /// Get a file with what is written to it at first, which can happen twice.
    pub fn create(
        &self,
        write: impl Fn(&StagingFile) -> io::Result<()>,
    ) -> io::Result<StagingFile> {
        let local_disk = self.local_disk.as_ref();
        if let Some(disk) = local_disk.filter(|disk| disk.has_free(FREE_FOR_NEW))
            && let Ok(file) = tempfile::tempfile_in(path_of(&disk.directory))
        {
            let staging = StagingFile::new(file, Some(Arc::clone(disk)));
            let written = write(&staging);
            if !staging.is_full() {
                return written.map(|()| staging);
            }
        }
        let file = tempfile::tempfile_in(path_of(&self.directory));
        let staging = StagingFile::new(file.or_else(|_| tempfile::tempfile())?, None);
        write(&staging)?;
        Ok(staging)
    }
}

impl LocalDisk {
    fn find() -> io::Result<Option<Self>> {
        let mut options = File::options();
        let options = options.read(true).custom_flags(libc::O_PATH);
        let directory = options.open(LOCAL_DIRECTORY)?;
        let is_usable = disk::is_local(&directory)? && !disk::is_in_memory(&directory)?;
        Ok(is_usable.then_some(LocalDisk {
            directory,
            has_failed: AtomicBool::new(false),
        }))
    }

    fn has_free(&self, size: u64) -> bool {
        !self.has_failed.load(Ordering::Relaxed)
            && disk::free_space(&self.directory).is_ok_and(|free| free >= size)
    }
}

impl StagingFile {
    fn new(file: File, local_disk: Option<Arc<LocalDisk>>) -> Self {
        StagingFile {
            file,
            local_disk,
            is_full: AtomicBool::new(false),
            has_lost: Mutex::default(),
        }
    }

    pub fn write(&self, data: &[u8], offset: u64) -> io::Result<()> {
        let Some(disk) = &self.local_disk else {
            return self.file.write_all_at(data, offset);
        };
        let written = match disk.has_free(LEFT_FREE + data.len() as u64) {
            true => self.file.write_all_at(data, offset).inspect_err(|e| {
                warn!("Not using {} anymore: {}", LOCAL_DIRECTORY, e);
                disk.has_failed.store(true, Ordering::Relaxed);
            }),
            false => Err(io::ErrorKind::StorageFull.into()),
        };
        if written.is_err() {
            self.is_full.store(true, Ordering::Relaxed);
        }
        written
    }

    /// Whether edits have to go to another file from now on.
    pub fn is_full(&self) -> bool {
        self.is_full.load(Ordering::Relaxed)
    }

    pub fn is_next_to_archive(&self) -> bool {
        self.local_disk.is_none()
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

fn path_of(directory: &File) -> String {
    format!("/proc/self/fd/{}", directory.as_raw_fd())
}

/// Read a range of a file as if it went on with zeros after its end.
fn read_with_zeros(file: &File, range: Range<u64>, read_at: ReadAt) -> io::Result<Vec<u8>> {
    let mut data = vec![0; (range.end - range.start) as usize];
    let end = file.metadata()?.len().clamp(range.start, range.end);
    let available = (end - range.start) as usize;
    read_at(file, &mut data[..available], range.start)?;
    Ok(data)
}
