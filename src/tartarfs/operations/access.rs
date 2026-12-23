use crate::inode::Inode;
use crate::TartarFS;
use fuser::{ReplyEmpty, Request};
use libc::ENOENT;
use tracing::debug;

impl TartarFS {
    pub fn access_impl(
        &mut self,
        _req: &Request,
        inode_number: u64,
        _mask: i32,
        reply: ReplyEmpty,
    ) {
        debug!("access(inode={})", inode_number);
        if self.index.get(Inode(inode_number)).is_some() {
            reply.ok();
        } else {
            reply.error(ENOENT);
        }
    }
}
