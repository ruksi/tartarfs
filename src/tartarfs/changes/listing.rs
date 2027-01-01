use super::state::State;
use super::Changes;
use crate::inode::Inode;
use fuser::FileAttr;
use std::ffi::OsStr;

impl Changes {
    /// Get a handle to list a directory with.
    pub fn open_directory(&self, inode: Inode) -> u64 {
        let mut state = self.state_mut();
        state.open(inode, false);
        state.last_listing += 1;
        let (listing, last_position) = (state.last_listing, state.last_position);
        // the kernel can have the start from an earlier listing, and only ask for the rest
        state.listings.insert(listing, last_position);
        listing
    }

    pub fn close_directory(&self, inode: Inode, listing: u64) {
        let mut state = self.state_mut();
        state.listings.remove(&listing);
        state.close(inode, false);
        state.forget_if_deleted(inode);
    }

    /// Go through a directory after a position, until told to stop.
    ///
    /// Names that were added after the listing started are left out, as a program that adds one for
    /// each name it gets would otherwise go on forever.
    pub fn list_after(
        &self,
        directory: Inode,
        listing: u64,
        position: u64,
        mut is_full_after: impl FnMut(u64, &FileAttr, &OsStr) -> bool,
    ) {
        if position == 0 {
            let mut state = self.state_mut();
            let last_position = state.last_position;
            state.listings.insert(listing, last_position);
        }

        let state = self.state();
        let mut is_full_after = |position, inode, name| {
            let attributes = state.file_attributes(inode);
            attributes.is_some_and(|attributes| is_full_after(position, &attributes, name))
        };
        let originals = state.original.children(directory);
        let first_added = originals.map_or(0, |originals| originals.len()) as u64;
        let originals = originals
            .and_then(|originals| originals.get_range(position as usize..))
            .into_iter()
            .flatten();
        for (next_position, (name, _)) in (position + 1..).zip(originals) {
            if let Some(inode) = state.child(directory, name)
                && is_full_after(next_position, inode, name)
            {
                return;
            }
        }

        let Some(children) = state.children.get(&directory) else {
            return;
        };
        let last_listed = position.saturating_sub(first_added);
        let last = state.listings.get(&listing).copied().unwrap_or(0);
        for (position, name) in children.positions.range(last_listed + 1..) {
            let is_new = *position > last;
            if is_new || is_full_after(first_added + position, children.added[name].inode, name) {
                return;
            }
        }
    }
}

impl State {
    /// The names that a directory has now, and what they belong to.
    pub fn children(&self, directory: Inode) -> impl Iterator<Item = (&OsStr, Inode)> {
        let originals = self.original.children(directory).into_iter().flatten();
        let originals = originals.map(|(name, _)| name);
        let added = self.children.get(&directory).into_iter();
        let added = added.flat_map(|children| children.positions.values());
        originals
            .chain(added)
            .filter_map(move |name| Some((name.as_os_str(), self.child(directory, name)?)))
    }
}
