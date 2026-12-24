use crate::inode::Inode;
use crate::tartarfs::TIME_TO_LIVE;
use crate::TartarFS;
use fuser::{Generation, ReplyEntry, Request};
use std::ffi::OsStr;
use tracing::debug;

impl TartarFS {
    pub fn link_impl(
        &self,
        _req: &Request,
        inode_number: u64,
        new_parent_inode_number: u64,
        new_name: &OsStr,
        reply: ReplyEntry,
    ) {
        debug!("link(inode={}, name={:?})", inode_number, new_name);
        let linked = self.changes().and_then(|changes| {
            changes.link(
                Inode(inode_number),
                Inode(new_parent_inode_number),
                new_name,
            )
        });
        match linked {
            Ok(attributes) => reply.entry(&TIME_TO_LIVE, &attributes, Generation(0)),
            Err(e) => reply.error(e),
        }
    }
}
