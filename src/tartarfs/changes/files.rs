use super::disk_space::Need;
use super::state::{Item, State};
use super::writer::{Request, Urgency};
use super::{Changes, NewAttributes};
use crate::inode::Inode;
use crate::tartarfs::disk::{self, ReadAt};
use crate::tartarfs::item::{ArchiveItem, Content};
use crate::tartarfs::source::{Edit, Source, Staged};
use fuser::{Errno, FileAttr};
use std::collections::hash_map::Entry;
use std::ffi::OsStr;
use std::ops::Range;
use std::sync::{Arc, RwLockWriteGuard};
use std::time::{Duration, Instant};
use tracing::warn;

/// How large a deleted file can be to copy it for the programs that have it open. The archive has
/// the others until they are closed.
const MOST_COPIED: u64 = 64 * 1024 * 1024;

/// How much of an open file can be copied for every delay that it has waited, so that writing the
/// same again and again takes only a small part of what a disk can do.
const COPIED_PER_DELAY: u64 = 64 * 1024 * 1024;

/// How many times longer the largest files wait, which is about a day.
const MOST_DELAYS: u64 = 24 * 60 * 2;

/// How often to try, as something can change the file while it's copied.
const MOST_COPIES: usize = 3;

impl Changes {
    /// Get the state to take a name from an item. If that will delete a file which programs have
    /// open, get a copy too, so that the archive doesn't have to keep it.
    pub(super) fn copy_if_open<'a>(
        &'a self,
        parent: Inode,
        name: &OsStr,
        lock_state: impl Fn(&'a Self) -> Result<RwLockWriteGuard<'a, State>, Errno>,
    ) -> Result<(RwLockWriteGuard<'a, State>, Option<Staged>), Errno> {
        let mut state = lock_state(self)?;
        for _ in 0..MOST_COPIES {
            let Some((inode, source)) = state.only_in_archive(parent, name) else {
                break;
            };
            drop(state);
            let copy = source.stage_everything(&self.archive_file, &self.staging_area);
            state = lock_state(self)?;
            let is_same = state
                .only_in_archive(parent, name)
                .is_some_and(|(other, current)| other == inode && current.is_same_as(&source));
            match copy {
                Ok(copy) if is_same => {
                    if copy.is_next_to_archive() {
                        self.disk_space.use_up(source.size);
                    }
                    return Ok((state, Some(copy)));
                }
                Err(e) if is_same => {
                    warn!("Failed to copy a deleted file that is still open: {}", e);
                    break;
                }
                _ => {}
            }
        }
        Ok((state, None))
    }

    /// Add an empty file that is open for writing.
    pub fn create(
        &self,
        parent: Inode,
        name: &OsStr,
        attributes: ArchiveItem,
    ) -> Result<FileAttr, Errno> {
        let reserved = self.reserve(|_| Ok(Need::FOR_ENTRY))?;
        let mut state = self.changeable_state()?;
        let inode = self.insert(&mut state, parent, name, attributes)?;
        state.open(inode, true);
        let attributes = state.attributes(inode).ok_or(Errno::ENOENT)?;
        let attributes = attributes.get_file_attributes(inode);
        drop(state);
        if let Err(e) = self.use_reserved(reserved) {
            self.close(inode, true);
            return Err(e);
        }
        Ok(attributes)
    }

    pub fn open(&self, inode: Inode, is_for_writing: bool) -> Result<(), Errno> {
        let mut state = match is_for_writing {
            true => self.changeable_state()?,
            false => self.state_mut(),
        };
        state.attributes(inode).ok_or(Errno::ENOENT)?;
        state.open(inode, is_for_writing);
        Ok(())
    }

    pub fn close(&self, inode: Inode, is_for_writing: bool) {
        let mut state = self.state_mut();
        state.close(inode, is_for_writing);
        state.forget_if_deleted(inode);
        if !state.unsaved.is_empty() || !state.deleted.is_empty() {
            self.save_soon(&mut state);
        }
    }

    pub fn read(&self, inode: Inode, range: Range<u64>, read_at: ReadAt) -> Result<Vec<u8>, Errno> {
        loop {
            let source = self.state().source_of(inode, range.clone())?;
            let data = source.read(&self.archive_file, range.clone(), read_at);
            // the archive can have something else there if the file was moved meanwhile
            if self.state().source(inode)?.move_count == source.move_count {
                return data.map_err(|e| disk::read_error(inode, e));
            }
        }
    }

    /// Write to a file, and reply once there's room for more.
    pub fn write_and_reply(
        self: &Arc<Self>,
        inode: Inode,
        offset: u64,
        data: &[u8],
        reply: impl FnOnce(Result<(), Errno>) + Send + 'static,
    ) {
        self.reply_when_there_is_room(self.write(inode, offset, data), reply);
    }

    /// Reply to a program that has changed the content of a file, once there's room for more.
    pub fn reply_when_there_is_room<T: Send + 'static>(
        self: &Arc<Self>,
        changed: Result<T, Errno>,
        reply: impl FnOnce(Result<T, Errno>) + Send + 'static,
    ) {
        if changed.is_err() || self.backlog.has_room() {
            return reply(changed);
        }
        let changes = Arc::clone(self);
        self.backlog.call_when_there_is_room(move || {
            let error = changes.state().save_error;
            reply(error.map_or(changed, Err));
        });
        let _ = self.requests.send(Request::Save(Urgency::Now));
    }

    fn write(&self, inode: Inode, offset: u64, data: &[u8]) -> Result<(), Errno> {
        self.edit(inode, Edit::Write { offset, data })
    }

    pub fn resize(&self, inode: Inode, size: u64) -> Result<(), Errno> {
        self.edit(inode, Edit::Resize { size })
    }

    /// Empty a file that is being opened. The kernel doesn't take away the setuid bit then, as it does
    /// before writing to a file.
    pub fn empty(&self, inode: Inode, is_by_root: bool) -> Result<(), Errno> {
        self.resize(inode, 0)?;
        let attributes = self.attributes(inode).ok_or(Errno::ENOENT)?;
        let new = NewAttributes {
            mode: Some(without_setuid(attributes.perm).into()),
            ..NewAttributes::default()
        };
        match is_by_root {
            true => Ok(()),
            false => self.change(inode, &new),
        }
    }

    fn edit(&self, inode: Inode, edit: Edit) -> Result<(), Errno> {
        loop {
            let reserved = self.reserve(|state| state.space_for_edit(inode, &edit))?;
            if self.edit_with_space(inode, &edit)? {
                return self.use_reserved(reserved);
            }
            drop(reserved);
            // only what this can't save has to be copied then
            let _ = self.save_everything();
        }
    }

    /// Edit a file, unless the local disk has no space for that anymore. Return whether it had.
    fn edit_with_space(&self, inode: Inode, edit: &Edit) -> Result<bool, Errno> {
        loop {
            let mut state = self.changeable_state()?;
            let mut source = state.source(inode)?;
            let is_shared = source.can_share(edit);
            if is_shared && source.staged.as_ref().is_some_and(Staged::is_in_memory) {
                drop(source); // otherwise the content would be copied
                let item = state.items.get_mut(&inode).ok_or(Errno::ENOENT)?;
                if let Some(staged) = &mut item.staged {
                    staged.write(edit)?;
                }
                self.record_edit(&mut state, inode, edit);
                return Ok(true);
            }
            drop(state);

            // others can go on during the slow part, so check afterwards what they did
            let size_to_stage = source.size_to_stage(edit);
            let shared = source.staged.take_if(|_| is_shared);
            let newly_staged = match &shared {
                Some(staged) => staged.clone().write(edit).map(|()| None),
                None => source
                    .stage(&self.archive_file, &self.staging_area, edit)
                    .map(Some),
            };
            let written_to = match &newly_staged {
                Ok(newly_staged) => newly_staged.as_ref().or(shared.as_ref()),
                Err(_) => shared.as_ref(),
            };
            if written_to.is_none_or(Staged::is_next_to_archive) {
                self.disk_space.use_up(size_to_stage);
            }
            if newly_staged.is_err() && shared.as_ref().is_some_and(Staged::is_full) {
                return Ok(false);
            }
            let mut state = self.changeable_state()?;
            let current = state.source(inode)?;
            let is_same = match &shared {
                Some(shared) => current.can_share(edit) && current.has_file_of(shared),
                None => current.is_same_as(&source),
            };
            drop(current);
            if is_same {
                let newly_staged = newly_staged?;
                if newly_staged.as_ref().is_some_and(Staged::is_in_memory) {
                    self.count_loaded(&mut state, source.size.min(edit.new_size(source.size)));
                }
                drop((source, shared)); // otherwise the list of all edits would be copied
                let item = state.item_mut(inode).ok_or(Errno::ENOENT)?;
                if item.staged.is_none() {
                    item.before_edits = Some(item.current_version());
                }
                if newly_staged.is_some() {
                    item.staged = newly_staged;
                }
                self.record_edit(&mut state, inode, edit);
                return Ok(true);
            }
        }
    }

    fn record_edit(&self, state: &mut State, inode: Inode, edit: &Edit) {
        if let Some(item) = state.items.get_mut(&inode)
            && let Content::File { size, .. } | Content::SparseFile { size, .. } =
                item.attributes.content
        {
            item.attributes.mark_written(edit.new_size(size));
            item.content_version += 1;
            if let Some(staged) = &mut item.staged {
                staged.record(edit, size);
            }
        }
        if let Edit::Write { data, .. } = edit {
            self.count_written(state, data.len() as u64);
        }
        state.mark_changed(inode);
        self.save_soon(state);
    }
}

/// Take away the setuid and setgid bits from a mode as Linux does when a file changes. Without the
/// permission for the group to run it, the setgid bit means something else.
fn without_setuid(mode: u16) -> u16 {
    let (setuid, setgid) = (libc::S_ISUID as u16, libc::S_ISGID as u16);
    match mode & libc::S_IXGRP as u16 {
        0 => mode & !setuid,
        _ => mode & !(setuid | setgid),
    }
}

impl State {
    fn open(&mut self, inode: Inode, is_for_writing: bool) {
        let handles = self.open_files.entry(inode).or_default();
        handles.count += 1;
        handles.for_writing += u32::from(is_for_writing);
    }

    fn close(&mut self, inode: Inode, is_for_writing: bool) {
        if let Entry::Occupied(mut handles) = self.open_files.entry(inode) {
            handles.get_mut().count -= 1;
            handles.get_mut().for_writing -= u32::from(is_for_writing);
            if handles.get().count == 0 {
                handles.remove();
            }
        }
    }

    /// Get an open file that has only one name, and that couldn't be read without the archive.
    fn only_in_archive(&self, parent: Inode, name: &OsStr) -> Option<(Inode, Source)> {
        let inode = self.child(parent, name)?;
        let needs_archive = self.items.get(&inode).is_none_or(Item::needs_archive);
        let is_last_name = self.attributes(inode)?.links == 1;
        if !needs_archive || !is_last_name || !self.open_files.contains_key(&inode) {
            return None;
        }
        let source = self.source(inode).ok()?;
        (source.size <= MOST_COPIED).then_some((inode, source))
    }

    pub fn is_open_for_writing(&self, inode: Inode) -> bool {
        let handles = self.open_files.get(&inode);
        handles.is_some_and(|handles| handles.for_writing > 0)
    }

    /// When to save a file even if it's still open for writing. That's later the more it takes to
    /// copy what hasn't changed, unless at least as much has.
    pub fn open_file_due(&self, inode: Inode, delay: Duration) -> Option<Instant> {
        let since = self.items.get(&inode)?.unsaved_since?;
        let (size, edited) = self.size_to_save(inode);
        let delays = size.saturating_sub(2 * edited) / COPIED_PER_DELAY;
        Some(since + delay * delays.clamp(1, MOST_DELAYS) as u32)
    }

    /// When the first file is due that is open for writing.
    pub fn next_open_file_due(&self, delay: Duration) -> Option<Instant> {
        let left_out = self.items_to_leave_out();
        let unsaved = self.unsaved.iter().copied();
        let open = unsaved.filter(|i| self.is_open_for_writing(*i) && !left_out.contains(i));
        open.filter_map(|inode| self.open_file_due(inode, delay))
            .min()
    }

    /// Get what it takes to read a range of a file, without holding on to the list of all edits.
    fn source_of(&self, inode: Inode, range: Range<u64>) -> Result<Source, Errno> {
        let mut source = self.source(inode)?;
        source.staged = source.staged.map(|staged| staged.part(range));
        Ok(source)
    }

    pub fn source(&self, inode: Inode) -> Result<Source, Errno> {
        let mut source = Source::new(self.attributes(inode).ok_or(Errno::ENOENT)?)?;
        if let Some(item) = self.items.get(&inode) {
            source.staged = item.staged.clone();
            source.version = item.content_version;
            source.move_count = item.move_count;
        }
        Ok(source)
    }
}
