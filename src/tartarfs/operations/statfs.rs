use crate::tartarfs::changes::LONGEST_NAME;
use crate::tartarfs::disk;
use crate::TartarFS;
use fuser::{ReplyStatfs, Request};

impl TartarFS {
    /// Show the space that is left for the archive to grow, which is none if it can't.
    pub fn statfs_impl(&self, _req: &Request, reply: ReplyStatfs) {
        if self.changes.is_none() {
            return reply.statfs(0, 0, 0, 0, 0, 512, LONGEST_NAME as u32, 0);
        }
        match disk::statistics(&self.archive_file) {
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
