use crate::inode::Inode;
use crate::tartarfs::changes::Changes;
use crate::TartarFS;
use fuser::{AccessFlags, Errno, FileType, Request};
use std::sync::Arc;

const EVERYTHING: AccessFlags = AccessFlags::all();

impl TartarFS {
    /// Check what a program can do with an item as if its user owned everything, like after
    /// extracting it. The owners in an archive often don't exist here.
    pub fn check_access(
        &self,
        request: &Request,
        inode: Inode,
        wanted: AccessFlags,
    ) -> Result<(), Errno> {
        let item = self.attributes(inode).ok_or(Errno::ENOENT)?;
        // nobody can change the permissions without `--write`, and there's nothing to protect
        let is_unlimited = self.changes.is_none() || request.uid() == Some(0);
        let allowed = match is_unlimited {
            true if item.kind == FileType::Directory || item.perm & 0o111 != 0 => EVERYTHING,
            true => AccessFlags::R_OK | AccessFlags::W_OK,
            false => AccessFlags::from_bits_truncate(i32::from(item.perm >> 6)),
        };
        match allowed.contains(wanted) {
            true => Ok(()),
            false => Err(Errno::EACCES),
        }
    }

    /// Get what adds, moves and deletes the items of a directory, if the program may do that.
    pub fn changes_in(&self, request: &Request, directory: Inode) -> Result<&Arc<Changes>, Errno> {
        let changes = self.changes()?;
        self.check_access(request, directory, AccessFlags::W_OK | AccessFlags::X_OK)?;
        Ok(changes)
    }
}
