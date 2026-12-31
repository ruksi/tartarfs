use std::env;
use std::fs::{self, File};
use std::io::{self, IsTerminal, Seek};
use std::os::fd::AsFd;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};

/// What `-` stands for.
pub const STDIN: &str = "/dev/stdin";

/// Where large files can be, unlike `/tmp`, which can be in memory.
const DIRECTORY: &str = "/var/tmp";

/// Copy an archive to the disk if it comes from a pipe, as programs read files in any order. The
/// copy goes away with the program.
pub fn copy(archive: &Path) -> io::Result<Option<File>> {
    let Ok(metadata) = fs::metadata(archive) else {
        return Ok(None); // opening it tells what's wrong
    };
    let kind = metadata.file_type();
    if archive == Path::new(STDIN) && io::stdin().is_terminal() {
        let message = "it's a terminal, so pipe a tar file to it";
        return Err(io::Error::new(io::ErrorKind::Unsupported, message));
    }
    if !kind.is_fifo() && !kind.is_socket() {
        return Ok(None);
    }
    let mut source = match kind.is_socket() && archive == Path::new(STDIN) {
        // Linux can't open sockets by their path, which Node.js uses as pipes
        true => File::from(io::stdin().as_fd().try_clone_to_owned()?),
        false => File::open(archive)?,
    };
    let directory = env::var_os("TMPDIR").map_or(DIRECTORY.into(), PathBuf::from);
    let copied = tempfile::tempfile_in(&directory).and_then(|mut copy| {
        io::copy(&mut source, &mut copy)?;
        copy.rewind()?;
        Ok(copy)
    });
    copied.map(Some).map_err(|e| {
        let message = format!("copying it to {} failed: {e}", directory.display());
        io::Error::new(io::ErrorKind::Unsupported, message)
    })
}
