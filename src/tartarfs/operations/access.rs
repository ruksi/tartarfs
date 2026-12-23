use crate::inode::Inode;
use crate::TartarFS;
use fuser::{AccessFlags, Errno, ReplyEmpty, Request};
use tracing::debug;

impl TartarFS {
    pub fn access_impl(
        &self,
        _req: &Request,
        inode_number: u64,
        _mask: AccessFlags,
        reply: ReplyEmpty,
    ) {
        debug!("access(inode={})", inode_number);
        if self.attributes(Inode(inode_number)).is_some() {
            reply.ok();
        } else {
            reply.error(Errno::ENOENT);
        }
    }
}
