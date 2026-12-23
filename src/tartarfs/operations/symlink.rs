use crate::inode::Inode;
use crate::tartarfs::item::{ArchiveItem, Content};
use crate::tartarfs::TIME_TO_LIVE;
use crate::TartarFS;
use fuser::{Generation, Owner, ReplyEntry, Request};
use std::ffi::OsStr;
use std::path::Path;
use tracing::debug;

impl TartarFS {
    pub fn symlink_impl(
        &self,
        _req: &Request,
        parent_inode_number: u64,
        name: &OsStr,
        target: &Path,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        debug!("symlink(parent={}, name={:?})", parent_inode_number, name);
        let target = target.as_os_str().to_owned();
        let link = ArchiveItem::new(Content::Symlink { target }, 0o777, owner);
        let added = self
            .additions()
            .and_then(|additions| additions.add(Inode(parent_inode_number), name, link));
        match added {
            Ok(attributes) => reply.entry(&TIME_TO_LIVE, &attributes, Generation(0)),
            Err(e) => reply.error(e),
        }
    }
}
