use super::state::State;
use crate::inode::Inode;
use crate::tartarfs::index::{path_inside_archive, Location};
use crate::tartarfs::pax_sparse::path_of;
use crate::tartarfs::skipping_reader::SkippingReader;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use tar::{Archive, Header};

/// The paths where the archive has items that have moved away or been deleted since. An item that
/// takes over one of them could end up hidden by the old entry.
pub struct TakenPaths {
    paths: HashMap<Inode, PathBuf>,
    owners: BTreeMap<PathBuf, Vec<Owner>>,
    moved: HashSet<Inode>,
    has_unknown: bool, // so that any path could be taken
}

struct Owner {
    inode: Inode,
    end: u64,        // of the entry
    is_newest: bool, // of the entries of the item
    is_deleted: bool,
}

/// The entries that the archive has at such paths.
pub struct Moved {
    inode: Inode,
    is_deleted: bool,
    is_readable: bool,
    entry: Option<Location>,
    replaced: Vec<Location>,
}

impl State {
    pub fn moved_items(&self) -> Vec<Moved> {
        let moved = self.moved.iter().filter_map(|inode| {
            let item = self.items.get(inode)?;
            Some(Moved {
                inode: *inode,
                is_deleted: item.is_deleted(),
                is_readable: !item.has_bad_place,
                entry: item.entry.clone(),
                replaced: item.replaced.clone(),
            })
        });
        moved.collect()
    }
}

impl TakenPaths {
    /// The archive can also have leftovers at unknown paths.
    pub fn new(moved: &[Moved], has_leftovers: bool, archive_file: &File) -> io::Result<Self> {
        let mut paths = HashMap::with_capacity(moved.len());
        let mut owners: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for item in moved.iter().filter(|item| item.is_readable) {
            let newest = item.entry.iter().map(|entry| (entry, true));
            let replaced = item.replaced.iter().map(|entry| (entry, false));
            for (entry, is_newest) in newest.chain(replaced) {
                let (path, _) = read_path_and_header(archive_file, entry)?;
                if is_newest {
                    paths.insert(item.inode, path.clone());
                }
                owners.entry(path).or_default().push(Owner {
                    inode: item.inode,
                    end: entry.end,
                    is_newest,
                    is_deleted: item.is_deleted,
                });
            }
        }
        Ok(TakenPaths {
            paths,
            owners,
            moved: moved.iter().map(|item| item.inode).collect(),
            has_unknown: has_leftovers || moved.iter().any(|item| !item.is_readable),
        })
    }

    pub fn is_free_for(&self, path: &Path, inode: Inode) -> bool {
        if self.has_unknown && self.moved.contains(&inode) {
            return false;
        }
        let owners = self.owners.get(path);
        owners.is_none_or(|owners| owners.iter().all(|owner| owner.inode == inode))
    }

    /// The items that lose something for good if another one gets an entry with the path before they
    /// have a new one themselves.
    pub fn owners_hidden_by(
        &self,
        path: &Path,
        inode: Inode,
        is_directory: bool,
    ) -> impl Iterator<Item = Inode> {
        let same = self.owners.get(path).into_iter();
        // directories don't hide what is in them
        let inside = self.owners_inside(path).filter(move |_| !is_directory);
        let owners = same.chain(inside).flatten();
        let others = owners.filter(move |owner| owner.inode != inode && !owner.is_deleted);
        others.map(|owner| owner.inode)
    }

    fn owners_inside(&self, path: &Path) -> impl Iterator<Item = &Vec<Owner>> {
        let after = (Bound::Excluded(path), Bound::Unbounded);
        let after = self.owners.range::<Path, _>(after);
        let inside = after.take_while(move |(other, _)| other.starts_with(path));
        inside.map(|(_, owners)| owners)
    }

    /// Where an entry with the path could be at the earliest, so that no other item hides it.
    /// There's no such place if the entry could be the first to hide an item for good.
    pub fn first_place_for(&self, path: &Path, inode: Inode) -> Option<u64> {
        if self.has_unknown {
            return None;
        }
        let above = path.ancestors().filter_map(|path| self.owners.get(path));
        let owners = above.chain(self.owners_inside(path)).flatten();
        let mut others = owners.filter(|owner| owner.inode != inode);
        others.try_fold(0, |first, owner| {
            let is_needed = owner.is_newest && !owner.is_deleted;
            (!is_needed).then_some(first.max(owner.end))
        })
    }

    /// Note that the archive has an item at its new path.
    pub fn release(&mut self, inode: Inode) -> Option<PathBuf> {
        let path = self.paths.remove(&inode)?;
        let owners = self.owners.get_mut(&path)?;
        let position = owners
            .iter()
            .position(|owner| owner.inode == inode && owner.is_newest)?;
        owners.swap_remove(position);
        if owners.is_empty() {
            self.owners.remove(&path);
        }
        Some(path)
    }
}

pub fn read_path_and_header(
    archive_file: &File,
    entry: &Location,
) -> io::Result<(PathBuf, Header)> {
    let reader = SkippingReader::starting_at(archive_file, entry.start);
    let mut archive = Archive::new(reader);
    match archive.entries()?.next() {
        Some(entry) => {
            let mut entry = entry?;
            let path = path_inside_archive(&path_of(&mut entry)?);
            Ok((path, entry.header().clone()))
        }
        None => Err(io::ErrorKind::InvalidData.into()),
    }
}
