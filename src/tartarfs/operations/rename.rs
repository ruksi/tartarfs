use crate::inode::Inode;
use crate::TartarFS;
use fuser::{Errno, RenameFlags, ReplyEmpty, Request};
use std::ffi::OsStr;
use tracing::debug;

impl TartarFS {
    pub fn rename_impl(
        &self,
        _req: &Request,
        parent_inode_number: u64,
        name: &OsStr,
        new_parent_inode_number: u64,
        new_name: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        debug!("rename(parent={}, name={:?})", parent_inode_number, name);
        let is_replacing = flags.is_empty();
        if !is_replacing && flags != RenameFlags::RENAME_NOREPLACE {
            return reply.error(Errno::EINVAL);
        }
        let renamed = self.additions().and_then(|additions| {
            additions.rename(
                (Inode(parent_inode_number), name),
                (Inode(new_parent_inode_number), new_name),
                is_replacing,
            )
        });
        match renamed {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }
}
