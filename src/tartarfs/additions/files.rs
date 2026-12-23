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
            let state = self.state();
            let item = state.items.get(&inode).ok_or(Errno::ENOENT)?;
            let location = item.location()?;
            let size = location.end - location.start;
            let (start, end) = (range.start.min(size), range.end.min(size));
            if let Some(content) = &item.staged {
                return Ok(content[start as usize..end as usize].to_vec());
            }
            drop(state);

            let data = self.read_archive(location.start + start..location.start + end);
            // another thread can have moved the file meanwhile
            if self.state().saved_location(inode) == Some(location) {
                return data;
            }
        }
    }

    pub fn write(&self, inode: Inode, offset: u64, data: &[u8]) -> Result<(), Errno> {
        loop {
            let mut state = self.changeable_state()?;
            let item = state.file_mut(inode)?;
            if let Some(content) = &mut item.staged {
                let content = Arc::make_mut(content);
                let start = offset as usize;
                let end = start + data.len();
                if content.len() < end {
                    content.resize(end, 0);
                }
                content[start..end].copy_from_slice(data);
                item.attributes.mark_written(content.len() as u64);
                state.mark_changed(inode);
                return Ok(());
            }

            let location = item.location()?;
            drop(state);
            let content = self.read_archive(location.clone())?;
            let mut state = self.changeable_state()?;
            if state.saved_location(inode) == Some(location) {
                state.file_mut(inode)?.staged = Some(Arc::new(content));
            }
        }
    }

    fn read_archive(&self, range: Range<u64>) -> Result<Vec<u8>, Errno> {
        let mut data = vec![0; (range.end - range.start) as usize];
        match self.archive_file.read_exact_at(&mut data, range.start) {
            Ok(()) => Ok(data),
            Err(e) => {
                error!("Failed to read the archive at {}: {}", range.start, e);
                Err(Errno::EIO)
            }
        }
    }
}

impl State {
    fn file_mut(&mut self, inode: Inode) -> Result<&mut Item, Errno> {
        // what the archive had when it was mounted isn't here, and never changes
        self.items.get_mut(&inode).ok_or(Errno::EPERM)
    }

    /// Where the archive has the newest content of a file.
    fn saved_location(&self, inode: Inode) -> Option<Range<u64>> {
        let item = self.items.get(&inode)?;
        match item.staged {
            Some(_) => None,
            None => item.location().ok(),
        }
    }
}

impl Item {
    fn location(&self) -> Result<Range<u64>, Errno> {
        match self.attributes.content {
            Content::File { size, offset } => Ok(offset..offset + size),
            Content::Directory(_) => Err(Errno::EISDIR),
            _ => Err(Errno::EINVAL),
        }
    }
}
