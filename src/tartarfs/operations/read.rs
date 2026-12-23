use crate::inode::Inode;
use crate::tartarfs::item::Content;
use crate::TartarFS;
use fuser::{ReplyData, Request};
use libc::{EIO, EISDIR, ENOENT};
use std::fs::File;
use std::os::unix::fs::FileExt;
use tracing::error;

impl TartarFS {
    pub fn read_impl(
        &mut self,
        _req: &Request,
        inode_number: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock: Option<u64>,
        reply: ReplyData,
    ) {
        let Some(item) = self.index.get(Inode(inode_number)) else {
            return reply.error(ENOENT);
        };
        let Content::File {
            size: file_size,
            offset: file_offset,
        } = item.content
        else {
            return reply.error(EISDIR);
        };

        let start = (offset as u64).min(file_size);
        let length = (file_size - start).min(size.into());
        let position = file_offset + start;
        let mut buffer = vec![0; length as usize];

        let result = File::open(&self.archive_path)
            .and_then(|archive_file| archive_file.read_exact_at(&mut buffer, position));
        match result {
            Ok(()) => reply.data(&buffer),
            Err(e) => {
                error!("Failed to read the archive at byte {}: {}", position, e);
                reply.error(EIO);
            }
        }
    }
}
