use crate::inode::Inode;
use crate::TartarFS;
use fuser::{ReplyEmpty, Request};
use std::ffi::OsStr;
use tracing::debug;

impl TartarFS {
    /// Delete anything, as the kernel has checked whether it should be a directory.
    pub fn unlink_impl(&self, req: &Request, parent: Inode, name: &OsStr, reply: ReplyEmpty) {
        debug!("unlink(parent={}, name={:?})", parent.0, name);
        let removed = self
            .changes_in(req, parent)
            .and_then(|changes| changes.remove(parent, name));
        match removed {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }
}
