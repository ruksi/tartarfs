use super::*;
use fuser::BackgroundSession;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;
use walkdir::WalkDir;

pub struct TestSetup {
    pub(crate) archive_path: PathBuf, // the path to the tar archive to test
    pub(crate) mount_path: PathBuf,   // the path to the mount point to test
    session: BackgroundSession,       // unmounts on drop, so must drop before the workspace
    save: Box<dyn Fn() -> std::io::Result<()>>,
    test_dir: TempDir, // the test workspace with the archive and mount point
}

impl TestSetup {
    /// Create a new test setup from a directory files to be archived.
    /// This creates the tar and mounts it which you can then test using
    /// the various `assert` methods.
    pub fn from_dir<P: AsRef<Path>>(source_dir: P) -> std::io::Result<Self> {
        let test_dir = TempDir::new()?;
        let archive_path = test_dir.path().join("test.tar");

        let tar_file = fs::File::create(&archive_path)?;
        let mut builder = tar::Builder::new(tar_file);

        let source_dir = source_dir.as_ref();
        for entry in WalkDir::new(source_dir) {
            let entry = entry?;
            let path = entry.path();
            let relative_path = path
                .strip_prefix(source_dir)
                .expect("Path must be under source directory");

            if relative_path.as_os_str().is_empty() {
                continue; // skip root, we don't want to archive _that_
            }

            if path.is_file() {
                builder.append_path_with_name(path, relative_path)?;
            } else if path.is_dir() {
                builder.append_dir(relative_path, path)?;
            }
        }
        builder.finish()?;

        Self::mount(test_dir, archive_path)
    }

    /// Create a new test setup from an archive that GNU tar creates
    /// when run in the directory with the arguments.
    pub fn from_gnu_tar<P: AsRef<Path>>(source_dir: P, args: &[&str]) -> std::io::Result<Self> {
        let test_dir = TempDir::new()?;
        let archive_path = test_dir.path().join("test.tar");

        let status = Command::new("tar")
            .arg("--create")
            .arg("--file")
            .arg(&archive_path)
            .args(args)
            .current_dir(source_dir)
            .status()?;
        assert!(status.success(), "Failed to create the archive");

        Self::mount(test_dir, archive_path)
    }

    /// Create a new test setup from the content of an archive.
    pub fn from_archive(content: &[u8]) -> std::io::Result<Self> {
        let test_dir = TempDir::new()?;
        let archive_path = test_dir.path().join("test.tar");
        fs::write(&archive_path, content)?;

        Self::mount(test_dir, archive_path)
    }

    /// Create a new test setup that can be written to, from the content of an archive.
    pub fn writable(content: &[u8]) -> std::io::Result<Self> {
        Self::writable_with(content, Backlog::default())
    }

    /// Create a new test setup that can be written to, with a limit on what there is to save.
    pub fn writable_with(content: &[u8], backlog: Backlog) -> std::io::Result<Self> {
        let test_dir = TempDir::new()?;
        let archive_path = test_dir.path().join("test.tar");
        fs::write(&archive_path, content)?;

        let filesystem = TartarFS::writable(&archive_path, Arc::new(backlog))?;
        Self::mount_filesystem(test_dir, archive_path, filesystem)
    }

    /// Unmount, which saves what has been added, and mount the archive again for reading.
    pub fn remount(self) -> std::io::Result<Self> {
        self.session.umount_and_join()?;
        (self.save)()?;
        Self::mount(self.test_dir, self.archive_path)
    }

    /// Extract the archive with GNU tar, which must have nothing to complain about.
    pub fn extract(&self) -> std::io::Result<TempDir> {
        let mut archive = tar::Archive::new(fs::File::open(&self.archive_path)?);
        let mut comments_in_a_row = 0;
        for entry in archive.entries()? {
            let entry = entry?;
            if entry.header().entry_type().is_pax_global_extensions() {
                assert_ne!(
                    entry.size(),
                    0,
                    "libarchive 3.8.9 can't read empty comments"
                );
                comments_in_a_row += 1;
            } else {
                comments_in_a_row = 0;
            }
            assert!(
                comments_in_a_row <= 1,
                "libarchive reads one comment before each entry"
            );
        }
        assert_eq!(
            comments_in_a_row, 0,
            "Python can't read a comment at the end"
        );

        let target_dir = TempDir::new()?;
        let output = Command::new("tar")
            .arg("--extract")
            .arg("--file")
            .arg(&self.archive_path)
            .current_dir(&target_dir)
            .output()?;
        assert_eq!(String::from_utf8_lossy(&output.stderr), "");
        assert!(output.status.success(), "Failed to extract the archive");
        Ok(target_dir)
    }

    fn mount(test_dir: TempDir, archive_path: PathBuf) -> std::io::Result<Self> {
        let filesystem = TartarFS::new(&archive_path)?;
        Self::mount_filesystem(test_dir, archive_path, filesystem)
    }

    fn mount_filesystem(
        test_dir: TempDir,
        archive_path: PathBuf,
        filesystem: TartarFS,
    ) -> std::io::Result<Self> {
        let mount_path = test_dir.path().join("mount");
        fs::create_dir_all(&mount_path)?;

        let save = Box::new(filesystem.saver());
        let config = filesystem.mount_config("test.tar");
        let session = fuser::spawn_mount(filesystem, &mount_path, &config)?;

        Ok(Self {
            archive_path,
            mount_path,
            session,
            save,
            test_dir,
        })
    }

    /// Assert that a path is a file in the mounted filesystem with expected contents and mode.
    pub fn assert_is_file(
        &self,
        path: &str,
        expected_mode: Option<u32>,
        expected_content: Option<&str>,
    ) {
        let full_path = self.mount_path.join(path);
        assert!(
            full_path.is_file(),
            "Path {} should be a file in mounted filesystem",
            path
        );

        if let Some(expected) = expected_content {
            let content = fs::read_to_string(&full_path)
                .unwrap_or_else(|e| panic!("Failed to read file {}: {}", path, e));
            assert_eq!(
                content, expected,
                "File {} content mismatch.\nExpected: {}\nActual: {}",
                path, expected, content
            );
        }

        if let Some(expected_mode) = expected_mode {
            let metadata = fs::metadata(&full_path)
                .unwrap_or_else(|e| panic!("Failed to get metadata for {}: {}", path, e));
            let mode = metadata.mode() & 0o7777;
            assert_eq!(
                mode, expected_mode,
                "File {} mode mismatch.\nExpected: {:o}\nActual: {:o}",
                path, expected_mode, mode
            );
        }
    }

    /// Assert that a path is a directory with expected mode
    pub fn assert_is_dir(&self, path: &str, expected_mode: Option<u32>) {
        let full_path = self.mount_path.join(path);
        assert!(
            full_path.is_dir(),
            "Path {} should be a directory in mounted filesystem",
            path
        );

        if let Some(expected_mode) = expected_mode {
            let metadata = fs::metadata(&full_path)
                .unwrap_or_else(|e| panic!("Failed to get metadata for {}: {}", path, e));
            let mode = metadata.mode() & 0o7777;
            assert_eq!(
                mode, expected_mode,
                "Directory {} mode mismatch.\nExpected: {:o}\nActual: {:o}",
                path, expected_mode, mode
            );
        }
    }

    /// List the names in a directory of the mounted filesystem in alphabetical order.
    pub fn list(&self, path: &str) -> Vec<OsString> {
        let mut names: Vec<_> = fs::read_dir(self.mount_path.join(path))
            .and_then(|entries| entries.map(|entry| Ok(entry?.file_name())).collect())
            .unwrap_or_else(|e| panic!("Failed to list {}: {}", path, e));
        names.sort();
        names
    }
}

/// A file with holes, in more pieces than fit in the first header of an archive.
pub fn write_sparse_file(path: &Path) -> std::io::Result<()> {
    let file = fs::File::create(path)?;
    file.set_len(4_000_000)?;
    for piece in 1..=30 {
        file.write_all_at(&[piece as u8; 5_000], piece * 131_072)?;
    }
    Ok(())
}
