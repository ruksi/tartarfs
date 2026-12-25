use crate::inode::Inode;
use crate::TartarFS;
use fuser::{AccessFlags, Errno, FileType, RenameFlags, ReplyEmpty, Request};
use std::ffi::OsStr;
use tracing::debug;

impl TartarFS {
    pub fn rename_impl(
        &self,
        req: &Request,
        parent: Inode,
        name: &OsStr,
        new_parent: Inode,
        new_name: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        debug!("rename(parent={}, name={:?})", parent.0, name);
        let is_replacing = flags.is_empty();
        if !is_replacing && flags != RenameFlags::RENAME_NOREPLACE {
            return reply.error(Errno::EINVAL);
        }
        let renamed = self.changes_in(req, parent).and_then(|changes| {
            self.changes_in(req, new_parent)?;
            if parent != new_parent {
                self.check_directory_move(req, parent, name)?;
            }
            changes.rename((parent, name), (new_parent, new_name), is_replacing)
        });
        match renamed {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    /// Moving a directory elsewhere changes what `..` is in it, so it has to be writable itself.
    fn check_directory_move(
        &self,
        req: &Request,
        parent: Inode,
        name: &OsStr,
    ) -> Result<(), Errno> {
        let inode = self.child(parent, name).ok_or(Errno::ENOENT)?;
        match self.attributes(inode).map(|item| item.kind) {
            Some(FileType::Directory) => self.check_access(req, inode, AccessFlags::W_OK),
            _ => Ok(()),
        }
    }
}
