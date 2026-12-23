use crate::inode::Inode;
use fuser::{FileAttr, FileType};
use indexmap::IndexMap;
use std::ffi::OsString;
use std::io::Read;
use std::time::{Duration, SystemTime};
use tar::Entry;

pub type Children = IndexMap<OsString, Inode>;

pub enum Content {
    Directory(Children),
    File { size: u64, offset: u64 },
}

pub struct ArchiveItem {
    pub content: Content,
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
            mode: 0o755,
            uid: 1000,
            gid: 1000,
            atime: now,
            mtime: now,
            ctime: now,
        }
    }

    pub fn from_entry(entry: &Entry<impl Read>) -> Self {
        let header = entry.header();
        let is_dir = header.entry_type().is_dir();
        let content = if is_dir {
            Content::Directory(Children::new())
        } else {
            Content::File {
                size: entry.size(),
                offset: entry.raw_file_position(),
            }
        };

        let mode = header.mode().unwrap_or(if is_dir { 0o755 } else { 0o644 });
        let uid = header.uid().unwrap_or(1000);
        let gid = header.gid().unwrap_or(1000);

        let mtime = header
            .mtime()
            .ok()
            .and_then(|t| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(t)))
            .unwrap_or_else(SystemTime::now);

        ArchiveItem {
            content,
            mode: mode.try_into().unwrap(),
            uid: uid.try_into().unwrap(),
            gid: gid.try_into().unwrap(),
            atime: mtime, // use mtime for all timestamps since that's what we got
            mtime,
            ctime: mtime,
        }
    }

    pub fn file_type(&self) -> FileType {
        match self.content {
            Content::Directory(_) => FileType::Directory,
            Content::File { .. } => FileType::RegularFile,
        }
    }

    pub fn get_file_attributes(&self, inode: Inode) -> FileAttr {
        let size = match self.content {
            Content::Directory(_) => 0,
            Content::File { size, .. } => size,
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
            perm: self.mode & 0o777,
            nlink: 1,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 512,
            flags: 0,
        }
    }
}
