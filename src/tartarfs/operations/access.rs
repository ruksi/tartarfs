use crate::inode::Inode;
use crate::TartarFS;
use fuser::{AccessFlags, ReplyEmpty, Request};
use tracing::debug;

impl TartarFS {
    pub fn access_impl(&self, req: &Request, inode: Inode, mask: AccessFlags, reply: ReplyEmpty) {
        debug!("access(inode={})", inode.0);
        match self.check_access(req, inode, mask) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }
}
