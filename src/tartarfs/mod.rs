mod changes;
mod disk;
mod exact_time;
mod global_records;
mod index;
mod item;
mod operations;
mod pax_records;
mod pax_sparse;
mod ranges;
mod read_ahead;
mod skipping_reader;
mod source;
mod staging;

use crate::inode::Inode;
pub use changes::Backlog;
use changes::{Changes, NewAttributes, Place};
use disk::WaitingAnswerers;
use fuser::{
    AccessFlags, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, INodeNo, InitFlags,
    KernelConfig, LockOwner, Mode, MountOption, OpenFlags, Owner, RenameFlags, ReplyAttr,
    ReplyCreate, ReplyData, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs,
    ReplyWrite, Request, SecurityContext, SetAttr, TimeOrNow, WriteFlags,
};
use index::{Index, ROOT};
use std::ffi::OsStr;
use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tracing::info;

/// How long the kernel can remember items, as it takes part in every change to them.
const TIME_TO_LIVE: Duration = Duration::from_secs(24 * 60 * 60);

/// How many requests are answered at a time, other than the reads that wait for the disk in threads
/// of their own. More takes more processor time, but isn't any faster.
const THREADS: usize = 4;

#[derive(Clone)]
pub struct TartarFS {
    archive_file: Arc<File>,
    index: Arc<Index>,
    changes: Option<Arc<Changes>>,
    root: Inode, // of what is shown
    waiting: Arc<WaitingAnswerers>,
}

impl TartarFS {
    pub fn new(archive_path: impl AsRef<Path>) -> io::Result<Self> {
        let archive_file = File::open(archive_path)?;
        lock(
            archive_file.try_lock_shared(),
            "it's mounted with --write, which allows no other mount",
        )?;
        if archive_file.metadata()?.len() == 0 {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "it's empty"));
        }
        Self::from_file(archive_file)
    }

    /// Open an archive that programs can add items to, or create it if there isn't one.
    pub fn writable(archive_path: impl AsRef<Path>, backlog: Arc<Backlog>) -> io::Result<Self> {
        let archive_file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&archive_path)?;
        lock(
            archive_file.try_lock(),
            "it's already mounted, and --write allows no other mount",
        )?;
        let place = Place::new(archive_path.as_ref(), &archive_file)?;
        let mut filesystem = Self::from_file(archive_file)?;
        filesystem.changes = Some(Changes::new(
            Arc::clone(&filesystem.archive_file),
            Arc::clone(&filesystem.index),
            place,
            backlog,
        )?);
        Ok(filesystem)
    }

    fn from_file(archive_file: File) -> io::Result<Self> {
        let index = Index::from_archive(&archive_file)?;
        info!("Initialized filesystem with {} items", index.len());
        Ok(TartarFS {
            archive_file: Arc::new(archive_file),
            index: Arc::new(index),
            changes: None,
            root: ROOT,
            waiting: Arc::default(),
        })
    }

    /// Show only what's in a directory of the archive. Return whether there is such a directory.
    pub(crate) fn show_directory(&mut self, path: &Path) -> bool {
        let directory = self.index.find_directory(path);
        self.root = directory.unwrap_or(self.root);
        directory.is_some()
    }

    /// Show only what's in the directory that everything in the archive is in, if there is one.
    pub(crate) fn skip_top_directory(&mut self) {
        self.root = self.index.top_directory().unwrap_or(self.root);
    }

    /// Get what saves the changes, which has to be finished after unmounting.
    pub(crate) fn saver(&self) -> impl Fn() -> io::Result<()> + Clone + Send + Sync + 'static {
        let changes = self.changes.clone();
        move || changes.as_ref().map_or(Ok(()), |changes| changes.finish())
    }

    fn changes(&self) -> Result<&Arc<Changes>, Errno> {
        self.changes.as_ref().ok_or(Errno::EROFS)
    }

    fn child(&self, parent: Inode, name: &OsStr) -> Option<Inode> {
        match &self.changes {
            Some(changes) => changes.child(parent, name),
            None => self.index.child(parent, name),
        }
    }

    fn attributes(&self, inode: Inode) -> Option<FileAttr> {
        match &self.changes {
            Some(changes) => changes.attributes(inode),
            None => Some(self.index.get(inode)?.get_file_attributes(inode)),
        }
    }

    fn inode(&self, number: INodeNo) -> Inode {
        match number {
            INodeNo::ROOT => self.root,
            _ => Inode(number.0),
        }
    }

    /// Whether the archive goes on after its last entry, which it doesn't if it was cut off there.
    pub fn has_end_marker(&self) -> io::Result<bool> {
        Ok(self.archive_file.metadata()?.len() > self.index.end())
    }

    /// Whether the archive has hard links without the files that they point to.
    pub(crate) fn has_broken_links(&self) -> bool {
        self.index.has_broken_links()
    }

    /// Whether the archive has names that are too long to show.
    pub(crate) fn has_unlisted_names(&self) -> bool {
        self.index.has_unlisted_names()
    }

    /// Get how to mount it, with the name that programs like `df` show.
    pub(crate) fn mount_config(&self, name: &str) -> Config {
        let mut config = Config::default();
        config.mount_options = vec![
            MountOption::FSName(name.into()),
            MountOption::Subtype("tartarfs".into()),
            match self.changes {
                Some(_) => MountOption::RW,
                None => MountOption::RO,
            },
        ];
        config.n_threads = Some(THREADS);
        config
    }
}

impl Filesystem for TartarFS {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        // with this, the kernel lists directories only with `readdirplus`
        let has_details = config.add_capabilities(InitFlags::FUSE_DO_READDIRPLUS);
        has_details.map_err(|_| io::ErrorKind::Unsupported)?;
        // without this, the kernel looks up one name at a time in each directory
        let _ = config.add_capabilities(InitFlags::FUSE_PARALLEL_DIROPS);
        // without this, the kernel empties a file with a request of its own before opening it
        let _ = config.add_capabilities(InitFlags::FUSE_ATOMIC_O_TRUNC);
        let _ = config.set_max_background(disk::MOST_WAITING as u16);
        Ok(())
    }

    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        self.lookup_impl(req, self.inode(parent), name, reply);
    }

    fn getattr(&self, req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        self.getattr_impl(req, self.inode(ino), fh, reply);
    }

    #[rustfmt::skip]
    fn setattr(&self, req: &Request, ino: INodeNo, new: SetAttr, fh: Option<FileHandle>, _kill_suid_gid: bool, reply: ReplyAttr) {
        let time = |time| match time {
            TimeOrNow::SpecificTime(time) => time,
            TimeOrNow::Now => SystemTime::now(),
        };
        let (atime, mtime) = (new.atime.map(time), new.mtime.map(time));
        let mode = new.mode.map(|mode| mode.bits().into());
        let attributes = NewAttributes { mode, uid: new.uid, gid: new.gid, mtime, atime };
        self.setattr_impl(req, self.inode(ino), fh, new.size, attributes, reply);
    }

    fn readlink(&self, req: &Request, ino: INodeNo, reply: ReplyData) {
        self.readlink_impl(req, self.inode(ino), reply);
    }

    #[rustfmt::skip]
    fn mknod(&self, req: &Request, parent: INodeNo, name: &OsStr, kind: FileType, mode: Mode, _umask: Mode, rdev: u32, owner: Owner, _contexts: &[SecurityContext<'_>], reply: ReplyEntry) {
        self.mknod_impl(req, self.inode(parent), name, kind, mode.bits().into(), rdev, owner, reply);
    }

    #[rustfmt::skip]
    fn mkdir(&self, req: &Request, parent: INodeNo, name: &OsStr, mode: Mode, _umask: Mode, owner: Owner, _contexts: &[SecurityContext<'_>], reply: ReplyEntry) {
        self.mkdir_impl(req, self.inode(parent), name, mode.bits().into(), owner, reply);
    }

    #[rustfmt::skip]
    fn symlink(&self, req: &Request, parent: INodeNo, name: &OsStr, target: &Path, owner: Owner, _contexts: &[SecurityContext<'_>], reply: ReplyEntry) {
        self.symlink_impl(req, self.inode(parent), name, target, owner, reply);
    }

    #[rustfmt::skip]
    fn link(&self, req: &Request, ino: INodeNo, new_parent: INodeNo, new_name: &OsStr, reply: ReplyEntry) {
        self.link_impl(req, self.inode(ino), self.inode(new_parent), new_name, reply);
    }

    fn unlink(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.unlink_impl(req, self.inode(parent), name, reply);
    }

    fn rmdir(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.unlink_impl(req, self.inode(parent), name, reply);
    }

    #[rustfmt::skip]
    fn rename(&self, req: &Request, parent: INodeNo, name: &OsStr, new_parent: INodeNo, new_name: &OsStr, flags: RenameFlags, _owner: Option<Owner>, reply: ReplyEmpty) {
        self.rename_impl(req, self.inode(parent), name, self.inode(new_parent), new_name, flags, reply);
    }

    #[rustfmt::skip]
    fn create(&self, req: &Request, parent: INodeNo, name: &OsStr, mode: Mode, _umask: Mode, _flags: OpenFlags, _kill_suid_gid: bool, owner: Owner, _contexts: &[SecurityContext<'_>], reply: ReplyCreate) {
        self.create_impl(req, self.inode(parent), name, mode.bits().into(), owner, reply);
    }

    #[rustfmt::skip]
    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, _kill_suid_gid: bool, reply: ReplyOpen) {
        self.open_impl(req, self.inode(ino), flags, reply);
    }

    #[rustfmt::skip]
    fn release(&self, req: &Request, ino: INodeNo, _fh: FileHandle, flags: OpenFlags, _lock: Option<LockOwner>, _flush: bool, reply: ReplyEmpty) {
        self.release_impl(req, self.inode(ino), flags, reply);
    }

    #[rustfmt::skip]
    fn fsync(&self, req: &Request, ino: INodeNo, _fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
        self.fsync_impl(req, self.inode(ino), reply);
    }

    #[rustfmt::skip]
    fn fsyncdir(&self, req: &Request, ino: INodeNo, _fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
        self.fsync_impl(req, self.inode(ino), reply);
    }

    // answering makes every close wait, and there is nothing to do
    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock: LockOwner,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::ENOSYS);
    }

    #[rustfmt::skip]
    fn read(&self, req: &Request, ino: INodeNo, fh: FileHandle, offset: u64, size: u32, flags: OpenFlags, lock: Option<LockOwner>, reply: ReplyData) {
        self.read_impl(req, self.inode(ino), fh, offset, size, flags, lock, reply);
    }

    #[rustfmt::skip]
    fn write(&self, req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, data: &[u8], _write_flags: WriteFlags, _flags: OpenFlags, _lock: Option<LockOwner>, reply: ReplyWrite) {
        self.write_impl(req, self.inode(ino), offset, data, reply);
    }

    fn opendir(&self, req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        self.opendir_impl(req, self.inode(ino), flags, reply);
    }

    #[rustfmt::skip]
    fn releasedir(&self, req: &Request, ino: INodeNo, fh: FileHandle, _flags: OpenFlags, reply: ReplyEmpty) {
        self.releasedir_impl(req, self.inode(ino), fh, reply);
    }

    #[rustfmt::skip]
    fn readdirplus(&self, req: &Request, ino: INodeNo, fh: FileHandle, offset: u64, reply: ReplyDirectoryPlus) {
        self.readdirplus_impl(req, self.inode(ino), fh, offset, reply);
    }

    fn statfs(&self, req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        self.statfs_impl(req, reply);
    }

    fn access(&self, req: &Request, ino: INodeNo, mask: AccessFlags, reply: ReplyEmpty) {
        self.access_impl(req, self.inode(ino), mask, reply);
    }
}

/// Refuse to use an archive that another mount is writing to, or to write to one that is in use.
fn lock(result: Result<(), TryLockError>, refusal: &str) -> io::Result<()> {
    let in_use = match result {
        Ok(()) => false,
        Err(TryLockError::WouldBlock) => true,
        // Linux answers with EACCES on SMB, and not every filesystem has locks
        Err(TryLockError::Error(error)) => error.kind() == io::ErrorKind::PermissionDenied,
    };
    match in_use {
        true => Err(io::Error::new(io::ErrorKind::Unsupported, refusal)),
        false => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::lock;
    use crate::test_utils::{write_sparse_file, TestSetup};
    use std::ffi::{OsStr, OsString};
    use std::fs::{self, File, TryLockError};
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{symlink, FileTypeExt, MetadataExt, PermissionsExt};
    use std::path::Path;
    use std::process::Command;
    use tar::{Builder, EntryType, Header};
    use tempfile::TempDir;

    #[test]
    fn test_basics() -> std::io::Result<()> {
        let source_dir = TempDir::new()?;
        fs::write(source_dir.path().join("greeting.txt"), "Hello from file!")?;
        fs::create_dir_all(source_dir.path().join("alphabet"))?;
        fs::write(source_dir.path().join("alphabet/a.txt"), "Nested content")?;
        fs::create_dir_all(source_dir.path().join("alphabet/greek"))?;
        fs::write(source_dir.path().join("alphabet/greek/alpha.txt"), "αααα")?;
        fs::set_permissions(
            source_dir.path().join("greeting.txt"),
            fs::Permissions::from_mode(0o644),
        )?;
        fs::set_permissions(
            source_dir.path().join("alphabet"),
            fs::Permissions::from_mode(0o755),
        )?;
        fs::set_permissions(
            source_dir.path().join("alphabet/a.txt"),
            fs::Permissions::from_mode(0o600),
        )?;
        fs::set_permissions(
            source_dir.path().join("alphabet/greek"),
            fs::Permissions::from_mode(0o750),
        )?;
        fs::set_permissions(
            source_dir.path().join("alphabet/greek/alpha.txt"),
            fs::Permissions::from_mode(0o644),
        )?;
        let mounted = TestSetup::from_dir(source_dir.path())?;

        mounted.assert_is_file("greeting.txt", Some(0o644), Some("Hello from file!"));
        mounted.assert_is_dir("alphabet", Some(0o755));
        mounted.assert_is_file("alphabet/a.txt", Some(0o600), Some("Nested content"));
        mounted.assert_is_dir("alphabet/greek", Some(0o750));
        mounted.assert_is_file("alphabet/greek/alpha.txt", Some(0o644), Some("αααα"));

        // Verify timestamps are preserved
        let metadata = fs::metadata(source_dir.path().join("greeting.txt"))?;
        let mounted_metadata = fs::metadata(mounted.mount_path.join("greeting.txt"))?;

        assert_eq!(
            metadata.mtime(),
            mounted_metadata.mtime(),
            "mtime should be preserved"
        );

        Ok(())
    }

    #[test]
    fn test_file_larger_than_one_read() -> std::io::Result<()> {
        let content: Vec<u8> = (0..250_000u32).flat_map(u32::to_le_bytes).collect();
        let source_dir = TempDir::new()?;
        fs::write(source_dir.path().join("numbers.bin"), &content)?;
        for is_cached in [true, false] {
            let mounted = TestSetup::from_dir(source_dir.path())?;
            if !is_cached {
                forget_content(&mounted.archive_path)?;
            }

            let mounted_path = mounted.mount_path.join("numbers.bin");
            let mounted_content = fs::read(&mounted_path)?;

            assert!(mounted_content == content, "content should be preserved");
            assert_eq!(fs::metadata(&mounted_path)?.blocks(), 1954);
            assert_eq!(fs::metadata(&mounted_path)?.blksize(), 4096);
        }
        Ok(())
    }

    /// Have the kernel read a file from the disk the next time.
    fn forget_content(path: &Path) -> io::Result<()> {
        let file = File::open(path)?;
        file.sync_all()?;
        let forget = libc::POSIX_FADV_DONTNEED;
        assert_eq!(
            unsafe { libc::posix_fadvise64(file.as_raw_fd(), 0, 0, forget) },
            0
        );
        Ok(())
    }

    #[test]
    fn test_directory_larger_than_one_listing() -> std::io::Result<()> {
        let names: Vec<_> = (0..3_000)
            .map(|n| OsString::from(format!("file-{n:04}.txt")))
            .collect();
        let source_dir = TempDir::new()?;
        for (size, name) in names.iter().enumerate() {
            fs::write(source_dir.path().join(name), vec![0; size])?;
        }
        let mounted = TestSetup::from_dir(source_dir.path())?;

        assert_eq!(mounted.list(""), names);
        for (size, name) in names.iter().enumerate() {
            let listed = fs::metadata(mounted.mount_path.join(name))?;
            assert_eq!(listed.len(), size as u64);
        }
        Ok(())
    }

    #[test]
    fn test_siblings_with_a_shared_prefix() -> std::io::Result<()> {
        let source_dir = TempDir::new()?;
        fs::create_dir(source_dir.path().join("a"))?;
        fs::create_dir(source_dir.path().join("ab"))?;
        fs::write(source_dir.path().join("a/one.txt"), "")?;
        fs::write(source_dir.path().join("ab/two.txt"), "")?;
        fs::write(source_dir.path().join("abc.txt"), "")?;
        let mounted = TestSetup::from_dir(source_dir.path())?;

        assert_eq!(mounted.list(""), ["a", "ab", "abc.txt"]);
        assert_eq!(mounted.list("a"), ["one.txt"]);
        assert_eq!(mounted.list("ab"), ["two.txt"]);
        Ok(())
    }

    #[test]
    fn test_directories_from_gnu_tar() -> std::io::Result<()> {
        let source_dir = TempDir::new()?;
        fs::create_dir(source_dir.path().join("empty"))?;
        fs::create_dir(source_dir.path().join("private"))?;
        fs::write(source_dir.path().join("private/key.txt"), "secret")?;
        fs::set_permissions(
            source_dir.path().join("private"),
            fs::Permissions::from_mode(0o700),
        )?;
        let mounted = TestSetup::from_gnu_tar(source_dir.path(), &["empty", "private"])?;

        assert_eq!(mounted.list(""), ["empty", "private"]);
        assert!(mounted.list("empty").is_empty());
        mounted.assert_is_dir("private", Some(0o700));
        mounted.assert_is_file("private/key.txt", None, Some("secret"));
        Ok(())
    }

    #[test]
    fn test_newest_version_of_a_file() -> std::io::Result<()> {
        let source_dir = TempDir::new()?;
        for version in ["old", "new"] {
            fs::create_dir(source_dir.path().join(version))?;
            fs::write(source_dir.path().join(version).join("note.txt"), version)?;
        }
        let mounted = TestSetup::from_gnu_tar(
            source_dir.path(),
            &["-C", "old", "note.txt", "-C", "../new", "note.txt"],
        )?;

        assert_eq!(mounted.list(""), ["note.txt"]);
        mounted.assert_is_file("note.txt", None, Some("new"));
        Ok(())
    }

    #[test]
    fn test_name_that_is_not_utf8() -> std::io::Result<()> {
        let name = OsStr::from_bytes(b"caf\xe9.txt");
        let source_dir = TempDir::new()?;
        fs::write(source_dir.path().join(name), "latin-1")?;
        let mounted = TestSetup::from_dir(source_dir.path())?;

        assert_eq!(mounted.list(""), [name]);
        assert_eq!(fs::read(mounted.mount_path.join(name))?, b"latin-1");
        Ok(())
    }

    #[test]
    fn test_name_that_is_too_long_to_list() -> std::io::Result<()> {
        let longest = "long".repeat(256);
        let too_long = "long".repeat(257);
        let names = [&longest, "note.txt", &too_long].map(OsString::from);
        let mut header = Header::new_gnu();
        header.set_size(0);
        let mut builder = Builder::new(Vec::new());
        for name in &names {
            builder.append_data(&mut header, name, std::io::empty())?;
        }
        let mounted = TestSetup::from_archive(&builder.into_inner()?)?;

        assert_eq!(mounted.list(""), names[..2]);
        Ok(())
    }

    #[test]
    fn test_archive_of_the_current_directory() -> std::io::Result<()> {
        let source_dir = TempDir::new()?;
        fs::create_dir(source_dir.path().join("sub"))?;
        fs::write(source_dir.path().join("sub/note.txt"), "nested")?;
        fs::set_permissions(source_dir.path(), fs::Permissions::from_mode(0o750))?;
        let mounted = TestSetup::from_gnu_tar(source_dir.path(), &["."])?;

        assert_eq!(mounted.list(""), ["sub"]);
        mounted.assert_is_dir("", Some(0o750));
        mounted.assert_is_file("sub/note.txt", None, Some("nested"));
        Ok(())
    }

    #[test]
    fn test_paths_outside_of_the_archive() -> std::io::Result<()> {
        let source_dir = TempDir::new()?;
        fs::create_dir(source_dir.path().join("sub"))?;
        fs::write(source_dir.path().join("relative.txt"), "above")?;
        fs::write(source_dir.path().join("absolute.txt"), "anywhere")?;
        let absolute_path = source_dir.path().join("absolute.txt");
        let absolute_path = absolute_path.to_str().unwrap();
        let mounted = TestSetup::from_gnu_tar(
            source_dir.path().join("sub"),
            &["-P", "../relative.txt", absolute_path],
        )?;

        mounted.assert_is_file("relative.txt", None, Some("above"));
        let inside_mount = absolute_path.trim_start_matches('/');
        mounted.assert_is_file(inside_mount, None, Some("anywhere"));
        Ok(())
    }

    #[test]
    fn test_symlink() -> std::io::Result<()> {
        let source_dir = TempDir::new()?;
        fs::create_dir(source_dir.path().join("versions"))?;
        fs::write(source_dir.path().join("versions/2.txt"), "second")?;
        symlink("versions/2.txt", source_dir.path().join("latest.txt"))?;
        let mounted = TestSetup::from_gnu_tar(source_dir.path(), &["latest.txt", "versions"])?;

        let target = fs::read_link(mounted.mount_path.join("latest.txt"))?;

        assert_eq!(target.to_str(), Some("versions/2.txt"));
        mounted.assert_is_file("latest.txt", None, Some("second"));
        Ok(())
    }

    #[test]
    fn test_hard_link() -> std::io::Result<()> {
        let source_dir = TempDir::new()?;
        fs::write(source_dir.path().join("one.txt"), "shared")?;
        fs::hard_link(
            source_dir.path().join("one.txt"),
            source_dir.path().join("two.txt"),
        )?;
        let mounted = TestSetup::from_gnu_tar(source_dir.path(), &["./one.txt", "./two.txt"])?;

        mounted.assert_is_file("two.txt", None, Some("shared"));
        let one = fs::metadata(mounted.mount_path.join("one.txt"))?;
        let two = fs::metadata(mounted.mount_path.join("two.txt"))?;
        assert_eq!(one.ino(), two.ino());
        assert_eq!(two.nlink(), 2);
        Ok(())
    }

    #[test]
    fn test_hard_links_to_something_else_than_a_file() -> std::io::Result<()> {
        let mut builder = Builder::new(Vec::new());
        let mut header = Header::new_gnu();
        header.set_mode(0o755);
        header.set_entry_type(EntryType::Directory);
        header.set_size(0);
        builder.append_data(&mut header, "directory/", std::io::empty())?;
        header.set_entry_type(EntryType::Link);
        builder.append_link(&mut header, "directory/itself", "directory")?;
        builder.append_link(&mut header, "other/link", "missing")?;
        let mounted = TestSetup::writable(&builder.into_inner()?)?;

        assert_eq!(mounted.list(""), ["directory"]);
        assert!(mounted.list("directory").is_empty());

        fs::write(mounted.mount_path.join("missing"), "")?;
        let mounted = mounted.remount()?;

        assert_eq!(mounted.list(""), ["directory", "missing"]);
        mounted.extract()?;
        Ok(())
    }

    #[test]
    fn test_sizes_of_items_without_content() -> std::io::Result<()> {
        let mut builder = Builder::new(Vec::new());
        let mut names = Vec::new();
        let mut append = |name: &str, entry_type, size, content: &[u8]| {
            let mut header = Header::new_ustar();
            header.set_path(name)?;
            header.set_entry_type(entry_type);
            header.set_link_name("file")?;
            header.set_mode(0o755);
            header.set_size(size);
            header.set_cksum();
            names.push(OsString::from(name));
            builder.append(&header, content)
        };
        append("file", EntryType::Regular, 5, b"first")?;
        for (name, entry_type) in [
            ("directory", EntryType::Directory),
            ("link", EntryType::Link),
            ("pipe", EntryType::Fifo),
            ("symlink", EntryType::Symlink),
        ] {
            append(name, entry_type, 5, b"")?;
            append(&format!("{name}.next"), EntryType::Regular, 0, b"")?;
        }
        // POSIX lets hard links have content in the pax format
        append("link.text", EntryType::Link, 5, b"first")?;
        append("link.zeros", EntryType::Link, 2_000, &[0; 2_000])?;
        append("next", EntryType::Regular, 4, b"next")?;
        append("last", EntryType::Link, 1_000_000, b"")?;
        let mounted = TestSetup::from_archive(&builder.into_inner()?)?;

        names.sort();
        assert_eq!(mounted.list(""), names);
        mounted.assert_is_file("next", None, Some("next"));
        for name in ["last", "link", "link.text", "link.zeros", "symlink"] {
            mounted.assert_is_file(name, None, Some("first"));
        }
        Ok(())
    }

    #[test]
    fn test_owner_and_mode_that_are_too_large() -> std::io::Result<()> {
        let mut header = tar::Header::new_gnu();
        header.set_uid(1 << 32);
        header.set_gid(1 << 32);
        header.set_mode(0o1_006_640);
        header.set_size(8);
        let mut builder = tar::Builder::new(Vec::new());
        builder.append_data(&mut header, "folder/note.txt", &b"readable"[..])?;
        let mounted = TestSetup::from_archive(&builder.into_inner()?)?;

        mounted.assert_is_file("folder/note.txt", Some(0o6640), Some("readable"));
        // the folders have no owner at all
        let whoever_mounts = unsafe { (libc::getuid(), libc::getgid()) };
        for path in ["", "folder", "folder/note.txt"] {
            let metadata = fs::metadata(mounted.mount_path.join(path))?;
            assert_eq!((metadata.uid(), metadata.gid()), whoever_mounts, "{path}");
        }
        Ok(())
    }

    #[test]
    fn test_attributes_with_line_breaks() -> std::io::Result<()> {
        let values = [
            "one line",
            "two\nlines",
            "an empty\n\nline",
            "a record\n14 path=wrong\n",
            "user::rw-\nuser:bob:r--\ngroup::r--\nmask::r--\nother::r--\n",
        ];
        let name = |number: usize| format!("{}\nof {number}", "long".repeat(40));
        let mut builder = tar::Builder::new(Vec::new());
        for (number, value) in values.iter().enumerate() {
            let content = format!("content {number}");
            let records = [
                ("SCHILY.xattr.user.note", *value),
                ("path", &name(number)),
                ("linkpath", &name(0)),
                ("size", &content.len().to_string()),
                ("uid", "3000000"),
                ("mtime", "1000000000.75"),
            ];
            let mut header = tar::Header::new_ustar();
            header.set_path("cut")?;
            header.set_mode(0o644);
            header.set_size(0); // as it is for a file that is too large for the field
            header.set_cksum();
            builder.append_pax_extensions(records.map(|(key, value)| (key, value.as_bytes())))?;
            builder.append(&header, content.as_bytes())?;

            header.set_path("cut link")?;
            header.set_entry_type(EntryType::Symlink);
            header.set_cksum();
            let link_name = format!("{number}\nlink");
            let records = [records[0], ("path", &link_name), records[2]];
            builder.append_pax_extensions(records.map(|(key, value)| (key, value.as_bytes())))?;
            builder.append(&header, std::io::empty())?;
        }
        let mounted = TestSetup::from_archive(&builder.into_inner()?)?;

        assert_eq!(mounted.list("").len(), 2 * values.len());
        for number in 0..values.len() {
            mounted.assert_is_file(
                &name(number),
                Some(0o644),
                Some(&format!("content {number}")),
            );
            let metadata = fs::metadata(mounted.mount_path.join(name(number)))?;
            assert_eq!(
                (metadata.uid(), metadata.mtime(), metadata.mtime_nsec()),
                (3_000_000, 1_000_000_000, 750_000_000)
            );
            let link = mounted.mount_path.join(format!("{number}\nlink"));
            assert_eq!(fs::read_link(link)?, Path::new(&name(0)));
        }
        Ok(())
    }

    #[test]
    fn test_pipe_and_device() -> std::io::Result<()> {
        let source_dir = TempDir::new()?;
        let status = Command::new("mkfifo")
            .arg(source_dir.path().join("pipe"))
            .status()?;
        assert!(status.success(), "Failed to create the pipe");
        let mounted = TestSetup::from_gnu_tar(source_dir.path(), &["pipe", "/dev/null"])?;

        let pipe = fs::metadata(mounted.mount_path.join("pipe"))?;
        let device = fs::metadata(mounted.mount_path.join("dev/null"))?;

        assert!(pipe.file_type().is_fifo());
        assert!(device.file_type().is_char_device());
        assert_eq!(device.rdev(), fs::metadata("/dev/null")?.rdev());
        Ok(())
    }

    #[test]
    fn test_header_for_the_whole_archive() -> std::io::Result<()> {
        let source_dir = TempDir::new()?;
        fs::write(source_dir.path().join("note.txt"), "")?;
        // `git archive` stores its commit in a header like this
        let mounted = TestSetup::from_gnu_tar(
            source_dir.path(),
            &["--format=pax", "--pax-option=comment=8dc9531", "note.txt"],
        )?;

        assert_eq!(mounted.list(""), ["note.txt"]);
        Ok(())
    }

    #[test]
    fn test_sparse_file() -> std::io::Result<()> {
        let source_dir = TempDir::new()?;
        let source_path = source_dir.path().join("disk.img");
        write_sparse_file(&source_path)?;
        for format in [
            &["--format=gnu"][..],
            &["--format=pax", "--sparse-version=0.0"],
            &["--format=pax", "--sparse-version=0.1"],
            &["--format=pax", "--sparse-version=1.0"],
        ] {
            let args = [format, &["--sparse", "disk.img"]].concat();
            let mounted = TestSetup::from_gnu_tar(source_dir.path(), &args)?;

            let content = fs::read(mounted.mount_path.join("disk.img"))?;

            assert!(content == fs::read(&source_path)?, "{format:?}");
        }
        Ok(())
    }

    #[test]
    fn test_archive_deleted_while_mounted() -> std::io::Result<()> {
        let source_dir = TempDir::new()?;
        fs::write(source_dir.path().join("note.txt"), "still here")?;
        let mounted = TestSetup::from_dir(source_dir.path())?;

        fs::remove_file(&mounted.archive_path)?;

        mounted.assert_is_file("note.txt", None, Some("still here"));
        Ok(())
    }

    #[test]
    fn test_locked_by_another_mount() {
        let error_on_smb = io::Error::from_raw_os_error(libc::EACCES);
        let no_locks = io::Error::from_raw_os_error(libc::ENOLCK);

        assert!(lock(Err(TryLockError::WouldBlock), "in use").is_err());
        assert!(lock(Err(TryLockError::Error(error_on_smb)), "in use").is_err());
        assert!(lock(Err(TryLockError::Error(no_locks)), "in use").is_ok());
    }
}
