use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tempfile::TempDir;

const ARCHIVE: &str = "files.tar";
const MOUNT: &str = "out";

/// The program running in a workspace of its own, using relative paths.
struct Cli {
    child: Child,
    mount_path: PathBuf,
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
        Self::start_command(mount, archive, |command| command.args(options))
    }

    fn start_command(
        mount: &str,
        archive: Option<&[u8]>,
        configure: impl FnOnce(&mut Command) -> &mut Command,
    ) -> io::Result<Self> {
        let workspace = TempDir::new()?;
        if let Some(archive) = archive {
            fs::write(workspace.path().join(ARCHIVE), archive)?;
        }
        let mut command = Command::new(env!("CARGO_BIN_EXE_tartarfs"));
        command
            .args([ARCHIVE, mount])
            .current_dir(&workspace)
            .stdout(Stdio::piped());
        let child = configure(&mut command).spawn()?;
        Ok(Self {
            child,
            mount_path: workspace
                .path()
                .canonicalize()?
                .join(mount)
                .components()
                .collect(),
            workspace,
        })
    }

    fn read_from_archive(&self, path: &str) -> io::Result<Vec<u8>> {
        let output = Command::new("tar")
            .args(["--extract", "--to-stdout", "--file", ARCHIVE, path])
            .current_dir(&self.workspace)
            .output()?;
        assert!(output.status.success(), "{path} is not in the archive");
        Ok(output.stdout)
    }

    fn is_mounted(&self) -> io::Result<bool> {
        let mounts = fs::read_to_string("/proc/self/mountinfo")?;
        Ok(mounts
            .lines()
            .any(|line| line.split(' ').nth(4) == self.mount_path.to_str()))
    }

    /// Wait until the archive is mounted, or return false if the program exits instead.
    fn wait_for_mount(&self) -> io::Result<bool> {
        let mounts = File::open("/proc/self/mountinfo")?;
        let stdout = self.child.stdout.as_ref().expect("stdout is piped");
        while !self.is_mounted()? {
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
    fn unmount(&self) -> io::Result<()> {
        let status = Command::new("fusermount")
            .arg("-uz")
            .arg(&self.mount_path)
            .status()?;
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
        if self.is_mounted().unwrap_or(true) {
            let _ = self.unmount();
        }
    }
}

fn archive_with_file(content: &[u8]) -> io::Result<Vec<u8>> {
    let mut header = tar::Header::new_gnu();
    header.set_size(content.len() as u64);
    header.set_mode(0o644);
    let mut builder = tar::Builder::new(Vec::new());
    builder.append_data(&mut header, "greeting.txt", content)?;
    builder.into_inner()
}

#[test]
fn test_unreadable_archives_are_refused() -> io::Result<()> {
    let archive = archive_with_file(&[b'x'; 10_000])?;
    for (case, archive) in [
        ("missing", None),
        ("truncated", Some(&archive[..5_000])),
        ("not a tar", Some(&[b'x'; 1024][..])),
    ] {
        let mut cli = Cli::start(archive)?;

        assert!(!cli.wait_for_mount()?, "{case} archive was mounted");
        assert!(!cli.child.wait()?.success(), "{case} archive succeeded");
        assert!(!cli.mount_path.exists(), "{case} archive left a directory");
    }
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
    assert_eq!(fs::read(cli.mount_path.join("greeting.txt"))?, b"hello");

    cli.signal(libc::SIGINT)?;
    assert!(cli.child.wait()?.success());
    assert!(!cli.is_mounted()?, "left the archive mounted");
    Ok(())
}

#[test]
fn test_exits_when_unmounted() -> io::Result<()> {
    let mut cli = Cli::start(Some(&archive_with_file(b"hello")?))?;
    assert!(cli.wait_for_mount()?);

    cli.unmount()?;

    assert!(cli.child.wait()?.success());
    Ok(())
}

#[test]
fn test_unmounts_when_terminated() -> io::Result<()> {
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        let mut cli = Cli::start(Some(&archive_with_file(b"hello")?))?;
        assert!(cli.wait_for_mount()?);

        cli.signal(signal)?;

        assert!(cli.child.wait()?.success(), "failed on signal {signal}");
        assert!(!cli.is_mounted()?, "signal {signal} left it mounted");
    }
    Ok(())
}

#[test]
fn test_saves_additions_before_exiting() -> io::Result<()> {
    let stops: [(&str, fn(&Cli) -> io::Result<()>); 2] = [
        ("interrupted", |cli| cli.signal(libc::SIGINT)),
        ("unmounted", Cli::unmount),
    ];
    for (case, stop) in stops {
        let mut cli = Cli::start_with(&["--write"], MOUNT, Some(&archive_with_file(b"hello")?))?;
        assert!(cli.wait_for_mount()?);
        fs::write(cli.mount_path.join("new.txt"), "new")?;

        stop(&cli)?;

        assert!(cli.child.wait()?.success(), "failed when {case}");
        assert_eq!(cli.read_from_archive("new.txt")?, b"new");
    }
    Ok(())
}

#[test]
fn test_saves_open_files_when_interrupted() -> io::Result<()> {
    let mut cli = Cli::start_with(&["--write"], MOUNT, Some(&archive_with_file(b"hello")?))?;
    assert!(cli.wait_for_mount()?);
    let mut file = File::create(cli.mount_path.join("new.txt"))?;
    file.write_all(b"unfinished")?;

    cli.signal(libc::SIGINT)?;

    assert!(cli.child.wait()?.success());
    assert_eq!(cli.read_from_archive("new.txt")?, b"unfinished");
    Ok(())
}

#[test]
fn test_mounted_over_the_directory_of_the_archive() -> io::Result<()> {
    let large = vec![b'x'; 5_000_000];
    let mut cli = Cli::start_with(&["--write"], ".", Some(&archive_with_file(b"hello")?))?;
    assert!(cli.wait_for_mount()?);
    fs::write(cli.mount_path.join("large.bin"), &large)?;

    cli.signal(libc::SIGINT)?;

    assert!(cli.child.wait()?.success());
    assert!(cli.read_from_archive("large.bin")? == large);
    Ok(())
}

#[test]
fn test_fails_when_additions_do_not_fit() -> io::Result<()> {
    let archive = archive_with_file(b"hello")?;
    let mut cli = Cli::start_command(MOUNT, Some(&archive), |command| {
        // the archive can't grow over this, like when the disk is full
        let limit = libc::rlimit {
            rlim_cur: 50_000,
            rlim_max: 50_000,
        };
        unsafe {
            command.pre_exec(move || {
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                match libc::setrlimit(libc::RLIMIT_FSIZE, &limit) {
                    0 => Ok(()),
                    _ => Err(io::Error::last_os_error()),
                }
            })
        }
        .arg("--write")
    })?;
    assert!(cli.wait_for_mount()?);

    let file = File::create(cli.mount_path.join("large.bin"))?;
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

#[test]
fn test_creates_a_missing_archive() -> io::Result<()> {
    for names in [&["new.txt"][..], &[]] {
        let mut cli = Cli::start_with(&["--write"], MOUNT, None)?;
        assert!(cli.wait_for_mount()?);
        for name in names {
            fs::write(cli.mount_path.join(name), "new")?;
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
