use crate::inode::Inode;
use crate::tartarfs::TIME_TO_LIVE;
use crate::TartarFS;
use fuser::{Errno, FileHandle, ReplyAttr, Request};
use tracing::debug;

impl TartarFS {
    pub fn getattr_impl(
        &self,
        _req: &Request,
        inode: Inode,
        _fh: Option<FileHandle>,
        reply: ReplyAttr,
    ) {
        debug!("getattr(inode={})", inode.0);
        let Some(attributes) = self.attributes(inode) else {
            return reply.error(Errno::ENOENT);
        };

        reply.attr(&TIME_TO_LIVE, &attributes);
    }
}
