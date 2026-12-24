use super::{Place, State};
use crate::inode::Inode;
use fuser::FileType;
use std::collections::{BTreeSet, HashSet};
use std::iter;

impl State {
    /// Find the entries to move to the end so that every program extracts them right, in the
    /// order they should have there.
    ///
    /// Extracting a file changes the time of its directory, and needs permission to write there.
    /// That's why tar programs set the attributes of a directory last, but GNU tar takes the first
    /// entry from elsewhere as a sign that a directory is complete. It also creates some of the
    /// symlinks at the very end, which it's prepared for only if they come after their directory.
    pub fn misplaced_items(&self) -> Vec<Inode> {
        let directories = self.directories_filled_later().into_iter();
        directories
            .flat_map(|directory| iter::once(directory).chain(self.symlinks_in(directory)))
            .collect()
    }

    fn symlinks_in(&self, directory: Inode) -> impl Iterator<Item = Inode> {
        let children = self.children.get(&directory).into_iter();
        let children = children.flat_map(|children| children.names.keys().copied());
        children.filter(|inode| self.items[inode].attributes.file_type() == FileType::Symlink)
    }

    fn directories_filled_later(&self) -> BTreeSet<Inode> {
        let items = self.items.iter();
        let mut entries: Vec<_> = items
            .filter_map(|(inode, item)| Some((item.entry.as_ref()?.start, *inode)))
            .collect();
        entries.sort_unstable();

        let mut open = Vec::new(); // the directories that the last entry is in
        let mut complete = HashSet::new();
        let mut filled_later = BTreeSet::new();
        for (_, inode) in entries {
            let parents: Vec<_> =
                iter::successors(self.parent(inode), |i| self.parent(*i)).collect();
            complete.extend(open.extract_if(.., |directory| !parents.contains(directory)));
            filled_later.extend(parents.iter().filter(|parent| complete.contains(parent)));
            if self.is_directory(inode) {
                open.push(inode);
            }
        }
        filled_later
    }

    fn parent(&self, inode: Inode) -> Option<Inode> {
        match self.items.get(&inode)?.place {
            Place::Added { parent, .. } => Some(parent),
            Place::Original | Place::Deleted => None,
        }
    }
}
