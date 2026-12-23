use crate::inode::Inode;
use crate::TartarFS;
use fuser::{
    Errno, FileHandle, FopenFlags, OpenAccMode, OpenFlags, ReplyEmpty, ReplyOpen, Request,
};
use tracing::debug;

impl TartarFS {
    pub fn open_impl(&self, _req: &Request, inode_number: u64, flags: OpenFlags, reply: ReplyOpen) {
        let Some(additions) = &self.additions else {
            // the kernel takes this as a sign to never ask again, also about closing files
            return reply.error(Errno::ENOSYS);
        };
        debug!("open(inode={}, flags={:#x})", inode_number, flags);
        let opened = match is_for_writing(flags) {
            true => additions.open_for_writing(Inode(inode_number)),
            false => Ok(()),
        };
        match opened {
            Ok(()) => reply.opened(FileHandle(0), FopenFlags::FOPEN_KEEP_CACHE),
            Err(e) => reply.error(e),
        }
    }

    pub fn release_impl(
        &self,
        _req: &Request,
        inode_number: u64,
        flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        debug!("release(inode={}, flags={:#x})", inode_number, flags);
        let released = match is_for_writing(flags) {
            true => self
                .additions()
                .and_then(|additions| additions.close_after_writing(Inode(inode_number))),
            false => Ok(()),
        };
        match released {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }
}

fn is_for_writing(flags: OpenFlags) -> bool {
    flags.acc_mode() != OpenAccMode::O_RDONLY
}
