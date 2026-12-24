mod args;

use crate::{Backlog, TartarFS};
pub use args::Args;
use args::Mount;
use fuser::{Session, SessionUnmounter};
use std::collections::HashMap;
use std::path::{self, Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::{fs, io, thread};
use tracing::{debug, info};

enum Stop {
    Interrupted,
    Unmounted(PathBuf, io::Result<()>),
}

/// What it takes to stop serving an archive.
struct Mounted<Save> {
    unmounter: SessionUnmounter,
    save: Save,
}

pub fn run(args: Args) -> ExitCode {
    let mounts = args.mounts().unwrap_or_else(|e| e.exit());
    let result = mount_until_stopped(&mounts, args.write);
    if let Err(e) = &result {
        eprintln!("error: {e}");
    }
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) | Err(_) => ExitCode::FAILURE,
    }
}

/// Return whether all went well after mounting, as what didn't has been reported already.
fn mount_until_stopped(mounts: &[Mount], is_writable: bool) -> io::Result<bool> {
    check_for_conflicts(mounts, is_writable)?;
    let backlog = is_writable.then(Arc::<Backlog>::default);
    let filesystems = mounts
        .iter()
        .map(|mount| open(&mount.archive, backlog.clone()));
    let filesystems = filesystems.collect::<io::Result<Vec<_>>>()?;
    for Mount { target, .. } in mounts {
        fs::create_dir_all(target).map_err(|e| cannot_mount(e, target))?;
    }

    // listen before mounting, as a signal that nobody handles would leave the mounts behind
    let (stop, stopped) = mpsc::channel();
    let interrupt = stop.clone();
    let hangup_action = unsafe { libc::signal(libc::SIGHUP, libc::SIG_DFL) };
    ctrlc::set_handler(move || {
        let _ = interrupt.send(Stop::Interrupted);
    })
    .expect("Error setting interrupt handler");
    if hangup_action == libc::SIG_IGN {
        // `nohup` asks for this, but `ctrlc` listens to hangups regardless
        unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
    }

    let mut sessions = Vec::with_capacity(mounts.len());
    for (Mount { archive, target }, filesystem) in mounts.iter().zip(filesystems) {
        info!("Mounting {} at {}", archive.display(), target.display());
        let (save, archive) = (filesystem.saver(), archive.clone());
        let save = move || {
            let action = format!("cannot save to {}", archive.display());
            save().map_err(|e| describe(e, action))
        };
        let config = filesystem.mount_config();
        let session = Session::new(filesystem, target, &config);
        // this unmounts the ones before it if it fails
        sessions.push((target, session.map_err(|e| cannot_mount(e, target))?, save));
    }

    let mut mounted = HashMap::new();
    for (target, mut session, save) in sessions {
        let unmounter = session.unmount_callable();
        let (stop, path, save_after) = (stop.clone(), target.clone(), save.clone());
        thread::spawn(move || {
            let result = session.run();
            let result = result.map_err(|e| describe(e, format!("failed at {}", path.display())));
            let _ = stop.send(Stop::Unmounted(path, save_after().and(result)));
        });
        mounted.insert(target.clone(), Mounted { unmounter, save });
    }
    Ok(wait_until_stopped(mounted, &stopped))
}

fn wait_until_stopped<Save>(
    mut mounted: HashMap<PathBuf, Mounted<Save>>,
    stopped: &Receiver<Stop>,
) -> bool
where
    Save: Fn() -> io::Result<()> + Send + Sync,
{
    let mut is_fine = true;
    while !mounted.is_empty() {
        match stopped.recv().expect("the sessions always send") {
            Stop::Unmounted(target, result) => {
                mounted.remove(&target);
                is_fine &= report(&target, result);
            }
            Stop::Interrupted => {
                info!("Interrupt received, unmounting...");
                for mount in mounted.values_mut() {
                    let _ = mount.unmounter.unmount();
                }
                // the sessions go on for as long as a program has a file open, so don't wait
                return is_fine & save_all(&mounted);
            }
        }
    }
    is_fine
}

fn save_all<Save>(mounted: &HashMap<PathBuf, Mounted<Save>>) -> bool
where
    Save: Fn() -> io::Result<()> + Sync,
{
    thread::scope(|scope| {
        let threads: Vec<_> = mounted
            .iter()
            .map(|(target, mount)| scope.spawn(|| report(target, (mount.save)())))
            .collect();
        let results = threads.into_iter().map(|thread| thread.join());
        results.fold(true, |is_fine, saved| is_fine & saved.unwrap_or(false))
    })
}

fn report(target: &Path, result: io::Result<()>) -> bool {
    match &result {
        Ok(()) => info!("Unmounted {}", target.display()),
        Err(e) => eprintln!("error: {e}"),
    }
    result.is_ok()
}

fn check_for_conflicts(mounts: &[Mount], is_writable: bool) -> io::Result<()> {
    let mut earlier: Vec<(&Mount, PathBuf, PathBuf)> = Vec::with_capacity(mounts.len());
    for mount in mounts {
        let archive = resolve(&path::absolute(&mount.archive)?);
        let target = resolve(&path::absolute(&mount.target)?);
        for (other, other_archive, other_target) in &earlier {
            if is_writable && archive == *other_archive {
                return Err(io::Error::other(format!(
                    "cannot write to {}: it's listed twice",
                    mount.archive.display()
                )));
            }
            if target.starts_with(other_target) || other_target.starts_with(&target) {
                let (one, another) = (other.target.display(), mount.target.display());
                return Err(io::Error::other(match target == *other_target {
                    true => format!(
                        "cannot mount both {} and {} at {another}, name one like {1}=NAME",
                        other.archive.display(),
                        mount.archive.display()
                    ),
                    false => format!("cannot mount at both {one} and {another}"),
                }));
            }
        }
        earlier.push((mount, archive, target));
    }
    Ok(())
}

/// Get where an absolute path leads to, even if only the start of it exists.
fn resolve(path: &Path) -> PathBuf {
    match (path.canonicalize(), path.parent(), path.file_name()) {
        (Ok(path), ..) => path,
        (Err(_), Some(parent), Some(name)) => resolve(parent).join(name),
        (Err(_), ..) => path.to_owned(),
    }
}

fn open(archive: &Path, backlog: Option<Arc<Backlog>>) -> io::Result<TartarFS> {
    let (opened, action) = match backlog {
        Some(backlog) => (TartarFS::writable(archive, backlog), "write to"),
        None => (TartarFS::new(archive), "read"),
    };
    opened.map_err(|e| {
        let action = format!("cannot {action} {}", archive.display());
        describe(readable(e), action)
    })
}

/// Errors on the content of an archive quote its bytes, which can be anything.
fn readable(error: io::Error) -> io::Error {
    if error.raw_os_error().is_some() || error.kind() == io::ErrorKind::Unsupported {
        return error;
    }
    debug!("Invalid archive: {:?}", error);
    io::Error::new(
        error.kind(),
        "the file is damaged or not an uncompressed tar archive",
    )
}

fn cannot_mount(error: io::Error, target: &Path) -> io::Error {
    describe(error, format!("cannot mount at {}", target.display()))
}

fn describe(error: io::Error, action: String) -> io::Error {
    io::Error::new(error.kind(), format!("{action}: {error}"))
}
