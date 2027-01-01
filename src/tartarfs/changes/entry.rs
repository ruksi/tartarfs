use super::records::{Changed, Records};
use crate::tartarfs::disk;
use crate::tartarfs::exact_time::{
    exact_mtime, has_rounded_mtime, mtime_of_header, record_of_time, set_exact_mtime,
};
use crate::tartarfs::global_records::GlobalRecords;
use crate::tartarfs::index::{Location, VOLUME_LABEL};
use crate::tartarfs::item::{ArchiveItem, Content};
use crate::tartarfs::pax_sparse::{path_for_others, path_of, NAME_KEY};
use crate::tartarfs::skipping_reader::SkippingReader;
use fuser::FileType;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::time::SystemTime;
use tar::{Archive, Entry, EntryType, Header};

pub const BLOCK_SIZE: usize = 512;

/// The largest that every version of libarchive reads.
pub const MAX_COMMENT_SIZE: u64 = 1024 * 1024;

/// The mode of headers that something else is extracted over.
const PLACEHOLDER_MODE: u32 = 0o600;

const NAME_SIZE: usize = 100;
const PREFIX_SIZE: usize = 155;

/// What GNU tar calls the entries for long names.
const LONG_NAME: &[u8] = b"././@LongLink";

/// The header of a volume label, which GNU tar skips whatever its content is. Other programs don't,
/// so before the end of an archive, it's only for the time that erasing something takes, and only
/// if no other header would do.
pub fn encode_label(name: &str, size: u64) -> io::Result<Vec<u8>> {
    let header = skipped_header(EntryType::new(VOLUME_LABEL), name, size)?;
    Ok(header.as_bytes().to_vec())
}

/// How many other records there can be in an entry with a comment.
pub const MAX_RECORDS_SIZE: usize = BLOCK_SIZE - "1048576 comment=?\n".len();

/// The start of an entry with a comment on the whole archive, like the one that `git archive`
/// writes, after other records. The rest of the text can be anything that ends with a newline.
pub fn encode_comment(size: u64, records: &[u8]) -> io::Result<Vec<u8>> {
    let text_size = size - BLOCK_SIZE as u64;
    let header = skipped_header(EntryType::XGlobalHeader, "pax_global_header", size)?;
    let mut comment = header.as_bytes().to_vec();
    if text_size > 0 {
        comment.extend(records);
        let text_size = text_size - records.len() as u64;
        comment.extend(format!("{text_size} comment=").bytes());
    }
    Ok(comment)
}

/// A header that has no effect anywhere before another entry, which is extracted over it, with room
/// for content that isn't used. One for a directory has no effect after it either. There's none for
/// some types, as Python can't extract them over anything.
pub fn encode_other_version(
    entry: &mut Entry<impl Read>,
    content_size: u64,
    global_records: &GlobalRecords,
) -> Option<Vec<u8>> {
    let needs_records = needs_records(entry, global_records);
    let path = path_of(entry).ok()?.into_os_string().into_vec();
    let mut header = Header::new_ustar();
    match entry.header().entry_type() {
        EntryType::Regular | EntryType::GNUSparse | EntryType::Symlink | EntryType::Link
            if !path.ends_with(b"/") =>
        {
            header.set_entry_type(EntryType::Regular);
            header.set_mode(PLACEHOLDER_MODE);
            header.set_uid(0);
            header.set_gid(0);
            header.set_mtime(0);
        }
        EntryType::Directory
            if content_size == 0 && !needs_records && can_come_twice(entry.header()) =>
        {
            header.set_entry_type(EntryType::Directory);
            copy_attributes(entry.header(), &mut header);
        }
        _ => return None,
    }

    let (prefix, name) = split_path(&path)?;
    let ustar = header.as_ustar_mut()?;
    ustar.prefix[..prefix.len()].copy_from_slice(prefix);
    ustar.name[..name.len()].copy_from_slice(name);
    header.set_size(content_size);
    header.set_cksum();
    Some(header.as_bytes().to_vec())
}

/// The header to have a directory in the archive again with, unless other programs would extract it
/// wrong then.
pub fn repeat_directory(
    entry: &Location,
    archive_file: &File,
    global_records: &GlobalRecords,
) -> io::Result<Option<Vec<u8>>> {
    let mut archive = Archive::new(SkippingReader::starting_at(archive_file, entry.start));
    let directory = archive.entries_with_seek()?.next().transpose()?;
    Ok(directory.and_then(|mut directory| encode_other_version(&mut directory, 0, global_records)))
}

/// Whether an entry has attributes that a header alone can't have, like an owner whose number doesn't
/// fit in it.
fn needs_records(entry: &mut Entry<impl Read>, global_records: &GlobalRecords) -> bool {
    let records = entry.pax_extensions().ok().flatten().into_iter().flatten();
    let mut keys = records.flatten().map(|record| record.key_bytes());
    let needed: Vec<_> = global_records.attributes().chain(["uid", "gid"]).collect();
    keys.any(|key| needed.iter().any(|needed| key == needed.as_bytes()))
}

/// Whether a header is like the ones that tartarfs writes before other versions of files.
pub fn is_placeholder(header: &Header) -> bool {
    let is_from_start_of_time = header.mtime().is_ok_and(|time| time == 0);
    let is_for_root = header.uid().ok() == Some(0) && header.gid().ok() == Some(0);
    let is_ustar = header.as_ustar().is_some() && owner_names(header) == Default::default();
    header.entry_type() == EntryType::Regular
        && header.mode().ok() == Some(PLACEHOLDER_MODE)
        && is_from_start_of_time
        && is_for_root
        && is_ustar
}

/// Have another version of a directory with the attributes of a new header.
pub fn update_other_version(other: &mut Header, new: &Header) {
    copy_attributes(new, other);
    other.set_cksum();
}

/// Whether an archive can have a directory more than once, as GNU tar can't add anything to one that
/// it has made read-only already.
pub fn can_come_twice(directory: &Header) -> bool {
    directory.mode().is_ok_and(|mode| mode & 0o300 == 0o300)
}

fn copy_attributes(from: &Header, to: &mut Header) {
    let (old, new) = (from.as_old(), to.as_old_mut());
    new.mode = old.mode;
    new.uid = old.uid;
    new.gid = old.gid;
    new.mtime = old.mtime;
    if let Some(mtime) = exact_mtime(from) {
        set_exact_mtime(to, mtime);
    }
    let (user, group) = owner_names(from);
    if let Some(ustar) = to.as_ustar_mut() {
        (ustar.uname, ustar.gname) = (user, group);
    }
}

fn owner_names(header: &Header) -> ([u8; 32], [u8; 32]) {
    let names = header.as_gnu().map(|gnu| (gnu.uname, gnu.gname));
    let names = names.or_else(|| header.as_ustar().map(|ustar| (ustar.uname, ustar.gname)));
    names.unwrap_or_default()
}

/// Split a path into the fields that a header has for it, which programs join with a slash.
fn split_path(path: &[u8]) -> Option<(&[u8], &[u8])> {
    if path.len() <= NAME_SIZE {
        return Some((b"", path));
    }
    let longest = PREFIX_SIZE.min(path.len() - 2);
    let shortest = (path.len() - NAME_SIZE - 1).max(1);
    let middle = (shortest..=longest).find(|position| path[*position] == b'/')?;
    Some((&path[..middle], &path[middle + 1..]))
}

fn skipped_header(entry_type: EntryType, name: &str, entry_size: u64) -> io::Result<Header> {
    let mut header = Header::new_ustar();
    header.set_entry_type(entry_type);
    header.set_path(name)?;
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(entry_size - BLOCK_SIZE as u64);
    header.set_cksum();
    Ok(header)
}

/// What the archive has before the content of an entry.
pub struct OldHeader {
    header: Header,
    records: Records,
    global: Records,
}

impl OldHeader {
    pub fn read(
        entry: &Location,
        archive_file: &File,
        global_records: &GlobalRecords,
    ) -> io::Result<Self> {
        let mut blocks = vec![0; (entry.content - entry.start) as usize];
        disk::read_archive(archive_file, &mut blocks, entry.start)?;
        let (before, block) = blocks.split_at(blocks.len() - BLOCK_SIZE);
        let mut header = Header::new_old();
        header.as_mut_bytes().copy_from_slice(block);
        Ok(OldHeader {
            header,
            records: Records::read(before),
            global: global_records.attributes_before(entry.start),
        })
    }

    /// Read what a new entry can have from an old one.
    pub fn read_for_new_entry(
        entry: &Location,
        archive_file: &File,
        global_records: &GlobalRecords,
    ) -> io::Result<Self> {
        let mut old_header = OldHeader::read(entry, archive_file, global_records)?;
        old_header.records.remove_empty_comments();
        Ok(old_header)
    }

    pub fn size(&self) -> Option<u64> {
        self.header.entry_size().ok()
    }

    /// The records that have an attribute, if there are any.
    fn records_with(&self, key: &str) -> &Records {
        match self.records.has(key) {
            true => &self.records,
            false => &self.global,
        }
    }

    fn uid(&self) -> Option<u64> {
        let uid = self.records_with("uid").number("uid");
        uid.or(self.header.uid().ok())
    }

    fn gid(&self) -> Option<u64> {
        let gid = self.records_with("gid").number("gid");
        gid.or(self.header.gid().ok())
    }

    fn user_name(&self) -> Vec<u8> {
        let (user, _) = owner_names(&self.header);
        self.owner_name("uname", &user)
    }

    fn group_name(&self) -> Vec<u8> {
        let (_, group) = owner_names(&self.header);
        self.owner_name("gname", &group)
    }

    fn owner_name(&self, key: &str, in_header: &[u8]) -> Vec<u8> {
        let name = self.records_with(key).get(key);
        let name = name.unwrap_or_else(|| in_header.split(|byte| *byte == 0).next().unwrap_or(b""));
        name.to_vec()
    }

    fn mtime(&self) -> Option<SystemTime> {
        let mtime = self.records_with("mtime").mtime();
        mtime.or(mtime_of_header(&self.header))
    }

    /// The records without an outdated time, if there is one that the header has too. It has no
    /// effect there if a header for the whole archive has a time.
    pub fn records_without_old_mtime(&self, item: &ArchiveItem) -> Option<Vec<u8>> {
        let exact = self.records.mtime().filter(|_| !self.global.has("mtime"))?;
        let is_same = has_rounded_mtime(&self.header, exact);
        let is_outdated = exact != item.mtime;
        (is_same && is_outdated).then(|| self.records.encode_without_mtime())
    }

    /// The records that are still right for a new header.
    fn records_for(
        &self,
        item: &ArchiveItem,
        header: &Header,
        (path, path_in_header): (&[u8], &[u8]),
        link_target: &[u8],
        is_content_new: bool,
    ) -> Records {
        let mut records = self.records.clone();
        records.update(&Changed {
            item,
            path,
            path_in_header,
            link_target,
            size: header.entry_size().unwrap_or(0),
            is_content_new,
            is_mode_new: self.header.mode().ok().map(|mode| mode & 0o7777)
                != Some(item.mode.into()),
            is_user_new: self.uid() != Some(item.uid.into()),
            is_group_new: self.gid() != Some(item.gid.into()),
            is_mtime_new: self.mtime() != Some(item.mtime),
        });
        records
    }
}

/// The blocks that come before the content of an entry. There are more than one if its path is
/// long, or if the old ones have records to keep.
pub fn encode_header(
    mut path: Vec<u8>,
    item: &ArchiveItem,
    old: Option<&OldHeader>,
    is_content_new: bool,
    global_records: &GlobalRecords,
) -> io::Result<Vec<u8>> {
    let mut header = match (&item.content, old) {
        // it has the start of the list of pieces, and the archive has the rest
        (Content::SparseFile { .. }, Some(old)) => old.header.clone(),
        _ => Header::new_gnu(),
    };
    set_attributes(&mut header, item, old);

    let mut link_target = &b""[..];
    if !matches!(item.content, Content::SparseFile { .. }) {
        header.set_size(0);
    }
    match &item.content {
        Content::Directory(_) => {
            header.set_entry_type(EntryType::Directory);
            if path.is_empty() {
                path.push(b'.');
            }
            if !path.ends_with(b"/") {
                path.push(b'/');
            }
        }
        Content::File { size, .. } => {
            header.set_entry_type(EntryType::Regular);
            header.set_size(*size);
        }
        Content::SparseFile { .. } => {}
        Content::Symlink { target } => {
            header.set_entry_type(EntryType::Symlink);
            link_target = target.as_bytes();
        }
        Content::Special { file_type, device } => {
            header.set_entry_type(match file_type {
                FileType::CharDevice => EntryType::Char,
                FileType::BlockDevice => EntryType::Block,
                _ => EntryType::Fifo,
            });
            header.set_device_major(libc::major((*device).into()))?;
            header.set_device_minor(libc::minor((*device).into()))?;
        }
    }
    let mut path_in_header = path.clone();
    if matches!(item.content, Content::SparseFile { .. })
        && old.is_some_and(|old| old.records.has(NAME_KEY))
    {
        path_in_header = path_for_others(&path);
    }
    let records = old.map(|old| {
        let paths = (&path[..], &path_in_header[..]);
        old.records_for(item, &header, paths, link_target, is_content_new)
    });
    let mut records = records.unwrap_or_default();
    add_global_attributes(&mut records, item, old, global_records);
    Ok(encode_entry(header, &path_in_header, link_target, &records))
}

/// An entry for another name of a file that comes earlier in the archive.
pub fn encode_hard_link(
    path: &[u8],
    target: &[u8],
    item: &ArchiveItem,
    old_file: Option<&OldHeader>,
    old: Option<&OldHeader>,
    global_records: &GlobalRecords,
) -> Vec<u8> {
    let mut header = Header::new_gnu();
    set_attributes(&mut header, item, old_file); // Python sets them again for every link
    header.set_entry_type(EntryType::Link);
    header.set_size(0);
    let records = old.map(|old| old.records_for(item, &header, (path, path), target, false));
    let mut records = records.unwrap_or_default();
    add_global_attributes(&mut records, item, old_file, global_records);
    encode_entry(header, path, target, &records)
}

/// Have records for what an entry would otherwise get from a header for the whole archive.
fn add_global_attributes(
    records: &mut Records,
    item: &ArchiveItem,
    old: Option<&OldHeader>,
    global_records: &GlobalRecords,
) {
    for key in global_records.attributes() {
        if records.has(key) {
            continue;
        }
        let value = match key {
            "uid" => item.uid.to_string().into(),
            "gid" => item.gid.to_string().into(),
            "uname" => old
                .filter(|old| old.uid() == Some(item.uid.into()))
                .map_or(Vec::new(), OldHeader::user_name),
            "gname" => old
                .filter(|old| old.gid() == Some(item.gid.into()))
                .map_or(Vec::new(), OldHeader::group_name),
            _ => record_of_time(item.mtime).into(),
        };
        records.add(key, &value);
    }
}

/// The tar crate would change some paths and targets, like leaving out a `./` at the start.
fn encode_entry(mut header: Header, path: &[u8], link_target: &[u8], records: &Records) -> Vec<u8> {
    // 7-Zip needs the records to be first
    let mut encoded = records.encode();
    let old = header.as_old_mut();
    let path_type = EntryType::GNULongName;
    // bsdtar would prefer another entry to the name of a sparse file in its record
    let is_known = records.has("path") || records.has(NAME_KEY);
    set_name(&mut encoded, &mut old.name, path, path_type, is_known);
    let target_type = EntryType::GNULongLink;
    let is_known = records.has("linkpath");
    set_name(
        &mut encoded,
        &mut old.linkname,
        link_target,
        target_type,
        is_known,
    );
    header.set_cksum();
    encoded.extend_from_slice(header.as_bytes());
    encoded
}

/// Put a name in the field of a header, or in an entry of its own if that's too short and a record
/// doesn't have it.
fn set_name(
    encoded: &mut Vec<u8>,
    field: &mut [u8; NAME_SIZE],
    name: &[u8],
    long_type: EntryType,
    has_record: bool,
) {
    if name.len() > field.len() && !has_record {
        let mut header = Header::new_gnu();
        header.as_old_mut().name[..LONG_NAME.len()].copy_from_slice(LONG_NAME);
        header.set_entry_type(long_type);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_size(name.len() as u64 + 1);
        header.set_cksum();
        encoded.extend_from_slice(header.as_bytes());
        encoded.extend_from_slice(name);
        encoded.push(0);
        encoded.resize(encoded.len().next_multiple_of(BLOCK_SIZE), 0);
    }
    let length = name.len().min(field.len());
    field.fill(0);
    field[..length].copy_from_slice(&name[..length]);
}

fn set_attributes(header: &mut Header, item: &ArchiveItem, old: Option<&OldHeader>) {
    header.set_mode(item.mode.into());
    header.set_uid(item.uid.into());
    header.set_gid(item.gid.into());
    set_exact_mtime(header, item.mtime);
    if let Some(old) = old {
        copy_owner_names(old, item, header);
    }
}

/// Programs prefer the names of the owners to their numbers.
fn copy_owner_names(old: &OldHeader, item: &ArchiveItem, to: &mut Header) {
    let (user, group) = owner_names(&old.header);
    let is_same_user = old.uid() == Some(item.uid.into());
    let is_same_group = old.gid() == Some(item.gid.into());
    if let Some(gnu) = to.as_gnu_mut() {
        gnu.uname = if is_same_user {
            user
        } else {
            Default::default()
        };
        gnu.gname = if is_same_group {
            group
        } else {
            Default::default()
        };
    }
}
