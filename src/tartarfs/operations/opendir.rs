use crate::inode::Inode;
use crate::TartarFS;
use fuser::{FileHandle, FopenFlags, OpenFlags, ReplyEmpty, ReplyOpen, Request};
use tracing::debug;

impl TartarFS {
    pub fn opendir_impl(&self, _req: &Request, inode: Inode, _flags: OpenFlags, reply: ReplyOpen) {
        debug!("opendir(inode={})", inode.0);
        let changes = self.changes.as_ref();
        let listing = changes.map_or(0, |changes| changes.open_directory());
        reply.opened(FileHandle(listing), FopenFlags::empty());
    }

    pub fn releasedir_impl(
        &self,
        _req: &Request,
        inode: Inode,
        listing: FileHandle,
        reply: ReplyEmpty,
    ) {
        debug!("releasedir(inode={})", inode.0);
        if let Some(changes) = &self.changes {
            changes.close_directory(listing.0);
        }
        reply.ok();
    }
}
