use super::shell;
use fuser::SessionUnmounter;
use std::ffi::{CString, OsString};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{env, fs, io, str};
use tracing::debug;

/// A directory that isn't mounted at yet.
pub struct Target {
    directory: File,
    path: PathBuf,
}

impl Target {
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut options = File::options();
        let flags = libc::O_PATH | libc::O_DIRECTORY;
        let directory = options.read(true).custom_flags(flags).open(path)?;
        let path = current_path(&directory)?;
        Ok(Self { directory, path })
    }

    /// Find the topmost mount at it, also if a folder above was renamed since.
    pub fn mount_point(self) -> io::Result<Option<MountPoint>> {
        loop {
            let path = current_path(&self.directory)?;
            let mount = Entry::read_all()?.into_iter().rfind(|m| m.path == path);
            if mount.is_some() || current_path(&self.directory)? == path {
                return Ok(mount.map(|mount| MountPoint {
                    identity: mount.identity,
                    original_path: self.path,
                }));
            }
        }
    }
}

fn current_path(directory: &File) -> io::Result<PathBuf> {
    fs::read_link(format!("/proc/self/fd/{}", directory.as_raw_fd()))
}

/// A mount that can be found again after a folder above it was renamed.
///
/// This never looks at the files in it, as that would wait for an answer from this process.
pub struct MountPoint {
    identity: Vec<Vec<u8>>,
    original_path: PathBuf,
}

impl MountPoint {
    /// Unmount it wherever it is now, also if programs still use it.
    pub fn unmount(&self, unmounter: &mut SessionUnmounter) -> io::Result<()> {
        let Some(path) = self.path()? else {
            return Ok(());
        };
        // `fuser` only knows the original path, where something else can be mounted by now
        let result = match path == self.original_path {
            true => unmounter.unmount(),
            false => unmount(&path),
        };
        match result {
            // something else can have unmounted it just before
            Err(e) if self.path()?.as_ref() == Some(&path) => {
                debug!("Unmounting failed: {e}");
                let (shown, quoted) = (path.display(), shell::quote(&path));
                let message =
                    format!("cannot unmount {shown}, remove it with: fusermount -uz {quoted}");
                Err(io::Error::other(message))
            }
            _ => Ok(()),
        }
    }

    fn path(&self) -> io::Result<Option<PathBuf>> {
        let mut mounts = Entry::read_all()?.into_iter();
        let mount = mounts.find(|mount| mount.identity == self.identity);
        Ok(mount.map(|mount| mount.path))
    }
}

fn unmount(path: &Path) -> io::Result<()> {
    let c_path = CString::new(path.as_os_str().as_bytes())?;
    if unsafe { libc::umount2(c_path.as_ptr(), libc::MNT_DETACH) } == 0 {
        return Ok(());
    }
    let helpers = match env::var_os("FUSERMOUNT_PATH") {
        Some(helper) => vec![helper],
        None => vec!["fusermount3".into(), "fusermount".into()],
    };
    let unmount_with = |helper: OsString| {
        let mut command = Command::new(helper);
        command.args(["-u", "-q", "-z", "--"]).arg(path);
        command.stdout(Stdio::null()).stderr(Stdio::null()).status()
    };
    let mut results = helpers.into_iter().map(unmount_with);
    match results.find_map(Result::ok) {
        Some(status) if status.success() => Ok(()),
        status => Err(io::Error::other(format!(
            "fusermount ended with {status:?}"
        ))),
    }
}

/// A line in the list of mounts.
struct Entry {
    /// The numbers of the mount and the device, which later mounts can get too, with the type and the
    /// source of the filesystem.
    identity: Vec<Vec<u8>>,
    path: PathBuf,
}

impl Entry {
    fn read_all() -> io::Result<Vec<Self>> {
        let mounts = fs::read("/proc/self/mountinfo")?;
        let lines = mounts.split(|byte| *byte == b'\n');
        Ok(lines.filter_map(Self::parse).collect())
    }

    fn parse(line: &[u8]) -> Option<Self> {
        let mut fields = line.split(|byte| *byte == b' ');
        let (id, device) = (fields.next()?, fields.nth(1)?);
        let path = unescape(fields.nth(1)?);
        let mut filesystem = fields.skip_while(|field| *field != b"-").skip(1);
        let identity = [id, device, filesystem.next()?, filesystem.next()?];
        Some(Self {
            identity: identity.map(<[u8]>::to_owned).to_vec(),
            path,
        })
    }
}

/// Decode the octal codes that stand for white space and backslashes, like `\040`.
fn unescape(escaped: &[u8]) -> PathBuf {
    let mut parts = escaped.split(|byte| *byte == b'\\');
    let mut path = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let (code, rest) = part.split_at(part.len().min(3));
        let code = str::from_utf8(code).ok();
        path.extend(code.and_then(|code| u8::from_str_radix(code, 8).ok()));
        path.extend(rest);
    }
    OsString::from_vec(path).into()
}
