use crate::inode::Inode;
use crate::tartarfs::item::{ArchiveItem, Content};
use crate::tartarfs::TIME_TO_LIVE;
use crate::TartarFS;
use fuser::{Errno, FileType, Generation, Owner, ReplyEntry, Request};
use std::ffi::OsStr;
use tracing::debug;

impl TartarFS {
    pub fn mknod_impl(
        &self,
        req: &Request,
        parent: Inode,
        name: &OsStr,
        mode: u32,
        device: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        debug!("mknod(parent={}, name={:?})", parent.0, name);
        let special = |file_type, device| Ok(Content::Special { file_type, device });
        let content = match mode & libc::S_IFMT {
            libc::S_IFREG => Ok(Content::File { size: 0, offset: 0 }),
            libc::S_IFIFO => special(FileType::NamedPipe, 0),
            libc::S_IFCHR => special(FileType::CharDevice, device),
            libc::S_IFBLK => special(FileType::BlockDevice, device),
            _ => Err(Errno::EPERM), // as archives can't have sockets
        };
        let added = content.and_then(|content| {
            let item = ArchiveItem::new(content, mode, owner);
            self.changes_in(req, parent)?.add(parent, name, item)
        });
        match added {
            Ok(attributes) => reply.entry(&TIME_TO_LIVE, &attributes, Generation(0)),
            Err(e) => reply.error(e),
        }
    }
}
