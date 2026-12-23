mod attributes;
mod content;
mod directories;
mod entry;
mod files;
mod tail;
#[cfg(test)]
mod tests;
mod writer;

use super::index::Index;
use super::item::{ArchiveItem, Content};
use crate::inode::Inode;
pub use attributes::Changes;
use content::Staged;
use fuser::{Errno, FileAttr, FileType};
use std::collections::{BTreeMap, BTreeSet, HashMap};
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

/// Items added while mounted. They are kept apart from the index, which never changes, and saved
/// to the archive by a thread of their own.
pub struct Additions {
    archive_file: Arc<File>,
    index: Arc<Index>,
    staging_directory: PathBuf,
    directory_paths: HashMap<Inode, PathBuf>,
    state: RwLock<State>,
    requests: Sender<Request>,
    writer: Mutex<Option<JoinHandle<io::Result<()>>>>,
    result: OnceLock<io::Result<()>>,
}

struct State {
    items: HashMap<Inode, Item>,
    children: HashMap<Inode, AddedChildren>,
    last_inode: Inode,
    unsaved: BTreeSet<Inode>,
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
    entry: Option<Range<u64>>, // the newest version in the archive
    replaced: Vec<Range<u64>>, // deleted items that stay in the archive until it has this one
    handles: u32,              // how many times a file is open
    writers: u32,              // how many of them are for writing
    version: u64,
}

enum Place {
    Original, // a changed directory that the archive had when it was mounted
    Added { parent: Inode, name: OsString },
    Deleted, // but still open
}

/// What has been added to a directory. Listing goes by inode, as those never change.
#[derive(Default)]
struct AddedChildren {
    inodes: HashMap<OsString, Inode>,
    names: BTreeMap<Inode, OsString>,
}

impl Additions {
    /// Large files are staged in the directory, which should be on the disk of the archive.
    pub fn new(
        archive_file: Arc<File>,
        index: Arc<Index>,
        staging_directory: PathBuf,
    ) -> io::Result<Arc<Self>> {
        let tail = Tail::new(Arc::clone(&archive_file), index.end())?;
        let (requests, received) = mpsc::channel();
        let additions = Arc::new(Additions {
            archive_file,
            staging_directory,
            directory_paths: index.directory_paths(),
            state: RwLock::new(State {
                items: HashMap::new(),
                children: HashMap::new(),
                last_inode: Inode(index.len() as u64),
                unsaved: BTreeSet::new(),
                deleted: index.half_erased().to_vec(),
                requested: None,
                written: 0,
                save_error: None,
                is_finished: false,
            }),
            index,
            requests,
            writer: Mutex::new(None),
            result: OnceLock::new(),
        });
        let writer = Arc::clone(&additions);
        let thread = thread::spawn(move || writer.save_until_finished(tail, received));
        *additions.writer.lock().expect(NOT_POISONED) = Some(thread);
        Ok(additions)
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
        Some(
            state
                .items
                .get(&inode)?
                .attributes
                .get_file_attributes(inode),
        )
    }

    pub fn link_target(&self, inode: Inode) -> Option<OsString> {
        match &self.state().items.get(&inode)?.attributes.content {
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
        if self.index.child(parent, name).is_some() {
            return Err(Errno::EPERM);
        }
        let inode = state.child(parent, name).ok_or(Errno::ENOENT)?;
        if state.has_children(inode) {
            return Err(Errno::ENOTEMPTY);
        }

        state.delete(inode);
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
        let is_original = self.index.child(new_parent, new_name).is_some();
        if !is_replacing && (replaced.is_some() || is_original) {
            return Err(Errno::EEXIST);
        }
        if is_original || self.index.child(parent, name).is_some() {
            return Err(Errno::EPERM);
        }
        let inode = state.child(parent, name).ok_or(Errno::ENOENT)?;
        if replaced.is_some_and(|replaced| state.has_children(replaced)) {
            return Err(Errno::ENOTEMPTY);
        }

        if let Some(replaced) = replaced {
            state.replace(replaced, inode);
        }
        state.unlink(inode);
        state.link(new_parent, new_name, inode);
        state.mark_moved(inode);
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
        if self.index.children(parent).is_none() && !state.is_directory(parent) {
            return Err(Errno::ENOENT);
        }
        if self.index.child(parent, name).is_some() || state.child(parent, name).is_some() {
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
        Ok(inode)
    }

    fn save_soon(&self, state: &mut State) {
        let urgency = state.urgency();
        if state.requested < Some(urgency) {
            state.requested = Some(urgency);
            let _ = self.requests.send(Request::Save(urgency));
        }
    }

    fn path(&self, state: &State, inode: Inode) -> Option<PathBuf> {
        if let Some(path) = self.directory_paths.get(&inode) {
            return Some(path.clone());
        }
        match &state.items.get(&inode)?.place {
            Place::Added { parent, name } => Some(self.path(state, *parent)?.join(name)),
            Place::Original | Place::Deleted => None,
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
        self.children.get(&parent)?.inodes.get(name).copied()
    }

    fn is_directory(&self, inode: Inode) -> bool {
        self.items
            .get(&inode)
            .is_some_and(|item| matches!(item.attributes.content, Content::Directory(_)))
    }

    fn mark_changed(&mut self, inode: Inode) {
        if let Some(item) = self.items.get_mut(&inode) {
            item.version += 1;
            if !matches!(item.place, Place::Deleted) {
                self.unsaved.insert(inode);
            }
        }
    }

    /// Note that the path of an item is different, and of everything that is in it.
    fn mark_moved(&mut self, inode: Inode) {
        let mut moved = vec![inode];
        while let Some(inode) = moved.pop() {
            self.mark_changed(inode);
            if let Some(children) = self.children.get(&inode) {
                moved.extend(children.names.keys());
            }
        }
    }

    fn has_children(&self, inode: Inode) -> bool {
        let children = self.children.get(&inode);
        children.is_some_and(|children| !children.names.is_empty())
    }

    fn link(&mut self, parent: Inode, name: &OsStr, inode: Inode) {
        let children = self.children.entry(parent).or_default();
        children.inodes.insert(name.to_owned(), inode);
        children.names.insert(inode, name.to_owned());
        if let Some(item) = self.items.get_mut(&inode) {
            let name = name.to_owned();
            item.place = Place::Added { parent, name };
        }
    }

    fn unlink(&mut self, inode: Inode) {
        let Some(item) = self.items.get_mut(&inode) else {
            return;
        };
        let place = mem::replace(&mut item.place, Place::Deleted);
        if let Place::Added { parent, name } = place
            && let Some(siblings) = self.children.get_mut(&parent)
        {
            siblings.inodes.remove(&name);
            siblings.names.remove(&inode);
        }
    }

    fn delete(&mut self, inode: Inode) {
        self.unlink(inode);
        self.unsaved.remove(&inode);
        self.children.remove(&inode);
        if let Some(item) = self.items.get_mut(&inode) {
            item.attributes.links = 0;
            item.version += 1;
            if item.is_forgotten() {
                self.forget(inode);
            }
        }
    }

    /// Delete an item, but let the archive have it for as long as it doesn't have the new one.
    fn replace(&mut self, inode: Inode, new_inode: Inode) {
        if let [Some(new), Some(old)] = self.items.get_disjoint_mut([&new_inode, &inode])
            && new.saved_header().is_none()
            && old.handles == 0
        {
            new.replaced.extend(old.entry.take());
            new.replaced.append(&mut old.replaced);
        }
        self.delete(inode);
    }

    fn forget(&mut self, inode: Inode) {
        if let Some(item) = self.items.remove(&inode) {
            self.deleted.extend(item.entry);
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
            replaced: Vec::new(),
            handles: 0,
            writers: 0,
            version: 0,
        }
    }

    fn is_forgotten(&self) -> bool {
        matches!(self.place, Place::Deleted) && self.handles == 0
    }
}
