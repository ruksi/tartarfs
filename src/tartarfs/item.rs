use crate::inode::Inode;
use fuser::{FileAttr, FileType};
use indexmap::IndexMap;
use std::ffi::OsString;
use std::io::{self, Read};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};
use tar::{Entry, EntryType, Header};

pub type Children = IndexMap<OsString, Inode>;

pub enum Content {
    Directory(Children),
    File { size: u64, offset: u64 },
    Symlink { target: OsString },
    Special { file_type: FileType, device: u32 },
}

pub struct ArchiveItem {
    pub content: Content,
    pub links: u32, // how many names it has
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub atime: SystemTime,
    pub mtime: SystemTime,
    pub ctime: SystemTime,
}

impl ArchiveItem {
    /// A directory that the archive has no entry for, like the parent of a lone file.
    pub fn implied_directory() -> Self {
        let now = SystemTime::now();
        ArchiveItem {
            content: Content::Directory(Children::new()),
            links: 0,
            mode: 0o755,
            uid: 1000,
            gid: 1000,
            atime: now,
            mtime: now,
            ctime: now,
        }
    }

    pub fn from_entry(entry: &Entry<impl Read>) -> io::Result<Self> {
        let header = entry.header();
        let content = match header.entry_type() {
            EntryType::Directory => Content::Directory(Children::new()),
            EntryType::Symlink => Content::Symlink {
                target: link_target(entry)?.into_os_string(),
            },
            EntryType::Fifo => Content::Special {
                file_type: FileType::NamedPipe,
                device: 0,
            },
            EntryType::Char => Content::Special {
                file_type: FileType::CharDevice,
                device: device_number(header)?,
            },
            EntryType::Block => Content::Special {
                file_type: FileType::BlockDevice,
                device: device_number(header)?,
            },
            _ => Content::File {
                size: entry.size(),
                offset: entry.raw_file_position(),
            },
        };

        let default_mode = match content {
            Content::Directory(_) => 0o755,
            Content::File { .. } | Content::Special { .. } => 0o644,
            Content::Symlink { .. } => 0o777,
        };
        let mode = header.mode().unwrap_or(default_mode);
        let uid = header.uid().ok().and_then(|uid| uid.try_into().ok());
        let gid = header.gid().ok().and_then(|gid| gid.try_into().ok());

        let mtime = header
            .mtime()
            .ok()
            .and_then(|t| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(t)))
            .unwrap_or_else(SystemTime::now);

        Ok(ArchiveItem {
            content,
            links: 0,
            mode: (mode & 0o777) as u16,
            uid: uid.unwrap_or(1000),
            gid: gid.unwrap_or(1000),
            atime: mtime, // use mtime for all timestamps since that's what we got
            mtime,
            ctime: mtime,
        })
    }

    pub fn file_type(&self) -> FileType {
        match self.content {
            Content::Directory(_) => FileType::Directory,
            Content::File { .. } => FileType::RegularFile,
            Content::Symlink { .. } => FileType::Symlink,
            Content::Special { file_type, .. } => file_type,
        }
    }

    pub fn get_file_attributes(&self, inode: Inode) -> FileAttr {
        let size = match &self.content {
            Content::Directory(_) | Content::Special { .. } => 0,
            Content::File { size, .. } => *size,
            Content::Symlink { target } => target.len() as u64,
        };

        let device = match self.content {
            Content::Special { device, .. } => device,
            _ => 0,
        };

        FileAttr {
            ino: inode.0,
            size,
            blocks: 1,
            atime: self.atime,
            mtime: self.mtime,
            ctime: self.ctime,
            crtime: self.ctime,
            kind: self.file_type(),
            perm: self.mode,
            nlink: self.links,
            uid: self.uid,
            gid: self.gid,
            rdev: device,
            blksize: 512,
            flags: 0,
        }
    }
}

pub fn link_target(entry: &Entry<impl Read>) -> io::Result<PathBuf> {
    match entry.link_name()? {
        Some(target) => Ok(target.into_owned()),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a link has no target",
        )),
    }
}

fn device_number(header: &Header) -> io::Result<u32> {
    let major = header.device_major()?.unwrap_or(0);
    let minor = header.device_minor()?.unwrap_or(0);
    // FUSE only has room for the lower half, which holds any number that Linux uses
    Ok(libc::makedev(major, minor) as u32)
}
