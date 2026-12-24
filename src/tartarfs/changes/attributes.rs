use super::Changes;
use crate::inode::Inode;
use fuser::Errno;
use std::time::SystemTime;

/// What to change about an item, of what the archive can hold.
#[derive(Default)]
pub struct NewAttributes {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub mtime: Option<SystemTime>,
}

impl Changes {
    pub fn change(&self, inode: Inode, new: &NewAttributes) -> Result<(), Errno> {
        let mut state = self.changeable_state()?;
        let attributes = state.attributes(inode).ok_or(Errno::ENOENT)?;
        if !attributes.is_changed_by(new) {
            return Ok(());
        }
        if self.index.get(inode).is_some() && self.index.children(inode).is_none() {
            return Err(Errno::EPERM);
        }
        let item = state.item_mut(inode).ok_or(Errno::ENOENT)?;
        item.attributes.apply(new);
        state.mark_changed(inode);
        self.save_soon(&mut state);
        Ok(())
    }
}
