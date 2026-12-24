use super::item::Piece;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::ops::Range;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use tar::Entry;

const BLOCK_SIZE: usize = 512;

/// What the keys of all the records start with that GNU tar has for sparse files.
pub const KEY_START: &str = "GNU.sparse.";

pub const NAME_KEY: &str = "GNU.sparse.name";

/// A sparse file in the pax format. The tar crate, like every program that doesn't know them, reads
/// it as a regular file at another path, whose content can start with the list of pieces.
pub struct PaxSparseFile {
    pub path: Option<PathBuf>, // if it isn't the one of the entry
    pub size: u64,
    pub pieces: Vec<Piece>,
}

impl PaxSparseFile {
    pub fn read(entry: &mut Entry<impl Read>, archive_file: &File) -> io::Result<Option<Self>> {
        let content = entry.raw_file_position()..entry.raw_file_position() + entry.size();
        let mut path = None;
        let mut size = None;
        let mut numbers = Vec::new(); // where each piece starts and how long it is
        let mut version = 0;
        let mut is_sparse = false;
        for extension in entry.pax_extensions()?.into_iter().flatten().flatten() {
            let key = String::from_utf8_lossy(extension.key_bytes());
            let Some(key) = key.strip_prefix(KEY_START) else {
                continue;
            };
            let value = extension.value_bytes();
            is_sparse = true;
            match key {
                "name" => path = Some(OsString::from_vec(value.to_vec()).into()),
                "size" | "realsize" => size = Some(parse(value)?),
                "major" => version = parse(value)?,
                "offset" | "numbytes" => numbers.push(parse(value)?),
                "map" => {
                    let values = value.split(|byte| *byte == b',');
                    numbers = values.map(parse).collect::<io::Result<_>>()?;
                }
                _ => {}
            }
        }
        if !is_sparse {
            return Ok(None);
        }

        let mut offset = content.start;
        match version {
            0 => {}
            1 => (numbers, offset) = read_list(archive_file, content.clone())?,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("sparse files of version {version} are not supported"),
                ))
            }
        }
        let size = size.ok_or_else(damaged)?;
        let mut pieces = Vec::with_capacity(numbers.len() / 2);
        let mut last_end = 0;
        for piece in numbers.chunks(2) {
            let [start, length] = *piece else {
                return Err(damaged());
            };
            let end = start.checked_add(length).ok_or_else(damaged)?;
            if start < last_end || end > size || length > content.end - offset {
                return Err(damaged());
            }
            pieces.push(Piece {
                start,
                length,
                offset,
            });
            last_end = end;
            offset += length;
        }
        Ok(Some(PaxSparseFile { path, size, pieces }))
    }
}

/// The path that an entry is extracted to.
pub fn path_of(entry: &mut Entry<impl Read>) -> io::Result<PathBuf> {
    let extensions = entry.pax_extensions()?.into_iter().flatten().flatten();
    let mut names = extensions.filter(|extension| extension.key_bytes() == NAME_KEY.as_bytes());
    let name = names.next().map(|name| name.value_bytes().to_vec());
    match name {
        Some(name) => Ok(OsString::from_vec(name).into()),
        None => Ok(entry.path()?.into_owned()),
    }
}

/// The path for the programs that don't know sparse files, like the one from GNU tar.
pub fn path_for_others(path: &[u8]) -> Vec<u8> {
    let path = Path::new(OsStr::from_bytes(path));
    let directory = path.parent().filter(|parent| *parent != Path::new(""));
    let directory = directory.unwrap_or(Path::new("."));
    let name = path.file_name().unwrap_or_default();
    let other = directory.join("GNUSparseFile.0").join(name);
    other.into_os_string().into_vec()
}

/// Read the list of pieces that the content starts with, and where the data starts. It has a number
/// on each line, and the first one is how many pieces there are.
fn read_list(archive_file: &File, content: Range<u64>) -> io::Result<(Vec<u64>, u64)> {
    let mut numbers = Vec::new();
    let mut line = Vec::new();
    for start in content.step_by(BLOCK_SIZE) {
        let mut block = [0; BLOCK_SIZE];
        archive_file.read_exact_at(&mut block, start)?;
        for byte in block {
            if byte != b'\n' {
                line.push(byte);
                continue;
            }
            numbers.push(parse(&line)?);
            line.clear();
            if numbers.len() as u64 > numbers[0].saturating_mul(2) {
                numbers.remove(0);
                return Ok((numbers, start + BLOCK_SIZE as u64));
            }
        }
    }
    Err(damaged())
}

fn parse(number: &[u8]) -> io::Result<u64> {
    let number = std::str::from_utf8(number).ok();
    let number = number.and_then(|number| number.parse().ok());
    number.ok_or_else(damaged)
}

fn damaged() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "the list of pieces of a sparse file is damaged",
    )
}
