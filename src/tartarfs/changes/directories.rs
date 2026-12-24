use super::state::State;
use crate::inode::Inode;
use crate::tartarfs::index::ROOT;
use crate::tartarfs::item::Content;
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
        // a directory that moves comes after others, so the ones that it's in have to move too
        let misplaced = self.misplaced_directories().into_iter();
        let with_parents: BTreeSet<_> = misplaced
            .flat_map(|directory| {
                let parents = iter::successors(self.parent(directory), |i| self.parent(*i));
                iter::once(directory).chain(parents.filter(|parent| *parent != ROOT))
            })
            .collect();
        let mut directories: Vec<_> = with_parents.into_iter().collect();
        directories.sort_by_cached_key(|directory| self.path(*directory));
        directories
            .into_iter()
            .flat_map(|directory| iter::once(directory).chain(self.symlinks_in(directory)))
            .collect()
    }

    fn symlinks_in(&self, directory: Inode) -> impl Iterator<Item = Inode> {
        let children = self.children(directory).map(|(_, inode)| inode);
        children.filter(|inode| self.is_symlink(*inode))
    }

    fn is_symlink(&self, inode: Inode) -> bool {
        self.attributes(inode)
            .is_some_and(|item| matches!(item.content, Content::Symlink { .. }))
    }

    /// Find the directories that get more items after others have followed, or that come after a
    /// symlink in them.
    fn misplaced_directories(&self) -> BTreeSet<Inode> {
        let mut misplaced = BTreeSet::new();
        if self.items.is_empty() {
            return misplaced;
        }

        let mut open = Vec::new(); // the directories that the last entry is in
        let mut complete = HashSet::new();
        let mut with_symlinks = HashSet::new();
        let mut last_parent = None;
        let mut entries = self.entries_in_order();
        entries.extend(self.hidden_entries_of_all());
        entries.sort_unstable_by_key(|(entry, _, _)| entry.start);
        for (_, inode, parent) in entries {
            if last_parent != Some(parent) {
                let parents: Vec<_> = iter::successors(parent, |i| self.parent(*i)).collect();
                complete.extend(open.extract_if(.., |directory| !parents.contains(directory)));
                misplaced.extend(parents.iter().filter(|parent| complete.contains(parent)));
            }
            last_parent = Some(parent);
            if self.is_symlink(inode) {
                with_symlinks.extend(parent);
            } else if self.is_directory(inode) {
                misplaced.extend(with_symlinks.get(&inode));
                open.push(inode);
                last_parent = None; // the next one can be in this directory, or right after it
            }
        }
        misplaced
    }
}
