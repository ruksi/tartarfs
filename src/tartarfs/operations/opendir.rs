use crate::inode::Inode;
use crate::TartarFS;
use fuser::{AccessFlags, FileHandle, FopenFlags, OpenFlags, ReplyEmpty, ReplyOpen, Request};
use tracing::debug;

impl TartarFS {
    pub fn opendir_impl(&self, req: &Request, inode: Inode, _flags: OpenFlags, reply: ReplyOpen) {
        debug!("opendir(inode={})", inode.0);
        if let Err(e) = self.check_access(req, inode, AccessFlags::R_OK) {
            return reply.error(e);
        }
        let changes = self.changes.as_ref();
        let listing = changes.map_or(0, |changes| changes.open_directory(inode));
        // the kernel forgets a listing by itself when something in the directory changes
        let flags = FopenFlags::FOPEN_CACHE_DIR | FopenFlags::FOPEN_KEEP_CACHE;
        reply.opened(FileHandle(listing), flags);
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
            changes.close_directory(inode, listing.0);
        }
        reply.ok();
    }
}
