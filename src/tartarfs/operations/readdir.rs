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
        let inode = Inode(inode_number);
        let Some(children) = self.index.children(inode) else {
            return reply.error(Errno::ENOENT);
        };

        let offset = offset as usize;
        let dots = DOTS
            .iter()
            .skip(offset)
            .map(|name| (OsStr::new(name), inode));
        let children = children
            .get_range(offset.saturating_sub(DOTS.len())..)
            .into_iter()
            .flatten()
            .map(|(name, child)| (name.as_os_str(), *child));

        for (next_offset, (name, inode)) in (offset + 1..).zip(dots.chain(children)) {
            let file_type = self
                .index
                .get(inode)
                .map_or(FileType::RegularFile, |item| item.file_type());
            let full = reply.add(INodeNo(inode.0), next_offset as u64, file_type, name);
            if full {
                break;
            }
        }
        reply.ok();
    }
}
