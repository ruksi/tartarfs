use super::changes::{encode_other_version, is_placeholder, is_postponed, repeat_directory};
use super::global_records::GlobalRecords;
use super::item::{link_target, sparse_pieces, ArchiveItem, Children, Content};
use super::pax_sparse::{path_of, PaxSparseFile};
use super::skipping_reader::SkippingReader;
use crate::inode::Inode;
use fuser::FileAttr;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::mem;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tar::{Archive, Entry, EntryType};
use tracing::debug;

pub const ROOT: Inode = Inode(1);
const BLOCK_SIZE: u64 = 512;

/// The type of an entry that names the whole archive.
pub const VOLUME_LABEL: u8 = b'V';

/// How many symlinks can lead from one to another, which is as many as Linux follows.
const MOST_SYMLINKS: usize = 40;

/// The longest name that Linux takes from a FUSE filesystem, in bytes. It doesn't list a directory
/// at all that has a longer one.
pub const LONGEST_LISTED_NAME: usize = 1024;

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

/// Headers that tartarfs has put between comments, by the entry that each is another version of.
#[derive(Default)]
struct Separators {
    of_names: HashMap<(Inode, OsString), Vec<Location>>,
    of_directories: HashMap<Inode, Vec<Location>>,
}

/// What paths have before the names in them, like `/` or `./`.
#[derive(Default)]
struct PathStarts {
    first: Option<Arc<[u8]>>,
    of_root: Option<Arc<[u8]>>,
    others: HashMap<OsString, Arc<[u8]>>, // by the first name, for the ones that differ
}

/// What a hard link points to.
struct LinkTarget {
    inode: Inode,
    is_link: bool,
    is_behind_symlink: bool,
}

/// The items of an archive as a tree, where an inode is a position in the list, counted from 1.
pub struct Index {
    items: Vec<ArchiveItem>,
    entries: Vec<Option<Location>>, // the newest one of each item
    links: HashMap<Inode, HashMap<OsString, Location>>, // for more names of files, by directory
    detached: HashSet<Inode>,
    hidden: HashMap<Inode, Vec<Location>>, // older ones that an item is extracted over
    leftovers: Vec<Location>,
    unfit: HashMap<u64, (Inode, OsString)>, // names of entries to replace, by where they start
    comments: Vec<Range<u64>>,              // entries that are about the whole archive
    global_records: Arc<GlobalRecords>,
    half_erased: Vec<Location>,
    placeholders: HashMap<Inode, Location>, // that have an inode as nothing has replaced them yet
    postponed: HashSet<Inode>,              // whose entries tartarfs was going to erase
    separators: Separators,
    path_starts: PathStarts,
    has_broken_links: bool,
    has_unlisted_names: bool,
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
            unfit: HashMap::new(),
            comments: Vec::new(),
            global_records: Arc::default(),
            half_erased: Vec::new(),
            placeholders: HashMap::new(),
            postponed: HashSet::new(),
            separators: Separators::default(),
            path_starts: PathStarts::default(),
            has_broken_links: false,
            has_unlisted_names: false,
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
                let global_records = Arc::make_mut(&mut index.global_records);
                global_records.add(&mut entry, &location, archive_file)?;
                index.comments.push(location.range());
            } else {
                index.add_entry(&mut entry, location, archive_file)?;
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

    /// The attributes that some of those give to all entries after them.
    pub fn global_records(&self) -> &Arc<GlobalRecords> {
        &self.global_records
    }

    /// What the archive has before a path inside it, going by others with the same first name or else
    /// by the first one. It's `./` in archives of a whole directory.
    pub fn path_start(&self, path: &Path) -> Arc<[u8]> {
        let PathStarts {
            first,
            of_root,
            others,
        } = &self.path_starts;
        let first = first.as_ref().or(of_root.as_ref());
        let start = match path.iter().next() {
            Some(name) => others.get(name).or(first),
            None => of_root.as_ref().or(first),
        };
        start.cloned().unwrap_or_default()
    }

    /// Whether there are hard links to something else than a file.
    pub fn has_broken_links(&self) -> bool {
        self.has_broken_links
    }

    /// Whether there are names that are too long to list.
    pub fn has_unlisted_names(&self) -> bool {
        self.has_unlisted_names
    }

    /// Where erasing entries was interrupted.
    pub fn half_erased(&self) -> &[Location] {
        &self.half_erased
    }

    /// Entries that would get in the way of changes, like hard links that something else is
    /// extracted over or whose file is missing, and older versions at a path through a symlink.
    pub fn leftovers(&self) -> impl Iterator<Item = &Location> {
        let unneeded = self.separators().filter(|(_, later)| later.is_none());
        self.leftovers
            .iter()
            .chain(unneeded.map(|(entry, _)| entry))
    }

    /// Headers that tartarfs has put between comments, and the entry that each is another version
    /// of. There's none if something else has replaced that.
    pub fn separators(&self) -> impl Iterator<Item = (&Location, Option<&Location>)> {
        let of_names = self
            .separators
            .of_names
            .iter()
            .map(|((parent, name), entries)| {
                let content = self
                    .child(*parent, name)
                    .and_then(|inode| self.entry(inode));
                (entries, self.link(*parent, name).or(content))
            });
        let of_directories = self.separators.of_directories.iter();
        let of_directories = of_directories.map(|(inode, entries)| (entries, self.entry(*inode)));
        let separators = of_names.chain(of_directories);
        separators.flat_map(|(entries, later)| entries.iter().map(move |entry| (entry, later)))
    }

    /// Files with hard links that would break if another entry was deleted. Either something else
    /// has the name that the content was archived with, or there are links to other links.
    pub fn detached(&self) -> impl Iterator<Item = Inode> {
        self.detached.iter().copied()
    }

    /// The names whose entries would break or be in the way once something else changes. They have a
    /// path through a symlink, or are hard links with content, which a new header has no size for.
    pub fn unfit(&self) -> impl Iterator<Item = (Inode, Inode, &OsStr)> {
        self.unfit.iter().filter_map(|(start, (parent, name))| {
            let inode = self.child(*parent, name)?;
            let entry = self.link(*parent, name).or(self.entry(inode))?;
            (entry.start == *start).then_some((inode, *parent, name.as_os_str()))
        })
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
        mut is_full_after: impl FnMut(u64, &FileAttr, &OsStr) -> bool,
    ) {
        let children = self.children(directory);
        let children = children.and_then(|children| children.get_range(position as usize..));
        for (next_position, (name, inode)) in (position + 1..).zip(children.into_iter().flatten()) {
            let item = &self.items[inode.0 as usize - 1];
            if is_full_after(next_position, &item.get_file_attributes(*inode), name) {
                break;
            }
        }
    }

    pub fn child(&self, parent: Inode, name: &OsStr) -> Option<Inode> {
        self.children(parent)?.get(name).copied()
    }

    /// Get the directory that everything in the archive is in, if there is one.
    pub fn top_directory(&self) -> Option<Inode> {
        let mut children = self.children(ROOT)?.into_iter();
        let (_, inode) = children.next().filter(|_| children.next().is_none())?;
        self.children(*inode).map(|_| *inode)
    }

    pub fn find_directory(&self, path: &Path) -> Option<Inode> {
        let mut names = names_inside_archive(path).into_iter();
        let inode = names.try_fold(ROOT, |parent, name| self.child(parent, name))?;
        self.children(inode).map(|_| inode)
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
        entry: &mut Entry<impl Read>,
        location: Location,
        archive_file: &File,
    ) -> io::Result<()> {
        let sparse_file = PaxSparseFile::read(entry, archive_file)?;
        let path = path_of(entry)?;
        debug!("Found archive item: {}", path.display());

        let names = names_inside_archive(&path);
        self.add_path_start(&path, names.first().copied());
        let Some((name, ancestors)) = names.split_last() else {
            let item = self.read_item(entry, &location, archive_file)?;
            return self.add_directory(ROOT, item, location, entry, archive_file);
        };

        let target = match location.is_hard_link {
            true => Some(link_target(entry)?),
            false => None,
        };
        // the directories that a broken link is in would go away with it, so don't add them
        if target
            .as_ref()
            .is_some_and(|path| self.find(path).is_none())
        {
            self.leave_out(location);
            return Ok(());
        }
        let mut parent = ROOT;
        let mut is_unfit = location.is_hard_link && location.content < location.end;
        for ancestor in ancestors {
            let (directory, is_behind_symlink) = match self.directory_behind(parent, ancestor) {
                Some(found) => found,
                None => (self.directory(parent, ancestor), false),
            };
            parent = directory;
            is_unfit |= is_behind_symlink;
        }
        let target = match target {
            Some(path) => {
                let Some(target) = self.find(&path) else {
                    self.leave_out(location); // as it's inside what it points to
                    return Ok(());
                };
                is_unfit |= target.is_behind_symlink;
                Some(target)
            }
            None => None,
        };
        if is_unfit {
            let name = (parent, name.to_os_string());
            self.unfit.insert(location.start, name);
        }
        if let Some(LinkTarget { inode, is_link, .. }) = target {
            if is_link {
                self.detached.insert(inode);
            }
            // tartarfs has no links to its placeholders, so this file only looks like one
            self.placeholders.remove(&inode);
            self.take_leftover(parent, name);
            self.add_link(parent, name, inode, location);
            return Ok(());
        }

        let mut item = self.read_item(entry, &location, archive_file)?;
        if let Some(PaxSparseFile { size, pieces }) = sparse_file {
            let pieces = pieces.into();
            item.content = Content::SparseFile { size, pieces };
        }
        if let Content::Directory(_) = item.content {
            self.take_leftover(parent, name);
            let inode = self.directory(parent, name);
            return self.add_directory(inode, item, location, entry, archive_file);
        }
        self.take_leftover(parent, name);
        let inode = self.insert(parent, name, item);
        if is_postponed(entry.header()) {
            self.postponed.insert(inode);
        } else if location.content - location.start == BLOCK_SIZE && is_placeholder(entry.header())
        {
            self.placeholders.insert(inode, location.clone());
        }
        self.entries[inode.0 as usize - 1] = Some(location);
        Ok(())
    }

    fn read_item(
        &self,
        entry: &mut Entry<impl Read>,
        location: &Location,
        archive_file: &File,
    ) -> io::Result<ArchiveItem> {
        let item = ArchiveItem::from_entry(entry, archive_file)?;
        let global = self.global_records.attributes_for(entry, location.start)?;
        let number = |key| global.number(key)?.try_into().ok();
        let mtime = global.mtime().unwrap_or(item.mtime);
        Ok(ArchiveItem {
            uid: number("uid").unwrap_or(item.uid),
            gid: number("gid").unwrap_or(item.gid),
            atime: mtime,
            mtime,
            ctime: mtime,
            ..item
        })
    }

    fn add_path_start(&mut self, path: &Path, first_name: Option<&OsStr>) {
        let start = path_start(path);
        let Some(name) = first_name else {
            let start = match start {
                b"" => b"./"[..].into(),
                start if start.ends_with(b"/") => start.into(),
                start => [start, b"/"].concat().into(),
            };
            self.path_starts.of_root = Some(start);
            return;
        };
        let first = self.path_starts.first.get_or_insert_with(|| start.into());
        if **first != *start && self.child(ROOT, name).is_none() {
            let others = &mut self.path_starts.others;
            others.insert(name.to_owned(), start.into());
        }
    }

    /// Set aside what tartarfs has left before another version of a file. If it has content, that was
    /// being erased or going to be.
    fn take_leftover(&mut self, parent: Inode, name: &OsStr) {
        let Some(inode) = self.child(parent, name) else {
            return;
        };
        if self.get(inode).is_none_or(|item| item.links > 1) {
            return;
        }
        if self.postponed.remove(&inode) {
            let hidden = self.hidden.remove(&inode).into_iter().flatten();
            let entry = self.entries[inode.0 as usize - 1].take();
            self.half_erased.extend(hidden.chain(entry));
        }
        if let Some(placeholder) = self.placeholders.remove(&inode) {
            self.entries[inode.0 as usize - 1] = None;
            if placeholder.end > placeholder.content {
                self.half_erased.push(placeholder);
            } else {
                let key = (parent, name.to_owned());
                self.separators
                    .of_names
                    .entry(key)
                    .or_default()
                    .push(placeholder);
            }
        }
    }

    /// Add the entry of a directory, unless it's one that tartarfs has repeated.
    fn add_directory(
        &mut self,
        inode: Inode,
        item: ArchiveItem,
        location: Location,
        entry: &mut Entry<impl Read>,
        archive_file: &File,
    ) -> io::Result<()> {
        let older = self.entry(inode).cloned();
        let mut separator = None;
        let global_records = &self.global_records;
        // the same header says something else after records for the whole archive
        let can_repeat = |older: &&Location| global_records.last_start() < Some(older.start);
        if let Some(older) = older.as_ref().filter(can_repeat) {
            if location.size() == BLOCK_SIZE
                && repeat_directory(older, archive_file, global_records)?.as_deref()
                    == Some(entry.header().as_bytes())
            {
                separator = Some(location.clone());
            } else if older.size() == BLOCK_SIZE
                && encode_other_version(entry, 0, global_records)
                    == Some(read_block(older, archive_file)?)
            {
                separator = Some(older.clone());
            }
        }
        let is_older_better = separator
            .as_ref()
            .is_some_and(|s| s.start == location.start);
        match separator {
            Some(separator) => {
                let separators = self.separators.of_directories.entry(inode);
                separators.or_default().push(separator);
            }
            None => {
                self.hide_entries(inode, older);
            }
        }
        if !is_older_better {
            self.update_directory(inode, item);
            self.entries[inode.0 as usize - 1] = Some(location);
        }
        Ok(())
    }

    fn leave_out(&mut self, broken_link: Location) {
        self.has_broken_links = true;
        self.leftovers.push(broken_link);
    }

    /// Find the file that a hard link points to.
    fn find(&self, path: &Path) -> Option<LinkTarget> {
        let names = names_inside_archive(path);
        let (name, ancestors) = names.split_last()?;
        let mut parent = ROOT;
        let mut is_behind_symlink = false;
        for ancestor in ancestors {
            let (directory, is_behind) = self.directory_behind(parent, ancestor)?;
            parent = directory;
            is_behind_symlink |= is_behind;
        }
        let inode = self.child(parent, name)?;
        self.children(inode).is_none().then(|| LinkTarget {
            inode,
            is_link: self.link(parent, name).is_some(),
            is_behind_symlink,
        })
    }

    /// Find the directory that a name leads to, and whether that's through a symlink.
    fn directory_behind(&self, parent: Inode, name: &OsStr) -> Option<(Inode, bool)> {
        let inode = self.child(parent, name)?;
        if self.children(inode).is_some() {
            return Some((inode, false));
        }
        let mut symlinks_left = MOST_SYMLINKS;
        let directory = self.follow(parent, inode, &mut symlinks_left)?;
        Some((directory, true))
    }

    /// Find the directory that a symlink points to. Like GNU tar, don't go anywhere above or outside.
    fn follow(&self, parent: Inode, symlink: Inode, symlinks_left: &mut usize) -> Option<Inode> {
        let Content::Symlink { target } = &self.get(symlink)?.content else {
            return None;
        };
        *symlinks_left = symlinks_left.checked_sub(1)?;
        let mut components = Path::new(target).components();
        components.try_fold(parent, |parent, component| match component {
            Component::Normal(name) => {
                let inode = self.child(parent, name)?;
                match self.children(inode) {
                    Some(_) => Some(inode),
                    None => self.follow(parent, inode, symlinks_left),
                }
            }
            Component::CurDir => Some(parent),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => None,
        })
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
        self.has_unlisted_names |= name.len() > LONGEST_LISTED_NAME;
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
        self.hide_entries(by, hidden);
    }

    /// Note that an item is extracted over older entries.
    fn hide_entries(&mut self, by: Inode, entries: impl IntoIterator<Item = Location>) {
        for entry in entries {
            match self.unfit.contains_key(&entry.start) {
                true => self.leftovers.push(entry),
                false => self.hidden.entry(by).or_default().push(entry),
            }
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

fn read_block(entry: &Location, archive_file: &File) -> io::Result<Vec<u8>> {
    let mut block = vec![0; BLOCK_SIZE as usize];
    archive_file.read_exact_at(&mut block, entry.start)?;
    Ok(block)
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

/// What a path has before the names that it's looked up by.
fn path_start(path: &Path) -> &[u8] {
    let path = path.as_os_str().as_bytes();
    let mut position = 0;
    let mut start = None;
    for part in path.split(|byte| *byte == b'/') {
        match part {
            b".." => start = None,
            b"" | b"." => {}
            _ => start = start.or(Some(position)),
        }
        position += part.len() + 1;
    }
    &path[..start.unwrap_or(path.len())]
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
