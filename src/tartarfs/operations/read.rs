use crate::inode::Inode;
use crate::tartarfs::item::{Content, Piece};
use crate::TartarFS;
use fuser::{ReplyData, Request};
use libc::{EIO, EISDIR, ENOENT};
use std::fs::File;
use std::io;
use std::ops::Range;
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
            _ => return reply.error(EISDIR),
        };

        let start = (offset as u64).min(file_size);
        let end = file_size.min(start + u64::from(size));
        let result = File::open(&self.archive_path)
            .and_then(|archive_file| read_pieces(&archive_file, pieces, start..end));
        match result {
            Ok(data) => reply.data(&data),
            Err(e) => {
                error!("Failed to read inode {} at {}: {}", inode_number, start, e);
                reply.error(EIO);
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
