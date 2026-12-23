use crate::tartarfs::additions::LONGEST_NAME;
use crate::TartarFS;
use fuser::{ReplyStatfs, Request};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::{io, mem};

impl TartarFS {
    /// Show the space that is left for the archive to grow, which is none if it can't.
    pub fn statfs_impl(&self, _req: &Request, reply: ReplyStatfs) {
        if self.additions.is_none() {
            return reply.statfs(0, 0, 0, 0, 0, 512, LONGEST_NAME as u32, 0);
        }
        match filesystem_statistics(&self.archive_file) {
            Ok(stats) => reply.statfs(
                stats.f_blocks,
                stats.f_bfree,
                stats.f_bavail,
                stats.f_files,
                stats.f_ffree,
                stats.f_bsize as u32,
                LONGEST_NAME as u32,
                stats.f_frsize as u32,
            ),
            Err(e) => reply.error(e.into()),
        }
    }
}

fn filesystem_statistics(file: &File) -> io::Result<libc::statvfs> {
    let mut stats = unsafe { mem::zeroed() };
    match unsafe { libc::fstatvfs(file.as_raw_fd(), &mut stats) } {
        0 => Ok(stats),
        _ => Err(io::Error::last_os_error()),
    }
}
