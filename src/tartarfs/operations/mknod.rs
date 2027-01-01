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
        kind: FileType,
        mode: u32,
        device: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        debug!("mknod(parent={}, name={:?})", parent.0, name);
        let special = |file_type, device| Ok(Content::Special { file_type, device });
        let content = match kind {
            FileType::RegularFile => Ok(Content::File { size: 0, offset: 0 }),
            FileType::NamedPipe => special(kind, 0),
            FileType::CharDevice | FileType::BlockDevice => special(kind, device),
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
