use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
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
    _workspace: TempDir,
}

impl Cli {
    fn start(archive: Option<&[u8]>) -> io::Result<Self> {
        Self::start_at(MOUNT, archive)
    }

    fn start_at(mount: &str, archive: Option<&[u8]>) -> io::Result<Self> {
        let workspace = TempDir::new()?;
        if let Some(archive) = archive {
            fs::write(workspace.path().join(ARCHIVE), archive)?;
        }
        let child = Command::new(env!("CARGO_BIN_EXE_tartarfs"))
            .args([ARCHIVE, mount])
            .current_dir(&workspace)
            .stdout(Stdio::piped())
            .spawn()?;
        Ok(Self {
            child,
            mount_path: workspace.path().canonicalize()?.join(mount),
            _workspace: workspace,
        })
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
            let _ = Command::new("fusermount")
                .arg("-uz")
                .arg(&self.mount_path)
                .status();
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

    // lazily, as a desktop can be looking at the new mount
    let status = Command::new("fusermount")
        .arg("-uz")
        .arg(&cli.mount_path)
        .status()?;

    assert!(status.success());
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
