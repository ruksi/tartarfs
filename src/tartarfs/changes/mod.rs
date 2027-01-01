mod archive_file;
mod archive_writer;
mod attributes;
mod backlog;
mod blanks;
mod claim;
mod comparison;
mod directories;
mod disk_space;
mod entry;
mod entry_writer;
mod files;
mod gaps;
mod later;
mod listing;
mod moves;
mod original;
mod place;
mod postponed;
mod records;
mod separators;
mod state;
#[cfg(test)]
mod tests;
mod tidying;
mod unsaved;
mod writer;

use super::index::Index;
use super::item::{ArchiveItem, Content};
use super::staging::StagingArea;
use crate::inode::Inode;
pub use archive_writer::is_blank;
use archive_writer::ArchiveWriter;
pub use attributes::NewAttributes;
pub use backlog::Backlog;
use disk_space::{DiskSpace, Need};
use entry::BLOCK_SIZE;
pub use entry::{encode_other_version, is_placeholder, repeat_directory};
use fuser::{Errno, FileAttr};
use original::Original;
pub use place::Place;
pub use postponed::is_postponed;
pub use records::Records;
use state::{Item, State};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread::{self, JoinHandle};
use writer::Request;

/// About how much an entry takes in addition to its content.
const ENTRY_SIZE: u64 = 1024;

/// Other filesystems couldn't extract a file with a longer name.
pub const LONGEST_NAME: usize = 255;

const NOT_POISONED: &str = "nothing panics while holding it";

/// What has changed while mounted. It's kept apart from the index, which never changes, and saved
/// to the archive by a thread of its own.
pub struct Changes {
    archive_file: Arc<File>,
    place: Place,
    staging_area: StagingArea,
    state: RwLock<State>,
    backlog: Arc<Backlog>,
    disk_space: Arc<DiskSpace>,
    requests: Sender<Request>,
    writer: Mutex<Option<JoinHandle<io::Result<()>>>>,
    result: OnceLock<io::Result<()>>,
}

impl Changes {
    pub fn new(
        archive_file: Arc<File>,
        index: Arc<Index>,
        place: Place,
        backlog: Arc<Backlog>,
    ) -> io::Result<Arc<Self>> {
        let comments = index.comments().iter().cloned();
        let separators = index.separators().filter_map(|(separator, later)| {
            let header = later?.content - BLOCK_SIZE as u64;
            Some((separator.start, header))
        });
        let has_half_erased = !index.half_erased().is_empty();
        let archive = ArchiveWriter::new(
            Arc::clone(&archive_file),
            index.end(),
            comments,
            Arc::clone(index.global_records()),
            separators,
            has_half_erased,
        )?;
        let archive_end = Some(index.end());
        let disk_space = backlog.disk_space_of(&archive_file)?;
        disk_space.measure(backlog.measure_free_space, &archive_file);
        let staging_area = StagingArea::new(place.directory(), place.is_on_smb())?;
        let (requests, received) = mpsc::channel();
        let changes = Arc::new(Changes {
            archive_file,
            place,
            staging_area,
            state: RwLock::new(State {
                original: Original::new(Arc::clone(&index)),
                is_original_ready: false,
                items: HashMap::new(),
                children: HashMap::new(),
                open_files: HashMap::new(),
                last_inode: Inode(index.len() as u64),
                last_position: 0,
                listings: HashMap::new(),
                last_listing: 0,
                unsaved: BTreeSet::new(),
                disk_space: Arc::clone(&disk_space),
                archive_end,
                moved: HashSet::new(),
                detached: HashSet::new(),
                deleted: index.half_erased().to_vec(),
                uncovered: Vec::new(),
                unreadable: HashMap::new(),
                postponed: HashSet::new(),
                requested: None,
                written: 0,
                loaded: 0,
                save_error: None,
                is_finished: false,
            }),
            backlog,
            disk_space,
            requests,
            writer: Mutex::new(None),
            result: OnceLock::new(),
        });
        let writer = Arc::clone(&changes);
        let thread = thread::spawn(move || writer.save_until_finished(archive, received));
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
        let request = Request::ReplyWhenSaved(Some(inode), Box::new(reply));
        let _ = self.requests.send(request);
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

    pub fn add(
        &self,
        parent: Inode,
        name: &OsStr,
        attributes: ArchiveItem,
    ) -> Result<FileAttr, Errno> {
        let reserved = self.reserve(|_| Ok(Need::FOR_ENTRY))?;
        let mut state = self.changeable_state()?;
        let inode = self.insert(&mut state, parent, name, attributes)?;
        self.save_soon(&mut state);
        let attributes = state.items[&inode].attributes.get_file_attributes(inode);
        drop(state);
        self.use_reserved(reserved)?;
        Ok(attributes)
    }

    /// Give a file another name.
    pub fn link(&self, inode: Inode, parent: Inode, name: &OsStr) -> Result<FileAttr, Errno> {
        let reserved = self.reserve(|_| Ok(Need::FOR_ENTRY))?;
        let mut state = self.changeable_state()?;
        check_new_name(&state, parent, name)?;
        // one that is open can already be deleted
        let attributes = state.attributes(inode).filter(|item| item.links > 0);
        attributes.ok_or(Errno::ENOENT)?;

        state.link(parent, name, inode);
        self.count_written(&mut state, ENTRY_SIZE);
        state.mark_changed(inode);
        state.mark_children_changed(parent);
        self.save_soon(&mut state);
        let attributes = state.attributes(inode).ok_or(Errno::ENOENT)?;
        let attributes = attributes.get_file_attributes(inode);
        drop(state);
        self.use_reserved(reserved)?;
        Ok(attributes)
    }

    pub fn remove(&self, parent: Inode, name: &OsStr) -> Result<(), Errno> {
        let (mut state, copy) = self.copy_if_open(parent, name, Self::unfinished_state)?;
        let inode = state.child(parent, name).ok_or(Errno::ENOENT)?;
        if state.has_children(inode) {
            return Err(Errno::ENOTEMPTY);
        }

        state.unlink(parent, name, inode, copy);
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
        let reserved =
            self.reserve(|state| state.space_for_move((parent, name), (new_parent, new_name)))?;
        let (mut state, copy) = self.copy_if_open(new_parent, new_name, Self::changeable_state)?;
        let replaced = state.child(new_parent, new_name);
        if !is_replacing && replaced.is_some() {
            return Err(Errno::EEXIST);
        }
        let inode = state.child(parent, name).ok_or(Errno::ENOENT)?;
        if replaced == Some(inode) {
            return Ok(()); // as POSIX has it for two names of the same file
        }
        if replaced.is_some_and(|replaced| state.has_children(replaced)) {
            return Err(Errno::ENOTEMPTY);
        }

        state.rename(inode, (parent, name), (new_parent, new_name));
        let older = replaced.map(|replaced| {
            let replaced = (replaced, copy);
            state.replace(new_parent, new_name, replaced, inode)
        });
        state.mark_moved(inode, new_parent, new_name);
        state.keep_postponed(older.unwrap_or_default(), inode);
        state.mark_children_changed(parent);
        state.mark_children_changed(new_parent);
        self.save_soon(&mut state);
        drop(state);
        self.use_reserved(reserved)
    }

    fn insert(
        &self,
        state: &mut State,
        parent: Inode,
        name: &OsStr,
        mut attributes: ArchiveItem,
    ) -> Result<Inode, Errno> {
        check_new_name(state, parent, name)?;
        attributes.inherit_group(state.attributes(parent).ok_or(Errno::ENOENT)?);
        let inode = Inode(state.last_inode.0 + 1);
        state.last_inode = inode;
        state.items.insert(inode, Item::new(attributes));
        state.link(parent, name, inode);
        self.count_written(state, ENTRY_SIZE);
        state.mark_changed(inode);
        state.mark_children_changed(parent);
        Ok(inode)
    }

    fn count_written(&self, state: &mut State, size: u64) {
        state.written += size;
        self.backlog.add(size);
    }

    fn count_loaded(&self, state: &mut State, size: u64) {
        state.loaded += size;
        self.backlog.add(size);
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
        let mut state = self.state_mut();
        match state.is_finished {
            true => Err(Errno::EROFS),
            false => {
                state.prepare_original();
                Ok(state)
            }
        }
    }
}

fn check_new_name(state: &State, parent: Inode, name: &OsStr) -> Result<(), Errno> {
    if name.len() > LONGEST_NAME {
        Err(Errno::ENAMETOOLONG)
    } else if !state.is_directory(parent) {
        Err(Errno::ENOENT)
    } else if state.child(parent, name).is_some() {
        Err(Errno::EEXIST)
    } else {
        Ok(())
    }
}
