use super::item::{link_target, sparse_pieces, ArchiveItem, Children, Content};
use super::skipping_reader::SkippingReader;
use crate::inode::Inode;
use fuser::FileType;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::mem;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use tar::{Archive, Entry, EntryType};
use tracing::debug;

pub const ROOT: Inode = Inode(1);
const BLOCK_SIZE: u64 = 512;

/// The type of an entry that names the whole archive.
pub const VOLUME_LABEL: u8 = b'V';

/// The name of deleted entries that are being erased.
pub const ERASED_LABEL: &str = "erased by tartarfs";

/// Where an entry is in the archive.
#[derive(Clone)]
pub struct Location {
    pub start: u64,
    pub content: u64, // after the header
    pub end: u64,
    pub is_hard_link: bool, // useless without the entry that has the content
}

impl Location {
    pub fn range(&self) -> Range<u64> {
        self.start..self.end
    }

    pub fn size(&self) -> u64 {
        self.end - self.start
    }
}

/// The items of an archive as a tree, where an inode is a position in the list, counted from 1.
pub struct Index {
    items: Vec<ArchiveItem>,
    entries: Vec<Option<Location>>, // the newest one of each item
    links: HashMap<Inode, HashMap<OsString, Location>>, // for more names of files, by directory
    detached: HashSet<Inode>,
    hidden: HashMap<Inode, Vec<Location>>, // older ones that an item is extracted over
    leftovers: Vec<Location>,
    comments: Vec<Range<u64>>, // entries that are about the whole archive
    half_erased: Vec<Location>,
    path_start: Option<&'static str>,
    end: u64,
}

impl Index {
    pub fn from_archive(archive_file: &File) -> io::Result<Self> {
        let mut index = Index {
            items: vec![ArchiveItem {
                links: 1,
                ..ArchiveItem::implied_directory()
            }],
            entries: vec![None],
            links: HashMap::new(),
            detached: HashSet::new(),
            hidden: HashMap::new(),
            leftovers: Vec::new(),
            comments: Vec::new(),
            half_erased: Vec::new(),
            path_start: None,
            end: 0,
        };
        let mut archive = Archive::new(SkippingReader::new(archive_file));
        for entry in archive.entries_with_seek()? {
            let mut entry = entry?;
            let entry_type = entry.header().entry_type();
            let start = mem::replace(&mut index.end, end_of_entry(&entry, archive_file)?);
            let location = Location {
                start,
                content: entry.raw_file_position(),
                end: index.end,
                is_hard_link: entry_type.is_hard_link(),
            };
            if entry_type.as_byte() == VOLUME_LABEL {
                if entry.path()? == Path::new(ERASED_LABEL) {
                    index.half_erased.push(location);
                }
            } else if entry_type.is_pax_global_extensions() {
                index.comments.push(location.range());
            } else {
                refuse_pax_sparse_file(&mut entry)?;
                index.add_entry(&entry, location, archive_file)?;
            }
        }

        // skipping past the end isn't an error, so the last entry can be cut short
        let mut reader = archive.into_inner();
        let ends_with_marker = !reader.is_at_end();
        let end_of_entries = reader.stream_position()?;
        let end_of_file = reader.seek(SeekFrom::End(0))?;
        if end_of_entries > end_of_file {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let end = match ends_with_marker {
            true => end_of_entries - BLOCK_SIZE, // the first empty block has been read
            false => end_of_entries,
        };
        assert_eq!(index.end, end, "entries aren't where they should be");
        Ok(index)
    }

    /// Where the next entry would be in the archive.
    pub fn end(&self) -> u64 {
        self.end
    }

    pub fn comments(&self) -> &[Range<u64>] {
        &self.comments
    }

    /// What paths start with, going by the first one. It's `./` in archives of a whole directory.
    pub fn path_start(&self) -> &'static str {
        let has_root = self.entry(ROOT).is_some();
        self.path_start.unwrap_or(if has_root { "./" } else { "" })
    }

    /// Where erasing entries was interrupted.
    pub fn half_erased(&self) -> &[Location] {
        &self.half_erased
    }

    /// Entries that would get in the way of changes, like hard links that something else is
    /// extracted over.
    pub fn leftovers(&self) -> &[Location] {
        &self.leftovers
    }

    /// Files with hard links that would break if another entry was deleted. Either something else
    /// has the name that the content was archived with, or there are links to other links.
    pub fn detached(&self) -> impl Iterator<Item = Inode> {
        self.detached.iter().copied()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn get(&self, inode: Inode) -> Option<&ArchiveItem> {
        self.items.get((inode.0 as usize).checked_sub(1)?)
    }

    pub fn children(&self, inode: Inode) -> Option<&Children> {
        match &self.get(inode)?.content {
            Content::Directory(children) => Some(children),
            _ => None,
        }
    }

    /// Go through a directory after a position, until told to stop.
    pub fn list_after(
        &self,
        directory: Inode,
        position: u64,
        mut is_full_after: impl FnMut(u64, Inode, FileType, &OsStr) -> bool,
    ) {
        let children = self.children(directory);
        let children = children.and_then(|children| children.get_range(position as usize..));
        for (next_position, (name, inode)) in (position + 1..).zip(children.into_iter().flatten()) {
            let file_type = self.items[inode.0 as usize - 1].file_type();
            if is_full_after(next_position, *inode, file_type, name) {
                break;
            }
        }
    }

    pub fn child(&self, parent: Inode, name: &OsStr) -> Option<Inode> {
        self.children(parent)?.get(name).copied()
    }

    pub fn entry(&self, inode: Inode) -> Option<&Location> {
        self.entries.get(inode.0 as usize - 1)?.as_ref()
    }

    pub fn hidden_entries(&self, inode: Inode) -> &[Location] {
        self.hidden.get(&inode).map_or(&[], |entries| entries)
    }

    pub fn with_hidden_entries(&self) -> impl Iterator<Item = Inode> {
        self.hidden.keys().copied()
    }

    /// The hard link that is behind a name, unless the name came with the content.
    pub fn link(&self, parent: Inode, name: &OsStr) -> Option<&Location> {
        self.links.get(&parent)?.get(name)
    }

    /// All the hard links, and the directories that they are in.
    pub fn links(&self) -> impl Iterator<Item = (Inode, &OsStr, &Location)> {
        self.links.iter().flat_map(|(parent, links)| {
            let links = links.iter();
            links.map(|(name, link)| (*parent, name.as_os_str(), link))
        })
    }

    fn add_entry(
        &mut self,
        entry: &Entry<impl Read>,
        location: Location,
        archive_file: &File,
    ) -> io::Result<()> {
        let path = entry.path()?;
        debug!("Found archive item: {}", path.display());

        let names = names_inside_archive(&path);
        let Some((name, ancestors)) = names.split_last() else {
            self.update_directory(ROOT, ArchiveItem::from_entry(entry, archive_file)?);
            self.set_entry(ROOT, location);
            return Ok(());
        };
        self.path_start.get_or_insert(match path.starts_with(".") {
            true => "./",
            false => "",
        });

        let mut parent = ROOT;
        for ancestor in ancestors {
            parent = self.directory(parent, ancestor);
        }
        if location.is_hard_link {
            let (inode, is_link) = self.find(&link_target(entry)?)?;
            if is_link {
                self.detached.insert(inode);
            }
            self.add_link(parent, name, inode, location);
        } else {
            let item = ArchiveItem::from_entry(entry, archive_file)?;
            let inode = self.insert(parent, name, item);
            self.set_entry(inode, location);
        }
        Ok(())
    }

    fn set_entry(&mut self, inode: Inode, location: Location) {
        if let Some(older) = self.entries[inode.0 as usize - 1].replace(location) {
            self.hidden.entry(inode).or_default().push(older);
        }
    }

    /// Find what a hard link points to, and whether that is another hard link.
    fn find(&self, path: &Path) -> io::Result<(Inode, bool)> {
        let mut is_link = false;
        let mut names = names_inside_archive(path).into_iter();
        let found = names.try_fold(ROOT, |parent, name| {
            is_link = self.link(parent, name).is_some();
            self.child(parent, name)
        });
        let problem = match found {
            Some(inode) if self.children(inode).is_none() => return Ok((inode, is_link)),
            Some(_) => "directory",
            None => "missing",
        };
        let message = format!("a hard link points to {problem} {}", path.display());
        Err(io::Error::new(io::ErrorKind::InvalidData, message))
    }

    /// Find a directory, or add it if the archive hasn't had an entry for it.
    fn directory(&mut self, parent: Inode, name: &OsStr) -> Inode {
        match self.child(parent, name) {
            Some(inode) if self.children(inode).is_some() => inode,
            _ => self.insert(parent, name, ArchiveItem::implied_directory()),
        }
    }

    /// Add an item in place of any older one with the same name, like extracting them in order.
    fn insert(&mut self, parent: Inode, name: &OsStr, item: ArchiveItem) -> Inode {
        if let Content::Directory(_) = item.content
            && let Some(inode) = self.child(parent, name)
            && self.children(inode).is_some()
        {
            self.update_directory(inode, item);
            return inode;
        }

        self.items.push(item);
        self.entries.push(None);
        let inode = Inode(self.items.len() as u64);
        self.add_name(parent, name, inode);
        inode
    }

    fn add_link(&mut self, parent: Inode, name: &OsStr, inode: Inode, link: Location) {
        let is_new = self.child(parent, name) != Some(inode);
        let has_link = self.link(parent, name).is_some();
        if is_new {
            self.add_name(parent, name, inode);
        }
        // GNU tar links a file to itself when it's told to archive the same one twice
        let leftover = match is_new || has_link {
            true => {
                let links = self.links.entry(parent).or_default();
                links.insert(name.to_owned(), link)
            }
            false => Some(link),
        };
        self.leftovers.extend(leftover);
    }

    fn add_name(&mut self, parent: Inode, name: &OsStr, inode: Inode) {
        let Content::Directory(children) = &mut self.get_mut(parent).content else {
            unreachable!("a parent is always a directory");
        };
        let replaced = children.insert(name.to_owned(), inode);
        self.get_mut(inode).links += 1;
        if let Some(replaced) = replaced {
            let links = self.links.get_mut(&parent);
            let link = links.and_then(|links| links.remove(name));
            self.hide(replaced, link, inode);
        }
    }

    /// Take away a name of an item, and of everything in it, that another item has now.
    fn hide(&mut self, replaced: Inode, link: Option<Location>, by: Inode) {
        let mut hidden = Vec::new();
        let mut unlinked = vec![(replaced, link)];
        while let Some((inode, link)) = unlinked.pop() {
            let has_content = link.is_none();
            self.leftovers.extend(link);
            let older = self.hidden.remove(&inode).unwrap_or_default();
            let item = self.get_mut(inode);
            item.links -= 1;
            if item.links > 0 {
                // there's no telling which of the names they are behind
                self.leftovers.extend(older);
                if has_content {
                    self.detached.insert(inode);
                }
                continue;
            }

            hidden.extend(older);
            let entry = self.entries[inode.0 as usize - 1].take();
            match self.detached.remove(&inode) {
                true => self.leftovers.extend(entry),
                false => hidden.extend(entry),
            }
            let mut links = self.links.remove(&inode).unwrap_or_default();
            let children = self.children(inode).into_iter().flatten();
            unlinked.extend(children.map(|(name, child)| (*child, links.remove(name))));
        }
        if !hidden.is_empty() {
            self.hidden.entry(by).or_default().extend(hidden);
        }
    }

    /// Replace everything about a directory except its children.
    fn update_directory(&mut self, inode: Inode, item: ArchiveItem) {
        let directory = self.get_mut(inode);
        *directory = ArchiveItem {
            content: mem::replace(&mut directory.content, Content::Directory(Children::new())),
            links: directory.links,
            ..item
        };
    }

    fn get_mut(&mut self, inode: Inode) -> &mut ArchiveItem {
        &mut self.items[inode.0 as usize - 1]
    }
}

fn end_of_entry(entry: &Entry<impl Read>, archive_file: &File) -> io::Result<u64> {
    let end = match entry.header().entry_type() {
        EntryType::GNUSparse => sparse_pieces(entry, archive_file)?
            .last()
            .map(|piece| piece.offset + piece.length),
        _ => Some(entry.raw_file_position() + entry.size()),
    };
    let end = end.unwrap_or(entry.raw_file_position());
    Ok(end.next_multiple_of(BLOCK_SIZE))
}

/// The tar crate reads these as regular files, with their list of pieces as a part of the content.
fn refuse_pax_sparse_file(entry: &mut Entry<impl Read>) -> io::Result<()> {
    let is_sparse = entry.pax_extensions()?.is_some_and(|extensions| {
        extensions
            .flatten()
            .any(|extension| extension.key_bytes().starts_with(b"GNU.sparse."))
    });
    if is_sparse {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "sparse files in the pax format are not supported",
        ));
    }
    Ok(())
}

/// The path that the names of an item make up.
pub fn path_inside_archive(path: &Path) -> PathBuf {
    names_inside_archive(path).into_iter().collect()
}

/// The names to look a path up by, without what GNU tar leaves out of names unless told not to:
/// a leading `/` and everything up to the last `..`.
pub fn names_inside_archive(path: &Path) -> Vec<&OsStr> {
    let mut names = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => names.push(name),
            Component::ParentDir => names.clear(),
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    names
}
