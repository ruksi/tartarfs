use crate::inode::Inode;
use crate::tartarfs::item::{Content, Piece};
use crate::TartarFS;
use fuser::{Errno, FileHandle, LockOwner, OpenFlags, ReplyData, Request};
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::unix::fs::FileExt;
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
        let range = offset..offset + u64::from(size);
        let Some(item) = self.index.get(Inode(inode_number)) else {
            let added = self
                .additions()
                .and_then(|additions| additions.read(Inode(inode_number), range));
            return match added {
                Ok(data) => reply.data(&data),
                Err(e) => reply.error(e),
            };
        };
        let whole_file;
        let (file_size, pieces) = match &item.content {
            Content::File { size, offset } => {
                whole_file = [Piece {
                    start: 0,
                    length: *size,
                    offset: *offset,
                }];
                (*size, &whole_file[..])
            }
            Content::SparseFile { size, pieces } => (*size, &pieces[..]),
            _ => return reply.error(Errno::EISDIR),
        };

        let (start, end) = (range.start.min(file_size), range.end.min(file_size));
        match read_pieces(&self.archive_file, pieces, start..end) {
            Ok(data) => reply.data(&data),
            Err(e) => {
                error!("Failed to read inode {} at {}: {}", inode_number, start, e);
                reply.error(Errno::EIO);
            }
        }
    }
}

/// Read a range of a file, with zeros where it has no pieces.
fn read_pieces(archive_file: &File, pieces: &[Piece], range: Range<u64>) -> io::Result<Vec<u8>> {
    let mut data = vec![0; (range.end - range.start) as usize];
    let first = pieces.partition_point(|piece| piece.start + piece.length <= range.start);
    for piece in &pieces[first..] {
        if piece.start >= range.end {
            break;
        }
        let start = piece.start.max(range.start);
        let end = range.end.min(piece.start + piece.length);
        let target = (start - range.start) as usize..(end - range.start) as usize;
        archive_file.read_exact_at(&mut data[target], piece.offset + (start - piece.start))?;
    }
    Ok(data)
}
