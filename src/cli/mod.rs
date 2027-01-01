mod args;
mod command;
mod compression;
mod mount_point;
mod piped;
mod shell;
mod signals;

use crate::{Backlog, TartarFS};
pub use args::Args;
use args::{Mount, Place};
use command::Running;
use fuser::{Session, SessionACL, SessionUnmounter};
use mount_point::{MountPoint, Target};
use signals::Signal;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::Write;
use std::num::NonZero;
use std::os::fd::AsRawFd;
use std::path::{self, Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::Duration;
use std::{fs, io, thread};
use tracing::{debug, info};

/// How long stopping can take before it looks stuck.
const NOTICE_DELAY: Duration = Duration::from_secs(1);

enum Stop {
    Signalled(Signal),
    CommandEnded,
    Unmounted(PathBuf, io::Result<()>),
}

/// What it takes to stop serving an archive.
struct Mounted<Save> {
    unmounter: Option<SessionUnmounter>,
    mount_point: Option<MountPoint>,
    save: Save,
}

impl<Save> Mounted<Save> {
    fn unmount(&mut self) -> io::Result<()> {
        match (&mut self.unmounter, &self.mount_point) {
            (Some(unmounter), Some(mount_point)) => mount_point.unmount(unmounter),
            (Some(unmounter), None) => unmounter.unmount(),
            (None, _) => Ok(()),
        }
    }
}

pub fn run(args: Args) -> ExitCode {
    let mounts = args.mounts().unwrap_or_else(|e| e.exit());
    mount_until_stopped(&mounts, &args).unwrap_or_else(|e| {
        print_error(&e);
        ExitCode::FAILURE
    })
}

fn mount_until_stopped(mounts: &[Mount], args: &Args) -> io::Result<ExitCode> {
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
        fs::create_dir_all(target).map_err(|e| cannot_mount(explain_broken(e, target), target))?;
    }

    // listen before mounting, as a signal that nobody handles would leave the mounts behind
    let (stop, stopped) = mpsc::channel();
    let interrupt = stop.clone();
    signals::listen(move |signal| {
        let _ = interrupt.send(Stop::Signalled(signal));
    })?;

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
        // once it's mounted, this would wait for an answer from this process
        let directory = Target::open(target).map_err(|e| cannot_mount(e, target))?;
        // this unmounts the ones before it if it fails
        let session = start_session(
            filesystem,
            target,
            &path::absolute(mount.path_to(place))?,
            args.allow_other,
        );
        let session = session.map_err(|e| cannot_mount(explain_refused(e), target))?;
        let mount_point = directory.mount_point()?;
        sessions.push((target, session, mount_point, save));
    }

    let still_stopping = match args.write {
        true => "Still saving changes, please wait",
        false => "Still unmounting, please wait",
    };
    let is_stopping = Arc::new(AtomicBool::new(false));
    let mut mounted = HashMap::new();
    for (target, mut session, mount_point, save) in sessions {
        let unmounter = session.as_mut().map(Session::unmount_callable);
        let (stop, path, save_after) = (stop.clone(), target.clone(), save.clone());
        let is_stopping = Arc::clone(&is_stopping);
        thread::spawn(move || {
            let result = session.map_or(Ok(()), Session::run);
            let result = result.map_err(|e| describe(e, format!("failed at {}", path.display())));
            let notice = || {
                if !is_stopping.load(Ordering::Relaxed) {
                    print_status(still_stopping);
                }
            };
            let saved = notice_if_slow(notice, save_after);
            let _ = stop.send(Stop::Unmounted(path, saved.and(result)));
        });
        let mount = Mounted {
            unmounter,
            mount_point,
            save,
        };
        mounted.insert(target.clone(), mount);
    }
    let running = match &args.command[..] {
        [] => {
            show_mounted(mounts, &places);
            Ok(None)
        }
        command => run_command(command, stop).map(Some),
    };
    let is_fine = match &running {
        Ok(running) => wait_until_stopped(&mut mounted, &stopped, running.as_ref()),
        Err(e) => {
            print_error(e);
            true
        }
    };
    is_stopping.store(true, Ordering::Relaxed);
    let notice = || print_status(still_stopping);
    let is_stopped = notice_if_slow(notice, || unmount_and_save(mounted));
    let code = match running {
        Ok(running) => running.map_or(0, Running::exit_code),
        Err(e) => command::exit_code_without_start(&e),
    };
    Ok(match (code, is_fine && is_stopped) {
        (0, false) => ExitCode::FAILURE,
        (code, _) => code.into(),
    })
}

/// Mount a filesystem, or return `None` if something else unmounted it right away.
fn start_session(
    filesystem: TartarFS,
    target: &Path,
    source: &Path,
    allow_other: bool,
) -> io::Result<Option<Session<TartarFS>>> {
    let mut config = filesystem.mount_config(&source.to_string_lossy());
    if allow_other {
        config.acl = SessionACL::All;
    }
    match Session::new(filesystem, target, &config) {
        // `fuser` gives no error number for this, unlike the kernel for a broken mount in the way
        Err(e) if e.kind() == io::ErrorKind::NotConnected && e.raw_os_error().is_none() => Ok(None),
        session => session.map(Some),
    }
}

fn run_command(command: &[OsString], stop: Sender<Stop>) -> io::Result<Running> {
    let on_exit = move || {
        let _ = stop.send(Stop::CommandEnded);
    };
    Running::start(command, on_exit)
        .map_err(|e| describe(e, format!("cannot run {}", command[0].display())))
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

/// Return whether all went well with the archives that something else unmounted.
fn wait_until_stopped<Save>(
    mounted: &mut HashMap<PathBuf, Mounted<Save>>,
    stopped: &Receiver<Stop>,
    running: Option<&Running>,
) -> bool {
    let mut is_fine = true;
    while running.is_some() || !mounted.is_empty() {
        match stopped
            .recv()
            .expect("the sessions and the command always send")
        {
            Stop::Unmounted(target, result) => {
                mounted.remove(&target);
                is_fine &= report(&target, result);
            }
            Stop::Signalled(signal) => match running {
                Some(running) => running.pass_on(&signal),
                None => {
                    info!("Received signal {}, unmounting...", signal.number);
                    break;
                }
            },
            Stop::CommandEnded => break,
        }
    }
    is_fine
}

/// Return whether everything is unmounted and saved.
fn unmount_and_save<Save>(mut mounted: HashMap<PathBuf, Mounted<Save>>) -> bool
where
    Save: Fn() -> io::Result<()> + Sync,
{
    let mut is_unmounted = true;
    for mount in mounted.values_mut() {
        if let Err(e) = mount.unmount() {
            print_error(&e);
            is_unmounted = false;
        }
    }
    // the sessions go on for as long as a program has a file open, so don't wait
    save_all(&mounted) && is_unmounted
}

fn notice_if_slow<T>(notice: impl FnOnce() + Send, action: impl FnOnce() -> T) -> T {
    let (ended, wait) = mpsc::channel::<()>();
    thread::scope(|scope| {
        scope.spawn(move || {
            if wait.recv_timeout(NOTICE_DELAY) == Err(RecvTimeoutError::Timeout) {
                notice();
            }
        });
        let result = action();
        drop(ended);
        result
    })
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
        Err(e) => print_error(e),
    }
    result.is_ok()
}

fn print_error(error: &io::Error) {
    print_status(&format!("error: {error}"));
}

/// Print to where it isn't mixed with the output of a command.
fn print_status(message: &str) {
    // the rest still has to be saved and unmounted if the terminal is closed
    let _ = writeln!(io::stderr(), "{message}");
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
        Some(backlog) => (open_to_write(archive, backlog), "write to"),
        None => (open_to_read(archive), "read"),
    };
    let mut filesystem =
        opened.map_err(|e| describe(e, format!("cannot {action} {}", archive.display())))?;
    let warnings = [
        // some programs leave it out, so this can also be fine
        (
            !filesystem.has_end_marker()?,
            "has no end marker, so a part of it can be missing",
        ),
        (
            filesystem.has_broken_links(),
            "has hard links to files that aren't in it, so they are left out",
        ),
        (
            filesystem.has_unlisted_names(),
            "has names of over 1024 bytes, which Linux can't show",
        ),
    ];
    for (_, warning) in warnings.iter().filter(|(applies, _)| *applies) {
        print_status(&format!("warning: {} {warning}", archive.display()));
    }
    let mut places = places.iter();
    let place = places.find(|place| filesystem.show_directory(&place.folder));
    let place = place.ok_or_else(|| {
        let path = mount.path_to(&mount.places[0]);
        let message = format!("cannot mount {}: there is no such folder", path.display());
        io::Error::other(message)
    })?;
    Ok((place, filesystem))
}

fn open_to_write(archive: &Path, backlog: Arc<Backlog>) -> io::Result<TartarFS> {
    let is_file = |path: &Path| path.metadata().map_or(true, |metadata| metadata.is_file());
    if archive == Path::new(piped::STDIN) || !is_file(archive) {
        let message = "--write needs a tar file that changes can be saved to";
        return Err(io::Error::other(message));
    }
    TartarFS::writable(archive, backlog).map_err(|e| readable(e, archive, false))
}

fn open_to_read(archive: &Path) -> io::Result<TartarFS> {
    let Some(copy) = piped::copy(archive)? else {
        let is_redirected = archive == Path::new(piped::STDIN);
        return TartarFS::new(archive).map_err(|e| readable(e, archive, is_redirected));
    };
    let path = PathBuf::from(format!("/proc/self/fd/{}", copy.as_raw_fd()));
    let filesystem = TartarFS::new(&path).map_err(|e| readable(e, &path, true))?;
    match filesystem.has_end_marker()? {
        true => Ok(filesystem),
        false => Err(io::Error::other(
            "it ends too early, so a part of it is missing",
        )),
    }
}

/// Errors on the content of an archive quote its bytes, which can be anything.
fn readable(error: io::Error, archive: &Path, is_piped: bool) -> io::Error {
    if error.raw_os_error().is_some() || error.kind() == io::ErrorKind::Unsupported {
        return error;
    }
    debug!("Invalid archive: {:?}", error);
    let message = match compression::unpack_command(archive, is_piped) {
        Some(command) => format!("it's compressed, unpack it first with: {command}"),
        None => "the file is damaged or not a tar archive".to_owned(),
    };
    io::Error::new(error.kind(), message)
}

/// Look for a mount that was left behind in a path, as errors on those say little.
fn explain_broken(error: io::Error, path: &Path) -> io::Error {
    let is_broken = |path: &&Path| {
        let error = path.metadata().err();
        error.and_then(|e| e.raw_os_error()) == Some(libc::ENOTCONN)
    };
    match path.ancestors().filter(is_broken).last() {
        Some(mount) => io::Error::other(format!(
            "a broken mount is in the way, remove it with: fusermount -uz {}",
            shell::quote(mount)
        )),
        None => error,
    }
}

/// Look for what `fusermount` says if root hasn't allowed letting other users in.
fn explain_refused(error: io::Error) -> io::Error {
    match error.to_string().contains("user_allow_other") {
        true => io::Error::other(
            "--allow-other needs a line in /etc/fuse.conf, add it with: \
             echo user_allow_other | sudo tee -a /etc/fuse.conf",
        ),
        false => error,
    }
}

fn cannot_mount(error: io::Error, target: &Path) -> io::Error {
    describe(error, format!("cannot mount at {}", target.display()))
}

fn describe(error: io::Error, action: String) -> io::Error {
    io::Error::new(error.kind(), format!("{action}: {error}"))
}
