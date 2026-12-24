use crate::TartarFS;
use clap::Parser;
use fuser::Session;
use std::path::Path;
use std::sync::mpsc;
use std::{io, thread};
use tracing::{debug, info};

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
pub struct Args {
    pub archive_path: String,
    pub mount_path: String,

    /// Allow changing files, which saves them to the archive
    #[arg(long)]
    pub write: bool,
}

enum Stop {
    Interrupted,
    Unmounted(io::Result<()>),
}

pub fn run(args: Args) -> io::Result<()> {
    let (opened, action) = match args.write {
        true => (TartarFS::writable(&args.archive_path), "write to"),
        false => (TartarFS::new(&args.archive_path), "read"),
    };
    let filesystem = opened.map_err(|e| {
        describe(
            readable(e),
            format!("cannot {action} {}", args.archive_path),
        )
    })?;

    let mount_path = Path::new(&args.mount_path);
    std::fs::create_dir_all(mount_path)
        .map_err(|e| describe(e, format!("cannot mount at {}", args.mount_path)))?;

    // listen before mounting, as a signal that nobody handles would leave the mount behind
    let (interrupt, stopped) = mpsc::channel();
    let unmount = interrupt.clone();
    let hangup_action = unsafe { libc::signal(libc::SIGHUP, libc::SIG_DFL) };
    ctrlc::set_handler(move || {
        let _ = interrupt.send(Stop::Interrupted);
    })
    .expect("Error setting interrupt handler");
    if hangup_action == libc::SIG_IGN {
        // `nohup` asks for this, but `ctrlc` listens to hangups regardless
        unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
    }

    let save = filesystem.saver();
    let config = filesystem.mount_config();
    let mut session = Session::new(filesystem, mount_path, &config)
        .map_err(|e| describe(e, format!("cannot mount at {}", args.mount_path)))?;
    let mut unmounter = session.unmount_callable();
    thread::spawn(move || unmount.send(Stop::Unmounted(session.run())));

    // when interrupted, the session goes on for as long as a program has a file open
    let result = match stopped.recv().expect("the session always sends") {
        Stop::Interrupted => {
            info!("Interrupt received, unmounting...");
            let _ = unmounter.unmount();
            Ok(())
        }
        Stop::Unmounted(result) => result,
    };
    save().map_err(|e| describe(e, format!("cannot save to {}", args.archive_path)))?;
    info!("Unmounted");
    result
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
