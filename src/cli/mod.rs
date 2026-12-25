mod args;
mod compression;

use crate::{Backlog, TartarFS};
pub use args::Args;
use args::{Mount, Place};
use fuser::{Session, SessionUnmounter};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::num::NonZero;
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
    let result = mount_until_stopped(&mounts, &args);
    if let Err(e) = &result {
        eprintln!("error: {e}");
    }
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) | Err(_) => ExitCode::FAILURE,
    }
}

/// Return whether all went well after mounting, as what didn't has been reported already.
fn mount_until_stopped(mounts: &[Mount], args: &Args) -> io::Result<bool> {
    if args.write {
        check_archives(mounts)?;
    }
    let backlog = args.write.then(Arc::<Backlog>::default);
    let mut opened = open_all(mounts, backlog.as_ref())?;
    if args.skip_root {
        let whole = opened.iter_mut().filter(|(place, _)| place.is_whole());
        whole.for_each(|(_, filesystem)| filesystem.skip_top_directory());
    }
    let places: Vec<_> = opened.iter().map(|(place, _)| *place).collect();
    check_targets(mounts, &places)?;
    for Place { target, .. } in &places {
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
    for (mount, (place, filesystem)) in mounts.iter().zip(opened) {
        let target = &place.target;
        let archive = mount.archive.clone();
        info!(
            "Mounting {} at {}",
            mount.path_to(place).display(),
            target.display()
        );
        let save = filesystem.saver();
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
    show_mounted(mounts, &places);
    Ok(wait_until_stopped(mounted, &stopped))
}

fn show_mounted(mounts: &[Mount], places: &[&Place]) {
    let lines = mounts.iter().zip(places).map(|(mount, place)| {
        let (path, target) = (mount.path_to(place), place.target.display());
        format!("Mounted {} at {target}\n", path.display())
    });
    let message = lines.collect::<String>() + "Press Ctrl+C to unmount\n";
    // it's mounted even if the output is closed
    let _ = io::stdout().write_all(message.as_bytes());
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

fn check_archives(mounts: &[Mount]) -> io::Result<()> {
    let mut archives = HashSet::new();
    for Mount { archive, .. } in mounts {
        if !archives.insert(resolve(&path::absolute(archive)?)) {
            let archive = archive.display();
            let message = format!("cannot write to {archive}: it's listed twice");
            return Err(io::Error::other(message));
        }
    }
    Ok(())
}

fn check_targets(mounts: &[Mount], places: &[&Place]) -> io::Result<()> {
    let mut earlier: Vec<(PathBuf, &Path, PathBuf)> = Vec::with_capacity(mounts.len());
    for (mount, place) in mounts.iter().zip(places) {
        let (path, target) = (mount.path_to(place), place.target.as_path());
        let resolved = resolve(&path::absolute(target)?);
        for (other_path, other_target, other_resolved) in &earlier {
            if resolved == *other_resolved {
                return Err(io::Error::other(format!(
                    "cannot mount both {} and {} at {}, name one like {1}=NAME",
                    other_path.display(),
                    path.display(),
                    target.display()
                )));
            }
            if resolved.starts_with(other_resolved) || other_resolved.starts_with(&resolved) {
                return Err(io::Error::other(format!(
                    "cannot mount at both {} and {}, as one is inside the other",
                    other_target.display(),
                    target.display()
                )));
            }
        }
        earlier.push((path, target, resolved));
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

/// Open archives at the same time, as each of them has to be read from start to end.
fn open_all<'a>(
    mounts: &'a [Mount],
    backlog: Option<&Arc<Backlog>>,
) -> io::Result<Vec<(&'a Place, TartarFS)>> {
    let threads = thread::available_parallelism().map_or(1, NonZero::get);
    let open_some = |mounts: &'a [Mount]| {
        let opened = mounts.iter().map(|mount| open(mount, backlog.cloned()));
        opened.collect::<io::Result<Vec<_>>>()
    };
    let opened = thread::scope(|scope| {
        let parts = mounts.chunks(mounts.len().div_ceil(threads));
        let parts: Vec<_> = parts
            .map(|part| scope.spawn(move || open_some(part)))
            .collect();
        let results = parts.into_iter().map(|part| part.join());
        results
            .map(|result| result.expect("opening never panics"))
            .collect::<io::Result<Vec<_>>>()
    })?;
    Ok(opened.into_iter().flatten().collect())
}

fn open(mount: &Mount, backlog: Option<Arc<Backlog>>) -> io::Result<(&Place, TartarFS)> {
    let Mount { archive, places } = mount;
    let (opened, action) = match backlog {
        Some(backlog) => (TartarFS::writable(archive, backlog), "write to"),
        None => (TartarFS::new(archive), "read"),
    };
    let mut filesystem = opened.map_err(|e| {
        let action = format!("cannot {action} {}", archive.display());
        describe(readable(e, archive), action)
    })?;
    let mut places = places.iter();
    let place = places.find(|place| filesystem.show_directory(&place.folder));
    let place = place.ok_or_else(|| {
        let path = mount.path_to(&mount.places[0]);
        let message = format!("cannot mount {}: there is no such folder", path.display());
        io::Error::other(message)
    })?;
    Ok((place, filesystem))
}

/// Errors on the content of an archive quote its bytes, which can be anything.
fn readable(error: io::Error, archive: &Path) -> io::Error {
    if error.raw_os_error().is_some() || error.kind() == io::ErrorKind::Unsupported {
        return error;
    }
    debug!("Invalid archive: {:?}", error);
    let message = match compression::unpack_command(archive) {
        Some(command) => format!("it's compressed, unpack it first with: {command}"),
        None => "the file is damaged or not a tar archive".to_owned(),
    };
    io::Error::new(error.kind(), message)
}

fn cannot_mount(error: io::Error, target: &Path) -> io::Error {
    describe(error, format!("cannot mount at {}", target.display()))
}

fn describe(error: io::Error, action: String) -> io::Error {
    io::Error::new(error.kind(), format!("{action}: {error}"))
}
