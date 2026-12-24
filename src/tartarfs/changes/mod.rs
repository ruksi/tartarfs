mod attributes;
mod directories;
mod entry;
mod files;
mod moves;
mod original;
mod state;
mod tail;
#[cfg(test)]
mod tests;
mod unsaved;
mod writer;

use super::index::Index;
use super::item::{ArchiveItem, Content};
use crate::inode::Inode;
pub use attributes::NewAttributes;
use fuser::{Errno, FileAttr, FileType};
use original::Original;
use state::{Item, Place, State};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread::{self, JoinHandle};
use tail::Tail;
use writer::{Request, Waiting};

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
