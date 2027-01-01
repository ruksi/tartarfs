use super::state::{Item, Name, State};
use crate::inode::Inode;
use crate::tartarfs::index::{Index, Location, ROOT};
use crate::tartarfs::item::{ArchiveItem, Children};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::mem;
use std::sync::Arc;

/// What the archive had when it was mounted.
pub struct Original {
    index: Arc<Index>,
    deleted: HashSet<Inode>,
    places: Vec<Option<Place>>, // where the archive has the content of each item
    links: HashMap<Inode, Vec<Place>>,
}

#[derive(Copy, Clone)]
struct Place {
    parent: Inode,
    position: usize, // among the children
}

impl Original {
    pub fn new(index: Arc<Index>) -> Self {
        let mut places = vec![None; index.len()];
        let mut links: HashMap<_, Vec<_>> = HashMap::new();
        let mut directories = vec![ROOT];
        while let Some(parent) = directories.pop() {
            for (position, child) in index.children(parent).into_iter().flatten().enumerate() {
                let (name, inode) = child;
                let place = Place { parent, position };
                match index.link(parent, name) {
                    Some(_) => links.entry(*inode).or_default().push(place),
                    None => places[inode.0 as usize - 1] = Some(place),
                }
                if index.children(*inode).is_some() {
                    directories.push(*inode);
                }
            }
        }
        Original {
            index,
            deleted: HashSet::new(),
            places,
            links,
        }
    }

    pub fn get(&self, inode: Inode) -> Option<&ArchiveItem> {
        self.index
            .get(inode)
            .filter(|_| !self.deleted.contains(&inode))
    }

    /// The entries of the items that haven't been deleted, and the directories that they are in.
    pub fn entries(&self) -> impl Iterator<Item = (&Location, Inode, Option<Inode>)> {
        let inodes = (1..=self.index.len() as u64).map(Inode);
        let contents =
            inodes.filter_map(|inode| Some((self.index.entry(inode)?, inode, self.parent(inode))));
        let links = self.index.links().filter_map(|(parent, name, link)| {
            let inode = self.index.child(parent, name)?;
            Some((link, inode, Some(parent)))
        });
        let entries = contents.chain(links);
        entries.filter(|(_, inode, _)| !self.deleted.contains(inode))
    }

    pub fn children(&self, inode: Inode) -> Option<&Children> {
        self.index.children(inode)
    }

    pub fn entry(&self, inode: Inode) -> Option<&Location> {
        self.index.entry(inode)
    }

    pub fn hidden_entries(&self, inode: Inode) -> &[Location] {
        self.index.hidden_entries(inode)
    }

    /// The items that aren't deleted and have older versions.
    pub fn with_hidden_entries(&self) -> impl Iterator<Item = Inode> {
        let inodes = self.index.with_hidden_entries();
        inodes.filter(|inode| !self.deleted.contains(inode))
    }

    /// What every path in the archive starts with. GNU tar can't tell that an item is in a directory
    /// if only one of them has it.
    pub fn path_start(&self) -> &'static str {
        self.index.path_start()
    }

    pub fn delete(&mut self, inode: Inode) {
        if self.index.get(inode).is_some() {
            self.deleted.insert(inode);
        }
    }

    pub fn parent(&self, inode: Inode) -> Option<Inode> {
        let place = *self.places.get(inode.0 as usize - 1)?;
        place.map(|place| place.parent)
    }

    /// The names of an item, starting with the one that the archive has the content for.
    pub fn names(&self, inode: Inode) -> impl Iterator<Item = (Inode, &OsStr)> {
        let content = self.places.get(inode.0 as usize - 1).into_iter().flatten();
        let links = self.links.get(&inode).into_iter().flatten();
        content.chain(links).filter_map(|place| {
            let siblings = self.index.children(place.parent)?;
            let (name, _) = siblings.get_index(place.position)?;
            Some((place.parent, name.as_os_str()))
        })
    }
}

impl State {
    /// Have the archive ready for changes to any of the items.
    pub fn prepare_original(&mut self) {
        if mem::replace(&mut self.is_original_ready, true) {
            return;
        }
        let index = Arc::clone(&self.original.index);
        self.uncovered.extend(index.leftovers().cloned());
        for inode in index.detached() {
            if let Some(item) = self.item_mut(inode) {
                item.detach_links();
                self.moved.insert(inode);
                self.detached.insert(inode);
                self.mark_changed(inode);
            }
        }
        for (parent, name, link) in index.links() {
            // a new header can't take the place of one with content after it
            if link.content < link.end
                && let Some(inode) = index.child(parent, name)
            {
                self.replace_entry(inode, parent, name);
            }
        }
    }

    /// Get an item to change, which for an original one is a copy that takes its place.
    pub fn item_mut(&mut self, inode: Inode) -> Option<&mut Item> {
        if !self.items.contains_key(&inode) {
            let attributes = self.original.get(inode)?.without_children();
            let index = &self.original.index;
            let names = self.original.names(inode).map(|(parent, name)| Name {
                parent,
                name: name.to_owned(),
                link: index.link(parent, name).cloned(),
            });
            let item = Item {
                names: names.collect(),
                entry: index.entry(inode).cloned(),
                hidden: index.hidden_entries(inode).to_vec(),
                ..Item::new(attributes)
            };
            self.items.insert(inode, item);
        }
        self.items.get_mut(&inode)
    }
}
