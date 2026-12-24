use super::{Changes, Item, Place, State};
use crate::inode::Inode;
use crate::tartarfs::item::{ArchiveItem, Children, Content};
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
        if let Some(original) = self.index.get(inode)
            && original.is_changed_by(new)
        {
            state.add_original_directory(inode, original)?;
        }
        if let Some(item) = state.items.get_mut(&inode)
            && item.attributes.is_changed_by(new)
        {
            item.attributes.apply(new);
            state.mark_changed(inode);
            self.save_soon(&mut state);
        }
        Ok(())
    }
}

impl State {
    /// A new entry for the same directory changes it without touching what is in it.
    fn add_original_directory(&mut self, inode: Inode, item: &ArchiveItem) -> Result<(), Errno> {
        let Content::Directory(_) = item.content else {
            return Err(Errno::EPERM);
        };
        self.items.entry(inode).or_insert_with(|| {
            Item::new(
                Place::Original,
                ArchiveItem {
                    content: Content::Directory(Children::new()),
                    ..*item
                },
            )
        });
        Ok(())
    }
}
