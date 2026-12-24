use super::Changes;
use crate::inode::Inode;
use crate::tartarfs::index::{path_inside_archive, Location};
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use tar::Archive;

/// The paths where the archive has items that have moved away or been deleted since. An item that
/// takes over one of them could end up hidden by the old entry.
pub struct TakenPaths {
    paths: HashMap<Inode, PathBuf>,
    owners: HashMap<PathBuf, usize>,
}

impl Changes {
    pub fn taken_paths(&self) -> io::Result<TakenPaths> {
        let state = self.state();
        let moved = state.moved.iter().filter_map(|inode| {
            let entry = state.items.get(inode)?.entry.clone()?;
            Some((*inode, entry))
        });
        let moved: Vec<_> = moved.collect();
        drop(state);

        let mut paths = HashMap::with_capacity(moved.len());
        let mut owners = HashMap::with_capacity(moved.len());
        for (inode, entry) in moved {
            let path = read_path(&self.archive_file, &entry)?;
            *owners.entry(path.clone()).or_default() += 1;
            paths.insert(inode, path);
        }
        Ok(TakenPaths { paths, owners })
    }
}

impl TakenPaths {
    pub fn is_free_for(&self, path: &Path, inode: Inode) -> bool {
        let is_own = self.paths.get(&inode).is_some_and(|own| own == path);
        self.owners.get(path).copied().unwrap_or(0) <= usize::from(is_own)
    }

    /// Note that the archive has an item at its new path.
    pub fn release(&mut self, inode: Inode) -> Option<PathBuf> {
        let path = self.paths.remove(&inode)?;
        *self.owners.get_mut(&path)? -= 1;
        Some(path)
    }
}

fn read_path(archive_file: &File, entry: &Location) -> io::Result<PathBuf> {
    let mut header = vec![0; (entry.content - entry.start) as usize];
    archive_file.read_exact_at(&mut header, entry.start)?;
    let mut archive = Archive::new(&header[..]);
    match archive.entries()?.next() {
        Some(entry) => Ok(path_inside_archive(&entry?.path()?)),
        None => Err(io::ErrorKind::InvalidData.into()),
    }
}
