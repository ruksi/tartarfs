use crate::inode::Inode;
use crate::tartarfs::disk::{self, ReadAt};
use crate::tartarfs::source::Source;
use crate::TartarFS;
use fuser::{Errno, FileHandle, LockOwner, OpenFlags, ReplyData, Request};
use std::ops::Range;

impl TartarFS {
    pub fn read_impl(
        &self,
        _req: &Request,
        inode: Inode,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let range = offset..offset + u64::from(size);
        let send = |data: Result<Vec<u8>, Errno>| match data {
            Ok(data) => reply.data(&data),
            Err(e) => reply.error(e),
        };
        match self.read_with(inode, range.clone(), disk::read_cached) {
            Err(Errno::EAGAIN) => {
                let filesystem = self.clone();
                self.waiting.wait(move || {
                    send(filesystem.read_with(inode, range, disk::read));
                });
            }
            data => send(data),
        }
    }

    fn read_with(
        &self,
        inode: Inode,
        range: Range<u64>,
        read_at: ReadAt,
    ) -> Result<Vec<u8>, Errno> {
        if let Some(changes) = &self.changes {
            return changes.read(inode, range, read_at);
        }
        let item = self.index.get(inode).ok_or(Errno::ENOENT)?;
        let data = Source::new(item)?.read(&self.archive_file, range, read_at);
        data.map_err(|e| disk::read_error(inode, e))
    }
}
