mod attributes;
mod directories;
mod entry;
mod files;
mod moves;
mod original;
mod tail;
#[cfg(test)]
mod tests;
mod unsaved;
mod writer;

use super::index::{Index, Location, ROOT};
use super::item::{ArchiveItem, Content};
use super::source::Staged;
use crate::inode::Inode;
pub use attributes::NewAttributes;
use fuser::{Errno, FileAttr, FileType};
use original::Original;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::mem;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread::{self, JoinHandle};
use tail::Tail;
use writer::{Request, Urgency, Waiting};

/// About how much an entry takes in addition to its content.
const ENTRY_SIZE: u64 = 1024;

/// Other filesystems couldn't extract a file with a longer name.
pub const LONGEST_NAME: usize = 255;

const NOT_POISONED: &str = "nothing panics while holding it";

/// What has changed while mounted. It's kept apart from the index, which never changes, and saved
/// to the archive by a thread of its own.
pub struct Changes {
    archive_file: Arc<File>,
    staging_directory: PathBuf,
    state: RwLock<State>,
    requests: Sender<Request>,
    writer: Mutex<Option<JoinHandle<io::Result<()>>>>,
    result: OnceLock<io::Result<()>>,
}

struct State {
    original: Original,
    items: HashMap<Inode, Item>,
    children: HashMap<Inode, ChangedChildren>,
    open_files: HashMap<Inode, Handles>,
    last_inode: Inode,
    unsaved: BTreeSet<Inode>,
    moved: HashSet<Inode>, // the archive has them at a path that others can take
    deleted: Vec<Range<u64>>, // entries that the archive still has
    requested: Option<Urgency>,
    written: u64, // since saving was last started, in bytes
    save_error: Option<Errno>,
    is_finished: bool,
}

struct Item {
    place: Place,
    attributes: ArchiveItem,
    staged: Option<Staged>,
    entry: Option<Location>,   // the newest version in the archive
    hidden: Vec<Range<u64>>,   // older versions, which only the newest one keeps out of sight
    replaced: Vec<Range<u64>>, // deleted items that stay in the archive until it has this one
    version: u64,
}

enum Place {
    Root,
    Linked { parent: Inode, name: OsString },
    Deleted, // but still open
}

/// How many times a file is open.
#[derive(Default)]
struct Handles {
    count: u32,
    for_writing: u32,
}

/// How a directory differs from the original one. Listing what has been added goes by inode, as
/// those never change.
#[derive(Default)]
struct ChangedChildren {
    inodes: HashMap<OsString, Inode>,
    names: BTreeMap<Inode, OsString>,
    removed: Arc<HashSet<OsString>>, // of the original ones, whose names can be in use again
}

impl Changes {
    /// Large files are staged in the directory, which should be on the disk of the archive.
    pub fn new(
        archive_file: Arc<File>,
        index: Arc<Index>,
        staging_directory: PathBuf,
    ) -> io::Result<Arc<Self>> {
        let comments = index.comments().iter().cloned();
        let tail = Tail::new(Arc::clone(&archive_file), index.end(), comments)?;
        let (requests, received) = mpsc::channel();
        let changes = Arc::new(Changes {
            archive_file,
            staging_directory,
            state: RwLock::new(State {
                original: Original::new(Arc::clone(&index)),
                items: HashMap::new(),
                children: HashMap::new(),
                open_files: HashMap::new(),
                last_inode: Inode(index.len() as u64),
                unsaved: BTreeSet::new(),
                moved: HashSet::new(),
                deleted: index.half_erased().to_vec(),
                requested: None,
                written: 0,
                save_error: None,
                is_finished: false,
            }),
            requests,
            writer: Mutex::new(None),
            result: OnceLock::new(),
        });
        let writer = Arc::clone(&changes);
        let thread = thread::spawn(move || writer.save_until_finished(tail, received));
        *changes.writer.lock().expect(NOT_POISONED) = Some(thread);
        Ok(changes)
    }

    /// Save everything that isn't in the archive yet, and refuse any more changes.
    pub fn finish(&self) -> io::Result<()> {
        let result = self.result.get_or_init(|| {
            self.state_mut().is_finished = true;
            let _ = self.requests.send(Request::Finish);
            let writer = self.writer.lock().expect(NOT_POISONED).take();
            writer.map_or(Ok(()), |thread| {
                thread
                    .join()
                    .unwrap_or_else(|_| Err(io::Error::other("the program has a bug")))
            })
        });
        match result {
            Ok(()) => Ok(()),
            Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
        }
    }

    /// Save everything that isn't open for writing, and the inode even if it is.
    pub fn save_and_reply(
        &self,
        inode: Inode,
        reply: impl FnOnce(Result<(), Errno>) + Send + 'static,
    ) {
        self.reply_when_saved(Some(inode), reply);
    }

    fn reply_when_saved(
        &self,
        inode: Option<Inode>,
        reply: impl FnOnce(Result<(), Errno>) + Send + 'static,
    ) {
        let reply = Box::new(reply);
        let _ = self.requests.send(Request::Reply(Waiting { inode, reply }));
    }

    pub fn attributes(&self, inode: Inode) -> Option<FileAttr> {
        let state = self.state();
        Some(state.attributes(inode)?.get_file_attributes(inode))
    }

    pub fn link_target(&self, inode: Inode) -> Option<OsString> {
        match &self.state().attributes(inode)?.content {
            Content::Symlink { target } => Some(target.clone()),
            _ => None,
        }
    }

    pub fn child(&self, parent: Inode, name: &OsStr) -> Option<Inode> {
        self.state().child(parent, name)
    }

    pub fn is_directory(&self, inode: Inode) -> bool {
        self.state().is_directory(inode)
    }

    /// The names of the original items that a directory doesn't have anymore.
    pub fn removed_names(&self, directory: Inode) -> Arc<HashSet<OsString>> {
        let state = self.state();
        let children = state.children.get(&directory);
        children.map_or_else(Arc::default, |children| Arc::clone(&children.removed))
    }

    /// Go through what has been added to a directory after an inode, until told to stop.
    pub fn list_after(
        &self,
        parent: Inode,
        inode: Inode,
        mut is_full_after: impl FnMut(Inode, FileType, &OsStr) -> bool,
    ) {
        let state = self.state();
        let Some(children) = state.children.get(&parent) else {
            return;
        };
        for (inode, name) in children.names.range(Inode(inode.0 + 1)..) {
            let file_type = state.items[inode].attributes.file_type();
            if is_full_after(*inode, file_type, name) {
                break;
            }
        }
    }

    pub fn add(
        &self,
        parent: Inode,
        name: &OsStr,
        attributes: ArchiveItem,
    ) -> Result<FileAttr, Errno> {
        let mut state = self.changeable_state()?;
        let inode = self.insert(&mut state, parent, name, attributes)?;
        self.save_soon(&mut state);
        Ok(state.items[&inode].attributes.get_file_attributes(inode))
    }

    pub fn remove(&self, parent: Inode, name: &OsStr) -> Result<(), Errno> {
        let mut state = self.unfinished_state()?;
        let inode = state.child(parent, name).ok_or(Errno::ENOENT)?;
        if state.has_children(inode) {
            return Err(Errno::ENOTEMPTY);
        }
        if state.attributes(inode).is_some_and(|item| item.links > 1) {
            return Err(Errno::EPERM);
        }

        state.delete(inode);
        state.mark_children_changed(parent);
        self.save_soon(&mut state);
        Ok(())
    }

    pub fn rename(
        &self,
        (parent, name): (Inode, &OsStr),
        (new_parent, new_name): (Inode, &OsStr),
        is_replacing: bool,
    ) -> Result<(), Errno> {
        if new_name.len() > LONGEST_NAME {
            return Err(Errno::ENAMETOOLONG);
        }
        let mut state = self.changeable_state()?;
        let replaced = state.child(new_parent, new_name);
        if !is_replacing && replaced.is_some() {
            return Err(Errno::EEXIST);
        }
        let inode = state.child(parent, name).ok_or(Errno::ENOENT)?;
        let is_linked = |inode| state.attributes(inode).is_some_and(|item| item.links > 1);
        if is_linked(inode) || replaced.is_some_and(is_linked) {
            return Err(Errno::EPERM);
        }
        if replaced.is_some_and(|replaced| state.has_children(replaced)) {
            return Err(Errno::ENOTEMPTY);
        }

        if let Some(replaced) = replaced {
            state.replace(replaced, inode);
        }
        state.unlink(inode);
        state.link(new_parent, new_name, inode);
        state.mark_moved(inode);
        state.mark_children_changed(parent);
        state.mark_children_changed(new_parent);
        self.save_soon(&mut state);
        Ok(())
    }

    fn insert(
        &self,
        state: &mut State,
        parent: Inode,
        name: &OsStr,
        attributes: ArchiveItem,
    ) -> Result<Inode, Errno> {
        if name.len() > LONGEST_NAME {
            return Err(Errno::ENAMETOOLONG);
        }
        if !state.is_directory(parent) {
            return Err(Errno::ENOENT);
        }
        if state.child(parent, name).is_some() {
            return Err(Errno::EEXIST);
        }

        let inode = Inode(state.last_inode.0 + 1);
        state.last_inode = inode;
        state
            .items
            .insert(inode, Item::new(Place::Deleted, attributes));
        state.link(parent, name, inode);
        state.written += ENTRY_SIZE;
        state.mark_changed(inode);
        state.mark_children_changed(parent);
        Ok(inode)
    }

    fn save_soon(&self, state: &mut State) {
        let urgency = state.urgency();
        if state.requested < Some(urgency) {
            state.requested = Some(urgency);
            let _ = self.requests.send(Request::Save(urgency));
        }
    }

    fn state(&self) -> RwLockReadGuard<'_, State> {
        self.state.read().expect(NOT_POISONED)
    }

    fn state_mut(&self) -> RwLockWriteGuard<'_, State> {
        self.state.write().expect(NOT_POISONED)
    }

    fn changeable_state(&self) -> Result<RwLockWriteGuard<'_, State>, Errno> {
        let state = self.unfinished_state()?;
        match state.save_error {
            Some(error) => Err(error),
            None => Ok(state),
        }
    }

    fn unfinished_state(&self) -> Result<RwLockWriteGuard<'_, State>, Errno> {
        let state = self.state_mut();
        match state.is_finished {
            true => Err(Errno::EROFS),
            false => Ok(state),
        }
    }
}

impl State {
    fn child(&self, parent: Inode, name: &OsStr) -> Option<Inode> {
        let changed = self.children.get(&parent);
        if let Some(added) = changed.and_then(|children| children.inodes.get(name)) {
            return Some(*added);
        }
        let is_removed = changed.is_some_and(|children| children.removed.contains(name));
        let original = self.original.children(parent)?.get(name);
        original.filter(|_| !is_removed).copied()
    }

    fn children(&self, directory: Inode) -> Vec<Inode> {
        let changed = self.children.get(&directory);
        let is_removed = |name| changed.is_some_and(|children| children.removed.contains(name));
        let original = self.original.children(directory).into_iter().flatten();
        let original = original.filter(|(name, _)| !is_removed(*name));
        let added = changed.into_iter().flat_map(|c| c.names.keys());
        original
            .map(|(_, inode)| inode)
            .chain(added)
            .copied()
            .collect()
    }

    fn attributes(&self, inode: Inode) -> Option<&ArchiveItem> {
        let changed = self.items.get(&inode).map(|item| &item.attributes);
        changed.or_else(|| self.original.get(inode))
    }

    fn is_directory(&self, inode: Inode) -> bool {
        self.attributes(inode)
            .is_some_and(|item| matches!(item.content, Content::Directory(_)))
    }

    fn place(&self, inode: Inode) -> Option<(Inode, &OsStr)> {
        match self.items.get(&inode).map(|item| &item.place) {
            Some(Place::Linked { parent, name }) => Some((*parent, name)),
            Some(Place::Root | Place::Deleted) => None,
            None => self.original.place(inode),
        }
    }

    fn path(&self, inode: Inode) -> Option<PathBuf> {
        if inode == ROOT {
            return Some(PathBuf::new());
        }
        let (parent, name) = self.place(inode)?;
        Some(self.path(parent)?.join(name))
    }

    fn mark_changed(&mut self, inode: Inode) {
        if let Some(item) = self.items.get_mut(&inode) {
            item.version += 1;
            if !matches!(item.place, Place::Deleted) {
                self.unsaved.insert(inode);
            }
        }
    }

    /// Note that something has come to a directory, or gone from it.
    fn mark_children_changed(&mut self, directory: Inode) {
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
    fn mark_moved(&mut self, inode: Inode) {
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
            moved.extend(self.children(inode));
        }
    }

    fn has_children(&self, inode: Inode) -> bool {
        let original = self.original.children(inode).map_or(0, |c| c.len());
        let changed = self.children.get(&inode);
        let (added, removed) = changed.map_or((0, 0), |c| (c.names.len(), c.removed.len()));
        original + added > removed
    }

    fn link(&mut self, parent: Inode, name: &OsStr, inode: Inode) {
        let children = self.children.entry(parent).or_default();
        children.inodes.insert(name.to_owned(), inode);
        children.names.insert(inode, name.to_owned());
        if let Some(item) = self.items.get_mut(&inode) {
            let name = name.to_owned();
            item.place = Place::Linked { parent, name };
        }
    }

    fn unlink(&mut self, inode: Inode) {
        let Some(item) = self.item_mut(inode) else {
            return;
        };
        let place = mem::replace(&mut item.place, Place::Deleted);
        if let Place::Linked { parent, name } = place {
            let siblings = self.children.entry(parent).or_default();
            if siblings.inodes.remove(&name).is_some() {
                siblings.names.remove(&inode);
            } else {
                Arc::make_mut(&mut siblings.removed).insert(name);
            }
        }
    }

    fn delete(&mut self, inode: Inode) {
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

    /// Delete an item, but let the archive have it for as long as it doesn't have the new one.
    fn replace(&mut self, inode: Inode, new_inode: Inode) {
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

    fn forget_if_deleted(&mut self, inode: Inode) {
        let is_deleted = |item: &Item| matches!(item.place, Place::Deleted);
        if self.items.get(&inode).is_some_and(is_deleted) && !self.open_files.contains_key(&inode) {
            self.forget(inode);
        }
    }

    fn forget(&mut self, inode: Inode) {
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
    fn new(place: Place, attributes: ArchiveItem) -> Self {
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
