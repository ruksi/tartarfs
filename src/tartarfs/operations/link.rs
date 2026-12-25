use crate::inode::Inode;
use crate::tartarfs::TIME_TO_LIVE;
use crate::TartarFS;
use fuser::{Generation, ReplyEntry, Request};
use std::ffi::OsStr;
use tracing::debug;

impl TartarFS {
    pub fn link_impl(
        &self,
        req: &Request,
        inode: Inode,
        new_parent: Inode,
        new_name: &OsStr,
        reply: ReplyEntry,
    ) {
        debug!("link(inode={}, name={:?})", inode.0, new_name);
        let linked = self
            .changes_in(req, new_parent)
            .and_then(|changes| changes.link(inode, new_parent, new_name));
        match linked {
            Ok(attributes) => reply.entry(&TIME_TO_LIVE, &attributes, Generation(0)),
            Err(e) => reply.error(e),
        }
    }
}
