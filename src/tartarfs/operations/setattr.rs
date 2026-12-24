use crate::inode::Inode;
use crate::tartarfs::changes::NewAttributes;
use crate::tartarfs::TIME_TO_LIVE;
use crate::TartarFS;
use fuser::{Errno, ReplyAttr, Request};
use tracing::debug;

impl TartarFS {
    pub fn setattr_impl(
        &self,
        req: &Request,
        inode_number: u64,
        size: Option<u64>,
        new: NewAttributes,
        reply: ReplyAttr,
    ) {
        debug!("setattr(inode={})", inode_number);
        let inode = Inode(inode_number);
        let changed = self.changes().and_then(|changes| {
            // `cp` tries this, and couldn't go on with a file that belongs to somebody else
            let owner = self.attributes(inode).map(|attributes| attributes.uid);
            if req.uid() != Some(0) && new.uid.is_some() && new.uid != owner {
                return Err(Errno::EPERM);
            }
            if let Some(size) = size {
                changes.resize(inode, size)?;
            }
            changes.change(inode, &new)?;
            self.attributes(inode).ok_or(Errno::ENOENT)
        });
        match changed {
            Ok(attributes) => reply.attr(&TIME_TO_LIVE, &attributes),
            Err(e) => reply.error(e),
        }
    }
}
