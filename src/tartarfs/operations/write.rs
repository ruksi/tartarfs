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
        let size = data.len() as u32;
        let reply = move |written| match written {
            Ok(()) => reply.written(size),
            Err(e) => reply.error(e),
        };
        match self.additions() {
            Ok(additions) => {
                additions.write_and_reply(Inode(inode_number), offset, data, reply);
            }
            Err(e) => reply(Err(e)),
        }
    }
}
