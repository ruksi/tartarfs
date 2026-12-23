use crate::inode::Inode;
use crate::tartarfs::additions::Changes;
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
        changes: Changes,
        reply: ReplyAttr,
    ) {
        debug!("setattr(inode={})", inode_number);
        let inode = Inode(inode_number);
        let changed = self.additions().and_then(|additions| {
            // `cp` tries this, and couldn't go on with a file that belongs to somebody else
            let owner = self.attributes(inode).map(|attributes| attributes.uid);
            if req.uid() != Some(0) && changes.uid.is_some() && changes.uid != owner {
                return Err(Errno::EPERM);
            }
            if let Some(size) = size {
                additions.resize(inode, size)?;
            }
            additions.change(inode, &changes)?;
            self.attributes(inode).ok_or(Errno::ENOENT)
        });
        match changed {
            Ok(attributes) => reply.attr(&TIME_TO_LIVE, &attributes),
            Err(e) => reply.error(e),
        }
    }
}
