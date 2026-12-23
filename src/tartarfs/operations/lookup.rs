use crate::inode::Inode;
use crate::tartarfs::TIME_TO_LIVE;
use crate::TartarFS;
use fuser::{Errno, Generation, ReplyEntry, Request};
use tracing::debug;

impl TartarFS {
    pub fn lookup_impl(
        &self,
        _req: &Request,
        parent_inode_number: u64,
        name: &std::ffi::OsStr,
        reply: ReplyEntry,
    ) {
        debug!("lookup(parent={}, name={:?})", parent_inode_number, name);
        let Some(inode) = self.index.child(Inode(parent_inode_number), name) else {
            return reply.error(Errno::ENOENT);
        };

        let Some(item) = self.index.get(inode) else {
            return reply.error(Errno::ENOENT);
        };

        reply.entry(
            &TIME_TO_LIVE,
            &item.get_file_attributes(inode),
            Generation(0),
        );
    }
}
