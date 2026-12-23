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
        let attributes = self
            .child(Inode(parent_inode_number), name)
            .and_then(|inode| self.attributes(inode));
        match attributes {
            Some(attributes) => reply.entry(&TIME_TO_LIVE, &attributes, Generation(0)),
            None => reply.error(Errno::ENOENT),
        }
    }
}
