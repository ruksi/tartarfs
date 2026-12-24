use crate::tartarfs::index::{ERASED_LABEL, VOLUME_LABEL};
use crate::tartarfs::item::{ArchiveItem, Content};
use fuser::FileType;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use tar::{Builder, Entry, EntryType, Header};

pub const BLOCK_SIZE: usize = 512;

/// The largest that every version of libarchive reads.
pub const MAX_COMMENT_SIZE: u64 = 1024 * 1024;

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
    let mut header = match entry.header().entry_type() {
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
    let mut archive = Builder::new(Vec::new());
    let result = archive.append_data(&mut header, entry.path().ok()?, io::empty());
    result.ok()?; // some paths can't be written
    Some(archive.get_ref().clone())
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
    path: &Path,
    item: &ArchiveItem,
    old_header: Option<&Header>,
) -> io::Result<Vec<u8>> {
    let mut header = match (&item.content, old_header) {
        // it has the start of the list of pieces, and the archive has the rest
        (Content::SparseFile { .. }, Some(old_header)) => old_header.clone(),
        _ => Header::new_gnu(),
    };
    set_attributes(&mut header, item, old_header);

    let mut archive = Builder::new(Vec::new());
    match &item.content {
        Content::Directory(_) => {
            header.set_entry_type(EntryType::Directory);
            header.set_size(0);
            let path = match path.as_os_str().is_empty() {
                true => PathBuf::from("./"),
                false => path.join(""), // ends with a slash
            };
            archive.append_data(&mut header, path, io::empty())?;
        }
        Content::File { size, .. } => {
            header.set_size(*size);
            archive.append_data(&mut header, path, io::empty())?;
        }
        Content::SparseFile { .. } => archive.append_data(&mut header, path, io::empty())?,
        Content::Symlink { target } => {
            header.set_entry_type(EntryType::Symlink);
            header.set_size(0);
            // only this one keeps short targets as they are, but it has no room for long ones
            match header.set_link_name_literal(target.as_bytes()) {
                Ok(()) => archive.append_data(&mut header, path, io::empty())?,
                Err(_) => archive.append_link(&mut header, path, target)?,
            }
        }
        Content::Special { file_type, device } => {
            header.set_entry_type(match file_type {
                FileType::CharDevice => EntryType::Char,
                FileType::BlockDevice => EntryType::Block,
                _ => EntryType::Fifo,
            });
            header.set_size(0);
            header.set_device_major(libc::major((*device).into()))?;
            header.set_device_minor(libc::minor((*device).into()))?;
            archive.append_data(&mut header, path, io::empty())?;
        }
    }
    Ok(archive.get_ref().clone())
}

/// An entry for another name of a file that comes earlier in the archive.
pub fn encode_hard_link(
    path: &Path,
    target: &Path,
    item: &ArchiveItem,
    old_header: Option<&Header>,
) -> io::Result<Vec<u8>> {
    let mut header = Header::new_gnu();
    set_attributes(&mut header, item, old_header); // Python sets them again for every link
    header.set_entry_type(EntryType::Link);
    header.set_size(0);
    let mut archive = Builder::new(Vec::new());
    archive.append_link(&mut header, path, target)?;
    Ok(archive.get_ref().clone())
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
