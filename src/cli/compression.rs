use std::fs::File;
use std::io::Read;
use std::path::Path;

/// Get the command that unpacks a file, if it's compressed.
pub fn unpack_command(path: &Path) -> Option<String> {
    let mut start = [0; 6];
    File::open(path).ok()?.read_exact(&mut start).ok()?;
    let program = match start {
        [0x1f, 0x8b, ..] => "gunzip",
        [0xfd, b'7', b'z', b'X', b'Z', 0] => "unxz",
        [b'B', b'Z', b'h', ..] => "bunzip2",
        [0x28, 0xb5, 0x2f, 0xfd, ..] => "unzstd",
        _ => return None,
    };
    Some(format!("{program} --keep {}", quote(path)))
}

/// Quote a path for the shell if it needs that.
fn quote(path: &Path) -> String {
    let path = path.display().to_string();
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "/._-+=".contains(c);
    match path.chars().all(is_plain) {
        true => path,
        false => format!("'{}'", path.replace('\'', r"'\''")),
    }
}
