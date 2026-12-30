use crate::tartarfs::disk;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Seek};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The place of an archive, where other programs can put something else while it's mounted.
pub struct Place {
    path: PathBuf,
    directory: File,
    is_local: bool, // asked only once, as a network drive takes a while to answer
    is_on_smb: bool,
}

impl Place {
    pub fn new(archive_path: &Path, archive_file: &File) -> io::Result<Self> {
        let path = archive_path.canonicalize()?;
        // open it now, as it can be mounted over
        let directory = File::options()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(path.parent().unwrap_or(Path::new("/")))?;
        Ok(Self {
            path,
            directory,
            is_local: disk::is_local(archive_file)?,
            is_on_smb: disk::is_on_smb(archive_file)?,
        })
    }

    pub fn is_local(&self) -> bool {
        self.is_local
    }

    pub fn is_on_smb(&self) -> bool {
        self.is_on_smb
    }

    pub fn directory(&self) -> &File {
        &self.directory
    }

    /// Fail if no known path leads to the archive anymore, which can mean that it goes away with
    /// the program.
    pub fn check_not_deleted(&self, archive_file: &File) -> io::Result<()> {
        let has_no_links = disk::has_no_links(archive_file, self.is_on_smb)?;
        if !has_no_links && self.has(archive_file) {
            return Ok(());
        }
        let path = current_path(archive_file)?;
        let name = path.file_name().unwrap_or_default().as_bytes();
        // NFS renames open files to this instead of deleting them, until they are closed
        let is_deleted = name.starts_with(b".nfs") || name.ends_with(b" (deleted)");
        match has_no_links || is_deleted {
            true => Err(io::Error::other(
                "another program replaced or deleted it while it was mounted",
            )),
            false => Ok(()),
        }
    }

    /// Fail if the archive is somewhere else now, and another file is in its place.
    pub fn check_not_replaced(&self, archive_file: &File) -> io::Result<()> {
        if self.has(archive_file) || !self.inside(self.path.file_name()).exists() {
            return Ok(());
        }
        let path = current_path(archive_file)?;
        match path == self.path {
            true => Ok(()), // some filesystems give the same file other numbers
            false => Err(io::Error::other(format!(
                "another file took its place while it was mounted, so the changes are in {}",
                path.display()
            ))),
        }
    }

    fn has(&self, archive_file: &File) -> bool {
        let found = self.inside(self.path.file_name()).metadata();
        let files = found.and_then(|found| Ok([found, archive_file.metadata()?]));
        files.is_ok_and(|[found, archive]| {
            (found.dev(), found.ino()) == (archive.dev(), archive.ino())
        })
    }

    /// Write another archive next to this one. Return its name.
    pub fn write_beside(&self, write: impl FnOnce(File) -> io::Result<()>) -> io::Result<OsString> {
        for number in 1.. {
            let name = self.name_beside(number);
            let path = self.inside(Some(&name));
            let mut options = File::options();
            let file = match options.read(true).write(true).create_new(true).open(&path) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                file => file?,
            };
            return match write(file) {
                Ok(()) => Ok(name),
                Err(e) => {
                    fs::remove_file(path)?;
                    Err(e)
                }
            };
        }
        unreachable!("there are more numbers than files")
    }

    fn name_beside(&self, number: u32) -> OsString {
        let mut name = self.path.file_stem().unwrap_or_default().to_owned();
        name.push("-unsaved");
        if number > 1 {
            name.push(format!("-{number}"));
        }
        if let Some(extension) = self.path.extension() {
            name.push(".");
            name.push(extension);
        }
        name
    }

    fn inside(&self, name: Option<&OsStr>) -> PathBuf {
        let directory = format!("/proc/self/fd/{}", self.directory.as_raw_fd());
        Path::new(&directory).join(name.unwrap_or_default())
    }
}

/// Get where the kernel has seen a file go, with a note at the end if it's deleted there.
fn current_path(file: &File) -> io::Result<PathBuf> {
    fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

/// Copy a whole file to a new one, and have it on the disk.
pub fn copy(mut from: &File, mut to: File) -> io::Result<()> {
    from.rewind()?;
    io::copy(&mut from, &mut to)?;
    to.sync_all()
}
