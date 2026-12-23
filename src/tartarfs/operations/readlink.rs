use crate::inode::Inode;
use crate::tartarfs::item::Content;
use crate::TartarFS;
use fuser::{ReplyData, Request};
use libc::{EINVAL, ENOENT};
use std::os::unix::ffi::OsStrExt;
use tracing::debug;

impl TartarFS {
    pub fn readlink_impl(&mut self, _req: &Request, inode_number: u64, reply: ReplyData) {
        debug!("readlink(inode={})", inode_number);
        let Some(item) = self.index.get(Inode(inode_number)) else {
            return reply.error(ENOENT);
        };
        let Content::Symlink { target } = &item.content else {
            return reply.error(EINVAL);
        };

        reply.data(target.as_bytes());
    }
}
