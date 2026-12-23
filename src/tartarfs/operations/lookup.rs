use crate::inode::Inode;
use crate::TartarFS;
use fuser::{ReplyEntry, Request};
use libc::ENOENT;
use std::time::Duration;
use tracing::debug;

impl TartarFS {
    pub fn lookup_impl(
        &mut self,
        _req: &Request,
        parent_inode_number: u64,
        name: &std::ffi::OsStr,
        reply: ReplyEntry,
    ) {
        debug!("lookup(parent={}, name={:?})", parent_inode_number, name);
        let Some(inode) = self.index.child(Inode(parent_inode_number), name) else {
            return reply.error(ENOENT);
        };

        let Some(item) = self.index.get(inode) else {
            return reply.error(ENOENT);
        };

        let ttl = Duration::from_secs(1);
        reply.entry(&ttl, &item.get_file_attributes(inode), 0);
    }
}
