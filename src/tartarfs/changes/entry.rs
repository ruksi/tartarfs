use crate::tartarfs::index::{ERASED_LABEL, VOLUME_LABEL};
use crate::tartarfs::item::{ArchiveItem, Content};
use fuser::FileType;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use tar::{Entry, EntryType, Header};

pub const BLOCK_SIZE: usize = 512;

/// The largest that every version of libarchive reads.
pub const MAX_COMMENT_SIZE: u64 = 1024 * 1024;

/// What GNU tar calls the entries for long names.
const LONG_NAME: &[u8] = b"././@LongLink";

/// The header of a volume label, which programs skip whatever its content is. Python and 7-Zip
/// don't, so it's only for the time that writing a comment takes.
pub fn encode_label(size: u64) -> io::Result<Vec<u8>> {
    let header = skipped_header(EntryType::new(VOLUME_LABEL), ERASED_LABEL, size)?;
    Ok(header.as_bytes().to_vec())
}

/// The start of an entry with a comment on the whole archive, like the one that `git archive`
/// writes. The rest of the text can be anything that ends with a newline.
pub fn encode_comment(size: u64) -> io::Result<Vec<u8>> {
    let text_size = size - BLOCK_SIZE as u64;
    let header = skipped_header(EntryType::XGlobalHeader, "pax_global_header", size)?;
    let mut comment = header.as_bytes().to_vec();
    if text_size > 0 {
        comment.extend(format!("{text_size} comment=").bytes());
    }
    Ok(comment)
}

/// An entry that has no effect anywhere before another one, which is extracted over it. There's
/// none for some types, as Python can't extract them over anything.
pub fn encode_older_version(entry: &Entry<impl Read>) -> Option<Vec<u8>> {
    let header = match entry.header().entry_type() {
        EntryType::Regular | EntryType::GNUSparse | EntryType::Symlink | EntryType::Link => {
            let mut header = Header::new_gnu();
            header.set_mode(0o600);
            header.set_size(0);
            header
        }
        // GNU tar can't add anything to a read-only directory that comes twice, and Python uses
        // the attributes that came first
        EntryType::Directory if entry.header().mode().ok()? & 0o300 == 0o300 => {
            entry.header().clone()
        }
        _ => return None,
    };
    Some(encode_entry(header, &entry.path_bytes(), b""))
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

/// The blocks that come before the content of an entry, of which there are more when its path is
/// long.
pub fn encode_header(
    mut path: Vec<u8>,
    item: &ArchiveItem,
    old_header: Option<&Header>,
) -> io::Result<Vec<u8>> {
    let mut header = match (&item.content, old_header) {
        // it has the start of the list of pieces, and the archive has the rest
        (Content::SparseFile { .. }, Some(old_header)) => old_header.clone(),
        _ => Header::new_gnu(),
    };
    set_attributes(&mut header, item, old_header);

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
        Content::File { size, .. } => header.set_size(*size),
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
    Ok(encode_entry(header, &path, link_target))
}

/// An entry for another name of a file that comes earlier in the archive.
pub fn encode_hard_link(
    path: &[u8],
    target: &[u8],
    item: &ArchiveItem,
    old_header: Option<&Header>,
) -> Vec<u8> {
    let mut header = Header::new_gnu();
    set_attributes(&mut header, item, old_header); // Python sets them again for every link
    header.set_entry_type(EntryType::Link);
    header.set_size(0);
    encode_entry(header, path, target)
}

/// The tar crate would change some paths and targets, like leaving out a `./` at the start.
fn encode_entry(mut header: Header, path: &[u8], link_target: &[u8]) -> Vec<u8> {
    let mut encoded = Vec::new();
    let old = header.as_old_mut();
    set_name(&mut encoded, &mut old.name, path, EntryType::GNULongName);
    let target_type = EntryType::GNULongLink;
    set_name(&mut encoded, &mut old.linkname, link_target, target_type);
    header.set_cksum();
    encoded.extend_from_slice(header.as_bytes());
    encoded
}

/// Put a name in the field of a header, or in an entry of its own if that's too short.
fn set_name(encoded: &mut Vec<u8>, field: &mut [u8; 100], name: &[u8], long_type: EntryType) {
    if name.len() > field.len() {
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

fn set_attributes(header: &mut Header, item: &ArchiveItem, old_header: Option<&Header>) {
    header.set_mode(item.mode.into());
    header.set_uid(item.uid.into());
    header.set_gid(item.gid.into());
    header.set_mtime(item.mtime_in_seconds());
    if let Some(old_header) = old_header {
        copy_owner_names(old_header, header);
    }
}

/// Programs prefer the names of the owners to their numbers.
fn copy_owner_names(from: &Header, to: &mut Header) {
    let names = from.as_gnu().map(|gnu| (gnu.uname, gnu.gname));
    let names = names.or_else(|| from.as_ustar().map(|ustar| (ustar.uname, ustar.gname)));
    let (user, group) = names.unwrap_or_default();
    let is_same_user = from.uid().ok() == to.uid().ok();
    let is_same_group = from.gid().ok() == to.gid().ok();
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
