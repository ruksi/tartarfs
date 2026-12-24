use super::{Item, Place, State};
use crate::inode::Inode;
use crate::tartarfs::index::{Index, ROOT};
use std::ffi::OsStr;
use std::sync::Arc;

/// What the archive had when it was mounted.
pub struct Original {
    pub index: Arc<Index>,
    places: Vec<Option<(Inode, usize)>>, // the parent of an item, and which of its children it is
}

impl Original {
    pub fn new(index: Arc<Index>) -> Self {
        let mut places = vec![None; index.len()];
        let mut directories = vec![ROOT];
        while let Some(parent) = directories.pop() {
            for (position, child) in index.children(parent).into_iter().flatten().enumerate() {
                let (_, inode) = child;
                places[inode.0 as usize - 1] = Some((parent, position));
                if index.children(*inode).is_some() {
                    directories.push(*inode);
                }
            }
        }
        Original { index, places }
    }

    /// Whether an item can be found, unlike older versions of another one.
    pub fn has(&self, inode: Inode) -> bool {
        inode == ROOT || self.place(inode).is_some()
    }

    pub fn place(&self, inode: Inode) -> Option<(Inode, &OsStr)> {
        let (parent, position) = (*self.places.get(inode.0 as usize - 1)?)?;
        let (name, _) = self.index.children(parent)?.get_index(position)?;
        Some((parent, name))
    }
}

impl State {
    /// Get an item to change, which for an original one is a copy that takes its place.
    pub fn item_mut(&mut self, inode: Inode) -> Option<&mut Item> {
        if !self.items.contains_key(&inode) {
            let attributes = self.original.index.get(inode)?.without_children();
            let place = match self.original.place(inode) {
                Some((parent, name)) => Place::Linked {
                    parent,
                    name: name.to_owned(),
                },
                None if inode == ROOT => Place::Root,
                None => return None,
            };
            let item = Item {
                entry: self.original.index.entry(inode).cloned(),
                ..Item::new(place, attributes)
            };
            self.items.insert(inode, item);
        }
        self.items.get_mut(&inode)
    }
}
