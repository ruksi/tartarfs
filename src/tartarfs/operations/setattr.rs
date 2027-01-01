use crate::inode::Inode;
use crate::tartarfs::changes::NewAttributes;
use crate::tartarfs::TIME_TO_LIVE;
use crate::TartarFS;
use fuser::{AccessFlags, Errno, FileHandle, ReplyAttr, Request};
use tracing::debug;

impl TartarFS {
    pub fn setattr_impl(
        &self,
        req: &Request,
        inode: Inode,
        file: Option<FileHandle>,
        size: Option<u64>,
        new: NewAttributes,
        reply: ReplyAttr,
    ) {
        debug!("setattr(inode={})", inode.0);
        let changed = self.changes().and_then(|changes| {
            self.check_new_owner(req, inode, &new)?;
            if size.is_some() && file.is_none() {
                self.check_access(req, inode, AccessFlags::W_OK)?;
            }
            if let Some(size) = size {
                changes.resize(inode, size)?;
            }
            changes.change(inode, &new)?;
            self.attributes(inode).ok_or(Errno::ENOENT)
        });
        let reply = move |changed| match changed {
            Ok(attributes) => reply.attr(&TIME_TO_LIVE, &attributes),
            Err(e) => reply.error(e),
        };
        match self.changes() {
            Ok(changes) if size.is_some() => changes.reply_when_there_is_room(changed, reply),
            _ => reply(changed),
        }
    }
}
