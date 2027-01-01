use super::disk_space::DiskSpace;
use super::original::Original;
use super::writer::Urgency;
use crate::inode::Inode;
use crate::tartarfs::index::{Location, ROOT};
use crate::tartarfs::item::{ArchiveItem, Content};
use crate::tartarfs::source::Staged;
use fuser::{Errno, FileAttr};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::iter;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

pub struct State {
    pub original: Original,
    pub is_original_ready: bool, // to be changed
    pub items: HashMap<Inode, Item>,
    pub access_times: HashMap<Inode, SystemTime>, // that programs have set, and only last this long
    pub children: HashMap<Inode, ChangedChildren>,
    pub open_items: HashMap<Inode, Handles>,
    pub last_inode: Inode,
    pub last_position: u64, // of the names that have been added to directories
    pub listings: HashMap<u64, u64>, // the last position that each of them goes to
    pub last_listing: u64,
    pub unsaved: BTreeSet<Inode>,
    pub disk_space: Arc<DiskSpace>,
    pub archive_end: Option<u64>, // unless something is being saved
    pub moved: HashSet<Inode>,    // the archive has them at a path that others can take
    pub detached: HashSet<Inode>, // the archive has something else over their older entries
    pub deleted: Vec<Location>,   // entries that the archive still has
    pub uncovered: Vec<Location>, // older ones that would show without the deleted ones
    pub unreadable: HashMap<Inode, u64>, // versions that need content which the disk can't read
    pub postponed: HashSet<Inode>, // files with older versions that only wait to be erased
    pub requested: Option<Urgency>,
    pub written: u64, // since saving was last started, in bytes
    pub loaded: u64,  // since then to edit parts of files in memory, which isn't worth saving early
    pub save_error: Option<Errno>,
    pub is_finished: bool,
}

pub struct Item {
    pub names: Vec<Name>, // the first one is where the archive has the content
    pub attributes: ArchiveItem,
    pub staged: Option<Staged>,
    pub before_edits: Option<Version>, // what the archive has while there's something staged
    pub entry: Option<Location>,       // the newest version in the archive
    pub needs_new_entry: bool,         // as changing that one wouldn't be enough
    pub has_bad_place: bool,           // where the disk couldn't read or write an entry of it
    pub hidden: Vec<Location>, // older versions, which only the newest one keeps out of sight
    pub replaced: Vec<Location>, // deleted entries that the archive needs until it has this one
    /// Another file that has taken a name from this one, which has others, or the other way around.
    /// The archive has to get both at once, or a path would have neither or this would be lost.
    pub exchanged_with: Option<Inode>,
    pub unsaved_since: Option<Instant>,
    pub version: u64,
    pub names_version: u64,
    pub content_version: u64,
    pub move_count: u64,    // of the content inside the archive, and out of it
    pub is_apart: bool,     // staged as a whole, as it's only for the programs that have it open
    pub counted_space: u64, // that saving it takes on the disk
}

#[derive(Clone)]
pub struct Version {
    pub attributes: ArchiveItem,
    pub number: u64,
    pub content_number: u64,
}

pub struct Name {
    pub parent: Inode,
    pub name: OsString,
    pub link: Option<Location>, // the entry that the archive has for a name after the first one
}

/// How many times a file or directory is open.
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

    /// The attributes that programs get.
    pub fn file_attributes(&self, inode: Inode) -> Option<FileAttr> {
        let mut attributes = self.attributes(inode)?.get_file_attributes(inode);
        if let Some(atime) = self.access_times.get(&inode) {
            attributes.atime = *atime;
        }
        Some(attributes)
    }

    pub fn is_directory(&self, inode: Inode) -> bool {
        self.attributes(inode)
            .is_some_and(|item| matches!(item.content, Content::Directory(_)))
    }

    /// Whether an item only exists for the programs that have it open.
    pub fn is_deleted(&self, inode: Inode) -> bool {
        self.items.get(&inode).is_some_and(Item::is_deleted)
    }

    /// The entry that the archive has for a directory at a path inside it.
    pub fn directory_entry(&self, path: &Path) -> Option<Location> {
        let mut names = path.iter();
        let inode = names.try_fold(ROOT, |parent, name| self.child(parent, name))?;
        let entry = match self.items.get(&inode) {
            Some(item) => item.entry.as_ref(),
            None => self.original.entry(inode),
        };
        entry.filter(|_| self.is_directory(inode)).cloned()
    }

    /// The entries that the archive has for all directories, in order.
    pub fn directory_entries(&self) -> Vec<Location> {
        let entries = self.entries_in_order().into_iter();
        let directories = entries.filter(|(_, inode, _)| self.is_directory(*inode));
        directories.map(|(entry, _, _)| entry.clone()).collect()
    }

    /// The older versions of an item, which only the newest one keeps out of sight.
    pub fn hidden_entries(&self, inode: Inode) -> &[Location] {
        match self.items.get(&inode) {
            Some(item) => &item.hidden,
            None => self.original.hidden_entries(inode),
        }
    }

    /// The directory that the archive has an item in.
    pub fn parent(&self, inode: Inode) -> Option<Inode> {
        match self.items.get(&inode) {
            Some(item) => item.names.first().map(|name| name.parent),
            None => self.original.parent(inode),
        }
    }

    /// Every directory that a changed item is in, at any depth and by any of its names.
    pub fn directories_above(&self, inode: Inode) -> impl Iterator<Item = Inode> {
        let names = self.items.get(&inode).map(|item| &item.names);
        let parents = names.into_iter().flatten().map(|name| name.parent);
        parents.flat_map(|parent| iter::successors(Some(parent), |i| self.parent(*i)))
    }

    pub fn path(&self, inode: Inode) -> Option<PathBuf> {
        if inode == ROOT {
            return Some(PathBuf::new());
        }
        let (parent, name) = self.first_name(inode)?;
        self.path_in(parent, name)
    }

    /// The name that the archive has the content with, and the directory that it's in.
    pub fn first_name(&self, inode: Inode) -> Option<(Inode, &OsStr)> {
        match self.items.get(&inode) {
            Some(item) => {
                let first = item.names.first()?;
                Some((first.parent, first.name.as_os_str()))
            }
            None => self.original.names(inode).next(),
        }
    }

    pub fn path_in(&self, parent: Inode, name: &OsStr) -> Option<PathBuf> {
        Some(self.path(parent)?.join(name))
    }

    pub fn mark_changed(&mut self, inode: Inode) {
        if let Some(item) = self.items.get_mut(&inode) {
            item.version += 1;
            if !item.is_deleted() {
                item.unsaved_since.get_or_insert_with(Instant::now);
                self.unsaved.insert(inode);
            }
        }
        self.count_space(inode);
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

    /// Note that something is at another path now, and everything that is in it.
    pub fn mark_moved(&mut self, inode: Inode, parent: Inode, name: &OsStr) {
        let mut moved = vec![(inode, parent, name.to_owned())];
        while let Some((inode, parent, name)) = moved.pop() {
            self.replace_entry(inode, parent, &name);
            let children = self.children(inode);
            moved.extend(children.map(|(name, child)| (child, inode, name.to_owned())));
        }
    }

    /// Have the archive get another entry for a name of an item than the one that it has.
    pub fn replace_entry(&mut self, inode: Inode, parent: Inode, name: &OsStr) {
        if let Some(item) = self.item_mut(inode) {
            match item.position(parent, name) {
                Some(0) | None => item.mark_content_moved(),
                Some(position) => item.replaced.extend(item.names[position].link.take()),
            }
            let hidden = mem::take(&mut item.hidden);
            item.names_version += 1;
            self.uncovered.extend(hidden);
            self.moved.insert(inode);
        }
        self.mark_changed(inode);
    }

    /// Where the last entry ends that a directory with a changed item has replaced. It could be a
    /// file, which would replace everything that comes before it in the directory.
    pub fn end_of_hidden_above(&self, inode: Inode) -> u64 {
        let above = self.directories_above(inode);
        let hidden = above.flat_map(|directory| self.hidden_entries(directory));
        hidden.map(|entry| entry.end).max().unwrap_or(0)
    }

    /// Every entry that the archive has for an item, with the directory that it's in.
    pub fn entries_in_order(&self) -> Vec<(&Location, Inode, Option<Inode>)> {
        let original = self.original.entries();
        let original = original.filter(|(_, inode, _)| !self.items.contains_key(inode));
        let changed = self.items.iter().flat_map(|(inode, item)| {
            let content = item.entry.iter();
            let content = content.map(|entry| (entry, *inode, self.parent(*inode)));
            let links = item.names.iter().filter_map(|name| {
                let link = name.link.as_ref()?;
                Some((link, *inode, Some(name.parent)))
            });
            content.chain(links)
        });
        let mut entries: Vec<_> = original.chain(changed).collect();
        entries.sort_unstable_by_key(|(entry, _, _)| entry.start);
        entries
    }

    /// The older versions of every item.
    pub fn hidden_entries_of_all(&self) -> impl Iterator<Item = (&Location, Inode, Option<Inode>)> {
        let original = self.original.with_hidden_entries();
        let original = original.filter(|inode| !self.items.contains_key(inode));
        let inodes = original.chain(self.items.keys().copied());
        inodes.flat_map(move |inode| {
            let hidden = self.hidden_entries(inode).iter();
            hidden.map(move |entry| (entry, inode, self.parent(inode)))
        })
    }

    pub fn has_children(&self, inode: Inode) -> bool {
        self.children(inode).next().is_some()
    }

    /// Give an item a name in place of any other item that has it.
    pub fn link(&mut self, parent: Inode, name: &OsStr, inode: Inode) {
        if let Some(item) = self.item_mut(inode) {
            item.names.push(Name {
                parent,
                name: name.to_owned(),
                link: None,
            });
            item.names_version += 1;
            item.attributes.links += 1;
            item.attributes.mark_status_changed();
            self.set_child(parent, name, inode);
        }
    }

    pub fn rename(
        &mut self,
        inode: Inode,
        (parent, name): (Inode, &OsStr),
        (new_parent, new_name): (Inode, &OsStr),
    ) {
        self.remove_child(parent, name);
        self.set_child(new_parent, new_name, inode);
        if let Some(item) = self.item_mut(inode)
            && let Some(position) = item.position(parent, name)
        {
            item.names[position].parent = new_parent;
            item.names[position].name = new_name.to_owned();
        }
    }

    /// Take a name from an item, which is deleted if it has no others. Programs that have it open
    /// can go on with a copy.
    pub fn unlink(&mut self, parent: Inode, name: &OsStr, inode: Inode, copy: Option<Staged>) {
        self.set_apart(inode, copy);
        self.remove_child(parent, name);
        let link = self.remove_name(parent, name, inode);
        self.deleted.extend(link);
        self.forget_if_deleted(inode);
    }

    /// Take a name from an item that a new one has now. Let the archive have what it has there for
    /// as long as it doesn't have the new one. Return the older versions that only wait to be
    /// erased, and can still do so.
    pub fn replace(
        &mut self,
        parent: Inode,
        name: &OsStr,
        (inode, copy): (Inode, Option<Staged>),
        new_inode: Inode,
    ) -> Vec<Location> {
        self.set_apart(inode, copy);
        let mut older = self.take_postponed_of(inode);
        if self.item_mut(inode).is_some_and(|old| old.names.len() > 1) {
            self.note_exchange(inode, new_inode);
            self.note_exchange(new_inode, inode);
        }
        let link = self.remove_name(parent, name, inode);
        if let Some(new) = self.item_mut(new_inode) {
            new.replaced.extend(link);
        }
        let is_open = self.open_items.contains_key(&inode);
        if let Some(old) = self
            .item_mut(inode)
            .filter(|old| old.is_deleted() && !(is_open && old.needs_archive()))
        {
            let mut entries = mem::take(&mut old.replaced);
            entries.extend(old.entry.take());
            let exchanged_with = old.exchanged_with;
            if let Some(new) = self.item_mut(new_inode) {
                new.replaced.append(&mut entries);
                new.exchanged_with = new.exchanged_with.or(exchanged_with);
            }
            if self.detached.remove(&inode) {
                self.detached.insert(new_inode);
            }
        } else {
            self.uncovered.append(&mut older);
        }
        self.forget_if_deleted(inode);
        older
    }

    fn note_exchange(&mut self, inode: Inode, other: Inode) {
        if let Some(item) = self.item_mut(inode) {
            item.exchanged_with = Some(other);
        }
    }

    /// Whether the archive has to get an item at once with another.
    pub fn is_exchanged(&self, inode: Inode) -> bool {
        let item = self.items.get(&inode);
        item.is_some_and(|item| item.exchanged_with.is_some())
    }

    fn set_apart(&mut self, inode: Inode, copy: Option<Staged>) {
        if copy.is_some()
            && let Some(item) = self.item_mut(inode)
        {
            item.staged = copy;
            item.is_apart = true;
            item.move_count += 1;
        }
    }

    /// Take a name from an item. Return the hard link that the archive has for it.
    fn remove_name(&mut self, parent: Inode, name: &OsStr, inode: Inode) -> Option<Location> {
        let item = self.item_mut(inode)?;
        let position = item.position(parent, name)?;
        if position == 0 {
            item.mark_content_moved();
        }
        let link = item.names.remove(position).link;
        item.names_version += 1;
        item.attributes.links -= 1;
        item.attributes.mark_status_changed();
        let hidden = mem::take(&mut item.hidden);
        let is_deleted = item.is_deleted();
        self.uncovered.extend(hidden);
        self.moved.insert(inode);
        self.mark_changed(inode);
        if is_deleted {
            self.unsaved.remove(&inode);
            self.count_space(inode);
        }
        link
    }

    fn set_child(&mut self, parent: Inode, name: &OsStr, inode: Inode) {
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
    }

    fn remove_child(&mut self, parent: Inode, name: &OsStr) {
        let children = self.children.entry(parent).or_default();
        match children.added.remove(name) {
            Some(added) => {
                children.positions.remove(&added.position);
            }
            None => {
                children.originals.insert(name.to_owned(), None);
            }
        }
    }

    pub fn forget_if_deleted(&mut self, inode: Inode) {
        let Some(item) = self.items.get(&inode).filter(|item| item.is_deleted()) else {
            return;
        };
        if !self.open_items.contains_key(&inode) {
            self.forget(inode);
        } else if !item.needs_archive() {
            self.delete_entries(inode);
        }
    }

    pub fn forget(&mut self, inode: Inode) {
        self.delete_entries(inode);
        self.access_times.remove(&inode);
        self.children.remove(&inode);
        if self.items.remove(&inode).is_some() {
            self.original.delete(inode);
        }
    }

    fn delete_entries(&mut self, inode: Inode) {
        if self.leave_entries_to_other(inode) {
            self.moved.remove(&inode);
        } else if let Some(item) = self.items.get_mut(&inode) {
            self.moved.remove(&inode);
            let is_before_replaced = item.is_before_replaced();
            let replaced = item.replaced.drain(..);
            let is_detached = self.detached.remove(&inode);
            match is_detached {
                true => self.uncovered.extend(replaced),
                false => self.deleted.extend(replaced),
            }
            match is_detached && is_before_replaced {
                true => self.uncovered.extend(item.entry.take()),
                false => self.deleted.extend(item.entry.take()),
            }
        }
    }

    /// Let the archive have a deleted item for as long as it doesn't have another that took a name
    /// from it. Return whether there is one.
    fn leave_entries_to_other(&mut self, inode: Inode) -> bool {
        let item = self.items.get(&inode);
        let other = item.and_then(|item| item.exchanged_with);
        let is_waiting = |other: &Inode| self.moved.contains(other) && self.is_exchanged(*other);
        let Some(other) = other.filter(is_waiting) else {
            return false;
        };
        if self.detached.contains(&inode) {
            return false;
        }
        let [Some(item), Some(other)] = self.items.get_disjoint_mut([&inode, &other]) else {
            return false;
        };
        other.replaced.append(&mut item.replaced);
        other.replaced.extend(item.entry.take());
        other.needs_new_entry |= other.is_before_replaced();
        true
    }
}

impl Item {
    pub fn new(attributes: ArchiveItem) -> Self {
        Item {
            names: Vec::new(),
            attributes,
            staged: None,
            before_edits: None,
            entry: None,
            needs_new_entry: false,
            has_bad_place: false,
            hidden: Vec::new(),
            replaced: Vec::new(),
            exchanged_with: None,
            unsaved_since: None,
            version: 0,
            names_version: 0,
            content_version: 0,
            move_count: 0,
            is_apart: false,
            counted_space: 0,
        }
    }

    pub fn current_version(&self) -> Version {
        Version {
            attributes: self.attributes.without_children(),
            number: self.version,
            content_number: self.content_version,
        }
    }

    /// Whether it only exists for the programs that have it open.
    pub fn is_deleted(&self) -> bool {
        self.attributes.links == 0
    }

    /// Whether some of the content is only in the archive.
    pub fn needs_archive(&self) -> bool {
        let is_directory = matches!(self.attributes.content, Content::Directory(_));
        self.entry.is_some() && !self.is_apart && !is_directory
    }

    fn position(&self, parent: Inode, name: &OsStr) -> Option<usize> {
        let mut names = self.names.iter();
        names.position(|other| other.parent == parent && other.name == name)
    }

    /// Note that the content is at another path than where the archive has it.
    fn mark_content_moved(&mut self) {
        self.detach_links();
        self.needs_new_entry |= self.is_before_replaced() || self.exchanged_with.is_some();
    }

    /// Whether the entry would be hidden by one that comes later, if it had the same path.
    pub fn is_before_replaced(&self) -> bool {
        let last_replaced = self.replaced.iter().map(|entry| entry.start).max();
        last_replaced > self.entry.as_ref().map(|entry| entry.start)
    }

    /// Note that the hard links that the archive has don't point to where the content will be.
    pub fn detach_links(&mut self) {
        let links = self.names.iter_mut().filter_map(|name| name.link.take());
        let links: Vec<_> = links.collect();
        self.needs_new_entry |= !links.is_empty();
        self.replaced.extend(links);
    }
}
