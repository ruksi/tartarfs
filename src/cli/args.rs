use clap::error::ErrorKind;
use clap::{CommandFactory, Parser};
use std::path::{Path, PathBuf};

const USAGE: &str = "tartarfs [OPTIONS] <TAR> <DIRECTORY>
       tartarfs [OPTIONS] --into <DIRECTORY> <TAR>...";

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None, override_usage = USAGE)]
pub struct Args {
    /// The tar file to mount and the directory to mount it at, or only tar files with --into
    #[arg(value_name = "PATH", required = true)]
    paths: Vec<String>,

    /// Mount each tar file in this directory, like alpha.tar at DIRECTORY/alpha
    #[arg(long, value_name = "DIRECTORY")]
    into: Option<PathBuf>,

    /// Allow changing files, which saves them to the tar file
    #[arg(long)]
    pub write: bool,
}

/// An archive and where to mount it.
#[derive(Debug, PartialEq)]
pub struct Mount {
    pub archive: PathBuf,
    pub target: PathBuf,
}

impl Args {
    pub fn mounts(&self) -> Result<Vec<Mount>, clap::Error> {
        match (&self.into, &self.paths[..]) {
            (Some(directory), archives) => {
                let archives = archives.iter().map(PathBuf::from);
                let mounts = archives.map(|archive| Mount {
                    target: directory.join(name_of(&archive)),
                    archive,
                });
                Ok(mounts.collect())
            }
            (None, [archive, target]) => Ok(vec![Mount {
                archive: archive.into(),
                target: target.into(),
            }]),
            (None, paths) => {
                let message = match paths.len() {
                    1 => "a directory to mount the tar file at is missing",
                    _ => "mounting several tar files needs --into <DIRECTORY>",
                };
                Err(Args::command().error(ErrorKind::WrongNumberOfValues, message))
            }
        }
    }
}

fn name_of(archive: &Path) -> &str {
    let name = archive.file_name().and_then(|name| name.to_str());
    let name = name.unwrap_or_default(); // is a directory, which can't be opened
    match name.strip_suffix(".tar") {
        Some(stem) if !stem.is_empty() => stem,
        _ => name,
    }
}
