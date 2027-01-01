use super::piped::STDIN;
use clap::error::ErrorKind;
use clap::{CommandFactory, Parser};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::iter;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const USAGE: &str = "tartarfs [OPTIONS] <TAR[/FOLDER]> <DIRECTORY> [-- <COMMAND>...]
       tartarfs [OPTIONS] --into <DIRECTORY> <TAR[/FOLDER][=NAME]>... [-- <COMMAND>...]";

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None, override_usage = USAGE)]
pub struct Args {
    /// The tar file to mount and the directory to mount it at, or only tar files with --into
    ///
    /// To mount only a folder that's in a tar file, continue the path into it, like alpha.tar/docs.
    /// Use - to read a tar file from a pipe, which copies it to the disk first.
    #[arg(value_name = "PATH", required = true)]
    paths: Vec<OsString>,

    /// Mount each tar file in this directory, like alpha.tar at DIRECTORY/alpha
    ///
    /// Give another name after the tar file, like alpha.tar=a, or a full path to mount it elsewhere, like
    /// alpha.tar=/mnt/alpha.
    #[arg(long, value_name = "DIRECTORY")]
    into: Option<PathBuf>,

    /// Leave out the top folder of each tar file that has everything in one, and show what's in it
    #[arg(long)]
    pub skip_root: bool,

    /// Allow changing files, which saves them to the tar file
    #[arg(short, long)]
    pub write: bool,

    /// Let other users open the files too, like programs in Docker containers
    ///
    /// Everyone who can get to the directory can read all files then, and change them with --write.
    #[arg(long)]
    pub allow_other: bool,

    /// Run a command while the tar files are mounted, and unmount them when it ends
    ///
    /// Changes are saved by then. The exit code is that of the command, or 1 if only saving failed.
    #[arg(last = true)]
    pub command: Vec<OsString>,
}

/// An archive to mount, as a whole or a folder in it.
pub struct Mount {
    pub archive: PathBuf,
    /// Every way to read what comes after the archive, from the longest folder to the shortest, as
    /// folders and targets can have a `=` in them. The first folder that exists is the right one.
    pub places: Vec<Place>,
}

pub struct Place {
    pub folder: PathBuf, // inside the archive, or empty for all of it
    pub target: PathBuf,
}

impl Args {
    pub fn mounts(&self) -> Result<Vec<Mount>, clap::Error> {
        match (&self.into, &self.paths[..]) {
            (Some(directory), archives) => {
                let mounts = archives.iter();
                let mounts = mounts.map(|text| Mount::parse(text.as_bytes(), directory));
                mounts.collect()
            }
            (None, [text, target]) => {
                let text = text.as_bytes();
                let (archive, folder) = split_archive(text, b"/").unwrap_or((text, b""));
                Ok(vec![Mount {
                    archive: archive_path(archive),
                    places: vec![Place::new(folder, target.into())],
                }])
            }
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
    /// Parse `archive/folder=name`, where only the archive is required.
    fn parse(text: &[u8], directory: &Path) -> Result<Self, clap::Error> {
        let (archive, rest) = split_archive(text, b"/=")
            .or_else(|| Some(text.split_at(positions_from_end(text, b"=").next()?))) // it doesn't exist
            .unwrap_or((text, b""));
        let archive = archive_path(archive);
        let places: Vec<_> = match rest.strip_prefix(b"=") {
            Some(name) => vec![(&b""[..], name)],
            None => {
                let named = positions_from_end(rest, b"=");
                let named = named.map(|end| (&rest[..end], &rest[end + 1..]));
                let unnamed = (rest, default_name(&archive, rest));
                iter::once(unnamed).chain(named).collect()
            }
        };
        let places = places.into_iter().filter(|(_, name)| !name.is_empty());
        let places: Vec<_> = places
            .map(|(folder, name)| Place::new(folder, directory.join(OsStr::from_bytes(name))))
            .collect();
        if places.is_empty() {
            let text = OsStr::from_bytes(text).display();
            let message = format!("a name is missing at the end of {text}");
            return Err(Args::command().error(ErrorKind::InvalidValue, message));
        }
        Ok(Mount { archive, places })
    }

    /// Get what is mounted at a place, for showing it.
    pub fn path_to(&self, place: &Place) -> PathBuf {
        let path = self.archive.join(&place.folder);
        path.components().collect() // without a slash at the end
    }
}

impl Place {
    fn new(folder: &[u8], target: PathBuf) -> Self {
        let folder = OsStr::from_bytes(without_outer_slashes(folder)).into();
        Place { folder, target }
    }

    pub fn is_whole(&self) -> bool {
        self.folder.as_os_str().is_empty()
    }
}

fn archive_path(text: &[u8]) -> PathBuf {
    let text = if text == b"-" { STDIN.as_bytes() } else { text };
    PathBuf::from(OsStr::from_bytes(text))
}

fn default_name<'a>(archive: &'a Path, folder: &'a [u8]) -> &'a [u8] {
    let folder = without_outer_slashes(folder);
    if let Some(name) = folder.rsplit(|byte| *byte == b'/').next()
        && !name.is_empty()
    {
        return name;
    }
    let name = archive.file_name().map(OsStr::as_bytes);
    let name = name.unwrap_or(b"."); // it's a directory, which can't be opened
    match name.strip_suffix(b".tar") {
        Some(stem) if !stem.is_empty() => stem,
        _ => name,
    }
}

fn without_outer_slashes(mut path: &[u8]) -> &[u8] {
    while let [b'/', rest @ ..] | [rest @ .., b'/'] = path {
        path = rest;
    }
    path
}

/// Split what's about the inside of an archive from its path, which has to exist, as that can have
/// any of the separators too.
fn split_archive<'a>(text: &'a [u8], separators: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let mut ends = iter::once(text.len()).chain(positions_from_end(text, separators));
    let is_archive = |path: &[u8]| {
        let metadata = fs::metadata(OsStr::from_bytes(path));
        metadata.is_ok_and(|metadata| !metadata.is_dir())
    };
    let end = ends.find(|end| is_archive(&text[..*end]))?;
    Some(text.split_at(end))
}

/// Where a text has any of some characters, starting with the last one.
fn positions_from_end(text: &[u8], characters: &[u8]) -> impl Iterator<Item = usize> {
    let positions = text.iter().enumerate().rev();
    let positions = positions.filter(|(_, byte)| characters.contains(byte));
    positions.map(|(position, _)| position)
}
