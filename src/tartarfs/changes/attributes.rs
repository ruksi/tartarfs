use super::disk_space::Need;
use super::Changes;
use crate::inode::Inode;
use fuser::Errno;
use std::time::SystemTime;

/// What to change about an item.
#[derive(Default)]
pub struct NewAttributes {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub mtime: Option<SystemTime>,
    pub atime: Option<SystemTime>, // which the archive can't hold
}

impl Changes {
    pub fn change(&self, inode: Inode, new: &NewAttributes) -> Result<(), Errno> {
        let reserved = self.reserve(|_| Ok(Need::NOTHING))?;
        let mut state = self.changeable_state()?;
        let attributes = state.attributes(inode).ok_or(Errno::ENOENT)?;
        let needs_saving = attributes.is_changed_by(new);
        if let Some(atime) = new.atime {
            state.access_times.insert(inode, atime);
        }
        if !needs_saving {
            return Ok(());
        }
        let item = state.item_mut(inode).ok_or(Errno::ENOENT)?;
        item.attributes.apply(new);
        state.mark_changed(inode);
        self.save_soon(&mut state);
        drop(state);
        self.use_reserved(reserved)
    }
}
