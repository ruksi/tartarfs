use crate::inode::Inode;
use crate::tartarfs::TIME_TO_LIVE;
use crate::TartarFS;
use fuser::{ReplyAttr, Request};
use libc::ENOENT;
use tracing::debug;

impl TartarFS {
    pub fn getattr_impl(
        &mut self,
        _req: &Request,
        inode_number: u64,
        _fh: Option<u64>,
        reply: ReplyAttr,
    ) {
        debug!("getattr(inode={})", inode_number);
        let Some(item) = self.index.get(Inode(inode_number)) else {
            return reply.error(ENOENT);
        };

        reply.attr(
            &TIME_TO_LIVE,
            &item.get_file_attributes(Inode(inode_number)),
        );
    }
}
