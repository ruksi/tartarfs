use crate::inode::Inode;
use crate::TartarFS;
use fuser::{Errno, ReplyEmpty, Request};
use tracing::debug;

impl TartarFS {
    /// Reply once the archive has the file or directory, without keeping other requests waiting.
    pub fn fsync_impl(&self, _req: &Request, inode_number: u64, reply: ReplyEmpty) {
        let Some(additions) = &self.additions else {
            // the kernel takes this as a sign to never ask again, and that all is well
            return reply.error(Errno::ENOSYS);
        };
        debug!("fsync(inode={})", inode_number);
        additions.save_and_reply(Inode(inode_number), |saved| match saved {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        });
    }
}
