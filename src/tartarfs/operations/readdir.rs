use crate::inode::Inode;
use crate::TartarFS;
use fuser::{Errno, FileHandle, FileType, INodeNo, ReplyDirectory, Request};
use std::ffi::OsStr;
use tracing::debug;

const DOTS: [&str; 2] = [".", ".."];

impl TartarFS {
    pub fn readdir_impl(
        &self,
        _req: &Request,
        inode_number: u64,
        listing: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        debug!("readdir(inode={}, offset={})", inode_number, offset);
        let directory = Inode(inode_number);
        let is_directory = match &self.changes {
            Some(changes) => changes.is_directory(directory),
            None => self.index.children(directory).is_some(),
        };
        if !is_directory {
            return reply.error(Errno::ENOENT);
        }

        for (next_offset, name) in (1..).zip(DOTS).skip(offset as usize) {
            if reply.add(INodeNo(directory.0), next_offset, FileType::Directory, name) {
                return reply.ok();
            }
        }
        let first_child = DOTS.len() as u64;
        let position = offset.saturating_sub(first_child);
        let is_full_after = |position, inode: Inode, file_type, name: &OsStr| {
            reply.add(INodeNo(inode.0), first_child + position, file_type, name)
        };
        match &self.changes {
            Some(changes) => changes.list_after(directory, listing.0, position, is_full_after),
            None => self.index.list_after(directory, position, is_full_after),
        }
        reply.ok();
    }
}
