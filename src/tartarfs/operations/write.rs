use crate::inode::Inode;
use crate::TartarFS;
use fuser::{ReplyWrite, Request};

impl TartarFS {
    pub fn write_impl(
        &self,
        _req: &Request,
        inode_number: u64,
        offset: u64,
        data: &[u8],
        reply: ReplyWrite,
    ) {
        let written = self
            .additions()
            .and_then(|additions| additions.write(Inode(inode_number), offset, data));
        match written {
            Ok(()) => reply.written(data.len() as u32),
            Err(e) => reply.error(e),
        }
    }
}
