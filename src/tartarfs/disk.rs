use crate::inode::Inode;
use crate::tartarfs::THREADS;
use fuser::Errno;
use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::fs::File;
use std::io;
use std::mem;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread;
use tracing::error;

/// How many reads can wait for the disk in threads of their own, for all archives together.
pub const MOST_WAITING: usize = 64;

const LOCAL_FILESYSTEMS: [u32; 7] = [
    libc::EXT4_SUPER_MAGIC as u32,
    libc::BTRFS_SUPER_MAGIC as u32,
    libc::XFS_SUPER_MAGIC as u32,
    libc::F2FS_SUPER_MAGIC as u32,
    libc::TMPFS_MAGIC as u32,
    libc::OVERLAYFS_SUPER_MAGIC as u32,
    0x2fc1_2fc1, // ZFS, which isn't a part of Linux
];

/// For version 1 and the later ones.
const SMB_FILESYSTEMS: [u32; 2] = [0xff53_4d42, 0xfe53_4d42];

/// Where in a file the disk has failed, as other places can still be fine.
#[derive(Debug)]
struct BadPlace {
    position: u64,
    error: io::Error,
}

impl fmt::Display for BadPlace {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        self.error.fmt(formatter)
    }
}

impl Error for BadPlace {}

/// Have an error tell where the disk has failed, if that's what it's about. Without the network, all
/// of a network drive fails.
pub fn at_position(file: &File, error: io::Error, position: u64) -> io::Error {
    match error.raw_os_error() {
        Some(libc::EIO) if count_links(file).is_ok() => {
            io::Error::other(BadPlace { position, error })
        }
        _ => error,
    }
}

/// Get where the disk has failed, also if that's only the cause of an error.
pub fn failed_position(error: &io::Error) -> Option<u64> {
    let inner = error.get_ref()?;
    match inner.downcast_ref::<BadPlace>() {
        Some(place) => Some(place.position),
        None => failed_position(inner.source()?.downcast_ref()?),
    }
}

/// How to fill a buffer from a position of a file.
pub type ReadAt = fn(&File, &mut [u8], u64) -> io::Result<()>;

const NEVER_POISONED: &str = "jobs run without the lock";

static WAITING: Mutex<Waiting> = Mutex::new(Waiting {
    jobs: VecDeque::new(),
    threads: 0,
    idle_threads: 0,
});
static HAS_JOBS: Condvar = Condvar::new();

type Job = Box<dyn FnOnce() + Send>;

struct Waiting {
    jobs: VecDeque<Job>,
    threads: usize,
    idle_threads: usize,
}

pub fn read(file: &File, buffer: &mut [u8], position: u64) -> io::Result<()> {
    file.read_exact_at(buffer, position)
}

/// Read something that others in the archive can do without if the disk fails.
pub fn read_archive(archive_file: &File, buffer: &mut [u8], position: u64) -> io::Result<()> {
    let read = archive_file.read_exact_at(buffer, position);
    read.map_err(|e| at_position(archive_file, e, position))
}

/// Read only what the kernel has in memory, or fail with `WouldBlock`.
pub fn read_cached(file: &File, buffer: &mut [u8], position: u64) -> io::Result<()> {
    let target = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    let position = position as libc::off64_t;
    // SAFETY: the target is a buffer of that length, which nothing else uses during the call
    let count = unsafe { libc::preadv2(file.as_raw_fd(), &target, 1, position, libc::RWF_NOWAIT) };
    match count == buffer.len() as isize {
        true => Ok(()),
        // also if it can't tell, like on network drives, or if something is wrong with the file
        false => Err(io::ErrorKind::WouldBlock.into()),
    }
}

/// Fail if the disk couldn't write some of a file since the last call. The kernel tells that only
/// once, and reading the file can give something else from then on.
pub fn check_written(file: &File) -> io::Result<()> {
    // it's told for any range, but only one after the end has nothing to wait for
    let (start, size) = (libc::off64_t::MAX - 1, 1);
    let flags = libc::SYNC_FILE_RANGE_WAIT_BEFORE;
    match unsafe { libc::sync_file_range(file.as_raw_fd(), start, size, flags) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Get how large the filesystem of a file is, and how much of it is free.
pub fn statistics(file: &File) -> io::Result<libc::statvfs> {
    let mut stats = unsafe { mem::zeroed() };
    match unsafe { libc::fstatvfs(file.as_raw_fd(), &mut stats) } {
        0 => Ok(stats),
        _ => Err(io::Error::last_os_error()),
    }
}

pub fn free_space(file: &File) -> io::Result<u64> {
    let stats = statistics(file)?;
    Ok(stats.f_bavail * stats.f_frsize)
}

/// Whether a file is on a common filesystem of this computer, which always tells its exact times.
pub fn is_local(file: &File) -> io::Result<bool> {
    Ok(LOCAL_FILESYSTEMS.contains(&filesystem(file)?))
}

pub fn is_on_smb(file: &File) -> io::Result<bool> {
    Ok(SMB_FILESYSTEMS.contains(&filesystem(file)?))
}

pub fn is_in_memory(file: &File) -> io::Result<bool> {
    Ok(filesystem(file)? == libc::TMPFS_MAGIC as u32)
}

fn filesystem(file: &File) -> io::Result<u32> {
    let mut stats: libc::statfs = unsafe { mem::zeroed() };
    match unsafe { libc::fstatfs(file.as_raw_fd(), &mut stats) } {
        0 => Ok(stats.f_type as u32),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Whether an open file has been deleted, also by another computer if it's on a network drive.
pub fn has_no_links(file: &File, is_on_smb: bool) -> io::Result<bool> {
    let has_links = count_links(file).and_then(|count| {
        if count > 0 && is_on_smb {
            // the server doesn't tell about files that it has deleted, but can't resize them
            file.set_len(file.metadata()?.len())?;
        }
        Ok(count > 0)
    });
    match has_links {
        Err(e) if is_gone(&e) => Ok(true),
        has_links => Ok(!has_links?),
    }
}

/// Get how many names an open file has, with an answer from the server on a network drive.
fn count_links(file: &File) -> io::Result<u32> {
    let flags = libc::AT_EMPTY_PATH | libc::AT_STATX_FORCE_SYNC;
    let mut found: libc::statx = unsafe { mem::zeroed() };
    let (descriptor, path) = (file.as_raw_fd(), c"".as_ptr());
    // SAFETY: the path ends with a zero, and `found` is as large as the kernel expects
    match unsafe { libc::statx(descriptor, path, flags, libc::STATX_NLINK, &mut found) } {
        0 => Ok(found.stx_nlink),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Whether an error about an open file is from a network drive that doesn't find it anymore.
pub fn is_gone(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESTALE))
}

/// Whether an error about an open file without a name means that an SMB server doesn't have it
/// anymore. It only keeps such files until the network has been gone for a while.
pub fn has_lost_unnamed(file: &File, error: &io::Error) -> bool {
    let is_refused = matches!(error.raw_os_error(), Some(libc::EBADF | libc::EINVAL));
    // Linux can't always tell anymore where such a file was
    is_gone(error) || is_refused && is_on_smb(file).unwrap_or(true)
}

/// Get what to reply, or `EAGAIN` if only the disk has the content.
pub fn read_error(inode: Inode, error: io::Error) -> Errno {
    if error.kind() == io::ErrorKind::WouldBlock {
        return Errno::EAGAIN;
    }
    error!("Failed to read inode {}: {}", inode.0, error);
    Errno::EIO
}

/// How many of the threads that answer requests are waiting for the disk.
#[derive(Default)]
pub struct WaitingAnswerers {
    count: AtomicUsize,
}

impl WaitingAnswerers {
    /// Run something that waits for the disk, here if enough others can still answer requests, as
    /// starting it in another thread takes a bit longer.
    pub fn wait(&self, job: impl FnOnce() + Send + 'static) {
        let others = self.count.fetch_add(1, Ordering::Relaxed);
        if others < THREADS / 2 {
            job();
            self.count.fetch_sub(1, Ordering::Relaxed);
        } else {
            self.count.fetch_sub(1, Ordering::Relaxed);
            wait_elsewhere(job);
        }
    }
}

fn wait_elsewhere(job: impl FnOnce() + Send + 'static) {
    let mut waiting = lock_waiting();
    waiting.jobs.push_back(Box::new(job));
    if waiting.jobs.len() <= waiting.idle_threads {
        HAS_JOBS.notify_one();
    } else if waiting.threads < MOST_WAITING {
        waiting.threads += 1;
        drop(waiting);
        if thread::Builder::new().spawn(run_jobs).is_err() {
            run_without_thread();
        }
    }
}

fn run_jobs() {
    let mut waiting = lock_waiting();
    loop {
        if let Some(job) = waiting.jobs.pop_front() {
            drop(waiting);
            // the kernel gets an error if a job panics, and others still need the thread
            let _ = panic::catch_unwind(AssertUnwindSafe(job));
            waiting = lock_waiting();
        } else {
            waiting.idle_threads += 1;
            waiting = HAS_JOBS.wait(waiting).expect(NEVER_POISONED);
            waiting.idle_threads -= 1;
        }
    }
}

/// Make up for a thread that couldn't be started, if there are no others.
fn run_without_thread() {
    let mut waiting = lock_waiting();
    waiting.threads -= 1;
    let job = match waiting.threads {
        0 => waiting.jobs.pop_front(),
        _ => None,
    };
    drop(waiting);
    if let Some(job) = job {
        job();
    }
}

fn lock_waiting() -> MutexGuard<'static, Waiting> {
    WAITING.lock().expect(NEVER_POISONED)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{mpsc, Arc, Barrier};

    #[test]
    fn test_waiting_at_the_same_time() {
        let everyone = Arc::new(Barrier::new(MOST_WAITING));
        let (done, all_done) = mpsc::channel();
        for _ in 0..MOST_WAITING * 2 {
            let (everyone, done) = (Arc::clone(&everyone), done.clone());
            wait_elsewhere(move || {
                everyone.wait();
                done.send(()).unwrap();
            });
        }
        drop(done);

        assert_eq!(all_done.iter().count(), MOST_WAITING * 2);
    }

    #[test]
    fn test_answering_while_others_wait() {
        let answerers = WaitingAnswerers::default();
        let everyone = Arc::new(Barrier::new(THREADS + 1));
        let (answered, answers) = mpsc::channel();
        thread::scope(|scope| {
            for _ in 0..THREADS {
                scope.spawn(|| {
                    let everyone = Arc::clone(&everyone);
                    answerers.wait(move || {
                        everyone.wait();
                    });
                    answered.send(()).unwrap();
                });
            }

            let first_answers = answers.iter().take(THREADS / 2);

            assert_eq!(first_answers.count(), THREADS / 2);
            everyone.wait();
        });
    }
}
