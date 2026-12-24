use crate::inode::Inode;
use crate::TartarFS;
use fuser::{
    Errno, FileHandle, FopenFlags, OpenAccMode, OpenFlags, ReplyEmpty, ReplyOpen, Request,
};
use tracing::debug;

impl TartarFS {
    pub fn open_impl(&self, _req: &Request, inode: Inode, flags: OpenFlags, reply: ReplyOpen) {
        let Some(changes) = &self.changes else {
            // the kernel takes this as a sign to never ask again, also about closing files
            return reply.error(Errno::ENOSYS);
        };
        debug!("open(inode={}, flags={:#x})", inode.0, flags);
        let is_truncating = flags.0 & libc::O_TRUNC != 0;
        match changes.open(inode, is_for_writing(flags), is_truncating) {
            Ok(()) => reply.opened(FileHandle(0), FopenFlags::FOPEN_KEEP_CACHE),
            Err(e) => reply.error(e),
        }
    }

    pub fn release_impl(&self, _req: &Request, inode: Inode, flags: OpenFlags, reply: ReplyEmpty) {
        debug!("release(inode={}, flags={:#x})", inode.0, flags);
        if let Some(changes) = &self.changes {
            changes.close(inode, is_for_writing(flags));
        }
        reply.ok();
    }
}

fn is_for_writing(flags: OpenFlags) -> bool {
    flags.acc_mode() != OpenAccMode::O_RDONLY
}
