use super::changes::NewAttributes;
use super::exact_time::{mtime_of_header, time_of_record};
use super::pax_records::restore_line_breaks;
use crate::inode::Inode;
use fuser::{FileAttr, FileType, INodeNo, Owner};
use indexmap::IndexMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;
use tar::{Entry, EntryType, GnuExtSparseHeader, GnuSparseHeader, Header};

pub type Children = IndexMap<OsString, Inode>;

#[derive(Clone)]
pub enum Content {
    Directory(Children),
    File { size: u64, offset: u64 },
    SparseFile { size: u64, pieces: Arc<[Piece]> },
    Symlink { target: OsString },
    Special { file_type: FileType, device: u32 },
}

/// A part of a file that the archive has data for.
pub struct Piece {
    pub start: u64, // in the file
    pub length: u64,
    pub offset: u64, // in the archive
}

const SETGID: u16 = libc::S_ISGID as u16;

/// The type that GNU tar gives directories in incremental backups, with a list of what's in them.
const LISTED_DIRECTORY: u8 = b'D';

#[derive(Clone)]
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
        let (uid, gid) = default_owner();
        ArchiveItem {
            content: Content::Directory(Children::new()),
            links: 0,
            mode: 0o755,
            uid,
            gid,
            atime: now,
            mtime: now,
            ctime: now,
        }
    }

    /// An item that a program adds, with what an archive can hold about it.
    pub fn new(content: Content, mode: u32, owner: Owner) -> Self {
        let now = SystemTime::now();
        ArchiveItem {
            content,
            links: 0,
            mode: permissions(mode),
            uid: owner.uid,
            gid: owner.gid,
            atime: now,
            mtime: now,
            ctime: now,
        }
    }

    /// Take over the group of the directory that this is added to, if that wants it.
    pub fn inherit_group(&mut self, directory: &ArchiveItem) {
        let setgid = directory.mode & SETGID;
        if setgid != 0 {
            self.gid = directory.gid;
            if matches!(self.content, Content::Directory(_)) {
                self.mode |= setgid;
            }
        }
    }

    pub fn from_entry(entry: &mut Entry<impl Read>, archive_file: &File) -> io::Result<Self> {
        let mtime = mtime_of(entry)?.unwrap_or(SystemTime::UNIX_EPOCH);
        let header = entry.header();
        let content = match header.entry_type() {
            _ if is_directory(entry) => Content::Directory(Children::new()),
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
            EntryType::GNUSparse => Content::SparseFile {
                size: entry.size(),
                pieces: sparse_pieces(entry, archive_file)?.into(),
            },
            _ => Content::File {
                size: entry.size(),
                offset: entry.raw_file_position(),
            },
        };

        let default_mode = match content {
            Content::Directory(_) => 0o755,
            Content::File { .. } | Content::SparseFile { .. } | Content::Special { .. } => 0o644,
            Content::Symlink { .. } => 0o777,
        };
        let mode = header.mode().unwrap_or(default_mode);
        let uid = header.uid().ok().and_then(|uid| uid.try_into().ok());
        let gid = header.gid().ok().and_then(|gid| gid.try_into().ok());

        Ok(ArchiveItem {
            content,
            links: 0,
            mode: permissions(mode),
            uid: uid.unwrap_or_else(|| default_owner().0),
            gid: gid.unwrap_or_else(|| default_owner().1),
            atime: mtime, // use mtime for all timestamps since that's what we got
            mtime,
            ctime: mtime,
        })
    }

    pub fn without_children(&self) -> Self {
        ArchiveItem {
            content: match &self.content {
                Content::Directory(_) => Content::Directory(Children::new()),
                content => content.clone(),
            },
            ..*self
        }
    }

    /// Whether the archive has to get the new attributes.
    pub fn is_changed_by(&self, new: &NewAttributes) -> bool {
        new.mode.is_some_and(|mode| permissions(mode) != self.mode)
            || new.uid.is_some_and(|uid| uid != self.uid)
            || new.gid.is_some_and(|gid| gid != self.gid)
            || new.mtime.is_some_and(|mtime| mtime != self.mtime)
    }

    pub fn apply(&mut self, new: &NewAttributes) {
        self.mode = new.mode.map_or(self.mode, permissions);
        self.uid = new.uid.unwrap_or(self.uid);
        self.gid = new.gid.unwrap_or(self.gid);
        self.mtime = new.mtime.unwrap_or(self.mtime);
        self.mark_status_changed();
    }

    /// Note that a file has been written to.
    pub fn mark_written(&mut self, new_size: u64) {
        match &mut self.content {
            Content::File { size, .. } => *size = new_size,
            content => {
                *content = Content::File {
                    size: new_size,
                    offset: 0, // until the archive has the new content
                }
            }
        }
        self.mark_changed_now();
    }

    pub fn mark_changed_now(&mut self) {
        self.mark_status_changed();
        self.mtime = self.ctime;
    }

    /// Note that something else than the content has changed, like the names.
    pub fn mark_status_changed(&mut self) {
        self.ctime = SystemTime::now();
    }

    pub fn file_type(&self) -> FileType {
        match self.content {
            Content::Directory(_) => FileType::Directory,
            Content::File { .. } | Content::SparseFile { .. } => FileType::RegularFile,
            Content::Symlink { .. } => FileType::Symlink,
            Content::Special { file_type, .. } => file_type,
        }
    }

    pub fn get_file_attributes(&self, inode: Inode) -> FileAttr {
        let size = match &self.content {
            Content::Directory(_) | Content::Special { .. } => 0,
            Content::File { size, .. } | Content::SparseFile { size, .. } => *size,
            Content::Symlink { target } => target.len() as u64,
        };

        let device = match self.content {
            Content::Special { device, .. } => device,
            _ => 0,
        };

        FileAttr {
            ino: INodeNo(inode.0),
            size,
            blocks: size.div_ceil(512),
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
            blksize: 4096,
            flags: 0,
        }
    }
}

fn permissions(mode: u32) -> u16 {
    (mode & 0o7777) as u16
}

/// Get the time of an entry, if it has one.
pub fn mtime_of(entry: &mut Entry<impl Read>) -> io::Result<Option<SystemTime>> {
    let records = entry.pax_extensions()?.into_iter().flatten().flatten();
    let times = records.filter(|record| record.key_bytes() == b"mtime");
    let precise = times
        .last()
        .and_then(|time| time_of_record(time.value_bytes()));
    // Python rounds the one in the header, so it can be the next second
    Ok(precise.or_else(|| mtime_of_header(entry.header())))
}

/// Whether programs extract an entry as a directory. In the oldest archives, only the slash at the
/// end of its path tells.
fn is_directory(entry: &Entry<impl Read>) -> bool {
    match entry.header().entry_type() {
        EntryType::Directory => true,
        EntryType::Regular => entry.path_bytes().ends_with(b"/"),
        entry_type => entry_type.as_byte() == LISTED_DIRECTORY,
    }
}

/// The user and the group of what the archive has no owner for, as if it had been extracted here.
fn default_owner() -> (u32, u32) {
    unsafe { (libc::getuid(), libc::getgid()) }
}

pub fn link_target(entry: &Entry<impl Read>) -> io::Result<PathBuf> {
    match entry.link_name()? {
        Some(target) => Ok(restore_line_breaks(target.into_owned())),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a link has no target",
        )),
    }
}

pub fn sparse_pieces(entry: &Entry<impl Read>, archive_file: &File) -> io::Result<Vec<Piece>> {
    let Some(header) = entry.header().as_gnu() else {
        return Ok(Vec::new());
    };

    let mut blocks = Vec::new();
    let mut add_blocks = |headers: &[GnuSparseHeader]| -> io::Result<()> {
        for header in headers.iter().filter(|header| !header.is_empty()) {
            blocks.push((header.offset()?, header.length()?));
        }
        Ok(())
    };

    // the headers that didn't fit in the first one are before the data
    let mut offset = entry.raw_file_position();
    let mut is_extended = header.is_extended();
    add_blocks(&header.sparse)?;
    while is_extended {
        let mut extension = GnuExtSparseHeader::new();
        archive_file.read_exact_at(extension.as_mut_bytes(), offset)?;
        offset += extension.as_bytes().len() as u64;
        is_extended = extension.is_extended();
        add_blocks(extension.sparse())?;
    }

    let mut pieces = Vec::with_capacity(blocks.len());
    for (start, length) in blocks {
        pieces.push(Piece {
            start,
            length,
            offset,
        });
        offset += length;
    }
    Ok(pieces)
}

fn device_number(header: &Header) -> io::Result<u32> {
    let major = header.device_major()?.unwrap_or(0);
    let minor = header.device_minor()?.unwrap_or(0);
    // FUSE only has room for the lower half, which holds any number that Linux uses
    Ok(libc::makedev(major, minor) as u32)
}
