use crate::tartarfs::item::{ArchiveItem, Content};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use tar::{Builder, EntryType, Header};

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
            let path = path.join(""); // ends with a slash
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
