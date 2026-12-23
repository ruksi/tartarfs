use super::content::{Source, Staged, MEMORY_LIMIT};
use super::{Additions, Item, State};
use crate::inode::Inode;
use crate::tartarfs::item::{ArchiveItem, Content};
use fuser::{Errno, FileAttr};
use std::ffi::OsStr;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use tracing::error;

impl Additions {
    /// Add an empty file that is open for writing.
    pub fn create(
        &self,
        parent: Inode,
        name: &OsStr,
        attributes: ArchiveItem,
    ) -> Result<FileAttr, Errno> {
        let mut state = self.changeable_state()?;
        let inode = self.insert(&mut state, parent, name, attributes)?;
        let item = state.file_mut(inode)?;
        item.writers = 1;
        Ok(item.attributes.get_file_attributes(inode))
    }

    pub fn open_for_writing(&self, inode: Inode) -> Result<(), Errno> {
        self.changeable_state()?.file_mut(inode)?.writers += 1;
        Ok(())
    }

    pub fn close_after_writing(&self, inode: Inode) -> Result<(), Errno> {
        let mut state = self.state_mut();
        let item = state.file_mut(inode)?;
        item.writers -= 1;
        if item.writers == 0 && state.unsaved.contains(&inode) {
            self.save_soon(&mut state);
        }
        Ok(())
    }

    pub fn read(&self, inode: Inode, range: Range<u64>) -> Result<Vec<u8>, Errno> {
        loop {
            let source = self.state().source(inode)?;
            let (start, end) = (range.start.min(source.size()), range.end.min(source.size()));
            let data = source.read(&self.archive_file, start..end);
            // the archive can have something else there if the file was moved meanwhile
            if source.staged.is_some() || self.state().has_source(inode, &source) {
                return data.map_err(|e| {
                    error!("Failed to read inode {} at {}: {}", inode.0, start, e);
                    Errno::EIO
                });
            }
        }
    }

    pub fn write(&self, inode: Inode, offset: u64, data: &[u8]) -> Result<(), Errno> {
        let end = offset + data.len() as u64;
        loop {
            let mut state = self.changeable_state()?;
            if let Some(Staged::InMemory(content)) = &mut state.file_mut(inode)?.staged
                && end <= MEMORY_LIMIT
            {
                write_in_memory(Arc::make_mut(content), offset as usize, data);
                state.mark_written(inode, end);
                return Ok(());
            }
            let source = state.source(inode)?;
            drop(state);

            // others can go on during the slow parts, so check afterwards what they did
            let staged = match &source.staged {
                Some(Staged::OnDisk(file)) => {
                    file.write_all_at(data, offset)?;
                    None
                }
                _ => Some(source.stage(&self.archive_file, &self.staging_directory, end)?),
            };
            let mut state = self.changeable_state()?;
            if state.has_source(inode, &source) {
                if staged.is_none() {
                    state.mark_written(inode, end);
                    return Ok(());
                }
                state.file_mut(inode)?.staged = staged;
            }
        }
    }
}

impl State {
    fn file_mut(&mut self, inode: Inode) -> Result<&mut Item, Errno> {
        // what the archive had when it was mounted isn't here, and never changes
        self.items.get_mut(&inode).ok_or(Errno::EPERM)
    }

    pub fn source(&self, inode: Inode) -> Result<Source, Errno> {
        let item = self.items.get(&inode).ok_or(Errno::ENOENT)?;
        match item.attributes.content {
            Content::File { size, offset } => Ok(Source {
                staged: item.staged.clone(),
                location: offset..offset + size,
            }),
            Content::Directory(_) => Err(Errno::EISDIR),
            _ => Err(Errno::EINVAL),
        }
    }

    fn has_source(&self, inode: Inode, source: &Source) -> bool {
        self.source(inode)
            .is_ok_and(|current| current.is_same_as(source))
    }

    fn mark_written(&mut self, inode: Inode, end: u64) {
        if let Some(item) = self.items.get_mut(&inode) {
            item.attributes.mark_written(end);
        }
        self.mark_changed(inode);
    }
}

fn write_in_memory(content: &mut Vec<u8>, start: usize, data: &[u8]) {
    let end = start + data.len();
    if content.len() < end {
        content.resize(end, 0);
    }
    content[start..end].copy_from_slice(data);
}
