use crate::inode::Inode;
use crate::tartarfs::item::Content;
use crate::TartarFS;
use fuser::{Errno, ReplyData, Request};
use std::os::unix::ffi::OsStrExt;
use tracing::debug;

impl TartarFS {
    pub fn readlink_impl(&self, _req: &Request, inode_number: u64, reply: ReplyData) {
        debug!("readlink(inode={})", inode_number);
        let inode = Inode(inode_number);
        if let Some(changes) = &self.changes {
            return match changes.link_target(inode) {
                Some(target) => reply.data(target.as_bytes()),
                None => reply.error(Errno::EINVAL),
            };
        }
        let Some(item) = self.index.get(inode) else {
            return reply.error(Errno::ENOENT);
        };
        let Content::Symlink { target } = &item.content else {
            return reply.error(Errno::EINVAL);
        };

        reply.data(target.as_bytes());
    }
}
