use crate::inode::Inode;
use crate::tartarfs::changes::{Changes, NewAttributes};
use crate::TartarFS;
use fuser::{AccessFlags, Errno, FileType, Request};
use std::fs;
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

    /// Check that a program doesn't give an item to somebody else, which only root can do. Others can
    /// change the group to one that they are in.
    pub fn check_new_owner(
        &self,
        request: &Request,
        inode: Inode,
        new: &NewAttributes,
    ) -> Result<(), Errno> {
        let item = self.attributes(inode).ok_or(Errno::ENOENT)?;
        let new_user = new.uid.filter(|uid| *uid != item.uid);
        let new_group = new.gid.filter(|gid| *gid != item.gid);
        if request.uid() == Some(0) {
            return Ok(());
        }
        // `cp` tries this, and couldn't go on with a file that belongs to somebody else
        if new_user.is_some() || new_group.is_some_and(|group| !is_in_group(request, group)) {
            return Err(Errno::EPERM);
        }
        Ok(())
    }

    /// Get what adds, moves and deletes the items of a directory, if the program may do that.
    pub fn changes_in(&self, request: &Request, directory: Inode) -> Result<&Arc<Changes>, Errno> {
        let changes = self.changes()?;
        self.check_access(request, directory, AccessFlags::W_OK | AccessFlags::X_OK)?;
        Ok(changes)
    }
}

fn is_in_group(request: &Request, group: u32) -> bool {
    if request.gid() == Some(group) {
        return true;
    }
    // the kernel only sends the main group
    let status = fs::read_to_string(format!("/proc/{}/status", request.pid())).unwrap_or_default();
    let groups = status.lines().find_map(|line| line.strip_prefix("Groups:"));
    let mut groups = groups.unwrap_or_default().split_whitespace();
    groups.any(|other| other.parse() == Ok(group))
}
