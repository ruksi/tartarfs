use super::state::State;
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

/// The entries that the archive has at such paths.
pub struct Moved {
    inode: Inode,
    entry: Option<Location>,
    replaced: Vec<Location>,
}

impl State {
    pub fn moved_items(&self) -> Vec<Moved> {
        let moved = self.moved.iter().filter_map(|inode| {
            let item = self.items.get(inode)?;
            Some(Moved {
                inode: *inode,
                entry: item.entry.clone(),
                replaced: item.replaced.clone(),
            })
        });
        moved.collect()
    }
}

impl TakenPaths {
    pub fn new(moved: &[Moved], archive_file: &File) -> io::Result<Self> {
        let mut paths = HashMap::with_capacity(moved.len());
        let mut owners: HashMap<_, Vec<_>> = HashMap::with_capacity(moved.len());
        for item in moved {
            for entry in &item.replaced {
                let path = read_path(archive_file, entry)?;
                owners.entry(path).or_default().push(item.inode);
            }
            if let Some(entry) = &item.entry {
                let path = read_path(archive_file, entry)?;
                owners.entry(path.clone()).or_default().push(item.inode);
                paths.insert(item.inode, path);
            }
        }
        Ok(TakenPaths { paths, owners })
    }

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
