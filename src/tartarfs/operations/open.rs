use crate::inode::Inode;
use crate::TartarFS;
use fuser::{
    AccessFlags, Errno, FileHandle, FopenFlags, OpenAccMode, OpenFlags, ReplyEmpty, ReplyOpen,
    Request,
};
use tracing::debug;

/// How the kernel opens a program to run it, from its `include/linux/fs.h`.
const FMODE_EXEC: i32 = 0x20;

impl TartarFS {
    pub fn open_impl(&self, req: &Request, inode: Inode, flags: OpenFlags, reply: ReplyOpen) {
        let Some(changes) = &self.changes else {
            // the kernel takes this as a sign to never ask again, also about closing files
            return reply.error(Errno::ENOSYS);
        };
        debug!("open(inode={}, flags={:#x})", inode.0, flags);
        let is_truncating = flags.0 & libc::O_TRUNC != 0;
        let opened = self
            .check_access(req, inode, access_for(flags))
            .and_then(|()| changes.open(inode, is_for_writing(flags), is_truncating));
        match opened {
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

fn access_for(flags: OpenFlags) -> AccessFlags {
    if flags.0 & FMODE_EXEC != 0 {
        return AccessFlags::X_OK;
    }
    let mut access = match flags.acc_mode() {
        OpenAccMode::O_RDONLY => AccessFlags::R_OK,
        OpenAccMode::O_WRONLY => AccessFlags::W_OK,
        OpenAccMode::O_RDWR => AccessFlags::R_OK | AccessFlags::W_OK,
    };
    if flags.0 & libc::O_TRUNC != 0 {
        access |= AccessFlags::W_OK;
    }
    access
}

fn is_for_writing(flags: OpenFlags) -> bool {
    flags.acc_mode() != OpenAccMode::O_RDONLY
}
