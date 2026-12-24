use super::state::{Item, Place, State};
use crate::inode::Inode;
use crate::tartarfs::index::{Index, Location, ROOT};
use crate::tartarfs::item::{ArchiveItem, Children};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::sync::Arc;

/// What the archive had when it was mounted.
pub struct Original {
    index: Arc<Index>,
    deleted: HashSet<Inode>,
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
        Original {
            index,
            deleted: HashSet::new(),
            places,
        }
    }

    pub fn get(&self, inode: Inode) -> Option<&ArchiveItem> {
        self.index
            .get(inode)
            .filter(|_| !self.deleted.contains(&inode))
    }

    /// Where the entries of the items are that haven't been deleted.
    pub fn entries(&self) -> impl Iterator<Item = (Inode, &Location)> {
        let inodes = (1..=self.index.len() as u64).map(Inode);
        inodes
            .filter(|inode| !self.deleted.contains(inode))
            .filter_map(|inode| Some((inode, self.index.entry(inode)?)))
    }

    pub fn children(&self, inode: Inode) -> Option<&Children> {
        self.index.children(inode)
    }

    pub fn delete(&mut self, inode: Inode) {
        if self.index.get(inode).is_some() {
            self.deleted.insert(inode);
        }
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
            let attributes = self.original.get(inode)?.without_children();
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
                hidden: self.original.index.hidden_entries(inode).to_vec(),
                ..Item::new(place, attributes)
            };
            self.items.insert(inode, item);
        }
        self.items.get_mut(&inode)
    }
}
