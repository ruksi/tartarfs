use super::original::Original;
use super::writer::Urgency;
use crate::inode::Inode;
use crate::tartarfs::index::{Location, ROOT};
use crate::tartarfs::item::{ArchiveItem, Content};
use crate::tartarfs::source::Staged;
use fuser::Errno;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::mem;
use std::ops::Range;
use std::path::PathBuf;

pub struct State {
    pub original: Original,
    pub items: HashMap<Inode, Item>,
    pub children: HashMap<Inode, ChangedChildren>,
    pub open_files: HashMap<Inode, Handles>,
    pub last_inode: Inode,
    pub last_position: u64, // of the names that have been added to directories
    pub listings: HashMap<u64, u64>, // the last position that each of them goes to
    pub last_listing: u64,
    pub unsaved: BTreeSet<Inode>,
    pub moved: HashSet<Inode>, // the archive has them at a path that others can take
    pub deleted: Vec<Range<u64>>, // entries that the archive still has
    pub requested: Option<Urgency>,
    pub written: u64, // since saving was last started, in bytes
    pub save_error: Option<Errno>,
    pub is_finished: bool,
}

pub struct Item {
    pub place: Place,
    pub attributes: ArchiveItem,
    pub staged: Option<Staged>,
    pub entry: Option<Location>,   // the newest version in the archive
    pub hidden: Vec<Range<u64>>,   // older versions, which only the newest one keeps out of sight
    pub replaced: Vec<Range<u64>>, // deleted items that stay in the archive until it has this one
    pub version: u64,
}

pub enum Place {
    Root,
    Linked { parent: Inode, name: OsString },
    Deleted, // but still open
}

/// How many times a file is open.
#[derive(Default)]
pub struct Handles {
    pub count: u32,
    pub for_writing: u32,
}

/// How a directory differs from the original one.
#[derive(Default)]
pub struct ChangedChildren {
    pub originals: HashMap<OsString, Option<Inode>>, // what original names belong to now, if used
    pub added: HashMap<OsString, AddedName>,
    pub positions: BTreeMap<u64, OsString>, // of the added names, which listing goes by
}

pub struct AddedName {
    pub inode: Inode,
    pub position: u64,
}

impl State {
    pub fn child(&self, parent: Inode, name: &OsStr) -> Option<Inode> {
        if let Some(changed) = self.children.get(&parent) {
            if let Some(inode) = changed.originals.get(name) {
                return *inode;
            }
            if let Some(added) = changed.added.get(name) {
                return Some(added.inode);
            }
        }
        self.original.children(parent)?.get(name).copied()
    }

    pub fn attributes(&self, inode: Inode) -> Option<&ArchiveItem> {
        let changed = self.items.get(&inode).map(|item| &item.attributes);
        changed.or_else(|| self.original.get(inode))
    }

    pub fn is_directory(&self, inode: Inode) -> bool {
        self.attributes(inode)
            .is_some_and(|item| matches!(item.content, Content::Directory(_)))
    }

    pub fn place(&self, inode: Inode) -> Option<(Inode, &OsStr)> {
        match self.items.get(&inode).map(|item| &item.place) {
            Some(Place::Linked { parent, name }) => Some((*parent, name)),
            Some(Place::Root | Place::Deleted) => None,
            None => self.original.place(inode),
        }
    }

    pub fn path(&self, inode: Inode) -> Option<PathBuf> {
        if inode == ROOT {
            return Some(PathBuf::new());
        }
        let (parent, name) = self.place(inode)?;
        Some(self.path(parent)?.join(name))
    }

    pub fn mark_changed(&mut self, inode: Inode) {
        if let Some(item) = self.items.get_mut(&inode) {
            item.version += 1;
            if !matches!(item.place, Place::Deleted) {
                self.unsaved.insert(inode);
            }
        }
    }

    /// Note that something has come to a directory, or gone from it.
    pub fn mark_children_changed(&mut self, directory: Inode) {
        let Some(item) = self.item_mut(directory) else {
            return;
        };
        item.attributes.mark_changed_now();
        // an entry for the mount point also changes the directory that somebody extracts to
        if directory != ROOT || item.entry.is_some() {
            self.mark_changed(directory);
        }
    }

    /// Note that the path of an item is different, and of everything that is in it.
    pub fn mark_moved(&mut self, inode: Inode) {
        let mut moved = vec![inode];
        while let Some(inode) = moved.pop() {
            if let Some(item) = self.item_mut(inode) {
                let hidden = mem::take(&mut item.hidden);
                if item.entry.is_some() {
                    self.moved.insert(inode);
                }
                self.deleted.extend(hidden);
            }
            self.mark_changed(inode);
            moved.extend(self.children(inode).map(|(_, child)| child));
        }
    }

    pub fn has_children(&self, inode: Inode) -> bool {
        self.children(inode).next().is_some()
    }

    /// Give an item a name in place of any other item that has it.
    pub fn link(&mut self, parent: Inode, name: &OsStr, inode: Inode) {
        let originals = self.original.children(parent);
        let is_original = originals.is_some_and(|children| children.contains_key(name));
        let children = self.children.entry(parent).or_default();
        if is_original {
            children.originals.insert(name.to_owned(), Some(inode));
        } else if let Some(added) = children.added.get_mut(name) {
            added.inode = inode;
        } else {
            self.last_position += 1;
            let position = self.last_position;
            let added = AddedName { inode, position };
            children.added.insert(name.to_owned(), added);
            children.positions.insert(position, name.to_owned());
        }
        if let Some(item) = self.items.get_mut(&inode) {
            let name = name.to_owned();
            item.place = Place::Linked { parent, name };
        }
    }

    pub fn unlink(&mut self, inode: Inode) {
        let Some(item) = self.item_mut(inode) else {
            return;
        };
        let place = mem::replace(&mut item.place, Place::Deleted);
        if let Place::Linked { parent, name } = place
            && self.child(parent, &name) == Some(inode)
        {
            let siblings = self.children.entry(parent).or_default();
            match siblings.added.remove(&name) {
                Some(added) => {
                    siblings.positions.remove(&added.position);
                }
                None => {
                    siblings.originals.insert(name, None);
                }
            }
        }
    }

    pub fn delete(&mut self, inode: Inode) {
        self.unlink(inode);
        self.unsaved.remove(&inode);
        self.children.remove(&inode);
        if let Some(item) = self.items.get_mut(&inode) {
            item.attributes.links = 0;
            item.version += 1;
            if item.entry.is_some() {
                self.moved.insert(inode);
            }
            self.forget_if_deleted(inode);
        }
    }

    /// Delete an item whose name the new one has, but let the archive have it for as long as it
    /// doesn't have the new one.
    pub fn replace(&mut self, inode: Inode, new_inode: Inode) {
        let is_open = self.open_files.contains_key(&inode);
        if let Some(old) = self.item_mut(inode).filter(|_| !is_open) {
            let mut entries = mem::take(&mut old.replaced);
            entries.append(&mut old.hidden);
            entries.extend(old.entry.take().map(|entry| entry.range()));
            if let Some(new) = self.item_mut(new_inode) {
                new.replaced.append(&mut entries);
            }
        }
        self.delete(inode);
    }

    pub fn forget_if_deleted(&mut self, inode: Inode) {
        let is_deleted = |item: &Item| matches!(item.place, Place::Deleted);
        if self.items.get(&inode).is_some_and(is_deleted) && !self.open_files.contains_key(&inode) {
            self.forget(inode);
        }
    }

    pub fn forget(&mut self, inode: Inode) {
        if let Some(item) = self.items.remove(&inode) {
            self.original.delete(inode);
            self.moved.remove(&inode);
            self.deleted.extend(item.hidden);
            self.deleted.extend(item.entry.map(|entry| entry.range()));
            self.deleted.extend(item.replaced);
        }
    }
}

impl Item {
    pub fn new(place: Place, attributes: ArchiveItem) -> Self {
        Item {
            place,
            attributes,
            staged: None,
            entry: None,
            hidden: Vec::new(),
            replaced: Vec::new(),
            version: 0,
        }
    }
}
