use super::archive_writer::ArchiveWriter;
use super::entry::{encode_comment, MAX_COMMENT_SIZE};
use crate::tartarfs::index::ERASED_LABEL;
use crate::test_utils::{write_sparse_file, TestSetup};
use crate::{Backlog, TartarFS};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{CString, OsString};
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::iter;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{
    chown, symlink, FileExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt,
};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime};
use tar::{Archive, Builder, EntryType, Header};
use tempfile::TempDir;
use walkdir::WalkDir;

/// An archive like the ones from GNU tar, with empty blocks after its end marker.
fn padded_archive() -> io::Result<Vec<u8>> {
    let mut builder = Builder::new(Vec::new());
    let mut header = Header::new_gnu();
    header.set_mode(0o755);
    header.set_entry_type(EntryType::Directory);
    header.set_size(0);
    builder.append_data(&mut header, "original/", io::empty())?;
    let mut header = Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(5);
    builder.append_data(&mut header, "original/note.txt", &b"hello"[..])?;
    let mut archive = builder.into_inner()?;
    archive.resize(10_240, 0);
    Ok(archive)
}

/// The content of every version of a file in an archive.
fn saved_versions(archive_path: &Path, path: &str) -> io::Result<Vec<String>> {
    let mut versions = Vec::new();
    for entry in Archive::new(fs::File::open(archive_path)?).entries()? {
        let mut entry = entry?;
        if entry.path()? == Path::new(path) {
            versions.push(io::read_to_string(&mut entry)?);
        }
    }
    Ok(versions)
}

/// The content of an archive, with empty bytes in place of older versions that can still be there.
fn read_newest(archive_path: &Path) -> io::Result<String> {
    let mut content = fs::read(archive_path)?;
    let mut newest = HashMap::new();
    let mut older = Vec::new();
    let mut start = 0;
    for entry in Archive::new(&content[..]).entries()? {
        let entry = entry?;
        let end = (entry.raw_file_position() + entry.size()).next_multiple_of(512);
        if !entry.header().entry_type().is_pax_global_extensions() {
            let path = entry.path()?.into_owned();
            older.extend(newest.insert(path, start as usize..end as usize));
        }
        start = end;
    }
    older.into_iter().for_each(|range| content[range].fill(0));
    Ok(String::from_utf8_lossy(&content).into_owned())
}

/// Where an archive has the content of each entry.
fn content_positions(archive_path: &Path) -> io::Result<Vec<u64>> {
    let mut archive = Archive::new(fs::File::open(archive_path)?);
    let entries = archive.entries()?;
    entries
        .map(|entry| Ok(entry?.raw_file_position()))
        .collect()
}

/// Where the end marker of an archive starts.
fn end_of_entries(archive_path: &Path) -> io::Result<u64> {
    let mut end = 0;
    for entry in Archive::new(fs::File::open(archive_path)?).entries()? {
        let entry = entry?;
        end = (entry.raw_file_position() + entry.size()).next_multiple_of(512);
    }
    Ok(end)
}

/// Everything in a directory, with the content or target of each and the first of its names.
fn describe(directory: &Path) -> io::Result<Vec<(PathBuf, String)>> {
    let mut first_names = HashMap::new();
    let mut described = Vec::new();
    for entry in WalkDir::new(directory).sort_by_file_name() {
        let entry = entry?;
        let path = entry.path().strip_prefix(directory).unwrap().to_owned();
        let metadata = fs::symlink_metadata(entry.path())?;
        let content = match metadata.is_file() {
            true => {
                let first_name = first_names.entry(metadata.ino()).or_insert(path.clone());
                let content = fs::read_to_string(entry.path())?;
                let (mode, links) = (metadata.mode() & 0o777, metadata.nlink());
                format!("{content}, {mode:o}, {links} names from {first_name:?}")
            }
            false => format!("{:?}", fs::read_link(entry.path()).ok()),
        };
        described.push((path, content));
    }
    Ok(described)
}

/// Write a file that is in the archive at once, with everything that was closed before.
fn write_synced(path: impl AsRef<Path>, content: &str) -> io::Result<()> {
    let mut file = fs::File::create(path)?;
    file.write_all(content.as_bytes())?;
    file.sync_all()
}

/// Have the archive up to date with every file, also those that the kernel hasn't told to be closed
/// yet.
fn sync_files(directory: &Path) -> io::Result<()> {
    for entry in WalkDir::new(directory) {
        let entry = entry?;
        if entry.file_type().is_file() {
            fs::File::open(entry.path())?.sync_all()?;
        }
    }
    fs::File::open(directory)?.sync_all()
}

/// Change the size of a file without opening it, unlike `File::set_len`, as that would put off saving
/// it.
fn truncate(path: &Path, size: i64) -> io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    match unsafe { libc::truncate(path.as_ptr(), size) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[test]
fn test_add_directories() -> io::Result<()> {
    let long_name = "long".repeat(50);
    let mounted = TestSetup::writable(&padded_archive()?)?;

    fs::create_dir_all(mounted.mount_path.join("new/nested"))?;
    fs::create_dir(mounted.mount_path.join("original").join(&long_name))?;
    let duplicate = fs::create_dir(mounted.mount_path.join("new"));

    assert_eq!(duplicate.unwrap_err().kind(), ErrorKind::AlreadyExists);
    let mounted_again = |mounted: &TestSetup| {
        assert_eq!(mounted.list(""), ["new", "original"]);
        assert_eq!(mounted.list("new"), ["nested"]);
        assert_eq!(mounted.list("original"), [&long_name, "note.txt"]);
        assert!(mounted.list("new/nested").is_empty());
        mounted.assert_is_file("original/note.txt", None, Some("hello"));
    };
    mounted_again(&mounted);
    let mounted = mounted.remount()?;
    mounted_again(&mounted);
    let extracted = mounted.extract()?;
    assert!(extracted.path().join("new/nested").is_dir());
    assert!(extracted.path().join("original").join(long_name).is_dir());
    Ok(())
}

#[test]
fn test_add_to_directories_with_a_group() -> io::Result<()> {
    let mut builder = Builder::new(Vec::new());
    let mut header = Header::new_gnu();
    header.set_mode(0o2775);
    header.set_gid(12345);
    header.set_entry_type(EntryType::Directory);
    header.set_size(0);
    builder.append_data(&mut header, "shared/", io::empty())?;
    let mounted = TestSetup::writable(&builder.into_inner()?)?;
    let shared = mounted.mount_path.join("shared");

    fs::create_dir(shared.join("new"))?;
    fs::write(shared.join("new/note.txt"), "hello")?;
    symlink("note.txt", shared.join("new/link"))?;

    let mounted = mounted.remount()?;
    let shared = mounted.mount_path.join("shared");
    for (path, setgid) in [("new", 0o2000), ("new/note.txt", 0), ("new/link", 0)] {
        let metadata = fs::symlink_metadata(shared.join(path))?;
        let found = (metadata.gid(), metadata.mode() & 0o2000);
        assert_eq!(found, (12345, setgid), "{path}");
    }
    Ok(())
}

#[test]
fn test_add_files() -> io::Result<()> {
    let long_name = "long".repeat(50);
    let files = [
        ("empty.txt", Vec::new()),
        ("original/new.txt", b"new".to_vec()),
        (&long_name, vec![b'x'; 512]),
        (
            "numbers.bin",
            (0..1_000_000u32).flat_map(u32::to_le_bytes).collect(),
        ),
    ];
    let mounted = TestSetup::writable(&padded_archive()?)?;

    for (path, content) in &files {
        fs::write(mounted.mount_path.join(path), content)?;
    }
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o750)
        .open(mounted.mount_path.join("script.sh"))?;

    let assert_same = |directory: &Path, when: &str| -> io::Result<()> {
        for (path, content) in &files {
            let is_same = &fs::read(directory.join(path))? == content;
            assert!(is_same, "{path} is different {when}");
        }
        Ok(())
    };
    assert_same(&mounted.mount_path, "before saving")?;
    let mounted = mounted.remount()?;
    assert_same(&mounted.mount_path, "after saving")?;
    assert_same(mounted.extract()?.path(), "when extracted")?;
    mounted.assert_is_file("script.sh", Some(0o750), Some(""));
    mounted.assert_is_file("original/note.txt", None, Some("hello"));

    for entry in Archive::new(fs::File::open(&mounted.archive_path)?).entries()? {
        let entry = entry?;
        if files
            .iter()
            .any(|(path, _)| entry.path_bytes() == path.as_bytes())
        {
            let entry_type = entry.header().as_old().linkflag;
            let reason =
                "Python takes others for directories if a slash is where a long path is cut";
            assert_eq!(entry_type, [b'0'], "{reason}");
        }
    }
    Ok(())
}

#[test]
fn test_add_symlinks() -> io::Result<()> {
    let long_target = "long/".repeat(50);
    let links = [
        ("note.txt", "original/note.txt"),
        ("untidy", "..//original/./note.txt/"),
        ("missing", &long_target),
    ];
    let mounted = TestSetup::writable(&padded_archive()?)?;

    for (name, target) in links {
        symlink(target, mounted.mount_path.join(name))?;
    }

    let assert_same = |directory: &Path| -> io::Result<()> {
        for (name, target) in links {
            assert_eq!(fs::read_link(directory.join(name))?.as_os_str(), target);
        }
        assert_eq!(fs::read(directory.join("note.txt"))?, b"hello");
        Ok(())
    };
    assert_same(&mounted.mount_path)?;
    let mounted = mounted.remount()?;
    assert_same(&mounted.mount_path)?;
    assert_same(mounted.extract()?.path())
}

#[test]
fn test_add_pipes() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let pipe = mounted.mount_path.join("pipe");
    let made_pipe = Command::new("mkfifo")
        .arg("--mode=600")
        .arg(&pipe)
        .status()?;
    assert!(made_pipe.success());
    let directory = fs::File::open(&mounted.mount_path)?;
    // the kernel only takes socket paths of up to 108 bytes, temporary directories can be longer
    let short_path = format!("/proc/self/fd/{}/socket", directory.as_raw_fd());
    let socket = UnixListener::bind(short_path);
    assert_eq!(socket.unwrap_err().kind(), ErrorKind::PermissionDenied);
    drop(directory);

    let mounted = mounted.remount()?;
    let saved = fs::File::open(&mounted.archive_path)?;
    for entry in Archive::new(saved).entries()? {
        let header = entry?.header().clone();
        if header.entry_type() == EntryType::Fifo {
            assert_eq!(header.device_major()?, Some(0)); // BusyBox would refuse others
            assert_eq!(header.device_minor()?, Some(0));
        }
    }
    assert_eq!(mounted.list(""), ["original", "pipe"]);
    for path in [pipe, mounted.extract()?.path().join("pipe")] {
        let metadata = fs::symlink_metadata(path)?;
        assert!(metadata.file_type().is_fifo());
        assert_eq!(metadata.mode() & 0o777, 0o600);
    }
    Ok(())
}

#[test]
fn test_move_and_add_devices() -> io::Result<()> {
    let mut builder = Builder::new(Vec::new());
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Block);
    header.set_mode(0o640);
    header.set_size(0);
    header.set_device_major(259)?;
    header.set_device_minor(70_000)?;
    builder.append_data(&mut header, "disk", io::empty())?;
    let mounted = TestSetup::writable(&builder.into_inner()?)?;

    let long_name = "long".repeat(50);
    let moved = mounted.mount_path.join(&long_name);
    fs::rename(mounted.mount_path.join("disk"), &moved)?;
    // anybody can add a device with this number, the others need root
    let added = mounted.mount_path.join("added");
    let made_device = Command::new("mknod")
        .arg(&added)
        .args(["c", "0", "0"])
        .status()?;
    assert!(made_device.success());

    let mounted = mounted.remount()?;
    assert_eq!(mounted.list(""), ["added", &long_name]);
    let metadata = fs::symlink_metadata(moved)?;
    assert!(metadata.file_type().is_block_device());
    assert_eq!(metadata.rdev(), libc::makedev(259, 70_000));
    assert_eq!(metadata.mode() & 0o777, 0o640);
    let metadata = fs::symlink_metadata(added)?;
    assert!(metadata.file_type().is_char_device());
    assert_eq!(metadata.rdev(), 0);
    Ok(())
}

#[test]
fn test_write_in_any_order() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = mounted.mount_path.join("note.txt");

    let file = fs::File::create(&path)?;
    file.write_all_at(b"end", 5)?;
    file.write_all_at(b"start", 0)?;
    file.write_all_at(b"!", 10)?;
    let while_open = fs::read(&path)?;
    drop(file);

    assert_eq!(while_open, b"startend\0\0!");
    assert_eq!(fs::metadata(&path)?.len(), 11);
    let mounted = mounted.remount()?;
    assert_eq!(fs::read(mounted.mount_path.join("note.txt"))?, while_open);
    Ok(())
}

#[test]
fn test_change_a_saved_file() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = mounted.mount_path.join("note.txt");
    let mut file = fs::File::create(&path)?;

    file.write_all(b"first")?;
    file.sync_all()?;
    assert_eq!(
        saved_versions(&mounted.archive_path, "note.txt")?,
        ["first"]
    );
    assert_eq!(fs::read(&path)?, b"first");
    file.write_all(b" second")?;
    drop(file);
    assert_eq!(fs::read(&path)?, b"first second");
    fs::File::open(&mounted.mount_path)?.sync_all()?;
    assert_eq!(fs::read(&path)?, b"first second");
    fs::OpenOptions::new()
        .append(true)
        .open(&path)?
        .write_all(b" third")?;

    let mounted = mounted.remount()?;
    mounted.assert_is_file("note.txt", None, Some("first second third"));
    let versions = saved_versions(&mounted.archive_path, "note.txt")?;
    assert_eq!(versions, ["first second third"]);
    Ok(())
}

#[test]
fn test_change_a_large_file() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = mounted.mount_path.join("disk.img");
    let mut expected = vec![b'a'; 700_000];
    fs::write(&path, &expected)?;
    let file = fs::OpenOptions::new().write(true).open(&path)?;

    for (position, content) in [(700_000, b'b'), (2_500_000, b'c'), (0, b'd')] {
        expected.resize(expected.len().max(position + 700_000), 0);
        expected[position..position + 700_000].fill(content);
        file.write_all_at(&[content; 700_000], position as u64)?;
        assert!(fs::read(&path)? == expected, "different before saving");
        file.sync_all()?;
        assert!(fs::read(&path)? == expected, "different after saving");
    }
    drop(file);

    let mounted = mounted.remount()?;
    assert!(fs::read(mounted.mount_path.join("disk.img"))? == expected);
    Ok(())
}

#[test]
fn test_edit_in_place() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = |name: &str| mounted.mount_path.join(name);
    write_synced(path("large.bin"), &"secret".repeat(500_000))?;
    write_synced(path("small.bin"), &"secret".repeat(500))?;
    fs::hard_link(path("small.bin"), path("link.bin"))?;
    sync_files(&mounted.mount_path)?;
    let end_before = end_of_entries(&mounted.archive_path)?;

    for name in ["large.bin", "small.bin"] {
        let mut expected = fs::read(path(name))?;
        let file = fs::OpenOptions::new().write(true).open(path(name))?;
        for (position, text) in [
            (1_000, "in the middle"),
            (expected.len() - 2, "after the end"),
        ] {
            expected.resize(expected.len().max(position + text.len()), 0);
            expected[position..position + text.len()].copy_from_slice(text.as_bytes());
            file.write_all_at(text.as_bytes(), position as u64)?;
            assert!(fs::read(path(name))? == expected, "{name} before saving");
            file.sync_all()?;
            assert!(fs::read(path(name))? == expected, "{name} after saving");
        }
        file.set_len(expected.len() as u64 - 50)?;
        file.sync_all()?;
    }

    assert_eq!(end_of_entries(&mounted.archive_path)?, end_before);
    let expected = describe(&mounted.mount_path)?;
    let mounted = mounted.remount()?;
    assert_eq!(end_of_entries(&mounted.archive_path)?, end_before);
    assert!(describe(&mounted.mount_path)? == expected);
    assert!(describe(mounted.extract()?.path())? == expected);
    let archive = String::from_utf8_lossy(&fs::read(&mounted.archive_path)?).into_owned();
    assert!(
        !archive.contains("after the end"),
        "what was cut off is left"
    );
    Ok(())
}

#[test]
fn test_edit_files_with_exact_times_in_place() -> io::Result<()> {
    let content = "large".repeat(300_000);
    let mut builder = Builder::new(Vec::new());
    for name in ["edited.bin", "last.log"] {
        let mut header = Header::new_ustar();
        header.set_mode(0o644);
        header.set_mtime(1_000_000_000);
        header.set_size(content.len() as u64);
        builder.append_pax_extensions([("mtime", &b"1000000000.25"[..])])?;
        builder.append_data(&mut header, name, content.as_bytes())?;
    }
    let mounted = TestSetup::writable(&builder.into_inner()?)?;
    let positions = content_positions(&mounted.archive_path)?;

    for (name, position) in [("edited.bin", 10), ("last.log", content.len() as u64)] {
        let path = mounted.mount_path.join(name);
        let file = fs::OpenOptions::new().write(true).open(path)?;
        file.write_all_at(b"changed", position)?;
        file.sync_all()?;
    }

    assert_eq!(content_positions(&mounted.archive_path)?, positions);
    let expected = describe(&mounted.mount_path)?;
    let modified = |name| fs::metadata(mounted.mount_path.join(name))?.modified();
    let times = [modified("edited.bin")?, modified("last.log")?];
    let mounted = mounted.remount()?;
    assert_eq!(content_positions(&mounted.archive_path)?, positions);
    let extracted = mounted.extract()?;
    assert!(describe(&mounted.mount_path)? == expected);
    assert!(describe(extracted.path())? == expected);
    for (name, time) in ["edited.bin", "last.log"].into_iter().zip(times) {
        let file = fs::metadata(mounted.mount_path.join(name))?;
        assert!(file.mtime() > 1_000_000_001);
        assert_eq!(file.modified()?, time);
        let extracted = fs::metadata(extracted.path().join(name))?;
        let extracted_time = (extracted.mtime(), extracted.mtime_nsec());
        assert_eq!(extracted_time, (file.mtime(), 0));
    }
    Ok(())
}

#[test]
fn test_grow_in_place() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = |name: &str| mounted.mount_path.join(name);
    let large = "large".repeat(300_000);
    write_synced(path("first.log"), &large)?;
    write_synced(path("gap"), &large)?;
    write_synced(path("gap"), "")?;
    write_synced(path("last.log"), &large.repeat(2))?;
    let end_before = end_of_entries(&mounted.archive_path)?;

    for (name, growth) in [("first.log", 0), ("last.log", 80 * 512)] {
        let mut file = fs::OpenOptions::new().append(true).open(path(name))?;
        for number in 100..120 {
            file.write_all(&number.to_string().repeat(700).as_bytes()[..2048])?;
            file.write_all_at(b"edited", number * 10_000)?;
            file.sync_all()?;
        }
        let end = end_of_entries(&mounted.archive_path)?;
        assert_eq!(end, end_before + growth, "after {name}");
    }

    write_synced(path("small.log"), &"small".repeat(1_000))?;
    let end_before = end_of_entries(&mounted.archive_path)?;
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(path("small.log"))?;
    for _ in 0..20 {
        file.write_all(&[b'x'; 1024])?;
        file.sync_all()?;
    }
    drop(file);
    let end = end_of_entries(&mounted.archive_path)?;
    assert_eq!(end, end_before + 20 * 1024, "after small.log");

    write_synced(path("mostly new"), "")?;
    let start_of_new = || -> io::Result<Option<u64>> {
        let mut start = None;
        for entry in Archive::new(fs::File::open(&mounted.archive_path)?).entries()? {
            let entry = entry?;
            if entry.path()? == Path::new("mostly new") {
                start = Some(entry.raw_header_position()); // the last one is what counts
            }
        }
        Ok(start)
    };
    let start = start_of_new()?;
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(path("mostly new"))?;
    file.write_all(&large.as_bytes()[..1_200_000])?;
    file.sync_all()?;
    assert_ne!(start_of_new()?, start, "a kill could have damaged the file");
    drop(file);

    fs::remove_file(path("last.log"))?;
    let expected = describe(&mounted.mount_path)?;
    let mounted = mounted.remount()?;
    assert!(describe(&mounted.mount_path)? == expected);
    assert!(describe(mounted.extract()?.path())? == expected);
    let archive = String::from_utf8_lossy(&fs::read(&mounted.archive_path)?).into_owned();
    assert_eq!(
        archive.matches("119119119").count(),
        227,
        "only in first.log"
    );
    Ok(())
}

#[test]
fn test_change_attributes() -> io::Result<()> {
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let changed = [
        ("", 0o750),
        ("original", 0o700),
        ("original/note.txt", 0o600),
        ("new", 0o2755),
        ("new/note.txt", 0o604),
    ];
    let mounted = TestSetup::writable(&padded_archive()?)?;
    fs::create_dir(mounted.mount_path.join("new"))?;
    write_synced(mounted.mount_path.join("new/note.txt"), "hello")?;
    let end_before = end_of_entries(&mounted.archive_path)?;

    for (path, mode) in changed {
        let path = mounted.mount_path.join(path);
        fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        fs::File::open(&path)?.set_modified(time)?;
    }
    let given_away = chown(mounted.mount_path.join("new"), Some(0), None);

    assert_eq!(given_away.unwrap_err().kind(), ErrorKind::PermissionDenied);
    let assert_same = |mounted: &TestSetup| -> io::Result<()> {
        for (path, mode) in changed {
            let metadata = fs::metadata(mounted.mount_path.join(path))?;
            assert_eq!(metadata.mode() & 0o7777, mode, "mode of {path}");
            assert_eq!(metadata.modified()?, time, "time of {path}");
        }
        mounted.assert_is_file("original/note.txt", None, Some("hello"));
        mounted.assert_is_file("new/note.txt", None, Some("hello"));
        Ok(())
    };
    assert_same(&mounted)?;
    let mounted = mounted.remount()?;
    assert_same(&mounted)?;
    let extracted = mounted.extract()?;
    for (path, _) in changed {
        let metadata = fs::metadata(extracted.path().join(path))?;
        assert_eq!(metadata.modified()?, time, "extracted time of {path}");
    }
    // only the mount point gets an entry, as the archive has one for everything else
    assert_eq!(end_of_entries(&mounted.archive_path)?, end_before + 512);
    Ok(())
}

#[test]
fn test_emptying_a_file_takes_away_the_setuid_bit() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = mounted.mount_path.join("original/note.txt");
    // without the permission to run it, the setgid bit is for locking
    for (before, after) in [(0o6755, 0o755), (0o2644, 0o2644)] {
        fs::set_permissions(&path, fs::Permissions::from_mode(before))?;
        fs::File::create(&path)?;

        assert_eq!(fs::metadata(&path)?.mode() & 0o7777, after, "{before:o}");
    }
    Ok(())
}

#[test]
fn test_change_only_the_access_time() -> io::Result<()> {
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let archive = padded_archive()?;
    let mounted = TestSetup::writable(&archive)?;
    let path = mounted.mount_path.join("original/note.txt");
    let modified = fs::metadata(&path)?.modified()?;

    fs::File::open(&path)?.set_times(fs::FileTimes::new().set_accessed(time))?;

    assert_eq!(mounted.list("original"), ["note.txt"]); // which also gets the attributes
    let metadata = fs::metadata(&path)?;
    assert_eq!(
        (metadata.accessed()?, metadata.modified()?),
        (time, modified)
    );
    let mounted = mounted.remount()?;
    assert!(fs::read(&mounted.archive_path)? == archive, "it was saved");
    Ok(())
}

#[test]
fn test_give_files_only_to_our_own_groups() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = mounted.mount_path.join("original/note.txt");
    let groups = Command::new("id").arg("-G").output()?;
    let groups = String::from_utf8_lossy(&groups.stdout);
    let groups: Vec<u32> = groups.split_whitespace().flat_map(str::parse).collect();
    let other = (0..).find(|group| !groups.contains(group));

    for group in groups {
        chown(&path, None, Some(group))?;
        assert_eq!(fs::metadata(&path)?.gid(), group);
    }
    let given_away = chown(&path, None, other);

    assert_eq!(given_away.unwrap_err().kind(), ErrorKind::PermissionDenied);
    Ok(())
}

#[test]
fn test_permissions_of_other_owners_apply_to_us() -> io::Result<()> {
    let mut builder = Builder::new(Vec::new());
    for (path, mode) in [
        ("open/", 0o700),
        ("open/file", 0o600),
        ("open/fixed", 0o477),
        ("open/secret", 0o277),
        ("open/subdirectory/", 0o577),
        ("full/", 0o577),
        ("full/file", 0o600),
        ("unlisted/", 0o377),
        ("closed/", 0o677),
        ("closed/file", 0o600),
    ] {
        let mut header = Header::new_gnu();
        header.set_mode(mode);
        header.set_uid(0);
        header.set_size(0);
        if path.ends_with('/') {
            header.set_entry_type(EntryType::Directory);
        }
        builder.append_data(&mut header, path, io::empty())?;
    }
    let mounted = TestSetup::writable(&builder.into_inner()?)?;
    let path = |name: &str| mounted.mount_path.join(name);
    let has_access = |flag: &str, name: &str| {
        let status = Command::new("test").arg(flag).arg(path(name)).status();
        status.map(|status| status.success())
    };

    let refused = [
        ("write", fs::write(path("open/fixed"), "")),
        ("read", fs::read(path("open/secret")).map(drop)),
        ("list", fs::read_dir(path("unlisted")).map(drop)),
        ("enter", fs::read(path("closed/file")).map(drop)),
        ("create", fs::write(path("full/new"), "")),
        ("add directory", fs::create_dir(path("full/new"))),
        ("add symlink", symlink("file", path("full/new"))),
        ("link", fs::hard_link(path("open/file"), path("full/new"))),
        ("delete", fs::remove_file(path("full/file"))),
        ("move out", fs::rename(path("full/file"), path("open/new"))),
        ("move in", fs::rename(path("open/file"), path("full/new"))),
        (
            "change parent",
            fs::rename(path("open/subdirectory"), path("moved")),
        ),
    ];
    for (action, result) in refused {
        let error = result.expect_err(action);
        assert_eq!(error.kind(), ErrorKind::PermissionDenied, "{action}");
    }
    assert_eq!(mounted.list("closed"), ["file"]);
    assert!(fs::metadata(path("closed/file")).is_err());
    assert!(!has_access("-w", "open/fixed")?);
    assert!(!has_access("-x", "open/file")?);

    assert!(has_access("-w", "open/file")?);
    fs::write(path("full/file"), "edited")?;
    fs::rename(path("open/subdirectory"), path("open/renamed"))?;
    let mut options = fs::OpenOptions::new();
    let mut fixed = options
        .write(true)
        .create_new(true)
        .mode(0o400)
        .open(path("open/new"))?;
    fixed.write_all(b"written once")?;
    fixed.set_len(7)?;
    drop(fixed);
    fs::set_permissions(path("open/fixed"), fs::Permissions::from_mode(0o600))?;
    fs::write(path("open/fixed"), "allowed")?;

    // nobody could change the permissions here
    let mounted = mounted.remount()?;
    mounted.assert_is_file("open/new", Some(0o400), Some("written"));
    mounted.assert_is_file("open/secret", Some(0o277), Some(""));
    mounted.assert_is_file("closed/file", Some(0o600), Some(""));
    Ok(())
}

#[test]
fn test_exact_times() -> io::Result<()> {
    let time = SystemTime::UNIX_EPOCH + Duration::new(1_000_000_000, 999_999_999);
    let names = ["source", "built", "original/note.txt", "directory", "link"];
    let modified = |mounted: &TestSetup| -> io::Result<Vec<_>> {
        let paths = names.iter().map(|name| mounted.mount_path.join(name));
        paths
            .map(|path| fs::symlink_metadata(path)?.modified())
            .collect()
    };
    let mounted = TestSetup::writable(&padded_archive()?)?;

    write_synced(mounted.mount_path.join("source"), "new")?;
    write_synced(mounted.mount_path.join("built"), "new")?;
    fs::create_dir(mounted.mount_path.join("directory"))?;
    symlink("source", mounted.mount_path.join("link"))?;
    fs::File::open(mounted.mount_path.join("original/note.txt"))?.set_modified(time)?;
    sync_files(&mounted.mount_path)?;

    let expected = modified(&mounted)?;
    assert!(expected[0] < expected[1]);
    assert_eq!(expected[2], time);
    let unfinished = TestSetup::writable(&fs::read(&mounted.archive_path)?)?;
    assert_eq!(modified(&unfinished)?, expected);
    let mounted = mounted.remount()?;
    assert_eq!(modified(&mounted)?, expected);
    let extracted = fs::metadata(mounted.extract()?.path().join("original/note.txt"))?;
    let extracted_time = (extracted.mtime(), extracted.mtime_nsec());
    assert_eq!(extracted_time, (1_000_000_000, 0));
    Ok(())
}

#[test]
fn test_times_before_1970() -> io::Result<()> {
    let time = SystemTime::UNIX_EPOCH - Duration::from_millis(14_182_940_500);
    let in_whole_seconds = SystemTime::UNIX_EPOCH - Duration::from_secs(14_182_941);
    let source_dir = TempDir::new()?;
    fs::write(source_dir.path().join("old"), "old")?;
    fs::File::open(source_dir.path().join("old"))?.set_modified(time)?;

    for (format, old_time) in [("gnu", in_whole_seconds), ("pax", time)] {
        let option = format!("--format={format}");
        let mounted = TestSetup::from_gnu_tar(source_dir.path(), &[&option, "old"])?;
        let mounted = TestSetup::writable(&fs::read(&mounted.archive_path)?)?;
        let path = |name: &str| mounted.mount_path.join(name);
        assert_eq!(fs::metadata(path("old"))?.modified()?, old_time, "{format}");

        fs::rename(path("old"), path("renamed"))?;
        fs::write(path("new"), "new")?;
        fs::File::open(path("new"))?.set_modified(time)?;
        let mounted = mounted.remount()?;

        let extracted = TempDir::new()?;
        let status = Command::new("tar")
            .args(["--extract", "--warning=no-timestamp", "--file"])
            .arg(&mounted.archive_path)
            .current_dir(&extracted)
            .status()?;
        assert!(status.success(), "{format}");
        let modified = |directory: &Path, name| fs::metadata(directory.join(name))?.modified();
        assert_eq!(modified(&mounted.mount_path, "renamed")?, old_time);
        assert_eq!(modified(extracted.path(), "renamed")?, old_time);
        assert_eq!(modified(&mounted.mount_path, "new")?, time);
        assert_eq!(modified(extracted.path(), "new")?, in_whole_seconds);
    }
    Ok(())
}

#[test]
fn test_headers_that_other_programs_have_changed() -> io::Result<()> {
    let time = Duration::new(1_000_000_000, 250_000_000);
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let file = fs::File::create(mounted.mount_path.join("file"))?;
    file.set_modified(SystemTime::UNIX_EPOCH + time)?;
    drop(file);
    let mounted = mounted.remount()?;
    let archive = fs::read(&mounted.archive_path)?;
    let start = archive.len() - 1536; // it's the last entry and has no content

    for (seconds, device, expected) in [
        (1_000_000_000, None, time),
        (1_000_000_001, None, Duration::from_secs(1_000_000_001)),
        (
            1_000_000_000,
            Some((8, 1)), // like those of the disk, which some programs have for files
            Duration::from_secs(1_000_000_000),
        ),
    ] {
        let mut changed = archive.clone();
        let mut header = Header::new_old();
        let old_header = &archive[start..start + 512];
        header.as_mut_bytes().copy_from_slice(old_header);
        header.set_username("other")?;
        header.set_mtime(seconds);
        if let Some((major, minor)) = device {
            header.set_device_major(major)?;
            header.set_device_minor(minor)?;
        }
        header.set_cksum();
        changed[start..start + 512].copy_from_slice(header.as_bytes());

        let mounted = TestSetup::writable(&changed)?;
        let modified = fs::metadata(mounted.mount_path.join("file"))?.modified()?;
        assert_eq!(modified, SystemTime::UNIX_EPOCH + expected);
    }
    Ok(())
}

#[test]
fn test_change_attributes_of_every_type() -> io::Result<()> {
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let long_name = "long".repeat(50);
    let source_dir = TempDir::new()?;
    let source = |name: &str| source_dir.path().join(name);
    fs::write(source("note.txt"), "hello")?;
    fs::hard_link(source("note.txt"), source("other name.txt"))?;
    fs::create_dir(source("directory"))?;
    fs::write(source(&long_name), "long")?;
    symlink("note.txt", source("link"))?;
    write_sparse_file(&source("disk.img"))?;
    let made_pipe = Command::new("mkfifo").arg(source("pipe")).status()?;
    assert!(made_pipe.success());
    let owner = |archive_path: &Path| -> io::Result<_> {
        let mut archive = Archive::new(fs::File::open(archive_path)?);
        let entry = archive
            .entries()?
            .last()
            .expect("nothing is in the archive")?;
        let name = entry.header().username_bytes().map(|name| name.to_owned());
        Ok(name.filter(|name| !name.is_empty()))
    };

    for format in ["gnu", "pax", "ustar"] {
        let option = format!("--format={format}");
        let mut args = vec![
            &option,
            "--sort=name",
            "directory",
            "disk.img",
            "link",
            "note.txt",
            "other name.txt",
            "pipe",
        ];
        args.extend((format != "ustar").then_some("--sparse"));
        args.extend((format != "ustar").then_some(&*long_name));
        let mounted = TestSetup::from_gnu_tar(source_dir.path(), &args)?;
        let old_owner = owner(&mounted.archive_path)?;
        let positions = content_positions(&mounted.archive_path)?;
        let mounted = TestSetup::writable(&fs::read(&mounted.archive_path)?)?;
        for name in mounted.list("") {
            let path = mounted.mount_path.join(name);
            let changed = Command::new("touch")
                .args(["--no-dereference", "--date=@1000000000"])
                .arg(path)
                .status()?;
            assert!(changed.success());
        }

        let mounted = mounted.remount()?;
        let new_positions = content_positions(&mounted.archive_path)?;
        assert_eq!(new_positions, positions, "{format}");
        let extracted = mounted.extract()?;
        for directory in [&mounted.mount_path, extracted.path()] {
            for name in mounted.list("") {
                let path = directory.join(&name);
                let metadata = fs::symlink_metadata(&path)?;
                let expected = fs::symlink_metadata(source_dir.path().join(&name))?;
                assert_eq!(metadata.modified()?, time, "{format} {name:?}");
                assert_eq!(metadata.mode(), expected.mode(), "{format} {name:?}");
                if metadata.is_file() {
                    let content = fs::read(source_dir.path().join(&name))?;
                    assert!(fs::read(path)? == content, "{format} {name:?}");
                }
            }
        }
        assert_eq!(owner(&mounted.archive_path)?, old_owner, "{format}");
    }
    Ok(())
}

#[test]
fn test_change_files_with_extended_attributes() -> io::Result<()> {
    let color = "SCHILY.xattr.user.color=red\nand \0 blue\n";
    let capability = "SCHILY.xattr.security.capability=\u{1}\0\0\u{2}\n";
    let acl = "SCHILY.acl.access=user::rw-,user:bob:rw-,group::r--,mask::rw-,other::r--\n";
    let new_acl = "SCHILY.acl.access=user::rwx,user:bob:rw-,group::r--,mask::r-x,other::---\n";
    let time = "mtime=1000000000.75\n";
    let long_path = format!("path={}\n", "long".repeat(50));
    let long_name = "long".repeat(50);

    let mut builder = Builder::new(Vec::new());
    let mut header = Header::new_ustar();
    header.set_mode(0o644);
    header.set_uid(1000);
    header.set_gid(1000);
    header.set_mtime(1_000_000_001); // rounded, as Python does
    header.set_size(5);
    let records = [color, capability, acl, time].map(|record| record.split_once('=').unwrap());
    let records = records.map(|(key, value)| (key, value.trim_end_matches('\n').as_bytes()));
    builder.append_pax_extensions(records)?;
    builder.append_data(&mut header, "note.txt", &b"hello"[..])?;
    let records = [("path", long_name.as_bytes()), records[0], records[3]];
    builder.append_pax_extensions(records)?;
    builder.append_data(&mut header, "short", &b"other"[..])?;
    let mounted = TestSetup::writable(&builder.into_inner()?)?;
    let path = |name: &str| mounted.mount_path.join(name);
    let saved = || -> io::Result<String> {
        sync_files(&mounted.mount_path)?;
        fs::File::open(&mounted.mount_path)?.sync_all()?;
        mounted.extract()?;
        read_newest(&mounted.archive_path)
    };
    let assert_has = |archive: &str, expected: &[(&str, usize)], step: &str| {
        for (record, count) in expected {
            assert_eq!(archive.matches(record).count(), *count, "{record} {step}");
        }
    };
    let positions = |archive: &str| ["hello", "other"].map(|content| archive.find(content));
    let before = saved()?;
    let everything = [
        (color, 2),
        (capability, 1),
        (acl, 1),
        (time, 2),
        (&long_path, 1),
    ];
    assert_has(&before, &everything, "at first");
    assert_eq!(fs::metadata(path("note.txt"))?.mtime(), 1_000_000_000);

    fs::rename(path("note.txt"), path("renamed.txt"))?;
    fs::set_permissions(path(&long_name), fs::Permissions::from_mode(0o600))?;
    let archive = saved()?;
    assert_has(&archive, &everything, "after renaming");
    assert_eq!(positions(&archive), positions(&before), "a file was copied");

    fs::set_permissions(path("renamed.txt"), fs::Permissions::from_mode(0o750))?;
    fs::rename(path(&long_name), path(&long_name[4..]))?;
    let archive = saved()?;
    let expected = [
        (color, 2),
        (capability, 1),
        (acl, 0),
        (new_acl, 1),
        (time, 2),
        (&long_path, 0),
    ];
    assert_has(&archive, &expected, "after changing the mode");

    let before = archive;
    fs::File::open(path("renamed.txt"))?.set_modified(SystemTime::now())?;
    let archive = saved()?;
    let no_time = "comment=           \n";
    let expected = [(color, 2), (capability, 1), (time, 1), (no_time, 1)];
    assert_has(&archive, &expected, "after changing the time");
    assert_eq!(positions(&archive), positions(&before), "a file was copied");

    fs::write(path("renamed.txt"), "edited")?;
    let archive = saved()?;
    let expected = [
        (color, 2),
        (capability, 0),
        (new_acl, 1),
        (time, 1),
        (no_time, 0),
    ];
    assert_has(&archive, &expected, "after editing");
    let expected = describe(&mounted.mount_path)?;
    let mounted = mounted.remount()?;
    assert_eq!(describe(&mounted.mount_path)?, expected);
    assert_eq!(describe(mounted.extract()?.path())?, expected);
    Ok(())
}

#[test]
fn test_attributes_for_the_whole_archive() -> io::Result<()> {
    let time = SystemTime::UNIX_EPOCH + Duration::new(1_500_000_000, 250_000_000);
    let mut builder = Builder::new(Vec::new());
    let mut append = |entry_type, name: &str, content: &[u8]| {
        let mut header = Header::new_ustar();
        header.set_entry_type(entry_type);
        header.set_mode(0o644);
        header.set_uid(1);
        header.set_gid(1);
        header.set_mtime(1);
        header.set_size(content.len() as u64);
        builder.append_data(&mut header, name, content)
    };
    let global = b"12 uid=1234\n9 gid=77\n14 uname=root\n22 mtime=1000000000.5\n";
    append(EntryType::XGlobalHeader, "global", global)?;
    append(EntryType::Regular, "deleted", &[b'x'; 10_000])?;
    append(EntryType::Regular, "changed", b"hello")?;
    append(EntryType::Regular, "moved", b"hello")?;
    append(EntryType::Regular, "same", b"hello")?;
    let global = b"12 uid=4321\n9 gid=77\n22 mtime=1000000000.5\n";
    append(EntryType::XGlobalHeader, "global", global)?;
    append(EntryType::Regular, "last", b"hello")?;
    let list = |mounted: &TestSetup, option| -> io::Result<BTreeMap<String, String>> {
        let archive = &mounted.archive_path;
        let options = [
            "--list",
            "--verbose",
            "--full-time",
            "--utc",
            option,
            "--file",
        ];
        let output = Command::new("tar").args(options).arg(archive).output()?;
        let listed = String::from_utf8_lossy(&output.stdout);
        let lines = listed.lines().filter_map(|line| line.rsplit_once(' '));
        let columns = lines.map(|(line, name)| (name, line.split_whitespace().collect::<Vec<_>>()));
        Ok(columns
            .map(|(name, columns)| (name.to_owned(), columns.join(" ")))
            .collect())
    };
    let attributes = |mounted: &TestSetup, name: &str| -> io::Result<_> {
        let metadata = fs::metadata(mounted.mount_path.join(name))?;
        let owner = (metadata.uid(), metadata.gid());
        Ok((owner, metadata.mtime(), metadata.mtime_nsec()))
    };
    let mounted = TestSetup::writable(&builder.into_inner()?)?;
    let path = |name: &str| mounted.mount_path.join(name);
    let expected = ((1234, 77), 1_000_000_000, 500_000_000);
    assert_eq!(attributes(&mounted, "changed")?, expected);

    fs::remove_file(path("deleted"))?;
    fs::set_permissions(path("changed"), fs::Permissions::from_mode(0o600))?;
    fs::rename(path("moved"), path("moved.txt"))?;
    fs::write(path("new"), "new")?;
    fs::set_permissions(path("new"), fs::Permissions::from_mode(0o640))?;
    fs::File::open(path("new"))?.set_modified(time)?;
    let new = fs::metadata(path("new"))?;
    let new_owner = format!("{}/{}", new.uid(), new.gid());
    let mounted = mounted.remount()?;

    let old = |mode, uid| format!("{mode} {uid}/77 5 2001-09-09 01:46:40.5");
    let expected = [
        ("changed", old("-rw-------", 1234)),
        ("last", old("-rw-r--r--", 4321)),
        ("moved.txt", old("-rw-r--r--", 1234)),
        (
            "new",
            format!("-rw-r----- {new_owner} 3 2017-07-14 02:40:00.25"),
        ),
        ("same", old("-rw-r--r--", 1234)),
    ];
    let expected = expected.map(|(name, line)| (name.to_owned(), line)).into();
    assert_eq!(list(&mounted, "--numeric-owner")?, expected);
    let with_names = list(&mounted, "--no-acls")?;
    for (name, owner) in [("changed", "root/77"), ("new", &new_owner)] {
        let line = &with_names[name];
        assert!(line.contains(&format!(" {owner} ")), "{name}: {line}");
    }
    for (name, uid) in [("changed", 1234), ("last", 4321), ("same", 1234)] {
        let expected = ((uid, 77), 1_000_000_000, 500_000_000);
        assert_eq!(attributes(&mounted, name)?, expected, "{name}");
    }
    mounted.extract()?;
    Ok(())
}

#[test]
fn test_directories_that_are_filled_later() -> io::Result<()> {
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let mounted = TestSetup::writable(&padded_archive()?)?;
    for name in ["first", "first/nested", "second"] {
        fs::create_dir(mounted.mount_path.join(name))?;
    }

    write_synced(mounted.mount_path.join("second/1.txt"), "1")?;
    write_synced(mounted.mount_path.join("first/nested/2.txt"), "2")?;
    write_synced(mounted.mount_path.join("second/3.txt"), "3")?;
    symlink("../original", mounted.mount_path.join("first/link"))?;
    for name in ["first/nested", "first", "second"] {
        fs::File::open(mounted.mount_path.join(name))?.set_modified(time)?;
    }

    // GNU tar sets the time of a directory when it gets to something that isn't in it, but
    // creates links to other directories at the end
    let mounted = mounted.remount()?;
    let extracted = mounted.extract()?;
    for name in ["first/nested", "first", "second"] {
        let metadata = fs::metadata(extracted.path().join(name))?;
        assert_eq!(metadata.modified()?, time, "time of {name}");
    }
    let versions = saved_versions(&mounted.archive_path, "second/")?;
    assert_eq!(versions.len(), 1);
    Ok(())
}

#[test]
fn test_order_of_directories() -> io::Result<()> {
    let source_dir = TempDir::new()?;
    let source = |name: &str| source_dir.path().join(name);
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let directories = ["one", "two", "three", "two/nested"];
    for name in directories {
        fs::create_dir(source(name))?;
        symlink("target", source(name).join("link"))?;
        fs::write(source(name).join("note.txt"), name)?;
    }
    for name in directories {
        fs::File::open(source(name))?.set_modified(old)?;
    }
    fs::write(source("again.txt"), "again")?;
    let links = ["two/link", "three/link", "two/nested/link"];
    let archived = [
        &["--no-recursion", "--hard-dereference"][..],
        // the first version of a file is between a directory and what is in it
        &["one", "again.txt", "one/note.txt", "again.txt"],
        // these have to move to the end, where nested ones have to stay together
        &links,
        &["two", "three", "two/nested"],
    ];
    let mounted = TestSetup::from_gnu_tar(source_dir.path(), &archived.concat())?;
    let mounted = TestSetup::writable(&fs::read(&mounted.archive_path)?)?;

    fs::write(mounted.mount_path.join("new.txt"), "new")?;

    let extracted = mounted.remount()?.extract()?;
    for name in directories {
        let metadata = fs::metadata(extracted.path().join(name))?;
        assert_eq!(metadata.modified()?, old, "time of {name}");
    }
    Ok(())
}

#[test]
fn test_directory_after_its_symlinks_keeps_its_attributes() -> io::Result<()> {
    let mut builder = Builder::new(Vec::new());
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Symlink);
    header.set_size(0);
    builder.append_link(&mut header, "directory/link", "target")?;
    builder.append_pax_extensions([("SCHILY.xattr.user.note", &b"kept"[..])])?;
    let mut header = Header::new_ustar();
    header.set_entry_type(EntryType::Directory);
    header.set_mode(0o755);
    header.set_size(0);
    builder.append_data(&mut header, "directory/", io::empty())?;
    let mounted = TestSetup::writable(&builder.into_inner()?)?;

    fs::write(mounted.mount_path.join("new.txt"), "new")?;

    let mounted = mounted.remount()?;
    let archive = String::from_utf8_lossy(&fs::read(&mounted.archive_path)?).into_owned();
    let attribute = archive.find(" SCHILY.xattr.user.note=kept\n");
    let link = archive.find("directory/link");
    assert!(attribute.is_some(), "the attribute is gone");
    assert!(attribute < link, "the link is still before the directory");
    Ok(())
}

#[test]
fn test_add_to_original_directories() -> io::Result<()> {
    let source_dir = TempDir::new()?;
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    for name in ["one", "two", "three"] {
        let directory = source_dir.path().join(name);
        fs::create_dir(&directory)?;
        fs::write(directory.join("note.txt"), name)?;
        symlink("../two", directory.join("link"))?;
        fs::File::open(&directory)?.set_modified(old)?;
    }

    // GNU tar tells what is in a directory by how the names start
    for start in ["", "./"] {
        fs::set_permissions(
            source_dir.path().join("one"),
            PermissionsExt::from_mode(0o555),
        )?;
        let names = ["three/note.txt", "one", "two", "three/link", "three"];
        let [first, second, third, fourth, last] = names.map(|name| format!("{start}{name}"));
        let archived = [&first, &second, &third, &fourth, "--no-recursion", &last];
        let mounted = TestSetup::from_gnu_tar(source_dir.path(), &archived)?;
        fs::set_permissions(
            source_dir.path().join("one"),
            PermissionsExt::from_mode(0o755),
        )?;
        let mounted = TestSetup::writable(&fs::read(&mounted.archive_path)?)?;

        let read_only = mounted.mount_path.join("one");
        fs::set_permissions(&read_only, PermissionsExt::from_mode(0o755))?;
        fs::write(read_only.join("new.txt"), "new")?;
        fs::set_permissions(&read_only, PermissionsExt::from_mode(0o555))?;

        let modified = |name| fs::metadata(mounted.mount_path.join(name))?.modified();
        assert!(modified("one")? > old);
        assert_eq!(modified("two")?, old);
        assert_eq!(modified("three")?, old);
        let mounted = mounted.remount()?;
        let extracted = mounted.extract()?;
        assert_eq!(fs::read(extracted.path().join("one/new.txt"))?, b"new");
        for name in ["one", "two", "three"] {
            let expected = fs::metadata(mounted.mount_path.join(name))?;
            let actual = fs::metadata(extracted.path().join(name))?;
            assert_eq!(actual.mtime(), expected.mtime(), "{start}{name}");
            assert_eq!(actual.mode(), expected.mode(), "{start}{name}");
        }
        fs::set_permissions(
            extracted.path().join("one"),
            PermissionsExt::from_mode(0o755),
        )?;
    }
    Ok(())
}

#[test]
fn test_keep_how_paths_start() -> io::Result<()> {
    let source_dir = TempDir::new()?;
    let folder = source_dir.path().join("folder");
    fs::create_dir(&folder)?;
    fs::write(folder.join("old.txt"), "old")?;
    fs::write(source_dir.path().join("relative.txt"), "old")?;
    let args = ["-P", "relative.txt", folder.to_str().unwrap()];
    let archived = TestSetup::from_gnu_tar(source_dir.path(), &args)?;
    let mounted = TestSetup::writable(&fs::read(&archived.archive_path)?)?;

    let inside_mount = mounted.mount_path.join(folder.strip_prefix("/").unwrap());
    fs::write(mounted.mount_path.join("relative.txt"), "changed")?;
    fs::write(inside_mount.join("new.txt"), "new")?;
    fs::write(inside_mount.join("old.txt"), "changed")?;
    fs::hard_link(inside_mount.join("old.txt"), inside_mount.join("link.txt"))?;

    let mounted = mounted.remount()?;
    let mut paths = BTreeSet::new();
    for entry in Archive::new(fs::File::open(&mounted.archive_path)?).entries()? {
        let entry = entry?;
        if !entry.header().entry_type().is_pax_global_extensions() {
            let target = entry.link_name()?.map(|target| target.into_owned());
            paths.insert((entry.path()?.into_owned(), target));
        }
    }
    let path = |name: &str| folder.join(name);
    let expected = [
        (PathBuf::from("relative.txt"), None),
        (folder.clone(), None),
        (path("link.txt"), Some(path("old.txt"))),
        (path("new.txt"), None),
        (path("old.txt"), None),
    ];
    assert_eq!(paths, BTreeSet::from(expected));
    Ok(())
}

#[test]
fn test_add_to_directories_that_have_another_type() -> io::Result<()> {
    let source_dir = TempDir::new()?;
    let private = source_dir.path().join("private");
    fs::create_dir(&private)?;
    fs::set_permissions(&private, PermissionsExt::from_mode(0o700))?;
    let incremental = TestSetup::from_gnu_tar(source_dir.path(), &["--incremental", "private"])?;
    // the oldest archives have only the slash to tell directories from files
    let mut header = Header::new_old();
    header.set_path("private/")?;
    header.set_mode(0o700);
    header.set_size(0);
    header.set_cksum();
    let mut oldest = Builder::new(Vec::new());
    oldest.append(&header, io::empty())?;

    for archive in [fs::read(&incremental.archive_path)?, oldest.into_inner()?] {
        let mounted = TestSetup::writable(&archive)?;
        fs::write(mounted.mount_path.join("private/note.txt"), "added")?;

        let mounted = mounted.remount()?;
        mounted.assert_is_dir("private", Some(0o700));
        mounted.assert_is_file("private/note.txt", None, Some("added"));
        let extracted = mounted.extract()?;
        let private = fs::metadata(extracted.path().join("private"))?;
        assert_eq!(private.mode() & 0o777, 0o700);
    }
    Ok(())
}

#[test]
fn test_resize() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = mounted.mount_path.join("numbers.bin");
    let mut expected: Vec<u8> = (0..1_000_000u32).flat_map(u32::to_le_bytes).collect();
    fs::write(&path, &expected)?;
    let file = fs::OpenOptions::new().write(true).open(&path)?;

    for size in [3_000_000, 5_000_000, 700, 1_000, 2_000_000] {
        expected.resize(size, 0);
        file.set_len(size as u64)?;
        assert!(fs::read(&path)? == expected, "different at {size}");
        file.sync_all()?;
        assert!(fs::read(&path)? == expected, "different saved at {size}");
    }
    drop(file);
    fs::write(&path, "written over")?;

    let mounted = mounted.remount()?;
    mounted.assert_is_file("numbers.bin", None, Some("written over"));
    Ok(())
}

#[test]
fn test_rename() -> io::Result<()> {
    let long_name = "long".repeat(50);
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = |name: &str| mounted.mount_path.join(name);
    fs::create_dir_all(path("directory/nested"))?;
    for name in ["directory/nested/1", "2", "3", "4", "5", "6", "7", "8"] {
        write_synced(path(name), name)?;
    }
    fs::write(path("new"), "new")?;
    fs::File::create(path("empty"))?;

    fs::rename(path("directory"), path("moved"))?;
    fs::rename(path("2"), path("original/2"))?;
    fs::rename(path("3"), path(&long_name))?;
    fs::rename(path("4"), path("5"))?; // both saved
    fs::rename(path("new"), path("6"))?; // only the target saved
    fs::rename(path("empty"), path("7"))?;
    fs::rename(path("8"), path("9"))?;
    fs::write(path("8"), "another")?;
    let not_empty = fs::rename(path("original/2"), path("moved")).is_err();

    assert!(not_empty);
    let assert_moved = |directory: &Path| -> io::Result<()> {
        let mut names: Vec<_> = fs::read_dir(directory)?
            .map(|entry| Ok(entry?.file_name()))
            .collect::<io::Result<_>>()?;
        names.sort();
        assert_eq!(
            names,
            ["5", "6", "7", "8", "9", &long_name, "moved", "original"]
        );
        for (name, content) in [
            ("moved/nested/1", "directory/nested/1"),
            ("original/2", "2"),
            (&long_name, "3"),
            ("5", "4"),
            ("6", "new"),
            ("7", ""),
            ("8", "another"),
            ("9", "8"),
            ("original/note.txt", "hello"),
        ] {
            assert_eq!(fs::read_to_string(directory.join(name))?, content, "{name}");
        }
        Ok(())
    };
    assert_moved(&mounted.mount_path)?;
    let mounted = mounted.remount()?;
    assert_moved(&mounted.mount_path)?;
    assert_moved(mounted.extract()?.path())
}

#[test]
fn test_rename_original_items() -> io::Result<()> {
    let source_dir = TempDir::new()?;
    let source = source_dir.path();
    for name in ["implied", "one/nested", "two/nested", "moved"] {
        fs::create_dir_all(source.join(name))?;
    }
    let files = [
        "implied/1",
        "log",
        "log.1",
        "log.2",
        "one/a",
        "one/nested/b",
        "open",
        "over",
        "swap.1",
        "swap.2",
        "two/a",
        "two/nested/b",
        "over.new",
        "moved/c",
        "closed",
    ];
    for name in files {
        fs::write(source.join(name), format!("first {name}"))?;
    }
    symlink("../log", source.join("one/link"))?;
    write_sparse_file(&source.join("disk.img"))?;
    let archive = source.join("files.tar");
    let tar = |args: &[&str]| Command::new("tar").current_dir(source).args(args).status();
    let archived = [
        &["-cf", "files.tar", "--no-recursion", "--sparse"],
        &["one", "one/link", "disk.img"][..],
        &files[..],
    ]
    .concat();
    assert!(tar(&archived)?.success());
    for name in ["log.1", "one/a", "moved/c"] {
        fs::write(source.join(name), format!("second {name}"))?;
    }
    assert!(tar(&["-rf", "files.tar", "log.1", "one/a", "moved"])?.success());
    let mounted = TestSetup::writable(&fs::read(&archive)?)?;
    fs::remove_file(archive)?;

    let open_file = fs::File::open(mounted.mount_path.join("open"))?;
    let long_name = "long".repeat(50);
    for directory in [source, &mounted.mount_path] {
        let rename = |from: &str, to: &str| fs::rename(directory.join(from), directory.join(to));
        rename("log.1", "log.2")?;
        rename("log", "log.1")?;
        for name in ["swap", "one", "two"] {
            let (one, two) = match name {
                "swap" => ("swap.1", "swap.2"),
                _ => ("one", "two"),
            };
            rename(one, "temporary")?;
            rename(two, one)?;
            rename("temporary", two)?;
        }
        fs::remove_file(directory.join("open"))?;
        rename("closed", "open")?;
        rename("over.new", "over")?;
        rename("implied/1", "two/1")?;
        rename("moved", &long_name)?;
        rename("disk.img", "renamed.img")?;
        fs::write(directory.join("log"), "new")?;
    }
    sync_files(&mounted.mount_path)?;

    let expected = describe(source)?;
    assert_eq!(describe(&mounted.mount_path)?, expected);
    assert_eq!(describe(mounted.extract()?.path())?, expected);
    assert_eq!(io::read_to_string(open_file)?, "first open");
    let mounted = mounted.remount()?;
    assert_eq!(describe(&mounted.mount_path)?, expected);
    assert_eq!(describe(mounted.extract()?.path())?, expected);
    Ok(())
}

#[test]
fn test_change_sparse_files_in_pax_format() -> io::Result<()> {
    let source_dir = TempDir::new()?;
    let source = source_dir.path();
    fs::create_dir(source.join("folder"))?;
    let names = ["folder/deleted", "edited", "linked", "moved", "replaced"];
    for name in names {
        write_sparse_file(&source.join(name))?;
    }
    fs::hard_link(source.join("linked"), source.join("link"))?;
    let archives = ["0.0", "0.1", "1.0"].map(|version| {
        let version = format!("--sparse-version={version}");
        let args = ["--format=pax", "--sparse", &version, "folder", "link"];
        TestSetup::from_gnu_tar(source, &[&args, &names[1..]].concat())
    });

    let change = |directory: &Path| -> io::Result<()> {
        let path = |name: &str| directory.join(name);
        fs::remove_file(path("folder/deleted"))?;
        let edited = fs::OpenOptions::new().write(true).open(path("edited"))?;
        edited.write_all_at(b"edited", 100_000)?;
        fs::set_permissions(path("link"), PermissionsExt::from_mode(0o600))?;
        fs::rename(
            path("moved"),
            path(&format!("folder/{}", "long".repeat(50))),
        )?;
        fs::rename(path("linked"), path("replaced"))
    };
    change(source)?;
    let expected = describe(source)?;
    for mounted in archives {
        let mounted = TestSetup::writable(&fs::read(mounted?.archive_path)?)?;
        change(&mounted.mount_path)?;
        assert!(describe(&mounted.mount_path)? == expected);
        let mounted = mounted.remount()?;
        assert!(describe(&mounted.mount_path)? == expected);
        assert!(describe(mounted.extract()?.path())? == expected);
        let archive = fs::read(&mounted.archive_path)?;
        assert!(archive.len() < 6_000_000, "they aren't sparse anymore");
        let has = |text: &[u8]| archive.windows(text.len()).any(|other| other == text);
        let has_two_names = has(b"GNU.sparse.name=") && has(b"@LongLink");
        assert!(!has_two_names, "bsdtar would prefer the other name");
    }
    Ok(())
}

#[test]
fn test_move_a_sparse_file_with_its_size_only_in_a_record() -> io::Result<()> {
    let content = [&b"1\n0\n6\n"[..], &[0; 506], b"sparse"].concat();
    let size = content.len().to_string();
    let records = [
        ("GNU.sparse.major", "1"),
        ("GNU.sparse.minor", "0"),
        ("GNU.sparse.name", "disk.img"),
        ("GNU.sparse.realsize", "6"),
        ("size", &size),
    ];
    let mut header = Header::new_ustar();
    header.set_path("GNUSparseFile.0/disk.img")?;
    header.set_mode(0o644);
    header.set_size(0); // as GNU tar has it for more than 8 GB
    header.set_cksum();
    let mut builder = Builder::new(Vec::new());
    builder.append_pax_extensions(records.map(|(key, value)| (key, value.as_bytes())))?;
    builder.append(&header, &content[..])?;
    let mounted = TestSetup::writable(&builder.into_inner()?)?;

    let path = |name: &str| mounted.mount_path.join(name);
    fs::rename(path("disk.img"), path("moved.img"))?;

    let mounted = mounted.remount()?;
    mounted.assert_is_file("moved.img", Some(0o644), Some("sparse"));
    let extracted = mounted.extract()?;
    assert_eq!(fs::read(extracted.path().join("moved.img"))?, b"sparse");
    Ok(())
}

#[test]
fn test_change_original_hard_links() -> io::Result<()> {
    let source_dir = TempDir::new()?;
    let source = source_dir.path();
    let files = [
        "detached",
        "edited",
        "first",
        "folder/inside",
        "gone",
        "hidden",
        "last",
        "mode",
        "moved",
        "over",
        "replacing",
        "twice",
    ];
    let mut names = Vec::new();
    fs::create_dir(source.join("folder"))?;
    for file in files {
        let links = ["1", "2", "3"].map(|number| format!("{file}.{number}"));
        fs::write(source.join(&links[0]), format!("first {file}"))?;
        fs::hard_link(source.join(&links[0]), source.join(&links[1]))?;
        fs::hard_link(source.join(&links[0]), source.join(&links[2]))?;
        names.extend(links);
    }
    fs::hard_link(source.join("folder/inside.1"), source.join("outside"))?;
    names.extend(["outside", "twice.1", "twice.2"].map(String::from));
    let archive = source.join("files.tar");
    let tar = |action: &str, names: &[String]| {
        let mut command = Command::new("tar");
        command.current_dir(source).args([action, "files.tar"]);
        command.args(names).status()
    };
    assert!(tar("-cf", &names)?.success());
    for name in ["detached.1", "hidden.2"] {
        fs::remove_file(source.join(name))?;
        fs::write(source.join(name), format!("second {name}"))?;
        assert!(tar("-rf", &[name.to_owned()])?.success());
    }
    let mounted = TestSetup::writable(&fs::read(&archive)?)?;
    fs::remove_file(archive)?;
    assert_eq!(describe(&mounted.mount_path)?, describe(source)?);

    let change = |directory: &Path| -> io::Result<()> {
        let rename = |from: &str, to: &str| fs::rename(directory.join(from), directory.join(to));
        fs::write(directory.join("edited.2"), "changed")?;
        for name in ["gone.1", "gone.2", "gone.3", "detached.1", "first.1"] {
            fs::remove_file(directory.join(name))?;
        }
        for name in ["hidden.1", "hidden.3", "last.3", "twice.1"] {
            fs::remove_file(directory.join(name))?;
        }
        fs::set_permissions(directory.join("mode.3"), PermissionsExt::from_mode(0o600))?;
        fs::create_dir(directory.join("new"))?;
        rename("moved.1", "new/moved.1")?;
        rename("moved.2", "new/moved.2")?;
        for name in ["over.1", "over.2"] {
            fs::write(directory.join("temporary"), format!("new {name}"))?;
            rename("temporary", name)?;
        }
        rename("replacing.1", "last.1")?;
        rename("replacing.2", "over.3")?;
        rename("folder", "new/folder")
    };
    let change_again = |directory: &Path| -> io::Result<()> {
        let rename = |from: &str, to: &str| fs::rename(directory.join(from), directory.join(to));
        rename("new/moved.1", "moved.1")?;
        rename("moved.3", "moved.2")?;
        rename("new/folder/inside.2", "new/folder/inside.1")?;
        rename("new/folder/inside.2", "folder")?;
        rename("first.3", "first.1")?;
        fs::remove_file(directory.join("edited.1"))?;
        fs::write(directory.join("mode.1"), "changed")
    };
    for change in [&change as &dyn Fn(&Path) -> _, &change_again] {
        change(source)?;
        change(&mounted.mount_path)?;
        sync_files(&mounted.mount_path)?;
        assert_eq!(describe(&mounted.mount_path)?, describe(source)?);
    }

    let mounted = mounted.remount()?;
    assert_eq!(describe(&mounted.mount_path)?, describe(source)?);
    assert_eq!(describe(mounted.extract()?.path())?, describe(source)?);
    Ok(())
}

#[test]
fn test_change_a_file_with_a_link_that_has_content() -> io::Result<()> {
    let mut builder = Builder::new(Vec::new());
    for (name, entry_type) in [
        ("file", EntryType::Regular),
        ("link", EntryType::Link), // as POSIX allows in the pax format
        ("next", EntryType::Regular),
    ] {
        let mut header = Header::new_ustar();
        header.set_path(name)?;
        header.set_entry_type(entry_type);
        header.set_link_name("file")?;
        header.set_mode(0o644);
        header.set_size(5);
        header.set_cksum();
        builder.append(&header, &b"hello"[..])?;
    }
    let mounted = TestSetup::writable(&builder.into_inner()?)?;

    let permissions = PermissionsExt::from_mode(0o600);
    fs::set_permissions(mounted.mount_path.join("file"), permissions)?;

    let mounted = mounted.remount()?;
    let expected = describe(&mounted.mount_path)?;
    for (name, mode) in [("file", 0o600), ("link", 0o600), ("next", 0o644)] {
        mounted.assert_is_file(name, Some(mode), Some("hello"));
    }
    assert_eq!(describe(mounted.extract()?.path())?, expected);
    Ok(())
}

#[test]
fn test_change_what_was_archived_through_a_symlink() -> io::Result<()> {
    let source_dir = TempDir::new()?;
    let source = source_dir.path();
    fs::create_dir_all(source.join("folder/nested"))?;
    fs::write(source.join("folder/one.txt"), "one")?;
    fs::hard_link(source.join("folder/one.txt"), source.join("folder/two.txt"))?;
    fs::write(source.join("folder/nested/three.txt"), "three")?;
    symlink("folder", source.join("link"))?;
    let names = [
        "folder",
        "link",
        "link/one.txt",
        "link/two.txt",
        "link/nested",
        "link/nested/three.txt",
    ];
    let archived = TestSetup::from_gnu_tar(source, &[&["--no-recursion"], &names[..]].concat())?;
    let mounted = TestSetup::writable(&fs::read(&archived.archive_path)?)?;
    assert_eq!(describe(&mounted.mount_path)?, describe(source)?);

    for directory in [source, &mounted.mount_path] {
        fs::remove_file(directory.join("link"))?;
        fs::create_dir(directory.join("link"))?;
        fs::write(directory.join("link/one.txt"), "another")?;
    }

    let mounted = mounted.remount()?;
    assert_eq!(describe(&mounted.mount_path)?, describe(source)?);
    assert_eq!(describe(mounted.extract()?.path())?, describe(source)?);
    Ok(())
}

#[test]
fn test_replace_a_link_to_an_older_version() -> io::Result<()> {
    let mut builder = Builder::new(Vec::new());
    for (entry_type, path, content) in [
        (EntryType::Regular, "file", "older"),
        (EntryType::Link, "link", ""),
        (EntryType::Regular, "file", "newer"),
    ] {
        let mut header = Header::new_gnu();
        header.set_mode(0o644);
        header.set_entry_type(entry_type);
        header.set_size(content.len() as u64);
        match entry_type {
            EntryType::Link => builder.append_link(&mut header, path, "file")?,
            _ => builder.append_data(&mut header, path, content.as_bytes())?,
        }
    }
    let mounted = TestSetup::writable(&builder.into_inner()?)?;
    let path = |name: &str| mounted.mount_path.join(name);

    let mut replacing = fs::File::create(path("replacing"))?;
    fs::rename(path("replacing"), path("link"))?;
    fs::remove_file(path("file"))?;
    fs::File::open(&mounted.mount_path)?.sync_all()?;

    let extracted = describe(mounted.extract()?.path())?;
    assert_eq!(extracted, describe(&mounted.mount_path)?);
    replacing.write_all(b"new")?;
    drop(replacing);
    let mounted = mounted.remount()?;
    mounted.assert_is_file("link", None, Some("new"));
    assert_eq!(mounted.list(""), ["link"]);
    Ok(())
}

#[test]
fn test_add_hard_links() -> io::Result<()> {
    let source_dir = TempDir::new()?;
    let source = source_dir.path();
    fs::write(source.join("file"), "original")?;
    fs::write(source.join("renamed"), "original too")?;
    let mounted = TestSetup::from_gnu_tar(source, &["file", "renamed"])?;
    let mounted = TestSetup::writable(&fs::read(&mounted.archive_path)?)?;

    let long_name = "long".repeat(50);
    let add = |directory: &Path| -> io::Result<()> {
        let link = |from: &str, to: &str| fs::hard_link(directory.join(from), directory.join(to));
        fs::write(directory.join("new"), "new")?;
        symlink("new", directory.join("symlink"))?;
        fs::create_dir(directory.join("directory"))?;
        link("file", "directory/file")?;
        link("directory/file", &long_name)?;
        link("new", "directory/new")?;
        link("symlink", "directory/symlink")?;
        link("renamed", "directory/renamed")?;
        fs::rename(directory.join("renamed"), directory.join("again"))
    };
    let add_again = |directory: &Path| -> io::Result<()> {
        fs::hard_link(directory.join("directory/new"), directory.join("newest"))?;
        fs::write(directory.join("new"), "changed")?;
        fs::write(directory.join("directory/file"), "changed too")
    };
    for add in [&add as &dyn Fn(&Path) -> _, &add_again] {
        add(source)?;
        add(&mounted.mount_path)?;
        sync_files(&mounted.mount_path)?;
        let expected = describe(source)?;
        assert_eq!(describe(&mounted.mount_path)?, expected);
        assert_eq!(describe(mounted.extract()?.path())?, expected);
    }
    let duplicate = fs::hard_link(
        mounted.mount_path.join("new"),
        mounted.mount_path.join("file"),
    );
    assert_eq!(duplicate.unwrap_err().kind(), ErrorKind::AlreadyExists);

    let mounted = mounted.remount()?;
    assert_eq!(describe(&mounted.mount_path)?, describe(source)?);
    assert_eq!(describe(mounted.extract()?.path())?, describe(source)?);
    Ok(())
}

#[test]
fn test_rename_an_open_file() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = |name: &str| mounted.mount_path.join("original").join(name);
    let mut file = fs::OpenOptions::new().append(true).open(path("note.txt"))?;
    file.write_all(b" world")?;

    fs::rename(path("note.txt"), path("note.1"))?;
    write_synced(path("note.txt"), "new")?;

    // as if the process was killed now, before the file is closed
    let extracted = mounted.extract()?;
    let extracted = |name: &str| fs::read_to_string(extracted.path().join("original").join(name));
    assert_eq!(extracted("note.txt")?, "new");
    assert_eq!(extracted("note.1")?, "hello");
    file.write_all(b"!")?;
    drop(file);
    let mounted = mounted.remount()?;
    mounted.assert_is_file("original/note.1", None, Some("hello world!"));
    Ok(())
}

#[test]
fn test_replace_an_open_file() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = mounted.mount_path.join("note.txt");
    write_synced(&path, "old")?;
    let old = fs::File::open(&path)?;
    fs::write(mounted.mount_path.join("new.txt"), "new")?;

    fs::rename(mounted.mount_path.join("new.txt"), &path)?;
    fs::File::open(&path)?.sync_all()?;

    let mut content = [0; 3];
    old.read_exact_at(&mut content, 0)?;
    assert_eq!(&content, b"old");
    drop(old);
    let mounted = mounted.remount()?;
    mounted.assert_is_file("note.txt", None, Some("new"));
    assert_eq!(saved_versions(&mounted.archive_path, "note.txt")?, ["new"]);
    Ok(())
}

#[test]
fn test_delete() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    fs::create_dir(mounted.mount_path.join("directory"))?;
    for name in ["directory/one.txt", "two.bin", "three.txt", "four.txt"] {
        let content = match name {
            "two.bin" => "secret".repeat(500_000), // takes more than one comment
            _ => name.to_owned(),
        };
        write_synced(mounted.mount_path.join(name), &content)?;
    }

    let not_empty = fs::remove_dir(mounted.mount_path.join("directory"));
    fs::remove_dir_all(mounted.mount_path.join("directory"))?;
    fs::remove_file(mounted.mount_path.join("two.bin"))?;
    fs::remove_file(mounted.mount_path.join("four.txt"))?;

    let not_empty = not_empty.unwrap_err().kind();
    assert_eq!(not_empty, ErrorKind::DirectoryNotEmpty);
    assert_eq!(mounted.list(""), ["original", "three.txt"]);
    let mounted = mounted.remount()?;
    assert_eq!(mounted.list(""), ["original", "three.txt"]);
    mounted.assert_is_file("three.txt", None, Some("three.txt"));
    let extracted = mounted.extract()?;
    assert_eq!(fs::read(extracted.path().join("three.txt"))?, b"three.txt");
    assert_eq!(fs::read_dir(&extracted)?.count(), 2);
    let archive = String::from_utf8_lossy(&fs::read(&mounted.archive_path)?).into_owned();
    assert!(!archive.contains("secret"), "deleted content is left");
    Ok(())
}

#[test]
fn test_delete_original_items() -> io::Result<()> {
    let source_dir = TempDir::new()?;
    let source = |name: &str| source_dir.path().join(name);
    for name in ["directory/nested", "implied", "emptied"] {
        fs::create_dir_all(source(name))?;
    }
    let files = [
        "directory/nested/1.txt",
        "directory/2.txt",
        "implied/3.txt",
        "emptied/4.txt",
        "5.txt",
        "6.txt",
    ];
    for name in files {
        fs::write(source(name), format!("secret {name}"))?;
    }
    // has another version of the same files later, and a header for the whole archive
    let args = ["--format=pax", "--pax-option=comment=1", "directory"];
    let mounted = TestSetup::from_gnu_tar(
        source_dir.path(),
        &[&args[..], &files, &["--hard-dereference"], &files].concat(),
    )?;
    let mounted = TestSetup::writable(&fs::read(&mounted.archive_path)?)?;
    let path = |name: &str| mounted.mount_path.join(name);

    let open_file = fs::File::open(path("5.txt"))?;
    fs::remove_dir_all(path("directory"))?;
    for name in ["implied/3.txt", "emptied/4.txt", "5.txt"] {
        fs::remove_file(path(name))?;
    }
    fs::write(path("directory"), "a file now")?;
    fs::File::open(&mounted.mount_path)?.sync_all()?;

    assert_eq!(io::read_to_string(open_file)?, "secret 5.txt");
    let assert_left = |directory: &Path| -> io::Result<()> {
        let mut left: Vec<_> = WalkDir::new(directory)
            .min_depth(1)
            .into_iter()
            .map(|entry| Ok(entry?.path().strip_prefix(directory).unwrap().to_owned()))
            .collect::<io::Result<_>>()?;
        left.sort();
        assert_eq!(
            left,
            ["6.txt", "directory", "emptied", "implied"].map(Path::new)
        );
        assert_eq!(fs::read(directory.join("directory"))?, b"a file now");
        Ok(())
    };
    assert_left(&mounted.mount_path)?;
    let mounted = mounted.remount()?;
    assert_left(&mounted.mount_path)?;
    assert_left(mounted.extract()?.path())?;
    let archive = String::from_utf8_lossy(&fs::read(&mounted.archive_path)?).into_owned();
    assert_eq!(archive.matches("secret").count(), 1, "only 6.txt is left");

    let mounted = TestSetup::writable(&fs::read(&mounted.archive_path)?)?;
    fs::remove_file(mounted.mount_path.join("6.txt"))?;
    for name in ["emptied", "implied"] {
        fs::remove_dir(mounted.mount_path.join(name))?;
    }
    fs::remove_file(mounted.mount_path.join("directory"))?;
    let mounted = mounted.remount()?;
    assert_eq!(fs::read_dir(mounted.extract()?.path())?.count(), 0);
    assert_eq!(fs::read(&mounted.archive_path)?, [0; 1024]);
    Ok(())
}

#[test]
fn test_delete_more_than_fits_in_a_few_comments() -> io::Result<()> {
    let large = 130 * 1024 * 1024;
    let mut builder = Builder::new(Vec::new());
    let mut header = Header::new_gnu();
    header.set_mode(0o400);
    header.set_size(0);
    builder.append_data(&mut header, "empty", io::empty())?;
    let mut read_only = Header::new_gnu();
    read_only.set_entry_type(EntryType::Directory);
    read_only.set_mode(0o500);
    read_only.set_size(0);
    builder.append_data(&mut read_only, "read-only/", io::empty())?;
    header.set_size(large);
    builder.append_data(&mut header, "large.bin", io::repeat(1).take(large))?;
    for number in 100..300 {
        let content = number.to_string();
        header.set_size(3);
        builder.append_data(&mut header, &content, content.as_bytes())?;
    }
    let mounted = TestSetup::writable(&builder.into_inner()?)?;
    let path = |name: &str| mounted.mount_path.join(name);
    let directory = fs::File::open(&mounted.mount_path)?;
    let assert_saved = |step: &str| -> io::Result<()> {
        sync_files(&mounted.mount_path)?;
        directory.sync_all()?;
        let extracted = describe(mounted.extract()?.path())?;
        assert!(extracted == describe(&mounted.mount_path)?, "{step}");
        Ok(())
    };

    fs::remove_file(path("large.bin"))?;
    assert_saved("after deleting")?;
    fs::remove_file(path("empty"))?;
    assert_saved("after deleting what is before the gap")?;
    fs::rename(path("100"), path("renamed"))?;
    assert_saved("after renaming the next one")?;
    fs::remove_file(path("101"))?;
    assert_saved("after deleting the next one")?;
    for number in (103..299).rev() {
        fs::remove_file(path(&number.to_string()))?;
        directory.sync_all()?;
    }
    assert_saved("after deleting many")?;
    fs::write(path("new.bin"), vec![2; 100 * 1024 * 1024])?;
    assert_saved("after filling the gap")?;
    let size = fs::metadata(&mounted.archive_path)?.len();
    assert!(size < large + 1024 * 1024, "the gap wasn't filled: {size}");

    drop(directory);
    let expected = describe(&mounted.mount_path)?;
    let mounted = mounted.remount()?;
    assert!(describe(&mounted.mount_path)? == expected, "mounted again");
    assert!(
        describe(mounted.extract()?.path())? == expected,
        "extracted"
    );
    Ok(())
}

#[test]
fn test_split_a_long_gap_between_a_file_and_its_link() -> io::Result<()> {
    let mut builder = Builder::new(Vec::new());
    let mut header = Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(3);
    builder.append_data(&mut header, "file", &b"old"[..])?;
    let comment = encode_comment(MAX_COMMENT_SIZE, b"")?;
    for _ in 0..130 {
        let archive = builder.get_mut();
        let end = archive.len() + MAX_COMMENT_SIZE as usize;
        archive.extend(&comment);
        archive.resize(end - 1, 0);
        archive.push(b'\n');
    }
    let mut link = Header::new_gnu();
    link.set_entry_type(EntryType::Link);
    link.set_size(0);
    builder.append_link(&mut link, "link", "file")?;
    builder.append_data(&mut header, "file", &b"new"[..])?;
    let mounted = TestSetup::writable(&builder.into_inner()?)?;

    let mounted = mounted.remount()?;
    let extracted = mounted.extract()?;
    for directory in [&mounted.mount_path, extracted.path()] {
        assert_eq!(fs::read_to_string(directory.join("link"))?, "old");
        assert_eq!(fs::read_to_string(directory.join("file"))?, "new");
    }
    Ok(())
}

#[test]
fn test_erase_what_takes_only_one_block() -> io::Result<()> {
    let mut builder = Builder::new(Vec::new());
    let mut header = Header::new_gnu();
    header.set_mode(0o644);
    let mut add = |path: &str, content: &str| {
        header.set_entry_type(match path.ends_with('/') {
            true => EntryType::Directory,
            false => EntryType::Regular,
        });
        header.set_mode(if path.ends_with('/') { 0o755 } else { 0o644 });
        header.set_size(content.len() as u64);
        builder.append_data(&mut header, path, content.as_bytes())
    };
    let long_name = format!("{}/{}", "a".repeat(60), "b".repeat(90));
    add("file", "content")?;
    add("before a file", "")?;
    add("next", "content")?;
    add("before a directory", "")?;
    add("directory/", "")?;
    add("directory/before a long name", "")?;
    add(&long_name, "content")?;
    add("before links", "")?;
    let mut link = Header::new_gnu();
    link.set_mode(0o644);
    link.set_entry_type(EntryType::Link);
    link.set_size(0);
    builder.append_link(&mut link, "link", "file")?;
    header.set_entry_type(EntryType::Regular);
    header.set_mode(0o644);
    builder.append_data(&mut header, "last", io::empty())?;
    let mounted = TestSetup::writable(&builder.into_inner()?)?;
    let path = |name: &str| mounted.mount_path.join(name);
    let assert_saved = |mounted: &TestSetup, step: &str| -> io::Result<()> {
        sync_files(&mounted.mount_path)?;
        let extracted = describe(mounted.extract()?.path())?;
        assert_eq!(extracted, describe(&mounted.mount_path)?, "{step}");

        // Python uses the first attributes of a directory, and GNU tar the last ones
        let mut attributes = Vec::new();
        for entry in Archive::new(fs::File::open(&mounted.archive_path)?).entries()? {
            let entry = entry?;
            if entry.path()? == Path::new("directory") {
                attributes.push((entry.header().mode()?, entry.header().mtime()?));
            }
        }
        attributes.dedup();
        assert_eq!(attributes.len(), 1, "{attributes:?} {step}");
        Ok(())
    };

    let deleted = [
        "before a file",
        "before a directory",
        "directory/before a long name",
        "before links",
    ];
    for name in deleted {
        fs::remove_file(path(name))?;
        assert_saved(&mounted, name)?;
    }
    fs::rename(path("next"), path("renamed"))?;
    assert_saved(&mounted, "after renaming a file")?;
    let new_name = format!("{}c", &long_name[..long_name.len() - 1]);
    fs::rename(path(&long_name), path(&new_name))?;
    assert_saved(&mounted, "after changing the end of a long name")?;
    for mode in [0o700, 0o500, 0o755] {
        fs::set_permissions(path("directory"), fs::Permissions::from_mode(mode))?;
        assert_saved(&mounted, "after changing a directory")?;
    }
    fs::remove_file(path("last"))?;
    assert_saved(&mounted, "after deleting the last file")?;
    fs::write(path("new"), "content")?;
    assert_saved(&mounted, "after adding a file")?;

    let expected = describe(&mounted.mount_path)?;
    let mounted = mounted.remount()?;
    assert_eq!(describe(&mounted.mount_path)?, expected);
    assert_saved(&mounted, "after unmounting")
}

#[test]
fn test_erasing_that_was_interrupted() -> io::Result<()> {
    let label = (b'V', ERASED_LABEL, 0o644);
    let older_version = (b'0', "later.txt", 0o600);
    for (entry_type, path, mode) in [label, older_version] {
        let mut builder = Builder::new(padded_archive()?[..2_560 - 1_024].to_vec());
        let mut header = Header::new_ustar();
        header.set_entry_type(EntryType::new(entry_type));
        header.set_path(path)?;
        header.set_mode(mode);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_size(3_000_000);
        header.set_cksum();
        builder.append(&header, "secret".repeat(500_000).as_bytes())?;
        let mut header = Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(5);
        builder.append_data(&mut header, "later.txt", &b"later"[..])?;
        let mounted = TestSetup::writable(&builder.into_inner()?)?;

        assert_eq!(mounted.list(""), ["later.txt", "original"]);
        let mounted = mounted.remount()?;

        assert_eq!(mounted.list(""), ["later.txt", "original"]);
        mounted.assert_is_file("later.txt", None, Some("later"));
        let archive = String::from_utf8_lossy(&fs::read(&mounted.archive_path)?).into_owned();
        assert!(!archive.contains("secret"), "deleted content is left");
        assert!(!archive.contains(ERASED_LABEL), "the label is left");
        let used = fs::metadata(&mounted.archive_path)?.blocks() * 512;
        assert!(used < 1_000_000, "deleted content still takes space");
    }
    Ok(())
}

#[test]
fn test_keep_linked_files_that_look_like_older_versions() -> io::Result<()> {
    let linked_to_itself = [("key", "first"), ("key", "")];
    let linked_by_a_replaced_name = [("key", "first"), ("link", ""), ("link", "2"), ("key", "3")];
    for (files, expected) in [
        (&linked_to_itself[..], &[("key", "first")][..]),
        (&linked_by_a_replaced_name, &[("key", "3"), ("link", "2")]),
    ] {
        let mut builder = Builder::new(Vec::new());
        for (path, content) in files {
            let mut header = Header::new_ustar();
            header.set_mode(0o600);
            header.set_uid(0);
            header.set_gid(0);
            header.set_mtime(0);
            header.set_size(content.len() as u64);
            if content.is_empty() {
                header.set_entry_type(EntryType::Link);
                builder.append_link(&mut header, path, "key")?;
            } else {
                builder.append_data(&mut header, path, content.as_bytes())?;
            }
        }
        let mounted = TestSetup::writable(&builder.into_inner()?)?;

        let mounted = mounted.remount()?;

        let extracted = mounted.extract()?;
        for (path, content) in expected {
            mounted.assert_is_file(path, Some(0o600), Some(content));
            assert_eq!(fs::read_to_string(extracted.path().join(path))?, *content);
        }
    }
    Ok(())
}

#[test]
fn test_deleted_files_free_their_space() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = |name: &str| mounted.mount_path.join(name);
    write_synced(path("deleted"), &"deleted".repeat(20_000))?;
    // too large to move into the gap when unmounting
    write_synced(path("last"), &"last".repeat(1_500_000))?;
    fs::remove_file(path("deleted"))?;
    fs::File::open(&mounted.mount_path)?.sync_all()?;
    let mounted = mounted.remount()?;

    let archive = fs::metadata(&mounted.archive_path)?;
    assert!(archive.len() > 6_100_000, "the gap is gone");
    assert!(archive.blocks() * 512 < 6_050_000, "it still takes space");
    Ok(())
}

#[test]
fn test_reuse_the_space_of_older_versions() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = |name: &str| mounted.mount_path.join(name);
    for name in ["edited", "linked", "replaced", "last"] {
        write_synced(path(name), &name.repeat(1000))?;
    }
    fs::hard_link(path("linked"), path("link"))?;
    let first_version = fs::File::open(path("replaced"))?; // which keeps its space

    let mut largest = 0;
    for round in 100..150 {
        let content = round.to_string().repeat(50_000 + round * 100);
        write_synced(path("edited"), &content)?;
        write_synced(path("linked"), &content)?;
        write_synced(path("temporary"), &content)?;
        fs::rename(path("temporary"), path("replaced"))?;
        fs::File::open(&mounted.mount_path)?.sync_all()?;
        largest = largest.max(end_of_entries(&mounted.archive_path)?);
    }

    // everything that was written is more than 25 MB
    assert!(largest < 10_000_000, "the archive grew to {largest} bytes");
    assert_eq!(io::read_to_string(first_version)?, "replaced".repeat(1000));
    let expected = describe(&mounted.mount_path)?;
    let mounted = mounted.remount()?;
    assert_eq!(describe(&mounted.mount_path)?, expected);
    assert_eq!(describe(mounted.extract()?.path())?, expected);
    Ok(())
}

#[test]
fn test_older_versions_stay_out_of_sight() -> io::Result<()> {
    let long_name = "long".repeat(50);
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = |name: &str| mounted.mount_path.join(name);
    let names = ["renamed", "deleted", "replaced", "linked", "moved/file"];
    fs::create_dir(path("moved"))?;
    for version in ["first", "second", "third"] {
        for name in names {
            write_synced(path("temporary"), &format!("{version} {name}"))?;
            fs::rename(path("temporary"), path(name))?;
        }
    }
    let steps: [(&str, &dyn Fn() -> io::Result<()>); 7] = [
        ("saving", &|| Ok(())),
        ("renaming", &|| {
            fs::rename(path("renamed"), path("new name"))
        }),
        ("deleting", &|| fs::remove_file(path("deleted"))),
        ("replacing", &|| {
            fs::rename(path("new name"), path("replaced"))
        }),
        ("needing a longer header", &|| {
            fs::rename(path("replaced"), path(&long_name))
        }),
        ("moving a link", &|| {
            fs::hard_link(path("linked"), path("link"))?;
            fs::remove_file(path("linked"))
        }),
        ("moving a directory", &|| {
            fs::rename(path("moved"), path("other"))
        }),
    ];

    for (step, change) in steps {
        change()?;
        fs::File::open(&mounted.mount_path)?.sync_all()?;
        let extracted = describe(mounted.extract()?.path())?;
        assert_eq!(extracted, describe(&mounted.mount_path)?, "after {step}");
    }

    let mounted = mounted.remount()?;
    let archive = String::from_utf8_lossy(&fs::read(&mounted.archive_path)?).into_owned();
    assert!(!archive.contains("first"), "older versions are left");
    assert!(!archive.contains("second"), "older versions are left");
    Ok(())
}

#[test]
fn test_erase_older_versions_after_a_kill() -> io::Result<()> {
    let mut builder = Builder::new(padded_archive()?[..1_536].to_vec());
    let mut header = Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(5);
    builder.append_data(&mut header, "original/note.txt", &b"added"[..])?;
    let mounted = TestSetup::writable(&builder.into_inner()?)?;
    for content in ["first secret", "second secret", "public"] {
        write_synced(mounted.mount_path.join("note.txt"), content)?;
    }
    let after_kill = fs::read(&mounted.archive_path)?;
    let mounted = TestSetup::writable(&after_kill)?;
    let versions = saved_versions(&mounted.archive_path, "note.txt")?;
    assert_eq!(versions, ["first secret", "second secret", "public"]);

    let mounted = mounted.remount()?;

    mounted.assert_is_file("note.txt", None, Some("public"));
    let archive = String::from_utf8_lossy(&fs::read(&mounted.archive_path)?).into_owned();
    assert!(!archive.contains("secret"), "older versions are left");
    let versions = saved_versions(&mounted.archive_path, "original/note.txt")?;
    assert_eq!(versions, ["hello", "added"], "another program added these");
    mounted.extract()?;
    Ok(())
}

#[test]
fn test_what_python_cannot_replace_is_erased_at_once() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = |name: &str| mounted.mount_path.join(name);
    symlink("original/note.txt", path("link"))?;
    write_synced(path("read-only"), "old")?;
    fs::set_permissions(path("read-only"), fs::Permissions::from_mode(0o444))?;
    for name in ["link", "read-only"] {
        write_synced(path("temporary"), "new")?;
        fs::rename(path("temporary"), path(name))?;
    }
    fs::File::open(&mounted.mount_path)?.sync_all()?;

    for entry in Archive::new(fs::File::open(&mounted.archive_path)?).entries()? {
        let header = entry?.header().clone();
        assert_ne!(header.entry_type(), EntryType::Symlink);
        assert_ne!(header.mode()? & 0o200, 0);
    }
    Ok(())
}

#[test]
fn test_fill_gaps_from_an_earlier_mount() -> io::Result<()> {
    let source_dir = TempDir::new()?;
    fs::create_dir(source_dir.path().join("data"))?;
    // the last one is large enough for the gaps not to be worth moving it
    let sizes = [9, 5000, 9, 3_000_000, 10_000_000];
    let names = ["data/1", "data/2", "data/3", "data/4", "data/5"];
    for (name, size) in names.iter().zip(sizes) {
        fs::write(source_dir.path().join(name), "secret".repeat(size / 6 + 1))?;
    }
    let args = ["--format=pax", "--pax-option=comment=kept"];
    let args = [&args[..], &["--no-recursion", "data"], &names].concat();
    let mounted = TestSetup::from_gnu_tar(source_dir.path(), &args)?;
    let mounted = TestSetup::writable(&fs::read(&mounted.archive_path)?)?;
    for name in ["data/2", "data/4"] {
        fs::remove_file(mounted.mount_path.join(name))?;
    }
    let archive = fs::read(mounted.remount()?.archive_path)?;
    let mounted = TestSetup::writable(&archive)?;

    let long_name = "long".repeat(50);
    let sizes = [100, 2_000_000, 4000, 400_000, 0, 500_000];
    for (number, size) in sizes.into_iter().enumerate() {
        let path = mounted.mount_path.join(format!("data/{long_name}{number}"));
        fs::write(path, number.to_string().repeat(size))?;
    }

    let expected = describe(&mounted.mount_path)?;
    let mounted = mounted.remount()?;
    let archive_after = fs::read(&mounted.archive_path)?;
    assert_eq!(archive_after.len(), archive.len());
    let comment = b"comment=kept";
    let has_comment = |archive: &[u8]| archive.windows(comment.len()).any(|text| text == comment);
    assert!(has_comment(&archive_after), "a comment is gone");
    assert_eq!(describe(&mounted.mount_path)?, expected);
    assert_eq!(describe(mounted.extract()?.path())?, expected);
    Ok(())
}

#[test]
fn test_shrink_when_unmounting() -> io::Result<()> {
    let source_dir = TempDir::new()?;
    let source = |name: &str| source_dir.path().join(name);
    let names = ["deleted", "1.txt", "disk.img", "2.txt", "link", "symlink"];
    fs::write(source("deleted"), "x".repeat(1_900_000))?;
    write_sparse_file(&source("disk.img"))?;
    for name in ["1.txt", "2.txt"] {
        fs::write(source(name), name.repeat(100_000))?;
    }
    fs::hard_link(source("disk.img"), source("link"))?;
    symlink("1.txt", source("symlink"))?;

    // the gap is large enough for disk.img only if that's sparse
    for option in ["--format=pax", "--sparse"] {
        let mounted =
            TestSetup::from_gnu_tar(source_dir.path(), &[&[option], &names[..]].concat())?;
        let mounted = TestSetup::writable(&fs::read(&mounted.archive_path)?)?;
        let count_times = |mounted: &TestSetup| -> io::Result<usize> {
            let archive = fs::read(&mounted.archive_path)?;
            Ok(archive.windows(7).filter(|text| text == b" mtime=").count())
        };
        let times = count_times(&mounted)?;
        fs::remove_file(mounted.mount_path.join("deleted"))?;
        let expected = describe(&mounted.mount_path)?;

        let mounted = mounted.remount()?;
        assert!(describe(&mounted.mount_path)? == expected, "{option}");
        assert!(describe(mounted.extract()?.path())? == expected, "{option}");
        let mut archive = Archive::new(fs::File::open(&mounted.archive_path)?);
        let count = archive.entries()?.count();
        assert_eq!(count, expected.len() - 1, "something is left with {option}");
        assert_eq!(count_times(&mounted)?, times.saturating_sub(1), "{option}");
    }
    Ok(())
}

#[test]
fn test_remove_small_gaps_from_small_archives() -> io::Result<()> {
    let source_dir = TempDir::new()?;
    let source = |name: &str| source_dir.path().join(name);
    let names = [
        "1.txt",
        "deleted",
        "folder",
        "folder/2.txt",
        "link",
        "3.txt",
    ];
    fs::create_dir(source("folder"))?;
    fs::write(source("deleted"), "")?;
    for name in ["1.txt", "folder/2.txt", "3.txt"] {
        fs::write(source(name), name.repeat(100_000))?;
    }
    fs::hard_link(source("folder/2.txt"), source("link"))?;
    let args = [&["--no-recursion"], &names[..]].concat();
    let mounted = TestSetup::from_gnu_tar(source_dir.path(), &args)?;
    let mounted = TestSetup::writable(&fs::read(&mounted.archive_path)?)?;

    fs::remove_file(mounted.mount_path.join("deleted"))?;

    let expected = describe(&mounted.mount_path)?;
    let mounted = mounted.remount()?;
    assert!(describe(&mounted.mount_path)? == expected);
    assert!(describe(mounted.extract()?.path())? == expected);
    let mut archive = Archive::new(fs::File::open(&mounted.archive_path)?);
    let paths = archive.entries()?.map(|entry| Ok(entry?.path()?.into()));
    let paths: Vec<PathBuf> = paths.collect::<io::Result<_>>()?;
    let left = names.into_iter().filter(|name| *name != "deleted");
    assert_eq!(paths, left.map(PathBuf::from).collect::<Vec<_>>());
    Ok(())
}

#[test]
fn test_fill_small_gaps_in_large_archives() -> io::Result<()> {
    let mut builder = Builder::new(Vec::new());
    // the second one is too large to be moved because of a small gap
    for (path, size) in [("deleted", 3000), ("large", 10_000_000), ("last", 3000)] {
        let mut header = Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(size);
        builder.append_data(&mut header, path, io::repeat(b'x').take(size))?;
    }
    let mounted = TestSetup::writable(&builder.into_inner()?)?;

    fs::remove_file(mounted.mount_path.join("deleted"))?;

    let expected = describe(&mounted.mount_path)?;
    let mounted = mounted.remount()?;
    assert!(describe(&mounted.mount_path)? == expected);
    assert!(describe(mounted.extract()?.path())? == expected);
    let mut archive = Archive::new(fs::File::open(&mounted.archive_path)?);
    let paths = archive.entries()?.map(|entry| Ok(entry?.path()?.into()));
    let paths: Vec<PathBuf> = paths.collect::<io::Result<_>>()?;
    assert_eq!(paths, ["last", "large"].map(PathBuf::from));
    Ok(())
}

#[test]
fn test_fill_gaps_before_older_versions_of_directories() -> io::Result<()> {
    let mut builder = Builder::new(Vec::new());
    let secret = "secret".repeat(1000);
    for (path, content) in [("gap", &*secret), ("other", ""), ("directory", "a file")] {
        let mut header = Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(content.len() as u64);
        builder.append_data(&mut header, path, content.as_bytes())?;
    }
    let mut header = Header::new_gnu();
    header.set_mode(0o755);
    header.set_entry_type(EntryType::Directory);
    header.set_size(0);
    builder.append_data(&mut header, "directory/", io::empty())?;
    let mounted = TestSetup::writable(&builder.into_inner()?)?;

    fs::remove_file(mounted.mount_path.join("gap"))?;
    fs::create_dir(mounted.mount_path.join("directory/nested"))?;
    fs::write(mounted.mount_path.join("directory/nested/1.txt"), "new")?;

    let mounted = mounted.remount()?;
    mounted.assert_is_file("directory/nested/1.txt", None, Some("new"));
    let expected = describe(&mounted.mount_path)?;
    assert_eq!(describe(mounted.extract()?.path())?, expected);
    Ok(())
}

#[test]
fn test_delete_everything_added() -> io::Result<()> {
    let archive = padded_archive()?;
    let mounted = TestSetup::writable(&archive)?;
    let names = ["one.txt", "two.txt", "three.txt"];
    for name in names {
        write_synced(mounted.mount_path.join(name), name)?;
    }
    let directory = fs::File::open(&mounted.mount_path)?;

    for name in names {
        fs::remove_file(mounted.mount_path.join(name))?;
        directory.sync_all()?;
    }

    drop(directory);
    let archive_after = fs::read(mounted.remount()?.archive_path)?;
    assert!(archive_after == archive[..2_560], "something is left");
    Ok(())
}

#[test]
fn test_delete_an_open_file() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = mounted.mount_path.join("temporary.txt");
    fs::write(&path, "first")?;
    let file = fs::OpenOptions::new().read(true).append(true).open(&path)?;
    file.sync_all()?;

    fs::remove_file(&path)?;
    fs::write(&path, "another")?;
    file.write_all_at(b" second", 0)?;
    file.sync_all()?;

    let mut content = [0; 12];
    file.read_exact_at(&mut content, 0)?;
    assert_eq!(&content, b"first second");
    drop(file);
    let mounted = mounted.remount()?;
    mounted.assert_is_file("temporary.txt", None, Some("another"));
    Ok(())
}

#[test]
fn test_delete_an_open_directory() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = mounted.mount_path.join("original");
    let directory = fs::File::open(&path)?;

    fs::remove_dir_all(&path)?;
    fs::File::open(&mounted.mount_path)?.sync_all()?;

    assert_eq!(directory.metadata()?.nlink(), 0);
    let size = end_of_entries(&mounted.archive_path)?;
    assert_eq!(size, 0, "the archive still has the directory");
    Ok(())
}

#[test]
fn test_archive_without_deleted_files_that_are_open() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = |name: &str| mounted.mount_path.join(name);
    let large = "large".repeat(300_000);
    let contents = [
        ("small", "small"),
        ("large", &large),
        ("edited", &large),
        ("replaced", "old"),
    ];
    let mut open = Vec::new();
    for (name, content) in contents {
        write_synced(path(name), content)?;
        let mut options = fs::OpenOptions::new();
        open.push((
            options.read(true).write(true).open(path(name))?,
            content.to_owned(),
        ));
    }
    let (file, content) = &mut open[2];
    file.write_all_at(b"edited", 700_000)?;
    content.replace_range(700_000..700_006, "edited");

    for name in ["small", "large", "edited"] {
        fs::remove_file(path(name))?;
    }
    fs::write(path("new"), "new")?;
    fs::rename(path("new"), path("replaced"))?;
    fs::File::open(path("replaced"))?.sync_all()?;

    let extracted = describe(mounted.extract()?.path())?;
    assert_eq!(extracted, describe(&mounted.mount_path)?);
    let archive = String::from_utf8_lossy(&fs::read(&mounted.archive_path)?).into_owned();
    assert!(!archive.contains("large"), "deleted content is left");
    for (file, content) in &mut open {
        file.write_all_at(b"more", content.len() as u64)?;
        content.push_str("more");
        let mut found = vec![0; content.len()];
        file.read_exact_at(&mut found, 0)?;
        assert!(found == content.as_bytes(), "a deleted file has changed");
    }
    drop(open);
    let mounted = mounted.remount()?;
    assert_eq!(describe(&mounted.mount_path)?, extracted);
    Ok(())
}

#[test]
fn test_write_in_parallel() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let shared = fs::File::create(mounted.mount_path.join("shared.bin"))?;

    thread::scope(|scope| {
        let write = |writer: u8| -> io::Result<()> {
            for number in 0..100u8 {
                let path = mounted.mount_path.join(format!("{writer}-{number}.bin"));
                fs::write(path, [writer, number])?;
                shared.write_all_at(&[writer], u64::from(number) * 8 + u64::from(writer))?;
            }
            Ok(())
        };
        let threads: Vec<_> = (0..8)
            .map(|writer| scope.spawn(move || write(writer)))
            .collect();
        threads
            .into_iter()
            .try_for_each(|thread| thread.join().expect("a writer panicked"))
    })?;
    drop(shared);

    let mounted = mounted.remount()?;
    for (writer, number) in (0..8u8).flat_map(|w| (0..100u8).map(move |n| (w, n))) {
        let path = mounted.mount_path.join(format!("{writer}-{number}.bin"));
        assert_eq!(fs::read(path)?, [writer, number]);
    }
    let shared = fs::read(mounted.mount_path.join("shared.bin"))?;
    assert_eq!(shared, [0, 1, 2, 3, 4, 5, 6, 7].repeat(100));
    Ok(())
}

const DISK_SIZE: u64 = 20_000_000;

/// The free space on a made-up disk that has only the archive.
fn free_space(archive_file: &fs::File) -> io::Result<u64> {
    Ok(DISK_SIZE.saturating_sub(archive_file.metadata()?.blocks() * 512))
}

#[test]
fn test_refuse_what_does_not_fit_on_the_disk() -> io::Result<()> {
    for file_size in [4_000, 1_500_000] {
        let backlog = Backlog::with_free_space(free_space);
        let mounted = TestSetup::writable_with(&padded_archive()?, backlog)?;
        let path = |number: usize| mounted.mount_path.join(number.to_string());
        let content = |number: usize| format!("{number:04}").repeat(file_size / 4);
        let most = DISK_SIZE as usize / file_size;

        let written = (0..most).find_map(|number| {
            let error = fs::write(path(number), content(number)).err()?;
            Some((number, error.kind()))
        });
        let (count, error) = written.expect("everything was accepted");
        assert_eq!(error, ErrorKind::StorageFull);
        assert!(count > most / 2, "only {count} of {most} were accepted");
        fs::remove_file(path(count)).or_else(|e| match e.kind() {
            ErrorKind::NotFound => Ok(()),
            _ => Err(e),
        })?;
        let first = fs::OpenOptions::new().write(true).open(path(1))?;
        first.write_all_at(b"0001", 4)?;
        drop(first);
        fs::rename(path(2), path(most))?;
        fs::rename(path(most), path(2))?;
        fs::remove_file(path(0))?;
        write_synced(path(0), "after making space")?;

        let archive = fs::metadata(&mounted.archive_path)?;
        assert!(archive.blocks() * 512 <= DISK_SIZE);
        let mounted = mounted.remount()?;
        mounted.assert_is_file("0", None, Some("after making space"));
        for number in 1..count {
            let name = number.to_string();
            mounted.assert_is_file(&name, None, Some(&content(number)));
        }
    }
    Ok(())
}

#[test]
fn test_refuse_to_move_a_folder_that_does_not_fit_on_the_disk() -> io::Result<()> {
    let backlog = Backlog::with_free_space(free_space);
    let mounted = TestSetup::writable_with(&padded_archive()?, backlog)?;
    let path = |name: &str| mounted.mount_path.join(name);
    let content = "x".repeat(3_000_000);
    fs::create_dir(path("folder"))?;
    for name in ["folder/1", "folder/2", "folder/3"] {
        write_synced(path(name), &content)?;
    }

    // every file in it needs a new entry for a path that is too long for a header
    let moved = fs::rename(path("folder"), path(&"long".repeat(50)));
    assert_eq!(moved.unwrap_err().kind(), ErrorKind::StorageFull);
    fs::rename(path("folder"), path("moved"))?;
    let mounted = mounted.remount()?;
    for name in ["moved/1", "moved/2", "moved/3"] {
        mounted.assert_is_file(name, None, Some(&content));
    }
    Ok(())
}

#[test]
fn test_save_while_writing() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;

    for number in 0..70u8 {
        let path = mounted.mount_path.join(format!("{number}.bin"));
        fs::write(path, vec![number; 1024 * 1024])?;
    }

    let mounted = mounted.remount()?;
    for number in 0..70u8 {
        let content = fs::read(mounted.mount_path.join(format!("{number}.bin")))?;
        assert!(content == vec![number; 1024 * 1024], "{number} differs");
    }
    Ok(())
}

#[test]
fn test_small_changes_wait_for_the_memory_that_whole_files_take() -> io::Result<()> {
    const SIZE: usize = 1024 * 1024;
    let names: Vec<_> = (0..8).map(|number| format!("{number}.bin")).collect();
    let mut builder = Builder::new(Vec::new());
    let mut header = Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(SIZE as u64);
    for name in &names {
        builder.append_data(&mut header, name, &vec![b'.'; SIZE][..])?;
    }
    let backlog = Backlog::new(SIZE as u64);
    let mounted = TestSetup::writable_with(&builder.into_inner()?, backlog)?;

    for name in &names {
        truncate(&mounted.mount_path.join(name), SIZE as i64 - 512)?;
    }

    // there's no room for all of them, so the archive has to have the first ones
    let archive = fs::File::open(&mounted.archive_path)?;
    let sizes: Vec<_> = Archive::new(archive)
        .entries()?
        .map(|entry| Ok(entry?.size()))
        .collect::<io::Result<_>>()?;
    assert!(sizes.contains(&(SIZE as u64 - 512)), "found {sizes:?}");
    Ok(())
}

#[test]
fn test_replaced_files_stay_until_the_archive_has_the_new_ones() -> io::Result<()> {
    // one that's still open, and one that's too large to save it with another
    for (size, is_open) in [(3, true), (2_000_000, false)] {
        let mounted = TestSetup::writable(&padded_archive()?)?;
        let path = |name| mounted.mount_path.join(name);
        write_synced(path("first.txt"), "synced")?;

        let new = fs::File::create(path("new.txt"))?;
        new.write_all_at(&vec![b'x'; size], 0)?;
        let _open = Some(new).filter(|_| is_open);
        fs::rename(path("first.txt"), path("moved.txt"))?;
        fs::rename(path("new.txt"), path("moved.txt"))?;
        write_synced(path("first.txt"), "other")?;

        let versions = saved_versions(&mounted.archive_path, "moved.txt")?;
        assert_eq!(versions, ["x".repeat(size)]);
    }
    Ok(())
}

#[test]
fn test_replaced_files_stay_until_the_new_ones_are_saved_as_a_whole() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = |name| mounted.mount_path.join(name);
    write_synced(path("old.txt"), "synced")?;

    let mut new = fs::File::create(path("new.txt"))?;
    new.write_all(b"half")?;
    new.sync_all()?;
    new.write_all(b" and the rest")?;
    fs::rename(path("new.txt"), path("old.txt"))?;
    write_synced(path("other.txt"), "other")?;
    let versions = saved_versions(&mounted.archive_path, "old.txt")?;
    assert_eq!(versions.last().unwrap(), "synced");

    // the archive could only have the new one's first half here, which this would hide
    write_synced(path("new.txt"), "newer")?;
    let versions = saved_versions(&mounted.archive_path, "old.txt")?;
    assert_eq!(versions.last().unwrap(), "half and the rest");
    Ok(())
}

#[test]
fn test_replacing_one_name_of_a_file() -> io::Result<()> {
    for (replaced, kept) in [("first.txt", "second.txt"), ("second.txt", "first.txt")] {
        for is_link_saved in [true, false] {
            let mounted = TestSetup::writable(&padded_archive()?)?;
            let path = |name| mounted.mount_path.join(name);
            write_synced(path("first.txt"), "old")?;
            fs::hard_link(path("first.txt"), path("second.txt"))?;
            if is_link_saved {
                fs::File::open(&mounted.mount_path)?.sync_all()?;
            }

            let mut new = fs::File::create(path("new.txt"))?;
            new.write_all(b"new")?;
            fs::rename(path("new.txt"), path(replaced))?;
            write_synced(path("other.txt"), "other")?;

            let versions = saved_versions(&mounted.archive_path, replaced)?;
            assert_eq!(versions.last().unwrap(), "new");
            let versions = saved_versions(&mounted.archive_path, kept)?;
            assert_eq!(versions.last().unwrap(), "old");
        }
    }
    Ok(())
}

#[test]
fn test_gaps_are_not_filled_with_what_hides_replaced_files() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let path = |name| mounted.mount_path.join(name);
    write_synced(path("first.txt"), "synced")?;
    fs::write(path("large"), vec![b'x'; 5_000_000])?;
    sync_files(&mounted.mount_path)?;
    write_synced(path("last.txt"), "last")?;
    fs::remove_file(path("large"))?;
    fs::File::open(&mounted.mount_path)?.sync_all()?;

    // this doesn't fit in the gap
    fs::write(path("new"), vec![b'n'; 6_000_000])?;
    fs::rename(path("first.txt"), path("moved"))?;
    fs::rename(path("new"), path("moved"))?;
    write_synced(path("first.txt"), "other")?;

    let mut archive = Archive::new(fs::File::open(&mounted.archive_path)?);
    let mut positions = HashMap::new();
    for entry in archive.entries()? {
        let entry = entry?;
        positions.insert(entry.path()?.into_owned(), entry.raw_file_position());
    }
    // the gap would be filled first
    assert!(positions[Path::new("moved")] < positions[Path::new("first.txt")]);
    Ok(())
}

#[test]
fn test_syncing_a_file_leaves_large_ones_for_later() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let large = mounted.mount_path.join("original/note.txt");

    // the last file of an archive could grow in place, and is never left for later
    write_synced(mounted.mount_path.join("last.txt"), "last")?;
    truncate(&large, 2_000_000)?;
    write_synced(mounted.mount_path.join("small.txt"), "small")?;
    fs::File::open(&large)?.sync_all()?;

    let mut archive = Archive::new(fs::File::open(&mounted.archive_path)?);
    let last_paths: Vec<_> = archive
        .entries()?
        .map(|entry| Ok(entry?.path()?.into_owned()))
        .collect::<io::Result<_>>()?;
    assert!(
        last_paths.ends_with(&["small.txt".into(), "original/note.txt".into()]),
        "{last_paths:?}"
    );
    Ok(())
}

#[test]
fn test_syncing_a_directory_saves_everything_in_it() -> io::Result<()> {
    for synced in ["original", "links", ""] {
        let mounted = TestSetup::writable(&padded_archive()?)?;
        let path = |name| mounted.mount_path.join(name);
        fs::create_dir(path("links"))?;
        write_synced(path("last.txt"), "last")?;

        truncate(&path("original/note.txt"), 2_000_000)?;
        fs::hard_link(path("original/note.txt"), path("links/link"))?;
        fs::File::open(path(synced))?.sync_all()?;

        let versions = saved_versions(&mounted.archive_path, "original/note.txt")?;
        let newest = versions.last().map(String::len);
        assert_eq!(newest, Some(2_000_000), "after syncing {synced:?}");
        let links = saved_versions(&mounted.archive_path, "links/link")?;
        assert_eq!(links.len(), 1, "after syncing {synced:?}");
    }
    Ok(())
}

#[test]
fn test_save_files_that_stay_open() -> io::Result<()> {
    let backlog = Backlog::with_open_file_delay(Duration::ZERO);
    let mounted = TestSetup::writable_with(&padded_archive()?, backlog)?;
    let saved = || saved_versions(&mounted.archive_path, "log.txt");
    let other = mounted.mount_path.join("other.txt");
    let mut log = fs::File::create(mounted.mount_path.join("log.txt"))?;

    log.write_all(b"first")?;
    write_synced(&other, "")?;
    assert_eq!(saved()?, ["first"]);
    log.write_all(b", second")?;
    write_synced(&other, "")?;
    assert_eq!(saved()?.last().unwrap(), "first, second");
    log.write_all(b", third")?;
    drop(log);

    let mounted = mounted.remount()?;
    mounted.assert_is_file("log.txt", None, Some("first, second, third"));
    Ok(())
}

#[test]
fn test_change_original_files() -> io::Result<()> {
    let source_dir = TempDir::new()?;
    fs::write(source_dir.path().join("note.txt"), "secret")?;
    fs::write(source_dir.path().join("large.bin"), vec![b'a'; 3_000_000])?;
    fs::write(source_dir.path().join("read.txt"), "unchanged")?;
    write_sparse_file(&source_dir.path().join("disk.img"))?;
    let args = ["--sparse", "note.txt", "large.bin", "read.txt", "disk.img"];
    let mounted = TestSetup::from_gnu_tar(source_dir.path(), &args)?;
    let mounted = TestSetup::writable(&fs::read(&mounted.archive_path)?)?;

    let read_before = fs::File::open(mounted.mount_path.join("large.bin"))?;
    for directory in [source_dir.path(), &mounted.mount_path] {
        fs::write(directory.join("note.txt"), "public")?;
        for (name, position) in [("large.bin", 2_000_000), ("disk.img", 131_000)] {
            let file = fs::OpenOptions::new()
                .write(true)
                .open(directory.join(name))?;
            file.write_all_at(&[b'b'; 2_000], position)?;
            file.set_len(position + 200_000)?;
        }
    }

    let mut read_after = vec![0; 10];
    read_before.read_exact_at(&mut read_after, 2_000_000)?;
    assert_eq!(read_after, [b'b'; 10]);
    drop(read_before);
    let assert_same = |directory: &Path| -> io::Result<()> {
        for name in ["note.txt", "large.bin", "read.txt", "disk.img"] {
            let expected = fs::read(source_dir.path().join(name))?;
            assert!(fs::read(directory.join(name))? == expected, "{name}");
        }
        Ok(())
    };
    assert_same(&mounted.mount_path)?;
    let mounted = mounted.remount()?;
    assert_same(&mounted.mount_path)?;
    assert_same(mounted.extract()?.path())?;
    let archive = String::from_utf8_lossy(&fs::read(&mounted.archive_path)?).into_owned();
    assert!(!archive.contains("secret"), "old content is left");
    Ok(())
}

#[test]
fn test_listing_more_than_fits_at_once() -> io::Result<()> {
    let names: Vec<_> = (0..3_000)
        .map(|n| OsString::from(format!("directory-{n:04}")))
        .collect();
    let mounted = TestSetup::writable(&[0; 1024])?;

    for name in &names {
        fs::create_dir(mounted.mount_path.join(name))?;
    }

    assert_eq!(mounted.list(""), names);
    assert_eq!(mounted.remount()?.list(""), names);
    Ok(())
}

#[test]
fn test_change_directories_while_listing() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;
    let names: Vec<_> = (0..200)
        .map(|n| OsString::from(format!("{n:03}")))
        .collect();
    for name in &names {
        fs::write(mounted.mount_path.join("original").join(name), "old")?;
    }
    fs::remove_file(mounted.mount_path.join("original/note.txt"))?;
    let mounted = mounted.remount()?;
    let mounted = TestSetup::writable(&fs::read(&mounted.archive_path)?)?;
    fs::create_dir(mounted.mount_path.join("new"))?;
    for name in &names {
        fs::write(mounted.mount_path.join("new").join(name), "old")?;
    }

    for directory in ["original", "new"] {
        let directory = mounted.mount_path.join(directory);
        let mut listed = Vec::new();
        for entry in fs::read_dir(&directory)?.take(1_000) {
            let entry = entry?;
            fs::write(directory.join("temporary"), "new")?;
            fs::rename(directory.join("temporary"), entry.path())?;
            fs::write(directory.join("more"), "")?;
            fs::remove_file(directory.join("more"))?;
            listed.push(entry.file_name());
        }
        listed.sort();
        assert_eq!(listed, names);
    }
    Ok(())
}

#[test]
fn test_listing_goes_on_after_another_one_starts() -> io::Result<()> {
    let names: Vec<_> = (0..3_000)
        .map(|n| OsString::from(format!("directory-{n:04}")))
        .collect();
    let mounted = TestSetup::writable(&[0; 1024])?;
    for name in &names {
        fs::create_dir(mounted.mount_path.join(name))?;
    }
    assert_eq!(mounted.list(""), names); // which the kernel remembers

    let mut listing = fs::read_dir(&mounted.mount_path)?;
    let first = listing.next();
    fs::create_dir(mounted.mount_path.join("new"))?;
    let mut another = fs::read_dir(&mounted.mount_path)?;
    another.next(); // the kernel forgets the older names, and has only some of the newer ones

    let listed = first.into_iter().chain(listing);
    let listed = listed.map(|entry| Ok(entry?.file_name()));
    let mut listed = listed.collect::<io::Result<Vec<_>>>()?;
    listed.retain(|name| name != "new");
    listed.sort();
    assert_eq!(listed, names);
    Ok(())
}

#[test]
fn test_archives_with_labels() -> io::Result<()> {
    let source_dir = TempDir::new()?;
    let tar = |args: &[&str]| {
        Command::new("tar")
            .current_dir(&source_dir)
            .args(args)
            .output()
    };
    fs::write(source_dir.path().join("one.txt"), "one")?;
    fs::write(source_dir.path().join("two.txt"), "two")?;
    for (name, label, file) in [
        ("1.tar", "First", "one.txt"),
        ("2.tar", "Second", "two.txt"),
    ] {
        assert!(tar(&["-cf", name, "--label", label, file])?
            .status
            .success());
    }
    assert!(tar(&["--concatenate", "-f", "1.tar", "2.tar"])?
        .status
        .success());
    let mounted = TestSetup::writable(&fs::read(source_dir.path().join("1.tar"))?)?;
    assert_eq!(mounted.list(""), ["one.txt", "two.txt"]);

    fs::remove_file(mounted.mount_path.join("one.txt"))?;
    fs::write(mounted.mount_path.join("three.txt"), "three")?;

    let mounted = mounted.remount()?;
    assert_eq!(mounted.list(""), ["three.txt", "two.txt"]);
    let archive_path = mounted.archive_path.to_str().unwrap();
    let label = tar(&["--test-label", "-f", archive_path])?;
    assert_eq!(String::from_utf8_lossy(&label.stdout), "First\n");
    let listed = tar(&["-tf", archive_path])?;
    assert_eq!(
        String::from_utf8_lossy(&listed.stdout),
        "First\nthree.txt\nSecond\ntwo.txt\n"
    );
    Ok(())
}

#[test]
fn test_archive_that_ends_without_a_marker() -> io::Result<()> {
    let mut archive = padded_archive()?;
    archive.truncate(1536);
    let mounted = TestSetup::writable(&archive)?;

    fs::create_dir(mounted.mount_path.join("new"))?;

    let mounted = mounted.remount()?;
    assert_eq!(mounted.list(""), ["new", "original"]);
    mounted.extract()?;
    Ok(())
}

#[test]
fn test_unfinished_entries_are_removed() -> io::Result<()> {
    let mut with_start = padded_archive()?;
    with_start.truncate(1536);
    with_start.extend([0; 512]); // where the first of the entries would start
    with_start.extend([b'x'; 5_000]);

    let test_dir = TempDir::new()?;
    let archive_path = test_dir.path().join("test.tar");
    fs::write(&archive_path, padded_archive()?)?;
    let archive_file = fs::File::options()
        .read(true)
        .write(true)
        .open(&archive_path)?;
    let mut archive = ArchiveWriter::new(
        Arc::new(archive_file),
        1536,
        iter::empty(),
        Arc::default(),
        iter::empty(),
        false,
    )?;
    let mut without_start = Vec::new();
    archive.append(|writer| {
        writer.write_all(&[b'x'; 512])?;
        writer.write_all(&[0; 1_000])?; // like where the disk doesn't have the entries yet
        writer.write_all(&[b'x'; 5_000])?;
        writer.flush()?;
        writer.write_all(&[0; 2_000_000])?;
        writer.flush()?;
        without_start = fs::read(&archive_path)?;
        Ok(())
    })?;

    for archive in [with_start, without_start] {
        for names in [&["original"][..], &["new", "original"]] {
            let mounted = TestSetup::writable(&archive)?;
            for name in names {
                let path = mounted.mount_path.join(name);
                match path.exists() {
                    true => fs::set_permissions(path, PermissionsExt::from_mode(0o700))?,
                    false => fs::create_dir(path)?,
                }
            }

            let mounted = mounted.remount()?;
            assert_eq!(mounted.list(""), names);
            let size = fs::metadata(&mounted.archive_path)?.len();
            let end = end_of_entries(&mounted.archive_path)?;
            assert_eq!(size, end + 1024, "unfinished entries are left");
            mounted.extract()?;
        }

        let mounted = TestSetup::writable(&archive)?.remount()?;
        assert!(fs::read(&mounted.archive_path)? == archive);
    }
    Ok(())
}

#[test]
fn test_two_archives_in_one_file_are_refused() -> io::Result<()> {
    let mut archive = padded_archive()?;
    archive.extend(padded_archive()?);

    let mounted = TestSetup::writable(&archive);

    assert!(mounted.is_err(), "the second archive would be lost");
    Ok(())
}

#[test]
fn test_written_by_one_mount_at_a_time() -> io::Result<()> {
    let mounted = TestSetup::writable(&padded_archive()?)?;

    assert!(TartarFS::writable(&mounted.archive_path, Arc::default()).is_err());
    assert!(TartarFS::new(&mounted.archive_path).is_err());

    let mounted = mounted.remount()?;
    assert!(TartarFS::writable(&mounted.archive_path, Arc::default()).is_err());
    assert!(TartarFS::new(&mounted.archive_path).is_ok());
    Ok(())
}
