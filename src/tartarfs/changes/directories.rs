use super::State;
use crate::inode::Inode;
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
        let directories = self.directories_filled_later().into_iter();
        directories
            .flat_map(|directory| iter::once(directory).chain(self.symlinks_in(directory)))
            .collect()
    }

    fn symlinks_in(&self, directory: Inode) -> impl Iterator<Item = Inode> {
        let original = self.original.index.children(directory).into_iter();
        let original = original.flat_map(|children| children.values().copied());
        let added = self.children.get(&directory).into_iter();
        let added = added.flat_map(|children| children.names.keys().copied());
        original.chain(added).filter(|inode| {
            let item = self.attributes(*inode);
            item.is_some_and(|item| matches!(item.content, Content::Symlink { .. }))
        })
    }

    fn directories_filled_later(&self) -> BTreeSet<Inode> {
        let mut filled_later = BTreeSet::new();
        if self.items.is_empty() {
            return filled_later;
        }

        let mut open = Vec::new(); // the directories that the last entry is in
        let mut complete = HashSet::new();
        let mut last_parent = None;
        for inode in self.items_in_archive_order() {
            let parent = self.parent(inode);
            if last_parent != Some(parent) {
                let parents: Vec<_> = iter::successors(parent, |i| self.parent(*i)).collect();
                complete.extend(open.extract_if(.., |directory| !parents.contains(directory)));
                filled_later.extend(parents.iter().filter(|parent| complete.contains(parent)));
            }
            last_parent = Some(parent);
            if self.is_directory(inode) {
                open.push(inode);
                last_parent = None; // the next one can be in this directory, or right after it
            }
        }
        filled_later
    }

    fn items_in_archive_order(&self) -> Vec<Inode> {
        let changed = self.items.iter();
        let changed =
            changed.filter_map(|(inode, item)| Some((item.entry.as_ref()?.start, *inode)));
        let original = (1..=self.original.index.len() as u64).map(Inode);
        let original = original
            .filter(|inode| !self.items.contains_key(inode) && self.original.has(*inode))
            .filter_map(|inode| Some((self.original.index.entry(inode)?.start, inode)));
        let mut entries: Vec<_> = original.chain(changed).collect();
        entries.sort_unstable();
        entries.into_iter().map(|(_, inode)| inode).collect()
    }

    fn parent(&self, inode: Inode) -> Option<Inode> {
        let (parent, _) = self.place(inode)?;
        Some(parent)
    }
}
