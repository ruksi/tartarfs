use super::item::{ArchiveItem, Children, Content};
use crate::inode::Inode;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::mem;
use tar::{Archive, Entry};
use tracing::debug;

const ROOT: Inode = Inode(1);

/// The items of an archive as a tree, where an inode is a position in the list, counted from 1.
pub struct Index {
    items: Vec<ArchiveItem>,
}

impl Index {
    pub fn from_archive(archive_file: File) -> io::Result<Self> {
        let mut index = Index {
            items: vec![ArchiveItem::implied_directory()],
        };
        for entry in Archive::new(archive_file).entries()? {
            index.add_entry(&entry?)?;
        }
        Ok(index)
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn get(&self, inode: Inode) -> Option<&ArchiveItem> {
        self.items.get((inode.0 as usize).checked_sub(1)?)
    }

    pub fn children(&self, inode: Inode) -> Option<&Children> {
        match &self.get(inode)?.content {
            Content::Directory(children) => Some(children),
            _ => None,
        }
    }

    pub fn child(&self, parent: Inode, name: &OsStr) -> Option<Inode> {
        self.children(parent)?.get(name).copied()
    }

    fn add_entry(&mut self, entry: &Entry<impl Read>) -> io::Result<()> {
        let path = entry.path()?;
        debug!("Found archive item: {}", path.display());

        let names: Vec<_> = path.components().map(|c| c.as_os_str()).collect();
        if let Some((name, ancestors)) = names.split_last() {
            let mut parent = ROOT;
            for ancestor in ancestors {
                parent = self.directory(parent, ancestor);
            }
            self.insert(parent, name, ArchiveItem::from_entry(entry));
        }
        Ok(())
    }

    /// Find a directory, or add it if the archive hasn't had an entry for it.
    fn directory(&mut self, parent: Inode, name: &OsStr) -> Inode {
        match self.child(parent, name) {
            Some(inode) if self.children(inode).is_some() => inode,
            _ => self.insert(parent, name, ArchiveItem::implied_directory()),
        }
    }

    /// Add an item in place of any older one with the same name, like extracting them in order.
    fn insert(&mut self, parent: Inode, name: &OsStr, mut item: ArchiveItem) -> Inode {
        if let Content::Directory(children) = &mut item.content
            && let Some(inode) = self.child(parent, name)
            && let Content::Directory(existing_children) = &mut self.get_mut(inode).content
        {
            *children = mem::take(existing_children);
            *self.get_mut(inode) = item;
            return inode;
        }

        self.items.push(item);
        let inode = Inode(self.items.len() as u64);
        let Content::Directory(children) = &mut self.get_mut(parent).content else {
            unreachable!("a parent is always a directory");
        };
        children.insert(name.to_owned(), inode);
        inode
    }

    fn get_mut(&mut self, inode: Inode) -> &mut ArchiveItem {
        &mut self.items[inode.0 as usize - 1]
    }
}
