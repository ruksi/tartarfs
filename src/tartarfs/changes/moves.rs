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
    owners: HashMap<PathBuf, Vec<Inode>>,
}

impl Changes {
    pub fn taken_paths(&self) -> io::Result<TakenPaths> {
        let state = self.state();
        let moved = state.moved.iter().filter_map(|inode| {
            let item = state.items.get(inode)?;
            Some((*inode, item.entry.clone(), item.replaced.clone()))
        });
        let moved: Vec<_> = moved.collect();
        drop(state);

        let mut paths = HashMap::with_capacity(moved.len());
        let mut owners: HashMap<_, Vec<_>> = HashMap::with_capacity(moved.len());
        for (inode, entry, replaced) in moved {
            for entry in &replaced {
                let path = read_path(&self.archive_file, entry)?;
                owners.entry(path).or_default().push(inode);
            }
            if let Some(entry) = entry {
                let path = read_path(&self.archive_file, &entry)?;
                owners.entry(path.clone()).or_default().push(inode);
                paths.insert(inode, path);
            }
        }
        Ok(TakenPaths { paths, owners })
    }
}

impl TakenPaths {
    pub fn is_free_for(&self, path: &Path, inode: Inode) -> bool {
        let owners = self.owners.get(path);
        owners.is_none_or(|owners| owners.iter().all(|owner| *owner == inode))
    }

    /// Note that the archive has an item at its new path.
    pub fn release(&mut self, inode: Inode) -> Option<PathBuf> {
        let path = self.paths.remove(&inode)?;
        let owners = self.owners.get_mut(&path)?;
        let position = owners.iter().position(|owner| *owner == inode)?;
        owners.swap_remove(position);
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
