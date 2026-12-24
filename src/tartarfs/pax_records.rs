use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

/// What takes the place of a line break, as no path can have it.
const HIDDEN_LINE_BREAK: u8 = 0;

/// How long the first record is, if it's valid. That is what it starts with, and its value can have
/// any bytes.
pub fn size_of_first(content: &[u8]) -> Option<usize> {
    let space = content.iter().position(|byte| *byte == b' ')?;
    let size = std::str::from_utf8(&content[..space]).ok()?.parse().ok()?;
    let record = content.get(..size)?;
    (size > space + 1 && record.ends_with(b"\n")).then_some(size)
}

/// Leave only the line breaks between records, as the tar crate takes every line for a record.
pub fn hide_line_breaks(mut content: &mut [u8]) {
    while let Some(size) = size_of_first(content) {
        let (record, others) = content.split_at_mut(size);
        let value = &mut record[..size - 1];
        for byte in value.iter_mut().filter(|byte| **byte == b'\n') {
            *byte = HIDDEN_LINE_BREAK;
        }
        content = others;
    }
}

/// Have a path as it is in the archive again.
pub fn restore_line_breaks(path: PathBuf) -> PathBuf {
    let mut path = path.into_os_string().into_vec();
    for byte in path.iter_mut().filter(|byte| **byte == HIDDEN_LINE_BREAK) {
        *byte = b'\n';
    }
    OsString::from_vec(path).into()
}
