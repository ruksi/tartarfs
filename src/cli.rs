use crate::TartarFS;
use clap::Parser;
use fuser::{MountOption, Session};
use std::path::Path;
use std::sync::mpsc;
use std::{io, process, thread};
use tracing::{debug, info};

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
pub struct Args {
    pub archive_path: String,
    pub mount_path: String,
}

pub fn run(args: Args) -> io::Result<()> {
    let filesystem = TartarFS::new(args.archive_path.clone())
        .map_err(|e| describe(readable(e), format!("cannot read {}", args.archive_path)))?;

    let mount_path = Path::new(&args.mount_path);
    if !mount_path.exists() {
        std::fs::create_dir_all(mount_path)
            .map_err(|e| describe(e, format!("cannot create {}", args.mount_path)))?;
    }

    let options = vec![MountOption::FSName("tartarfs".into()), MountOption::RO];

    // listen before mounting, as a signal that nobody handles would leave the mount behind
    let (interrupt, interrupted) = mpsc::channel();
    let hangup_action = unsafe { libc::signal(libc::SIGHUP, libc::SIG_DFL) };
    ctrlc::set_handler(move || {
        let _ = interrupt.send(());
    })
    .expect("Error setting interrupt handler");
    if hangup_action == libc::SIG_IGN {
        // `nohup` asks for this, but `ctrlc` listens to hangups regardless
        unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
    }

    let mut session = Session::new(filesystem, mount_path, &options)
        .map_err(|e| describe(e, format!("cannot mount at {}", args.mount_path)))?;
    let mut unmounter = session.unmount_callable();
    thread::spawn(move || {
        if interrupted.recv().is_ok() {
            info!("Interrupt received, unmounting...");
            let _ = unmounter.unmount();
            // the session would go on for as long as a program has a file open
            process::exit(0);
        }
    });

    session.run()?;
    info!("Unmounted");
    Ok(())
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

fn describe(error: io::Error, action: String) -> io::Error {
    io::Error::new(error.kind(), format!("{action}: {error}"))
}
