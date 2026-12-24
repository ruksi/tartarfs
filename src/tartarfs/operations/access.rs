use crate::inode::Inode;
use crate::TartarFS;
use fuser::{AccessFlags, Errno, ReplyEmpty, Request};
use tracing::debug;

impl TartarFS {
    pub fn access_impl(&self, _req: &Request, inode: Inode, _mask: AccessFlags, reply: ReplyEmpty) {
        debug!("access(inode={})", inode.0);
        if self.attributes(inode).is_some() {
            reply.ok();
        } else {
            reply.error(Errno::ENOENT);
        }
    }
}
