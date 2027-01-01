use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;
use tempfile::TempDir;

#[path = "cli/kills.rs"]
mod kills;

const ARCHIVE: &str = "files.tar";
const MOUNT: &str = "out";

/// The program running in a workspace of its own, using relative paths.
struct Cli {
    child: Child,
    mount_paths: Vec<PathBuf>,
    workspace: TempDir,
}

impl Cli {
    fn start(archive: Option<&[u8]>) -> io::Result<Self> {
        Self::start_at(MOUNT, archive)
    }

    fn start_at(mount: &str, archive: Option<&[u8]>) -> io::Result<Self> {
        Self::start_with(&[], mount, archive)
    }

    fn start_with(options: &[&str], mount: &str, archive: Option<&[u8]>) -> io::Result<Self> {
        let archive = archive.map(|content| (ARCHIVE, content));
        let args = [&[ARCHIVE, mount], options].concat();
        Self::start_command(&args, &[mount], archive.as_slice(), |command| command)
    }

    fn start_command(
        args: &[&str],
        mounts: &[&str],
        archives: &[(&str, &[u8])],
        configure: impl FnOnce(&mut Command) -> &mut Command,
    ) -> io::Result<Self> {
        let workspace = TempDir::new()?;
        for (name, content) in archives {
            fs::write(workspace.path().join(name), content)?;
        }
        let directory = workspace.path().canonicalize()?;
        let mount_paths = mounts.iter().map(|mount| directory.join(mount));
        let mut command = Command::new(env!("CARGO_BIN_EXE_tartarfs"));
        command
            .args(args)
            .current_dir(&workspace)
            .stdout(Stdio::piped());
        let child = configure(&mut command).spawn()?;
        Ok(Self {
            child,
            mount_paths: mount_paths
                .map(|path| path.components().collect())
                .collect(),
            workspace,
        })
    }

    fn read_from(&self, archive: &str, path: &str) -> io::Result<Vec<u8>> {
        let output = Command::new("tar")
            .args(["--extract", "--to-stdout", "--file", archive, path])
            .current_dir(&self.workspace)
            .output()?;
        assert!(output.status.success(), "{path} is not in {archive}");
        Ok(output.stdout)
    }

    fn mounted(&self) -> io::Result<Vec<&Path>> {
        let mounts = fs::read("/proc/self/mountinfo")?;
        let mounts = String::from_utf8_lossy(&mounts); // other tests mount at all kinds of paths
        let mounts = mounts.lines().filter_map(|line| line.split(' ').nth(4));
        let mounts: Vec<_> = mounts.map(|path| path.replace(r"\040", " ")).collect();
        let paths = self.mount_paths.iter().map(PathBuf::as_path);
        Ok(paths
            .filter(|path| mounts.iter().any(|mount| Path::new(mount) == *path))
            .collect())
    }

    /// Wait until everything is mounted, or return false if the program exits instead.
    fn wait_for_mount(&self) -> io::Result<bool> {
        let mounts = File::open("/proc/self/mountinfo")?;
        let stdout = self.child.stdout.as_ref().expect("stdout is piped");
        while self.mounted()?.len() < self.mount_paths.len() {
            // the kernel reports changed mounts as POLLPRI, and an exit closes stdout
            let mut events = [(mounts.as_raw_fd(), libc::POLLPRI), (stdout.as_raw_fd(), 0)].map(
                |(fd, events)| libc::pollfd {
                    fd,
                    events,
                    revents: 0,
                },
            );
            if unsafe { libc::poll(events.as_mut_ptr(), 2, -1) } < 0 {
                return Err(io::Error::last_os_error());
            }
            if events[1].revents != 0 {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn exits_within(&self, time: Duration) -> io::Result<bool> {
        let stdout = self.child.stdout.as_ref().expect("stdout is piped");
        let mut event = libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: 0,
            revents: 0,
        };
        match unsafe { libc::poll(&mut event, 1, time.as_millis() as i32) } {
            -1 => Err(io::Error::last_os_error()),
            closed => Ok(closed > 0),
        }
    }

    /// Unmount lazily, as a desktop can be looking at a new mount.
    fn unmount(&self, path: &Path) -> io::Result<()> {
        let status = Command::new("fusermount").arg("-uz").arg(path).status()?;
        assert!(status.success(), "failed to unmount");
        Ok(())
    }

    fn signal(&self, signal: i32) -> io::Result<()> {
        match unsafe { libc::kill(self.child.id() as i32, signal) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

impl Drop for Cli {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for path in self.mounted().unwrap_or_default() {
            let _ = self.unmount(path);
        }
    }
}

fn archive_with_file(content: &[u8]) -> io::Result<Vec<u8>> {
    archive_with_files(&["greeting.txt"], content)
}

fn archive_with_files(paths: &[&str], content: &[u8]) -> io::Result<Vec<u8>> {
    let mut header = tar::Header::new_gnu();
    header.set_size(content.len() as u64);
    header.set_mode(0o644);
    let mut builder = tar::Builder::new(Vec::new());
    for path in paths {
        builder.append_data(&mut header, path, content)?;
    }
    builder.into_inner()
}

#[test]
fn test_unreadable_archives_are_refused() -> io::Result<()> {
    let archive = archive_with_file(&[b'x'; 10_000])?;
    for (case, archive) in [
        ("missing", None),
        ("empty", Some(&[][..])),
        ("truncated", Some(&archive[..5_000])),
        ("not a tar", Some(&[b'x'; 1024][..])),
    ] {
        let mut cli = Cli::start(archive)?;

        assert!(!cli.wait_for_mount()?, "{case} archive was mounted");
        assert!(!cli.child.wait()?.success(), "{case} archive succeeded");
        assert!(
            !cli.mount_paths[0].exists(),
            "{case} archive left a directory"
        );
    }
    Ok(())
}

#[test]
fn test_compressed_archives_get_a_command_to_unpack_them() -> io::Result<()> {
    let workspace = TempDir::new()?;
    let path = workspace.path().join("it's.tar");
    let archive = archive_with_file(b"hello")?;
    fs::write(&path, &archive)?;
    let run = |program: &str, args: &[&str]| {
        let mut command = Command::new(program);
        command.args(args).current_dir(&workspace).output()
    };
    run("gzip", &["it's.tar"])?;
    assert!(!path.exists());

    let refused = run(env!("CARGO_BIN_EXE_tartarfs"), &["it's.tar.gz", MOUNT])?;

    run_suggested(&refused, workspace.path())?;
    assert!(fs::read(&path)? == archive);
    Ok(())
}

/// Run the command that an error suggests.
fn run_suggested(refused: &Output, directory: &Path) -> io::Result<()> {
    assert!(!refused.status.success());
    let message = String::from_utf8_lossy(&refused.stderr);
    let command = message.split_once("with: ").map(|(_, command)| command);
    let mut shell = Command::new("sh");
    shell.args(["-c", command.expect("no command is given")]);
    assert!(shell.current_dir(directory).status()?.success());
    Ok(())
}

#[test]
fn test_broken_mounts_get_a_command_to_remove_them() -> io::Result<()> {
    let mut cli = Cli::start_at("it's", Some(&archive_with_file(b"hello")?))?;
    assert!(cli.wait_for_mount()?);
    cli.child.kill()?;
    cli.child.wait()?;

    let mut command = Command::new(env!("CARGO_BIN_EXE_tartarfs"));
    command.args([ARCHIVE, "it's/inside"]);
    let refused = command.current_dir(&cli.workspace).output()?;

    run_suggested(&refused, cli.workspace.path())?;
    assert!(cli.mounted()?.is_empty(), "the broken mount is still there");
    Ok(())
}

#[test]
fn test_mounting_over_a_file_is_refused() -> io::Result<()> {
    let mut cli = Cli::start_at(ARCHIVE, Some(&archive_with_file(b"hello")?))?;

    assert!(!cli.wait_for_mount()?, "mounted over a file");
    assert!(!cli.child.wait()?.success());
    Ok(())
}

#[test]
fn test_mounted_until_interrupted() -> io::Result<()> {
    let mut cli = Cli::start(Some(&archive_with_file(b"hello")?))?;
    assert!(cli.wait_for_mount()?);

    assert!(!cli.exits_within(Duration::from_secs(2))?, "exited early");
    assert_eq!(fs::read(cli.mount_paths[0].join("greeting.txt"))?, b"hello");

    cli.signal(libc::SIGINT)?;
    assert!(cli.child.wait()?.success());
    assert!(cli.mounted()?.is_empty(), "left the archive mounted");
    Ok(())
}

#[test]
fn test_unmounts_after_a_folder_above_was_renamed() -> io::Result<()> {
    let archive = archive_with_file(b"hello")?;
    let mount = "my files/out";
    let helper = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/rename_early.sh");
    for is_still_mounting in [false, true] {
        let archives = [(ARCHIVE, &archive[..])];
        let mut cli = Cli::start_command(&[ARCHIVE, mount], &[mount], &archives, |command| {
            command.envs(is_still_mounting.then_some(("FUSERMOUNT_PATH", helper)))
        })?;
        let directory = cli.workspace.path().canonicalize()?;
        if !is_still_mounting {
            let stdout = cli.child.stdout.as_mut().expect("stdout is piped");
            BufReader::new(stdout).read_line(&mut String::new())?;
            fs::rename(directory.join("my files"), directory.join("moved"))?;
        }
        cli.mount_paths = vec![directory.join("moved/out")];
        assert!(cli.wait_for_mount()?);

        cli.signal(libc::SIGINT)?;

        assert!(cli.child.wait()?.success(), "{is_still_mounting}");
        assert!(cli.mounted()?.is_empty(), "left the archive mounted");
    }
    Ok(())
}

#[test]
fn test_exits_when_unmounted() -> io::Result<()> {
    let mut cli = Cli::start(Some(&archive_with_file(b"hello")?))?;
    assert!(cli.wait_for_mount()?);

    cli.unmount(&cli.mount_paths[0])?;

    assert!(cli.child.wait()?.success());
    Ok(())
}

#[test]
fn test_exits_when_unmounted_while_mounting() -> io::Result<()> {
    let helper = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/unmount_early.sh");
    let args = ["--write", ARCHIVE, MOUNT];
    let mut cli = Cli::start_command(&args, &[MOUNT], &[], |command| {
        command.env("FUSERMOUNT_PATH", helper)
    })?;

    assert!(cli.child.wait()?.success());
    let archive = fs::metadata(cli.workspace.path().join(ARCHIVE))?;
    assert_eq!(archive.len(), 1024, "the new archive isn't finished");
    Ok(())
}

#[test]
fn test_other_users_are_only_let_in_if_asked() -> io::Result<()> {
    let workspace = TempDir::new()?;
    fs::write(workspace.path().join(ARCHIVE), archive_with_file(b"hello")?)?;
    let helper = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/refuse_others.sh");
    let run = |options: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tartarfs"));
        command.args(options).args([ARCHIVE, MOUNT, "--", "true"]);
        command.env("FUSERMOUNT_PATH", helper);
        command.current_dir(&workspace).output()
    };

    let refused = run(&["--allow-other"])?;

    assert!(run(&[])?.status.success());
    assert!(!refused.status.success());
    let message = String::from_utf8_lossy(&refused.stderr);
    assert!(message.contains("/etc/fuse.conf"), "{message}");
    Ok(())
}

#[test]
fn test_saves_additions_before_exiting() -> io::Result<()> {
    let stops: [(&str, fn(&Cli) -> io::Result<()>); 2] = [
        ("interrupted", |cli| cli.signal(libc::SIGINT)),
        ("unmounted", |cli| cli.unmount(&cli.mount_paths[0])),
    ];
    for (case, stop) in stops {
        let mut cli = Cli::start_with(&["--write"], MOUNT, Some(&archive_with_file(b"hello")?))?;
        assert!(cli.wait_for_mount()?);
        fs::write(cli.mount_paths[0].join("new.txt"), "new")?;

        stop(&cli)?;

        assert!(cli.child.wait()?.success(), "failed when {case}");
        assert_eq!(cli.read_from(ARCHIVE, "new.txt")?, b"new");
    }
    Ok(())
}

#[test]
fn test_saves_open_files_when_interrupted() -> io::Result<()> {
    let mut cli = Cli::start_with(&["--write"], MOUNT, Some(&archive_with_file(b"hello")?))?;
    assert!(cli.wait_for_mount()?);
    let mut file = File::create(cli.mount_paths[0].join("new.txt"))?;
    file.write_all(b"unfinished")?;

    cli.signal(libc::SIGINT)?;

    assert!(cli.child.wait()?.success());
    assert_eq!(cli.read_from(ARCHIVE, "new.txt")?, b"unfinished");
    Ok(())
}

#[test]
fn test_several_archives() -> io::Result<()> {
    let archive = archive_with_file(b"hello")?;
    let archives = [("alpha.tar", &archive[..]), ("beta.tar", &archive)];
    let args = ["--write", "--into", "data", "alpha.tar", "beta.tar=../b"];
    let mounts = ["data/alpha", "b"];
    let stops: [(&str, fn(&Cli) -> io::Result<()>); 2] = [
        ("interrupted", |cli| cli.signal(libc::SIGINT)),
        ("unmounted", |cli| cli.unmount(&cli.mount_paths[0])),
    ];
    for (case, stop) in stops {
        let mut cli = Cli::start_command(&args, &mounts, &archives, |command| command)?;
        assert!(cli.wait_for_mount()?);
        fs::write(cli.mount_paths[0].join("new.txt"), "alpha")?;
        cli.unmount(&cli.mount_paths[1])?;
        assert!(!cli.exits_within(Duration::from_secs(1))?, "exited early");
        assert_eq!(fs::read(cli.mount_paths[0].join("new.txt"))?, b"alpha");

        stop(&cli)?;

        assert!(cli.child.wait()?.success(), "failed when {case}");
        assert!(cli.mounted()?.is_empty(), "left mounted when {case}");
        assert_eq!(cli.read_from("alpha.tar", "new.txt")?, b"alpha");
    }
    Ok(())
}

#[test]
fn test_folder_in_an_archive() -> io::Result<()> {
    let archive = archive_with_files(&["v=1/a.txt", "v=1/sub/b.txt", "c.txt"], b"hello")?;
    for (mounts, args) in [
        (&["out"][..], &["files=1.tar/v=1/", "out"][..]),
        (&["v"], &["--into", ".", "files=1.tar/v=1=v"]),
        (
            &["sub", "files=1"],
            &["--into", ".", "files=1.tar/v=1/sub", "files=1.tar"],
        ),
    ] {
        let archives = [("files=1.tar", &archive[..])];
        let cli = Cli::start_command(args, mounts, &archives, |command| command)?;
        assert!(cli.wait_for_mount()?, "{args:?}");
    }

    let args = ["--write", "files.tar/v=1", "out"];
    let archives = [(ARCHIVE, &archive[..])];
    let mut cli = Cli::start_command(&args, &[MOUNT], &archives, |command| command)?;
    assert!(cli.wait_for_mount()?);
    let mount = &cli.mount_paths[0];
    fs::write(mount.join("new.txt"), "new")?;
    fs::rename(mount.join("sub/b.txt"), mount.join("b.txt"))?;
    fs::remove_file(mount.join("a.txt"))?;
    let names = fs::read_dir(mount)?.map(|entry| Ok(entry?.file_name()));
    let mut names = names.collect::<io::Result<Vec<_>>>()?;
    names.sort();
    assert_eq!(names, ["b.txt", "new.txt", "sub"]);

    cli.signal(libc::SIGINT)?;

    assert!(cli.child.wait()?.success());
    assert_eq!(cli.read_from(ARCHIVE, "v=1/new.txt")?, b"new");
    assert_eq!(cli.read_from(ARCHIVE, "v=1/b.txt")?, b"hello");
    assert_eq!(cli.read_from(ARCHIVE, "c.txt")?, b"hello");
    Ok(())
}

#[test]
fn test_archive_with_a_name_that_is_not_utf8() -> io::Result<()> {
    let workspace = TempDir::new()?;
    let name = |name| OsStr::from_bytes(name);
    let archive = archive_with_files(&["docs/a.txt"], b"hello")?;
    fs::write(workspace.path().join(name(b"caf\xe9.tar")), archive)?;
    for (args, path) in [
        (&[&b"caf\xe9.tar/docs"[..], b"out"][..], &b"out/a.txt"[..]),
        (&[b"--into", b".", b"caf\xe9.tar/docs=out"], b"out/a.txt"),
        (&[b"--into", b".", b"caf\xe9.tar"], b"caf\xe9/docs/a.txt"),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tartarfs"));
        command.args(args.iter().copied().map(name));
        command.args(["--", "cat"]).arg(name(path));

        let output = command.current_dir(&workspace).output()?;

        assert_eq!(output.stdout, b"hello", "{args:?}");
    }
    Ok(())
}

#[test]
fn test_archives_from_a_pipe() -> io::Result<()> {
    let archive = archive_with_files(&["greeting.txt", "other.txt"], b"hello")?;
    let first_entry = 1024;
    let workspace = TempDir::new()?;
    for (options, content, is_mounted) in [
        (&["-", MOUNT][..], &archive[..], true),
        (&["--into", ".", "/dev/stdin=out"], &archive, true),
        (&["-", MOUNT], &archive[..first_entry + 700], false),
        (&["-", MOUNT], &archive[..first_entry], false),
        (&["-", MOUNT], &[], false),
        (&["-", MOUNT, "--write"], &archive, false),
        (&["/dev/stdin", MOUNT, "--write"], &archive, false),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tartarfs"));
        command
            .args(options)
            .args(["--", "cat", "out/greeting.txt"]);
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = command.current_dir(&workspace).spawn()?;
        let mut input = child.stdin.take().expect("stdin is piped");
        let _ = input.write_all(content); // some are refused before they are read
        drop(input);

        let output = child.wait_with_output()?;

        let case = format!("{options:?} with {} bytes", content.len());
        assert_eq!(output.status.success(), is_mounted, "{case}");
        let expected = if is_mounted { &b"hello"[..] } else { b"" };
        assert_eq!(output.stdout, expected, "{case}");
    }
    Ok(())
}

#[test]
fn test_warns_about_archives_that_were_cut_off() -> io::Result<()> {
    let archive = archive_with_files(&["greeting.txt", "other.txt"], b"hello")?;
    let first_entry = 1024;
    let workspace = TempDir::new()?;
    for options in [&[][..], &["--write"]] {
        for (content, is_cut) in [(&archive[..], false), (&archive[..first_entry], true)] {
            fs::write(workspace.path().join(ARCHIVE), content)?;
            let mut command = Command::new(env!("CARGO_BIN_EXE_tartarfs"));
            command.args(options).args([ARCHIVE, MOUNT, "--"]);
            command.args(["cat", "out/greeting.txt"]);

            let output = command.current_dir(&workspace).output()?;

            assert_eq!(output.stdout, b"hello");
            let has_warned = !output.stderr.is_empty();
            assert_eq!(has_warned, is_cut, "{options:?}");
        }
    }
    Ok(())
}

#[test]
fn test_mounts_are_listed_with_their_archive() -> io::Result<()> {
    let name = r"a, b\c.tar";
    let archive = archive_with_file(b"hello")?;
    let args = [name, MOUNT];
    let cli = Cli::start_command(&args, &[MOUNT], &[(name, &archive)], |command| command)?;
    assert!(cli.wait_for_mount()?);

    let mut df = Command::new("df");
    let listed = df
        .arg("--output=source")
        .arg(&cli.mount_paths[0])
        .output()?;

    let listed = String::from_utf8_lossy(&listed.stdout);
    let path = cli.workspace.path().canonicalize()?.join(name);
    assert_eq!(listed.lines().nth(1).map(Path::new), Some(&*path));
    Ok(())
}

#[test]
fn test_skipping_the_top_folder() -> io::Result<()> {
    let single = archive_with_files(&["alpha-1.0/a.txt", "alpha-1.0/sub/b.txt"], b"hello")?;
    let several = archive_with_files(&["beta-1.0/a.txt", "c.txt"], b"hello")?;
    let file = archive_with_files(&["d.txt"], b"hello")?;
    let archives = [
        ("single.tar", &single[..]),
        ("several.tar", &several),
        ("file.tar", &file),
    ];
    let tars = [
        "single.tar",
        "several.tar",
        "file.tar",
        "single.tar/alpha-1.0=folder",
    ];
    let args = [&["--skip-root", "--into", "."], &tars[..]].concat();
    let mounts = ["single", "several", "file", "folder"];
    let cli = Cli::start_command(&args, &mounts, &archives, |command| command)?;
    assert!(cli.wait_for_mount()?);

    let shown = ["a.txt", "beta-1.0/a.txt", "d.txt", "a.txt"];

    for (mount, path) in cli.mount_paths.iter().zip(shown) {
        assert_eq!(fs::read(mount.join(path))?, b"hello");
    }
    Ok(())
}

#[test]
fn test_conflicting_archives_are_refused() -> io::Result<()> {
    let archive = archive_with_file(b"hello")?;
    let archives = [("alpha.tar", &archive[..]), ("beta.tar", b"not a tar")];
    for args in [
        &["alpha.tar", "beta.tar"][..],
        &["alpha.tar", "./alpha.tar"],
        &["alpha.tar", "alpha.tar=alpha/inside"],
        &["alpha.tar", "alpha.tar="],
        &["alpha.tar", "alpha.tar/missing"],
        &["alpha.tar", "alpha.tar/greeting.txt"],
        &["--write", "alpha.tar", "alpha.tar=b"],
    ] {
        let args = [&["--into", "data"], args].concat();
        let mut cli = Cli::start_command(&args, &["data/alpha"], &archives, |command| command)?;

        assert!(!cli.wait_for_mount()?, "mounted {args:?}");
        assert!(!cli.child.wait()?.success(), "succeeded with {args:?}");
        assert!(!cli.workspace.path().join("data").exists());
    }
    Ok(())
}

#[test]
fn test_mounted_over_the_directory_of_the_archive() -> io::Result<()> {
    let large = vec![b'x'; 5_000_000];
    let mut cli = Cli::start_with(&["--write"], ".", Some(&archive_with_file(b"hello")?))?;
    assert!(cli.wait_for_mount()?);
    fs::write(cli.mount_paths[0].join("large.bin"), &large)?;

    cli.signal(libc::SIGINT)?;

    assert!(cli.child.wait()?.success());
    assert!(cli.read_from(ARCHIVE, "large.bin")? == large);
    Ok(())
}

/// Don't let files grow over 50 KB, like when the disk is full.
fn limit_file_size(command: &mut Command) -> &mut Command {
    let limit = libc::rlimit {
        rlim_cur: 50_000,
        rlim_max: 50_000,
    };
    unsafe {
        command.pre_exec(move || match libc::setrlimit(libc::RLIMIT_FSIZE, &limit) {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        })
    }
}

#[test]
fn test_fails_when_additions_do_not_fit() -> io::Result<()> {
    let archive = archive_with_file(b"hello")?;
    let args = [ARCHIVE, MOUNT, "--write"];
    let archives = [(ARCHIVE, &archive[..])];
    let mut cli = Cli::start_command(&args, &[MOUNT], &archives, limit_file_size)?;
    assert!(cli.wait_for_mount()?);

    let file = File::create(cli.mount_paths[0].join("large.bin"))?;
    file.write_all_at(&[b'x'; 100_000], 0)?;
    let synced = file.sync_all();
    let written = file.write_all_at(b"more", 0);
    cli.signal(libc::SIGINT)?;

    assert_eq!(synced.unwrap_err().raw_os_error(), Some(libc::EFBIG));
    assert_eq!(written.unwrap_err().raw_os_error(), Some(libc::EFBIG));
    assert!(!cli.child.wait()?.success(), "the lost file was not noted");
    let archive_after = fs::read(cli.workspace.path().join(ARCHIVE))?;
    assert!(archive_after == archive, "the archive changed");
    Ok(())
}

/// Archive a file with two more names and another file after them.
fn archive_with_hard_links() -> io::Result<Vec<u8>> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(5);
    builder.append_data(&mut header, "greeting.txt", &b"hello"[..])?;
    let mut link = header.clone();
    link.set_entry_type(tar::EntryType::Link);
    link.set_size(0);
    for path in ["link.1", "link.2"] {
        builder.append_link(&mut link, path, "greeting.txt")?;
    }
    builder.append_data(&mut header, "other.txt", &b"other"[..])?;
    builder.into_inner()
}

/// Stands in for a disk that fails to write once.
struct FailingDisk {
    directory: TempDir,
}

impl FailingDisk {
    fn new() -> io::Result<Self> {
        let directory = TempDir::new()?;
        let mut compiler = Command::new("cc");
        let compiler = compiler.args(["-shared", "-fPIC", "tests/failing_disk.c", "-o"]);
        let library = directory.path().join("failing_disk.so");
        assert!(compiler.arg(library).status()?.success());
        Ok(Self { directory })
    }

    /// Mount an archive that is on the disk, with what the disk really has in `disk.tar`.
    fn mount(
        &self,
        failing_sync: u32,
        configure: impl FnOnce(&mut Command) -> &mut Command,
    ) -> io::Result<Cli> {
        self.mount_archive(&archive_with_hard_links()?, failing_sync, configure)
    }

    fn mount_archive(
        &self,
        archive: &[u8],
        failing_sync: u32,
        configure: impl FnOnce(&mut Command) -> &mut Command,
    ) -> io::Result<Cli> {
        let args = [ARCHIVE, MOUNT, "--write"];
        let archives = [(ARCHIVE, archive), ("disk.tar", archive)];
        let cli = Cli::start_command(&args, &[MOUNT], &archives, |command| {
            let library = self.directory.path().join("failing_disk.so");
            configure(command)
                .env("LD_PRELOAD", library)
                .env("FAILING_SYNC", failing_sync.to_string())
        })?;
        assert!(cli.wait_for_mount()?);
        Ok(cli)
    }
}

/// Sync every file and then the directory, as that alone leaves out files which are open for
/// writing, and the kernel tells about closed ones a moment later.
fn sync_everything(directory: &Path) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        File::open(entry?.path())?.sync_all()?;
    }
    File::open(directory)?.sync_all()
}

/// Change an archive on a disk that fails to write once. Whenever that is, the first program to
/// sync has to get an error, and once syncing works, the disk has to have everything.
fn sync_to_failing_disk(change: impl Fn(&Path) -> io::Result<()>) -> io::Result<()> {
    let disk = FailingDisk::new()?;
    for failing_sync in 1.. {
        let mut cli = disk.mount(failing_sync, |command| command)?;

        change(&cli.mount_paths[0])?;
        let first_sync = sync_everything(&cli.mount_paths[0]);
        let is_synced = first_sync.is_ok() || sync_everything(&cli.mount_paths[0]).is_ok();
        cli.child.kill()?;
        cli.child.wait()?;

        assert!(is_synced, "nothing is saved after failure {failing_sync}");
        let read = |name| fs::read(cli.workspace.path().join(name));
        assert!(
            read(ARCHIVE)? == read("disk.tar")?,
            "the disk lacks something after failure {failing_sync}"
        );
        match first_sync {
            Ok(()) if failing_sync > 1 => break,
            result => assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EIO)),
        }
    }
    Ok(())
}

#[test]
fn test_syncs_what_a_disk_failed_to_write_before() -> io::Result<()> {
    let mode = fs::Permissions::from_mode(0o600);
    sync_to_failing_disk(|mount| fs::set_permissions(mount.join("greeting.txt"), mode.clone()))?;
    sync_to_failing_disk(|mount| fs::rename(mount.join("other.txt"), mount.join("moved")))?;
    sync_to_failing_disk(|mount| {
        let shortened = File::options().write(true).open(mount.join("other.txt"))?;
        shortened.set_len(3)
    })?;
    sync_to_failing_disk(|mount| {
        let edited = File::options().write(true).open(mount.join("other.txt"))?;
        edited.write_all_at(b"O", 0)?;
        fs::write(mount.join("new.txt"), [b'x'; 5_000])
    })?;
    sync_to_failing_disk(|mount| {
        let paths = ["greeting.txt", "link.1", "link.2"];
        paths
            .iter()
            .try_for_each(|path| fs::remove_file(mount.join(path)))
    })
}

#[test]
fn test_new_files_are_on_the_disk_after_a_failure_in_a_gap() -> io::Result<()> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    // both together are too large to write over them, so they leave holes, but one isn't
    for (large, small) in [("large.1", "small.1"), ("large.2", "small.2")] {
        header.set_size(200_000);
        builder.append_data(&mut header, large, &[b'x'; 200_000][..])?;
        header.set_size(5);
        builder.append_data(&mut header, small, &b"hello"[..])?;
    }
    let archive = builder.into_inner()?;
    let disk = FailingDisk::new()?;
    for failing_sync in 1..20 {
        let mut cli = disk.mount_archive(&archive, failing_sync, |c| c.env("IS_EXT4", ""))?;
        fs::remove_file(cli.mount_paths[0].join("large.1"))?;
        fs::remove_file(cli.mount_paths[0].join("large.2"))?;
        fs::write(cli.mount_paths[0].join("new.bin"), [b'n'; 20_000])?;
        cli.signal(libc::SIGINT)?;

        assert!(cli.child.wait()?.success(), "failure {failing_sync}");
        let new = cli.read_from("disk.tar", "new.bin")?;
        assert!(new == [b'n'; 20_000], "failure {failing_sync}");
    }
    Ok(())
}

#[test]
fn test_saves_again_if_a_disk_only_failed_once_when_exiting() -> io::Result<()> {
    let disk = FailingDisk::new()?;
    for failing_sync in 1..10 {
        let mut cli = disk.mount(failing_sync, |command| command)?;
        fs::write(cli.mount_paths[0].join("new.txt"), "new")?;
        fs::remove_file(cli.mount_paths[0].join("link.1"))?;
        cli.signal(libc::SIGINT)?;

        assert!(cli.child.wait()?.success(), "failure {failing_sync}");
        let read = |name| fs::read(cli.workspace.path().join(name));
        assert!(read(ARCHIVE)? == read("disk.tar")?, "{failing_sync}");
        assert_eq!(cli.read_from(ARCHIVE, "new.txt")?, b"new");
    }
    Ok(())
}

#[test]
fn test_archive_stays_writable_when_a_change_stops_halfway() -> io::Result<()> {
    let mut builder = tar::Builder::new(archive_with_file(b"hello")?);
    builder.get_mut().truncate(1024);
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(5_000);
    let starts_empty = [[0; 2_500], [b'x'; 2_500]].concat();
    builder.append_data(&mut header, "starts_empty", &starts_empty[..])?;
    let archive = builder.into_inner()?;
    let changes: [fn(&Path) -> io::Result<()>; 3] = [
        |mount| fs::write(mount.join("new.txt"), [b'x'; 5_000]),
        |mount| fs::remove_file(mount.join("starts_empty")),
        |mount| {
            let mut last = File::create(mount.join("last.txt"))?;
            last.write_all(&[b'x'; 5_000])?;
            last.sync_all()?;
            fs::remove_file(mount.join("last.txt"))?;
            File::open(mount)?.sync_all()?;
            fs::write(mount.join("smaller.txt"), [b'y'; 2_000])
        },
    ];
    let disk = FailingDisk::new()?;
    for (change, sizes) in changes
        .iter()
        .flat_map(|c| [(c, "FAILS_TWICE"), (c, "KEEPS_SIZE")])
    {
        for failing_sync in 1.. {
            let mut cli = disk.mount_archive(&archive, failing_sync, |command| {
                command.env("KEEPS_LAST_WRITE", "").env(sizes, "")
            })?;
            let mount = File::open(&cli.mount_paths[0])?;
            let synced = change(&cli.mount_paths[0]).and_then(|()| mount.sync_all());
            drop(mount);
            cli.child.kill()?;
            cli.child.wait()?;

            let written = fs::read(cli.workspace.path().join("disk.tar"))?;
            assert_eq!(cli.read_from("disk.tar", "greeting.txt")?, b"hello");
            let again = Cli::start_with(&["--write"], MOUNT, Some(&written))?;
            assert!(
                again.wait_for_mount()?,
                "refused after {failing_sync}, {sizes}"
            );
            if synced.is_ok() {
                break;
            }
        }
    }
    Ok(())
}

#[test]
fn test_power_cuts_show_no_older_versions() -> io::Result<()> {
    let disk = FailingDisk::new()?;
    for failing_sync in 1.. {
        let mut cli = disk.mount(failing_sync, |c| c.env("KEEPS_LAST_WRITE", ""))?;
        let path = |name: &str| cli.mount_paths[0].join(name);
        let has_versions = ["first", "second"].iter().try_for_each(|content| {
            // with something else after each version, so that they can't be erased all at once
            ["other.txt", content].iter().try_for_each(|name| {
                let mut file = File::create(path(name))?;
                file.write_all(content.as_bytes())?;
                file.sync_all()
            })
        });
        if has_versions.is_err() {
            continue;
        }

        fs::write(path("new.txt"), "third")?;
        fs::rename(path("new.txt"), path("other.txt"))?;
        fs::remove_file(path("other.txt"))?;
        let synced = File::open(&cli.mount_paths[0])?.sync_all();
        cli.child.kill()?;
        cli.child.wait()?;

        let mut shown = None;
        let written = File::open(cli.workspace.path().join("disk.tar"))?;
        for entry in tar::Archive::new(written).entries()? {
            let mut entry = entry?;
            if entry.path()? == Path::new("other.txt") {
                shown = Some(io::read_to_string(&mut entry)?);
            }
        }
        assert!(
            shown.is_none() || synced.is_err() && shown.as_deref() == Some("second"),
            "{shown:?} came back after failure {failing_sync}"
        );
        if synced.is_ok() {
            break;
        }
    }
    Ok(())
}

#[test]
fn test_keeps_the_last_version_of_what_a_disk_lost() -> io::Result<()> {
    let disk = FailingDisk::new()?;
    let mut cli = disk.mount(0, |command| command.env("LOSES_UNSAVED", ""))?;
    let path = |name: &str| cli.mount_paths[0].join(name);
    let edit = |name, content: &[u8]| {
        let mut options = File::options();
        options.write(true).create(true).truncate(false);
        let file = options.open(path(name))?;
        file.write_all_at(content, 0)?;
        Ok::<_, io::Error>(file)
    };

    let too_large_for_memory = vec![b'x'; 2 * 1024 * 1024];
    for name in ["new.bin", "rewritten.bin"] {
        let file = edit(name, &too_large_for_memory)?;
        for _ in 0..2 {
            let synced = file.sync_all();
            assert_eq!(synced.unwrap_err().raw_os_error(), Some(libc::EIO));
        }
    }
    fs::rename(path("new.bin"), path("other.txt"))?;
    let shortened = edit("rewritten.bin", b"")?.set_len(5);
    File::create(path("rewritten.bin"))?;
    edit("rewritten.bin", b"small")?.sync_all()?;
    let synced = File::open(&cli.mount_paths[0])?.sync_all();
    fs::create_dir(path("links"))?;
    fs::hard_link(path("other.txt"), path("links/link"))?;
    let link_synced = File::open(path("links"))?.sync_all();
    edit("greeting.txt", &too_large_for_memory)?;
    edit("unrelated.txt", b"new")?;
    cli.signal(libc::SIGINT)?;

    for result in [shortened, synced, link_synced] {
        assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EIO));
    }
    assert!(
        !cli.child.wait()?.success(),
        "the lost files were not noted"
    );
    for (name, content) in [
        ("greeting.txt", "hello"),
        ("other.txt", "other"),
        ("rewritten.bin", "small"),
        ("unrelated.txt", "new"),
    ] {
        assert_eq!(cli.read_from(ARCHIVE, name)?, content.as_bytes(), "{name}");
    }
    Ok(())
}

fn large_content(name: &str) -> Vec<u8> {
    vec![name.as_bytes()[0]; 3 * 4096 - 512]
}

/// Archive files that each take three blocks of a disk, with the header at the start of the first.
fn archive_with_large_files(names: &[&str]) -> io::Result<Vec<u8>> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(3 * 4096 - 512);
    for name in names {
        builder.append_data(&mut header, name, &large_content(name)[..])?;
    }
    builder.into_inner()
}

#[test]
fn test_saves_everything_except_what_a_disk_cannot_read() -> io::Result<()> {
    let archive = archive_with_large_files(&["a", "bad", "c"])?;
    let disk = FailingDisk::new()?;
    let long_name = "l".repeat(200);
    type Change<'a> = &'a dyn Fn(&Path) -> io::Result<()>;
    let rename: Change = &|out| fs::rename(out.join("bad"), out.join("moved"));
    let rename_to_long: Change = &|out| fs::rename(out.join("bad"), out.join(&long_name));
    let swap: Change = &|out| {
        fs::rename(out.join("bad"), out.join("moved"))?;
        fs::rename(out.join("c"), out.join("bad"))?;
        fs::write(out.join("c"), large_content("c"))
    };
    let write_again: Change = &|out| fs::write(out.join("bad"), "good");
    let replace: Change = &|out| {
        fs::write(out.join("temporary"), "good")?;
        fs::rename(out.join("temporary"), out.join("bad"))
    };
    let delete: Change = &|out| fs::remove_file(out.join("bad"));
    let (header, middle) = (3, 4);
    for (case, (bad_block, change, is_successful, bad_content)) in [
        (header, rename, false, None),
        (middle, rename, true, None),
        (header, rename_to_long, false, Some(large_content("bad"))),
        (middle, rename_to_long, false, Some(large_content("bad"))),
        (middle, swap, true, Some(large_content("c"))),
        (header, swap, false, Some(large_content("c"))),
        (header, write_again, false, Some(b"good".to_vec())),
        (middle, write_again, true, Some(b"good".to_vec())),
        (header, replace, true, Some(b"good".to_vec())),
        (header, delete, false, None),
        (middle, delete, true, None),
    ]
    .into_iter()
    .enumerate()
    {
        let mut cli = disk.mount_archive(&archive, 0, |command| command)?;
        let out = &cli.mount_paths[0];
        fs::write(
            cli.workspace.path().join("bad_block"),
            bad_block.to_string(),
        )?;

        change(out)?;
        fs::write(out.join("new"), "new")?;
        fs::rename(out.join("a"), out.join("renamed"))?;
        File::open(out.join("new"))?.sync_all()?;
        cli.signal(libc::SIGINT)?;
        let status = cli.child.wait()?;

        assert_eq!(status.success(), is_successful, "case {case}");
        assert_eq!(cli.read_from(ARCHIVE, "new")?, b"new");
        assert_eq!(cli.read_from(ARCHIVE, "renamed")?, large_content("a"));
        assert_eq!(cli.read_from(ARCHIVE, "c")?, large_content("c"));
        if let Some(content) = bad_content {
            // the last version is the one that counts
            let versions = cli.read_from(ARCHIVE, "bad")?;
            assert!(versions.ends_with(&content), "case {case}");
        }
    }
    Ok(())
}

#[test]
fn test_hides_what_a_disk_can_only_erase_in_part() -> io::Result<()> {
    let mut archive = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    let content = vec![b'x'; 2 * 1024 * 1024];
    header.set_size(content.len() as u64);
    archive.append_data(&mut header, "bad", &content[..])?;
    header.set_size(4);
    for name in ["next", "last"] {
        archive.append_data(&mut header, name, name.as_bytes())?;
    }
    let mut cli = FailingDisk::new()?.mount_archive(&archive.into_inner()?, 0, |c| c)?;
    let out = &cli.mount_paths[0];
    // where erasing goes on after the first 1 MB
    fs::write(cli.workspace.path().join("bad_block"), "256")?;

    for name in ["bad", "next"] {
        fs::remove_file(out.join(name))?;
        File::open(out)?.sync_all()?;
    }
    cli.signal(libc::SIGINT)?;

    assert!(cli.child.wait()?.success());
    let extracted = cli.workspace.path().join("extracted");
    fs::create_dir(&extracted)?;
    let mut command = Command::new("tar");
    let command = command.args(["--extract", "--file", "../files.tar"]);
    assert!(command.current_dir(&extracted).status()?.success());
    let names = fs::read_dir(&extracted)?.map(|entry| Ok(entry?.file_name()));
    assert_eq!(names.collect::<io::Result<Vec<_>>>()?, ["last"]);
    Ok(())
}

#[test]
fn test_saves_to_another_archive_if_a_disk_cannot_write() -> io::Result<()> {
    let archive = archive_with_files(&["a", "b"], b"content")?;
    let mut cli = FailingDisk::new()?.mount_archive(&archive, 0, |command| command)?;
    let out = &cli.mount_paths[0];
    let content = vec![b'x'; 2 * 1024 * 1024];
    fs::write(out.join("large"), &content)?;
    File::open(out.join("large"))?.sync_all()?;
    let end = fs::metadata(cli.workspace.path().join(ARCHIVE))?.len() - 1024;
    fs::write(
        cli.workspace.path().join("bad_block"),
        (end / 4096).to_string(),
    )?;

    fs::write(out.join("new"), "new")?;
    let synced = File::open(out.join("new"))?.sync_all();
    cli.signal(libc::SIGINT)?;

    assert_eq!(synced.unwrap_err().raw_os_error(), Some(libc::EIO));
    assert!(!cli.child.wait()?.success(), "the failure was not noted");
    assert_eq!(cli.read_from(ARCHIVE, "a")?, b"content");
    assert_eq!(cli.read_from("files-unsaved.tar", "new")?, b"new");
    Ok(())
}

/// What another program does in the directory of a mounted archive.
type Interference<'a> = &'a dyn Fn(&Path) -> io::Result<()>;

/// Mount an archive with a file, save another one to it, and let another program do something to it.
/// Then add a third file, and exit. Return whether syncing that file and exiting succeeded.
fn change_after(interfere: Interference) -> io::Result<(Cli, bool, bool)> {
    let archive = archive_with_file(b"hello")?;
    let mut cli = Cli::start_with(&["--write"], MOUNT, Some(&archive))?;
    assert!(cli.wait_for_mount()?);
    let add = |name: &str| {
        let mut file = File::create(cli.mount_paths[0].join(name))?;
        file.write_all(name.as_bytes())?;
        file.sync_all()
    };
    add("before.txt")?;
    interfere(cli.workspace.path())?;
    let is_synced = add("after.txt").is_ok();
    cli.signal(libc::SIGINT)?;
    let is_successful = cli.child.wait()?.success();
    Ok((cli, is_synced, is_successful))
}

#[test]
fn test_keeps_changes_when_the_archive_is_replaced() -> io::Result<()> {
    let other = archive_with_file(b"other")?;
    let delete = |directory: &Path| fs::remove_file(directory.join(ARCHIVE));
    let replace = |directory: &Path| {
        fs::write(directory.join("other.tar"), &other)?;
        fs::rename(directory.join("other.tar"), directory.join(ARCHIVE))
    };
    // NFS does this when an open file is deleted, and deletes it once it's closed
    let delete_on_nfs = |directory: &Path| {
        let name = ".nfs0000000000041cdf00000002";
        fs::rename(directory.join(ARCHIVE), directory.join(name))
    };
    let interferences: [Interference; 3] = [&delete, &replace, &delete_on_nfs];
    for interfere in interferences {
        let (cli, is_synced, is_successful) = change_after(interfere)?;

        assert!(!is_synced && !is_successful, "the changes seem saved");
        for (name, content) in [
            ("greeting.txt", "hello"),
            ("before.txt", "before.txt"),
            ("after.txt", "after.txt"),
        ] {
            let found = cli.read_from("files-unsaved.tar", name)?;
            assert_eq!(found, content.as_bytes(), "{name}");
        }
        let archive = fs::read(cli.workspace.path().join(ARCHIVE));
        assert!(archive.map_or(true, |content| content == other));
    }
    Ok(())
}

#[test]
fn test_keeps_changes_when_a_network_drive_lost_the_archive() -> io::Result<()> {
    let disk = FailingDisk::new()?;
    for is_gone in ["", "writing", "resizing"] {
        let mut cli = disk.mount(0, |command| command.env("IS_SMB", ""))?;
        let add = |name: &str| {
            let mut file = File::create(cli.mount_paths[0].join(name))?;
            file.write_all(name.as_bytes())?;
            file.sync_all()
        };
        add("before.txt")?;
        fs::write(cli.workspace.path().join("is_gone"), is_gone)?;
        let synced = add("after.txt");
        cli.signal(libc::SIGINT)?;

        assert!(synced.is_err() && !cli.child.wait()?.success());
        for name in ["greeting.txt", "before.txt", "after.txt"] {
            cli.read_from("files-unsaved.tar", name)?;
        }
    }
    Ok(())
}

#[test]
fn test_saves_the_rest_if_a_network_drive_lost_unsaved_edits() -> io::Result<()> {
    let disk = FailingDisk::new()?;
    for is_gone in ["unreadable", "unknown"] {
        let mut cli = disk.mount(0, |command| command.env("IS_SMB", ""))?;
        let path = |name: &str| cli.mount_paths[0].join(name);
        fs::write(cli.workspace.path().join("local_is_full"), "")?;
        fs::write(cli.workspace.path().join("is_gone"), is_gone)?;
        let too_large_for_memory = vec![b'x'; 2 * 1024 * 1024];
        let mut large = File::options().write(true).open(path("other.txt"))?;
        large.write_all(&too_large_for_memory)?;
        let lost = large.sync_all();
        fs::write(path("small.txt"), "small")?;
        File::open(path("small.txt"))?.sync_all()?;
        cli.signal(libc::SIGINT)?;

        assert_eq!(lost.unwrap_err().raw_os_error(), Some(libc::EIO));
        assert!(!cli.child.wait()?.success(), "the lost file was not noted");
        assert_eq!(cli.read_from(ARCHIVE, "small.txt")?, b"small");
        assert_eq!(cli.read_from(ARCHIVE, "other.txt")?, b"other");
    }
    Ok(())
}

#[test]
fn test_keeps_large_edits_on_this_computer_if_the_archive_is_on_a_network_drive() -> io::Result<()>
{
    let disk = FailingDisk::new()?;
    // the local disk can also get full halfway, but then the network drive has to stay
    for (note, content) in [
        ("is_gone", "unreadable"),
        ("local_is_full", ""),
        ("local_is_full", "quota"),
    ] {
        let mut cli = disk.mount(0, |command| command.env("IS_SMB", ""))?;
        let parts = [b'x', b'y'].map(|byte| vec![byte; 2 * 1024 * 1024]);
        let mut large = File::options()
            .write(true)
            .open(cli.mount_paths[0].join("other.txt"))?;
        large.write_all(&parts[0])?;
        fs::write(cli.workspace.path().join(note), content)?;
        large.write_all(&parts[1])?;
        let synced = large.sync_all();
        cli.signal(libc::SIGINT)?;

        synced?;
        assert!(cli.child.wait()?.success());
        assert!(cli.read_from(ARCHIVE, "other.txt")? == parts.concat());
    }
    Ok(())
}

#[test]
fn test_does_not_try_every_file_without_a_network() -> io::Result<()> {
    let names: Vec<_> = (0..50).map(|number| format!("{number}.txt")).collect();
    let paths: Vec<_> = names.iter().map(String::as_str).collect();
    let archive = archive_with_files(&paths, b"content")?;
    let disk = FailingDisk::new()?;
    let mut cli = disk.mount_archive(&archive, 0, |command| command.env("IS_SMB", ""))?;
    fs::write(cli.workspace.path().join("is_gone"), "network")?;
    for path in paths {
        fs::set_permissions(
            cli.mount_paths[0].join(path),
            fs::Permissions::from_mode(0o600),
        )?;
    }
    cli.signal(libc::SIGINT)?;

    assert!(!cli.child.wait()?.success(), "the failure was not noted");
    let failed_writes = fs::metadata(cli.workspace.path().join("failed_writes"))?.len();
    assert!(failed_writes < 10, "tried {failed_writes} times");
    Ok(())
}

#[test]
fn test_keeps_what_another_program_writes_to_the_archive() -> io::Result<()> {
    let other = archive_with_file(b"other")?;
    let overwrite = |directory: &Path| fs::write(directory.join(ARCHIVE), &other);
    let append = |directory: &Path| {
        fs::write(directory.join("added.txt"), "added")?;
        let mut command = Command::new("tar");
        let command = command.args(["--append", "--file", ARCHIVE, "added.txt"]);
        assert!(command.current_dir(directory).status()?.success());
        Ok(())
    };
    let interferences: [(Interference, _, _); 2] = [
        (&overwrite, "greeting.txt", "other"),
        (&append, "added.txt", "added"),
    ];
    for (interfere, name, content) in interferences {
        let (cli, is_synced, is_successful) = change_after(interfere)?;

        assert!(!is_synced && !is_successful, "the changes seem saved");
        assert_eq!(cli.read_from(ARCHIVE, name)?, content.as_bytes());
        let added = cli.read_from("files-unsaved.tar", "after.txt")?;
        assert_eq!(added, b"after.txt");
    }
    Ok(())
}

#[test]
fn test_keeps_moved_files_when_another_program_writes_to_the_archive() -> io::Result<()> {
    let others = archive_with_files(&["folder/b", "d", "e"], b"content")?;
    let mut builder = tar::Builder::new(Vec::new());
    // in the pax format, GNU tar has sizes over 8 GB and times before 1970 only in records
    for (path, size, record) in [("c", 0, ("size", "7")), ("folder/a", 7, ("mtime", "-5.5"))] {
        let mut header = tar::Header::new_ustar();
        header.set_path(path)?;
        header.set_mode(0o644);
        header.set_size(size);
        header.set_cksum();
        builder.append_pax_extensions([(record.0, record.1.as_bytes())])?;
        builder.append(&header, &b"content"[..])?;
    }
    let archive = [builder.get_ref(), &others[..]].concat();
    let run = |directory: &Path, command: &str| {
        let mut shell = Command::new("sh");
        let shell = shell.args(["-c", command]).current_dir(directory);
        assert!(shell.status()?.success());
        io::Result::Ok(())
    };
    let overwrite = r"tar xf files.tar && printf changed > d && tar cf - d folder c e > files.tar";
    for (command, is_kept) in [
        ("touch files.tar", true),
        ("echo new > c && tar rf files.tar c", true),
        (overwrite, false),
    ] {
        let mut cli = Cli::start_command(
            &["--write", ARCHIVE, MOUNT],
            &[MOUNT],
            &[(ARCHIVE, &archive)],
            |command| command.stderr(Stdio::piped()),
        )?;
        assert!(cli.wait_for_mount()?);
        let out = &cli.mount_paths[0];
        run(cli.workspace.path(), command)?;
        fs::rename(out.join("folder"), out.join("moved"))?;
        fs::remove_file(out.join("d"))?;
        fs::hard_link(out.join("c"), out.join("link"))?;
        fs::write(out.join("e"), "edited")?;
        cli.signal(libc::SIGINT)?;

        assert!(!cli.child.wait()?.success(), "{command}");
        let mut message = String::new();
        let mut stderr = cli.child.stderr.take().expect("stderr is piped");
        stderr.read_to_string(&mut message)?;
        assert_eq!(cli.read_from("files-unsaved.tar", "e")?, b"edited");
        assert_eq!(
            message.contains("still has: d, folder\n"),
            is_kept,
            "{message}"
        );
        if is_kept {
            for path in ["moved/a", "moved/b", "c"] {
                assert_eq!(cli.read_from("files-unsaved.tar", path)?, b"content");
            }
            cli.read_from("files-unsaved.tar", "link")?;
        }
    }
    Ok(())
}

#[test]
fn test_saves_to_a_moved_archive() -> io::Result<()> {
    let (cli, is_synced, is_successful) = change_after(&|directory| {
        fs::rename(directory.join(ARCHIVE), directory.join("moved.tar"))
    })?;

    assert!(is_synced && is_successful);
    assert_eq!(cli.read_from("moved.tar", "after.txt")?, b"after.txt");
    Ok(())
}

#[test]
fn test_creates_a_missing_archive() -> io::Result<()> {
    for names in [&["new.txt"][..], &[]] {
        let mut cli = Cli::start_with(&["--write"], MOUNT, None)?;
        assert!(cli.wait_for_mount()?);
        for name in names {
            fs::write(cli.mount_paths[0].join(name), "new")?;
        }

        cli.signal(libc::SIGINT)?;

        assert!(cli.child.wait()?.success());
        let archive = fs::read(cli.workspace.path().join(ARCHIVE))?;
        assert_eq!(archive.len(), 1024 * (1 + names.len()));
        assert_eq!(
            tar::Archive::new(&archive[..]).entries()?.count(),
            names.len()
        );
    }
    Ok(())
}

#[test]
fn test_running_a_command() -> io::Result<()> {
    let archive = archive_with_file(b"hello")?;
    let archives = [(ARCHIVE, &archive[..])];
    let too_large = "for i in 1 2 3; do head -c 40000 /dev/zero > out/$i; done";
    let cases: [(&[&str], _, _); 4] = [
        (&["cat", "out/greeting.txt"], "hello", 0),
        (&["sh", "-c", "printf new > out/new.txt; exit 3"], "", 3),
        (&["sh", "-c", too_large], "", 1),
        (&["missing-program"], "", 127),
    ];
    for (command, output, code) in cases {
        let args = [&["--write", ARCHIVE, MOUNT, "--"], command].concat();
        let mut cli = Cli::start_command(&args, &[MOUNT], &archives, |command| {
            limit_file_size(command).env("RUST_LOG", "info")
        })?;

        let mut printed = String::new();
        let stdout = cli.child.stdout.as_mut().expect("stdout is piped");
        stdout.read_to_string(&mut printed)?;

        assert_eq!(cli.child.wait()?.code(), Some(code), "{command:?}");
        assert_eq!(printed, output, "{command:?}");
        assert!(cli.mounted()?.is_empty(), "{command:?} left it mounted");
        if code == 3 {
            assert_eq!(cli.read_from(ARCHIVE, "new.txt")?, b"new");
        }
    }
    Ok(())
}

#[test]
fn test_signals_that_stop_it() -> io::Result<()> {
    let archive = archive_with_file(b"hello")?;
    let alone = ["--write", ARCHIVE, MOUNT];
    let with_command = [&alone[..], &["--", "sleep", "60"]].concat();
    for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGUSR1] {
        for (args, code) in [(&alone[..], 0), (&with_command, 128 + signal)] {
            let (keyboard, terminal) = open_terminal()?;
            let mut cli = Cli::start_command(args, &[MOUNT], &[(ARCHIVE, &archive)], |command| {
                use_terminal(command, terminal).env("RUST_LOG", "info")
            })?;
            assert!(cli.wait_for_mount()?);
            fs::write(cli.mount_paths[0].join("new.txt"), "new")?;

            match signal {
                libc::SIGHUP => drop(keyboard), // closes the terminal
                _ => cli.signal(signal)?,
            }

            assert_eq!(cli.child.wait()?.code(), Some(code), "signal {signal}");
            assert!(cli.mounted()?.is_empty(), "signal {signal} left it mounted");
            assert_eq!(cli.read_from(ARCHIVE, "new.txt")?, b"new");
        }
    }
    Ok(())
}

#[test]
fn test_a_command_decides_what_keys_do() -> io::Result<()> {
    let archive = archive_with_file(b"hello")?;
    let script = "trap 'echo interrupted' INT
        trap 'echo quit' QUIT
        trap 'kill $!; cat out/greeting.txt; exit 4' TERM
        { echo started; exec sleep 60; } & wait; wait; wait";
    let args = [ARCHIVE, MOUNT, "--", "sh", "-c", script];
    let (mut keyboard, terminal) = open_terminal()?;
    let mut cli = Cli::start_command(&args, &[MOUNT], &[(ARCHIVE, &archive)], |command| {
        use_terminal(command, terminal)
    })?;
    let stdout = cli.child.stdout.take().expect("stdout is piped");
    let mut lines = BufReader::new(stdout).lines();
    let mut next_line = || lines.next().transpose();

    assert_eq!(next_line()?.as_deref(), Some("started"));
    for (key, output) in [(b"\x03", "interrupted"), (b"\x1c", "quit")] {
        keyboard.write_all(key)?;
        assert_eq!(next_line()?.as_deref(), Some(output));
    }
    // this only gets to the command after the program has handled the keys
    cli.signal(libc::SIGTERM)?;

    assert_eq!(next_line()?.as_deref(), Some("hello"));
    assert_eq!(cli.child.wait()?.code(), Some(4));
    Ok(())
}

/// Get both ends of a new terminal: what a person types into, and what programs read from.
fn open_terminal() -> io::Result<(File, File)> {
    let keyboard = File::options().read(true).write(true).open("/dev/ptmx")?;
    let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
    let terminal = unsafe {
        libc::ioctl(keyboard.as_raw_fd(), libc::TIOCSPTLCK, &0);
        libc::ioctl(keyboard.as_raw_fd(), libc::TIOCGPTPEER, flags)
    };
    match terminal {
        -1 => Err(io::Error::last_os_error()),
        terminal => Ok((keyboard, unsafe { File::from_raw_fd(terminal) })),
    }
}

/// Run a program as the first one in a terminal, which sends it signals then.
/// It can't get them if they were ignored before, like in the background of a script.
fn use_terminal(command: &mut Command, terminal: File) -> &mut Command {
    let screen = terminal.try_clone().expect("files can be cloned");
    unsafe {
        command.stdin(terminal).stderr(screen).pre_exec(|| {
            for signal in [libc::SIGHUP, libc::SIGQUIT] {
                libc::signal(signal, libc::SIG_DFL);
            }
            match libc::setsid() != -1 && libc::ioctl(0, libc::TIOCSCTTY, 0) != -1 {
                true => Ok(()),
                false => Err(io::Error::last_os_error()),
            }
        })
    }
}
