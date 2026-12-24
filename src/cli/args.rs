use clap::error::ErrorKind;
use clap::{CommandFactory, Parser};
use std::path::{Path, PathBuf};

const USAGE: &str = "tartarfs [OPTIONS] <TAR> <DIRECTORY>
       tartarfs [OPTIONS] --into <DIRECTORY> <TAR[=NAME]>...";

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None, override_usage = USAGE)]
pub struct Args {
    /// The tar file to mount and the directory to mount it at, or only tar files with --into
    #[arg(value_name = "PATH", required = true)]
    paths: Vec<String>,

    /// Mount each tar file in this directory, like alpha.tar at DIRECTORY/alpha
    ///
    /// Give another name after the tar file, like alpha.tar=a, or a full path to mount it elsewhere, like
    /// alpha.tar=/mnt/alpha.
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
                let mounts = archives.iter().map(|text| Mount::parse(text, directory));
                mounts.collect()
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

impl Mount {
    /// Parse a tar file that can have the name to mount it by after it, like `alpha.tar=a`.
    fn parse(text: &str, directory: &Path) -> Result<Self, clap::Error> {
        let (archive, name) = match text.rsplit_once('=') {
            Some((archive, name)) if !Path::new(text).exists() => (archive, Some(name)),
            _ => (text, None),
        };
        if name == Some("") {
            let message = format!("a name is missing at the end of {text}");
            return Err(Args::command().error(ErrorKind::InvalidValue, message));
        }
        let archive = PathBuf::from(archive);
        Ok(Mount {
            target: directory.join(name.unwrap_or_else(|| name_of(&archive))),
            archive,
        })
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
