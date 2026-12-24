use super::state::State;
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
        let children = self.children(directory).map(|(_, inode)| inode);
        children.filter(|inode| {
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
        for (inode, parent) in self.items_in_archive_order() {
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

    /// The items and the directories that they are in, where files can be in many of them.
    fn items_in_archive_order(&self) -> Vec<(Inode, Option<Inode>)> {
        let original = self.original.entries();
        let original = original
            .filter(|(inode, _, _)| !self.items.contains_key(inode))
            .map(|(inode, parent, entry)| (entry.start, inode, parent));
        let changed = self.items.iter().flat_map(|(inode, item)| {
            let content = item.entry.iter();
            let content = content.map(|entry| (entry.start, *inode, self.parent(*inode)));
            let links = item.names.iter().filter_map(|name| {
                let link = name.link.as_ref()?;
                Some((link.start, *inode, Some(name.parent)))
            });
            content.chain(links)
        });
        let mut entries: Vec<_> = original.chain(changed).collect();
        entries.sort_unstable();
        let items = entries.into_iter();
        items.map(|(_, inode, parent)| (inode, parent)).collect()
    }
}
