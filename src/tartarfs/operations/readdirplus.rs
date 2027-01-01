use crate::inode::Inode;
use crate::tartarfs::index::LONGEST_LISTED_NAME;
use crate::tartarfs::TIME_TO_LIVE;
use crate::TartarFS;
use fuser::{
    AccessFlags, Errno, FileAttr, FileHandle, FileType, Generation, ReplyDirectoryPlus, Request,
};
use std::ffi::OsStr;
use std::time::Duration;
use tracing::debug;

const DOTS: [&str; 2] = [".", ".."];

impl TartarFS {
    pub fn readdirplus_impl(
        &self,
        req: &Request,
        directory: Inode,
        listing: FileHandle,
        offset: u64,
        mut reply: ReplyDirectoryPlus,
    ) {
        debug!("readdirplus(inode={}, offset={})", directory.0, offset);
        let attributes = self.attributes(directory);
        let Some(attributes) = attributes.filter(|item| item.kind == FileType::Directory) else {
            return reply.error(Errno::ENOENT);
        };

        // otherwise the kernel wouldn't ask whether a program can get to the items by their names
        let time_to_live = match self.check_access(req, directory, AccessFlags::X_OK) {
            Ok(()) => TIME_TO_LIVE,
            Err(_) => Duration::ZERO,
        };
        let mut is_full_after = |next_offset, item: &FileAttr, name: &OsStr| {
            let generation = Generation(0);
            name.len() <= LONGEST_LISTED_NAME
                && reply.add(next_offset, name, &time_to_live, item, generation)
        };
        for (next_offset, name) in (1..).zip(DOTS).skip(offset as usize) {
            if is_full_after(next_offset, &attributes, OsStr::new(name)) {
                return reply.ok();
            }
        }
        let first_child = DOTS.len() as u64;
        let position = offset.saturating_sub(first_child);
        let is_full_after = |position, item: &FileAttr, name: &OsStr| {
            is_full_after(first_child + position, item, name)
        };
        match &self.changes {
            Some(changes) => changes.list_after(directory, listing.0, position, is_full_after),
            None => self.index.list_after(directory, position, is_full_after),
        }
        reply.ok();
    }
}
