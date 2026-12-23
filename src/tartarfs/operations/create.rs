use crate::inode::Inode;
use crate::tartarfs::item::{ArchiveItem, Content};
use crate::tartarfs::TIME_TO_LIVE;
use crate::TartarFS;
use fuser::{FileHandle, FopenFlags, Generation, Owner, ReplyCreate, Request};
use std::ffi::OsStr;
use tracing::debug;

impl TartarFS {
    pub fn create_impl(
        &self,
        _req: &Request,
        parent_inode_number: u64,
        name: &OsStr,
        mode: u32,
        owner: Owner,
        reply: ReplyCreate,
    ) {
        debug!("create(parent={}, name={:?})", parent_inode_number, name);
        let file = ArchiveItem::new(Content::File { size: 0, offset: 0 }, mode, owner);
        let created = self
            .additions()
            .and_then(|additions| additions.create(Inode(parent_inode_number), name, file));
        match created {
            Ok(attributes) => reply.created(
                &TIME_TO_LIVE,
                &attributes,
                Generation(0),
                FileHandle(0),
                FopenFlags::FOPEN_KEEP_CACHE,
            ),
            Err(e) => reply.error(e),
        }
    }
}
