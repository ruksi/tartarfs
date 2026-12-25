use crate::inode::Inode;
use crate::tartarfs::item::{ArchiveItem, Children, Content};
use crate::tartarfs::TIME_TO_LIVE;
use crate::TartarFS;
use fuser::{Generation, Owner, ReplyEntry, Request};
use std::ffi::OsStr;
use tracing::debug;

impl TartarFS {
    pub fn mkdir_impl(
        &self,
        req: &Request,
        parent: Inode,
        name: &OsStr,
        mode: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        debug!("mkdir(parent={}, name={:?})", parent.0, name);
        let directory = ArchiveItem::new(Content::Directory(Children::new()), mode, owner);
        let added = self
            .changes_in(req, parent)
            .and_then(|changes| changes.add(parent, name, directory));
        match added {
            Ok(attributes) => reply.entry(&TIME_TO_LIVE, &attributes, Generation(0)),
            Err(e) => reply.error(e),
        }
    }
}
