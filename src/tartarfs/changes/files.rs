use super::state::State;
use super::Changes;
use crate::inode::Inode;
use crate::tartarfs::item::{ArchiveItem, Content};
use crate::tartarfs::source::{Data, Source, Staged, MEMORY_LIMIT};
use fuser::{Errno, FileAttr};
use std::collections::hash_map::Entry;
use std::ffi::OsStr;
use std::io;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use tracing::error;

impl Changes {
    /// Add an empty file that is open for writing.
    pub fn create(
        &self,
        parent: Inode,
        name: &OsStr,
        attributes: ArchiveItem,
    ) -> Result<FileAttr, Errno> {
        let mut state = self.changeable_state()?;
        let inode = self.insert(&mut state, parent, name, attributes)?;
        state.open(inode, true);
        let attributes = state.attributes(inode).ok_or(Errno::ENOENT)?;
        Ok(attributes.get_file_attributes(inode))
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

    pub fn read(&self, inode: Inode, range: Range<u64>) -> Result<Vec<u8>, Errno> {
        loop {
            let source = self.state().source(inode)?;
            let data = source.read(&self.archive_file, range.clone());
            // the archive can have something else there if the file was moved meanwhile
            let is_staged = matches!(source.data, Data::Staged(_));
            if is_staged || self.state().has_source(inode, &source) {
                return data.map_err(|e| {
                    error!("Failed to read inode {}: {}", inode.0, e);
                    Errno::EIO
                });
            }
        }
    }

    /// Write to a file, and reply once there's room for more.
    pub fn write_and_reply(
        &self,
        inode: Inode,
        offset: u64,
        data: &[u8],
        reply: impl FnOnce(Result<(), Errno>) + Send + 'static,
    ) {
        let written = self.write(inode, offset, data);
        if written.is_ok() && self.state().has_too_much_unsaved() {
            self.reply_when_saved(None, reply);
        } else {
            reply(written);
        }
    }

    fn write(&self, inode: Inode, offset: u64, data: &[u8]) -> Result<(), Errno> {
        self.edit(inode, Edit::Write { offset, data })
    }

    pub fn resize(&self, inode: Inode, size: u64) -> Result<(), Errno> {
        self.edit(inode, Edit::Resize { size })
    }

    fn edit(&self, inode: Inode, edit: Edit) -> Result<(), Errno> {
        loop {
            let mut state = self.changeable_state()?;
            let source = state.source(inode)?;
            let new_size = edit.new_size(source.size);
            if let Data::Staged(Staged::InMemory(_)) = source.data
                && new_size <= MEMORY_LIMIT
            {
                drop(source); // otherwise the content would be copied
                let item = state.items.get_mut(&inode).ok_or(Errno::ENOENT)?;
                if let Some(staged) = &mut item.staged {
                    edit.apply(staged)?;
                }
                self.mark_edited(&mut state, inode, &edit);
                return Ok(());
            }
            drop(state);

            // others can go on during the slow part, so check afterwards what they did
            let mut staged = match &source.data {
                Data::Staged(staged @ Staged::OnDisk(_)) if new_size >= source.size => {
                    staged.clone()
                }
                _ => source.stage(&self.archive_file, &self.staging_directory, new_size)?,
            };
            edit.apply(&mut staged)?;
            let mut state = self.changeable_state()?;
            if state.has_source(inode, &source) {
                let item = state.item_mut(inode).ok_or(Errno::ENOENT)?;
                if item.staged.is_none() {
                    item.before_edits = Some(item.current_version());
                }
                item.staged = Some(staged);
                self.mark_edited(&mut state, inode, &edit);
                return Ok(());
            }
        }
    }

    fn mark_edited(&self, state: &mut State, inode: Inode, edit: &Edit) {
        if let Some(item) = state.items.get_mut(&inode)
            && let Content::File { size, .. } | Content::SparseFile { size, .. } =
                item.attributes.content
        {
            item.attributes.mark_written(edit.new_size(size));
            item.content_version += 1;
        }
        if let Edit::Write { data, .. } = edit {
            state.written += data.len() as u64;
        }
        state.mark_changed(inode);
        self.save_soon(state);
    }
}

enum Edit<'a> {
    Write { offset: u64, data: &'a [u8] },
    Resize { size: u64 },
}

impl Edit<'_> {
    fn new_size(&self, old_size: u64) -> u64 {
        match self {
            Edit::Write { offset, data } => old_size.max(offset + data.len() as u64),
            Edit::Resize { size } => *size,
        }
    }

    fn apply(&self, staged: &mut Staged) -> io::Result<()> {
        match (staged, self) {
            (Staged::InMemory(content), Edit::Write { offset, data }) => {
                let content = Arc::make_mut(content);
                let start = *offset as usize;
                let end = start + data.len();
                if content.len() < end {
                    content.resize(end, 0);
                }
                content[start..end].copy_from_slice(data);
                Ok(())
            }
            (Staged::InMemory(content), Edit::Resize { size }) => {
                Arc::make_mut(content).resize(*size as usize, 0);
                Ok(())
            }
            (Staged::OnDisk(file), Edit::Write { offset, data }) => {
                file.write_all_at(data, *offset)
            }
            (Staged::OnDisk(file), Edit::Resize { size }) => file.set_len(*size),
        }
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

    pub fn is_open_for_writing(&self, inode: Inode) -> bool {
        let handles = self.open_files.get(&inode);
        handles.is_some_and(|handles| handles.for_writing > 0)
    }

    pub fn source(&self, inode: Inode) -> Result<Source, Errno> {
        let item = self.items.get(&inode);
        let staged = item.and_then(|item| item.staged.clone());
        let source = Source::new(self.attributes(inode).ok_or(Errno::ENOENT)?, staged)?;
        Ok(Source {
            move_count: item.map_or(0, |item| item.move_count),
            ..source
        })
    }

    fn has_source(&self, inode: Inode, source: &Source) -> bool {
        self.source(inode)
            .is_ok_and(|current| current.is_same_as(source))
    }
}
