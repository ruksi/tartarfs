mod content;
mod entry;
mod files;
mod tail;
#[cfg(test)]
mod tests;
mod writer;

use super::index::Index;
use super::item::{ArchiveItem, Content};
use crate::inode::Inode;
use content::Staged;
use fuser::{Errno, FileAttr, FileType};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread::{self, JoinHandle};
use tail::Tail;
use writer::{Request, Urgency, Waiting};

/// About how much an entry takes in addition to its content.
const ENTRY_SIZE: u64 = 1024;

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
    requested: Option<Urgency>,
    written: u64, // since saving was last started, in bytes
    save_error: Option<Errno>,
    is_finished: bool,
}

struct Item {
    parent: Inode,
    name: OsString,
    attributes: ArchiveItem,
    staged: Option<Staged>,
    writers: u32, // how many times a file is open for writing
    version: u64,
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

    fn insert(
        &self,
        state: &mut State,
        parent: Inode,
        name: &OsStr,
        attributes: ArchiveItem,
    ) -> Result<Inode, Errno> {
        if self.index.children(parent).is_none() && !state.is_directory(parent) {
            return Err(Errno::ENOENT);
        }
        if self.index.child(parent, name).is_some() || state.child(parent, name).is_some() {
            return Err(Errno::EEXIST);
        }

        let inode = Inode(state.last_inode.0 + 1);
        state.last_inode = inode;
        state.items.insert(
            inode,
            Item {
                parent,
                name: name.to_owned(),
                attributes,
                staged: None,
                writers: 0,
                version: 0,
            },
        );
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

    fn path(&self, state: &State, inode: Inode) -> PathBuf {
        match self.directory_paths.get(&inode) {
            Some(path) => path.clone(),
            None => {
                let item = &state.items[&inode];
                self.path(state, item.parent).join(&item.name)
            }
        }
    }

    fn state(&self) -> RwLockReadGuard<'_, State> {
        self.state.read().expect(NOT_POISONED)
    }

    fn state_mut(&self) -> RwLockWriteGuard<'_, State> {
        self.state.write().expect(NOT_POISONED)
    }

    fn changeable_state(&self) -> Result<RwLockWriteGuard<'_, State>, Errno> {
        let state = self.state_mut();
        match state.save_error {
            _ if state.is_finished => Err(Errno::EROFS),
            Some(error) => Err(error),
            None => Ok(state),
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
        self.unsaved.insert(inode);
        if let Some(item) = self.items.get_mut(&inode) {
            item.version += 1;
        }
    }

    fn link(&mut self, parent: Inode, name: &OsStr, inode: Inode) {
        let children = self.children.entry(parent).or_default();
        children.inodes.insert(name.to_owned(), inode);
        children.names.insert(inode, name.to_owned());
    }
}
