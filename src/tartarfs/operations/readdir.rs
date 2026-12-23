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
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        debug!("readdir(inode={}, offset={})", inode_number, offset);
        let directory = Inode(inode_number);
        let additions = self.additions.as_ref();
        let children = self.index.children(directory);
        if children.is_none() && !additions.is_some_and(|a| a.is_directory(directory)) {
            return reply.error(Errno::ENOENT);
        }

        let first_added = (DOTS.len() + children.map_or(0, |children| children.len())) as u64;
        let position = offset as usize;
        let dots = DOTS
            .iter()
            .skip(position)
            .map(|name| (OsStr::new(name), directory));
        let children = children
            .and_then(|children| children.get_range(position.saturating_sub(DOTS.len())..))
            .into_iter()
            .flatten()
            .map(|(name, child)| (name.as_os_str(), *child));

        for (next_offset, (name, inode)) in (offset + 1..).zip(dots.chain(children)) {
            let file_type = self
                .index
                .get(inode)
                .map_or(FileType::Directory, |item| item.file_type());
            if reply.add(INodeNo(inode.0), next_offset, file_type, name) {
                return reply.ok();
            }
        }

        // positions would change when items are deleted halfway through the listing
        if let Some(additions) = additions {
            let last_listed = Inode(offset.saturating_sub(first_added));
            additions.list_after(directory, last_listed, |inode, file_type, name| {
                reply.add(INodeNo(inode.0), first_added + inode.0, file_type, name)
            });
        }
        reply.ok();
    }
}
