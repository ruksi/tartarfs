use crate::tartarfs::index::{ERASED_LABEL, VOLUME_LABEL};
use crate::tartarfs::item::{ArchiveItem, Content};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use tar::{Builder, EntryType, Header};

pub const BLOCK_SIZE: usize = 512;

/// The largest that every version of libarchive reads.
pub const MAX_COMMENT_SIZE: usize = 1024 * 1024;

/// The header of a volume label, which programs skip whatever its content is. Python and 7-Zip
/// don't, so it's only for the time that writing a comment takes.
pub fn encode_label(size: u64) -> io::Result<Vec<u8>> {
    let header = skipped_header(EntryType::new(VOLUME_LABEL), ERASED_LABEL, size)?;
    Ok(header.as_bytes().to_vec())
}

/// An entry with a comment on the whole archive, like the one that `git archive` writes.
pub fn encode_comment(size: usize) -> io::Result<Vec<u8>> {
    let text_size = size - BLOCK_SIZE;
    let header = skipped_header(EntryType::XGlobalHeader, "pax_global_header", size as u64)?;
    let mut comment = header.as_bytes().to_vec();
    if text_size > 0 {
        comment.extend(format!("{text_size} comment=").bytes());
        comment.resize(size - 1, b' ');
        comment.push(b'\n');
    }
    Ok(comment)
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
pub fn encode_header(path: &Path, item: &ArchiveItem) -> io::Result<Vec<u8>> {
    let mut header = Header::new_gnu();
    header.set_mode(item.mode.into());
    header.set_uid(item.uid.into());
    header.set_gid(item.gid.into());
    header.set_mtime(item.mtime_in_seconds());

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
        Content::Symlink { target } => {
            header.set_entry_type(EntryType::Symlink);
            header.set_size(0);
            // only this one keeps short targets as they are, but it has no room for long ones
            match header.set_link_name_literal(target.as_bytes()) {
                Ok(()) => archive.append_data(&mut header, path, io::empty())?,
                Err(_) => archive.append_link(&mut header, path, target)?,
            }
        }
        _ => unreachable!("nothing else can be added"),
    }
    Ok(archive.get_ref().clone())
}
