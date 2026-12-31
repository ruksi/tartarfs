use super::shell::quote;
use std::fs::File;
use std::io::Read;
use std::path::Path;

/// Get the command that unpacks a file, if it's compressed.
pub fn unpack_command(path: &Path, is_piped: bool) -> Option<String> {
    let mut start = [0; 6];
    File::open(path).ok()?.read_exact(&mut start).ok()?;
    let program = match start {
        [0x1f, 0x8b, ..] => "gunzip",
        [0xfd, b'7', b'z', b'X', b'Z', 0] => "unxz",
        [b'B', b'Z', b'h', ..] => "bunzip2",
        [0x28, 0xb5, 0x2f, 0xfd, ..] => "unzstd",
        _ => return None,
    };
    Some(match is_piped {
        true => format!("{program} | tartarfs -"),
        false => format!("{program} --keep {}", quote(path)),
    })
}
