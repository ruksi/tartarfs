use crate::inode::Inode;
use crate::tartarfs::TIME_TO_LIVE;
use crate::TartarFS;
use fuser::{Errno, FileHandle, ReplyAttr, Request};
use tracing::debug;

impl TartarFS {
    pub fn getattr_impl(
        &self,
        _req: &Request,
        inode_number: u64,
        _fh: Option<FileHandle>,
        reply: ReplyAttr,
    ) {
        debug!("getattr(inode={})", inode_number);
        let Some(item) = self.index.get(Inode(inode_number)) else {
            return reply.error(Errno::ENOENT);
        };

        reply.attr(
            &TIME_TO_LIVE,
            &item.get_file_attributes(Inode(inode_number)),
        );
    }
}
