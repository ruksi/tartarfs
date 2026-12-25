use crate::inode::Inode;
use crate::tartarfs::TIME_TO_LIVE;
use crate::TartarFS;
use fuser::{AccessFlags, FileAttr, FileType, Generation, INodeNo, ReplyEntry, Request};
use std::time::SystemTime;
use tracing::debug;

/// The kernel remembers that nothing has a name if it gets an item without an inode, but not if it
/// gets an error.
const NOTHING: FileAttr = FileAttr {
    ino: INodeNo(0),
    size: 0,
    blocks: 0,
    atime: SystemTime::UNIX_EPOCH,
    mtime: SystemTime::UNIX_EPOCH,
    ctime: SystemTime::UNIX_EPOCH,
    crtime: SystemTime::UNIX_EPOCH,
    kind: FileType::RegularFile,
    perm: 0,
    nlink: 0,
    uid: 0,
    gid: 0,
    rdev: 0,
    blksize: 0,
    flags: 0,
};

impl TartarFS {
    pub fn lookup_impl(
        &self,
        req: &Request,
        parent: Inode,
        name: &std::ffi::OsStr,
        reply: ReplyEntry,
    ) {
        debug!("lookup(parent={}, name={:?})", parent.0, name);
        if let Err(e) = self.check_access(req, parent, AccessFlags::X_OK) {
            return reply.error(e);
        }
        let attributes = self
            .child(parent, name)
            .and_then(|inode| self.attributes(inode))
            .unwrap_or(NOTHING);
        reply.entry(&TIME_TO_LIVE, &attributes, Generation(0));
    }
}
