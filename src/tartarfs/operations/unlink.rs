use crate::inode::Inode;
use crate::TartarFS;
use fuser::{ReplyEmpty, Request};
use std::ffi::OsStr;
use tracing::debug;

impl TartarFS {
    /// Delete anything, as the kernel has checked whether it should be a directory.
    pub fn unlink_impl(
        &self,
        _req: &Request,
        parent_inode_number: u64,
        name: &OsStr,
        reply: ReplyEmpty,
    ) {
        debug!("unlink(parent={}, name={:?})", parent_inode_number, name);
        let removed = self
            .additions()
            .and_then(|additions| additions.remove(Inode(parent_inode_number), name));
        match removed {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }
}
