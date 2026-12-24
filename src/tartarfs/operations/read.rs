use crate::inode::Inode;
use crate::tartarfs::source::Source;
use crate::TartarFS;
use fuser::{Errno, FileHandle, LockOwner, OpenFlags, ReplyData, Request};
use std::ops::Range;
use tracing::error;

impl TartarFS {
    pub fn read_impl(
        &self,
        _req: &Request,
        inode_number: u64,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let inode = Inode(inode_number);
        let range = offset..offset + u64::from(size);
        let data = match &self.changes {
            Some(changes) => changes.read(inode, range),
            None => self.read_original(inode, range),
        };
        match data {
            Ok(data) => reply.data(&data),
            Err(e) => reply.error(e),
        }
    }

    fn read_original(&self, inode: Inode, range: Range<u64>) -> Result<Vec<u8>, Errno> {
        let item = self.index.get(inode).ok_or(Errno::ENOENT)?;
        Source::new(item)?
            .read(&self.archive_file, range)
            .map_err(|e| {
                error!("Failed to read inode {}: {}", inode.0, e);
                Errno::EIO
            })
    }
}
