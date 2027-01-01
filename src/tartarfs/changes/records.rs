use super::entry::BLOCK_SIZE;
use crate::tartarfs::exact_time::time_of_record;
use crate::tartarfs::item::{ArchiveItem, Content};
use crate::tartarfs::pax_records::size_of_first;
use crate::tartarfs::pax_sparse::{KEY_START, NAME_KEY};
use std::time::SystemTime;
use tar::{EntryType, Header};

/// The keys of attributes that can be under the names of different programs.
const PREFIXES: [&str; 2] = ["SCHILY.xattr.", "LIBARCHIVE.xattr."];

/// What Python calls the entries for records.
const NAME: &[u8] = b"././@PaxHeader";

/// How much longer the key of a comment is than the one of a time.
const EXTRA_SIZE: usize = "comment".len() - "mtime".len();

/// What an entry has in addition to its header, like extended attributes, in the pax format.
#[derive(Clone, Default)]
pub struct Records {
    header: Option<Header>,
    records: Vec<Record>,
}

/// A line like `30 mtime=1700000000.123456789`, which starts with its own length. The value can
/// have any bytes, also newlines.
#[derive(Clone, PartialEq)]
struct Record {
    line: Vec<u8>,
    key_start: usize,
    value_start: usize,
}

/// What changes with an entry, so that some records aren't right anymore.
pub struct Changed<'a> {
    pub item: &'a ArchiveItem,
    pub path: &'a [u8],
    pub path_in_header: &'a [u8], // for the programs that don't know sparse files
    pub link_target: &'a [u8],
    pub size: u64,
    pub is_content_new: bool,
    pub is_mode_new: bool,
    pub is_user_new: bool,
    pub is_group_new: bool,
    pub is_mtime_new: bool,
}

impl Records {
    /// Read them from everything that comes before the header.
    pub fn read(mut blocks: &[u8]) -> Self {
        let mut found = Records::default();
        while let Some((header, rest)) = blocks.split_first_chunk::<BLOCK_SIZE>() {
            let header = Header::from_byte_slice(header);
            let size = header.entry_size().unwrap_or(0) as usize;
            let content = rest.get(..size).unwrap_or(rest);
            if header.entry_type() == EntryType::XHeader {
                found.header = Some(header.clone());
                found.records.extend(read_lines(content));
            }
            let size = size.next_multiple_of(BLOCK_SIZE);
            blocks = rest.get(size..).unwrap_or_default();
        }
        found
    }

    /// Read them from the content of an entry for records.
    pub fn parse(content: &[u8]) -> Self {
        Records {
            header: None,
            records: read_lines(content),
        }
    }

    pub fn number(&self, key: &str) -> Option<u64> {
        std::str::from_utf8(self.get(key)?).ok()?.parse().ok()
    }

    pub fn mtime(&self) -> Option<SystemTime> {
        time_of_record(self.get("mtime")?)
    }

    pub fn has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn get(&self, key: &str) -> Option<&[u8]> {
        let record = self.records.iter().rfind(|r| r.key() == key.as_bytes());
        record.map(Record::value)
    }

    pub fn add(&mut self, key: &str, value: &[u8]) {
        self.records.push(Record::new(key, value));
    }

    pub fn remove(&mut self, key: &[u8]) {
        self.records.retain(|record| record.key() != key);
    }

    /// Leave out what isn't right anymore. The header or other entries have those then.
    pub fn update(&mut self, new: &Changed) {
        let is_owner_new = new.is_user_new || new.is_group_new;
        let is_sparse = matches!(new.item.content, Content::SparseFile { .. });
        self.records.retain_mut(|record| {
            let value = record.value();
            let key = String::from_utf8_lossy(record.key());
            if let Some(name) = PREFIXES.iter().find_map(|prefix| key.strip_prefix(prefix)) {
                return match name {
                    // the kernel removes it too
                    "security.capability" => !new.is_content_new && !is_owner_new,
                    "system.posix_acl_access" => !new.is_mode_new,
                    _ => true,
                };
            }
            if key.starts_with(KEY_START) && !is_sparse {
                return false;
            }
            match &*key {
                NAME_KEY if value != new.path => {
                    *record = Record::new(&key, new.path);
                    true
                }
                "path" => value == new.path_in_header, // which Python could prefer to the other
                "linkpath" => value == new.link_target,
                // its content stays the same, and GNU tar has sizes over 8 GB only here
                "size" => is_sparse || value == new.size.to_string().as_bytes(),
                "uid" => value == new.item.uid.to_string().as_bytes(),
                "gid" => value == new.item.gid.to_string().as_bytes(),
                "uname" => !new.is_user_new,
                "gname" => !new.is_group_new,
                "mtime" => !new.is_mtime_new,
                "SCHILY.acl.access" if new.is_mode_new => {
                    *record = Record::new(&key, &with_mode(value, new.item.mode));
                    true
                }
                _ => true,
            }
        });
    }

    /// The same entry with empty comments in place of the exact time, so that it stays as long.
    pub fn encode_without_mtime(&self) -> Vec<u8> {
        let mut others = self.clone();
        for record in &mut others.records {
            let size = record.value().len();
            if record.key() == b"mtime" && size > EXTRA_SIZE {
                *record = Record::new("comment", &vec![b' '; size - EXTRA_SIZE]);
            }
        }
        others.encode()
    }

    /// Leave out empty comments, which nothing needs in another place.
    pub fn remove_empty_comments(&mut self) {
        let is_empty = |record: &Record| record.value().iter().all(|byte| *byte == b' ');
        self.records
            .retain(|record| record.key() != b"comment" || !is_empty(record));
    }

    pub fn content(&self) -> Vec<u8> {
        let lines = self.records.iter().map(|record| &record.line[..]);
        lines.collect::<Vec<_>>().concat()
    }

    /// The entry with all the records, if there are any.
    pub fn encode(&self) -> Vec<u8> {
        if self.is_empty() {
            return Vec::new();
        }
        let content = self.content();
        let mut header = self.header.clone().unwrap_or_else(new_header);
        if header.entry_size().ok() != Some(content.len() as u64) {
            header.set_size(content.len() as u64);
            header.set_cksum();
        }
        let mut encoded = [header.as_bytes(), &content[..]].concat();
        encoded.resize(encoded.len().next_multiple_of(BLOCK_SIZE), 0);
        encoded
    }
}

impl Record {
    fn new(key: &str, value: &[u8]) -> Self {
        let rest = [format!(" {key}=").as_bytes(), value, b"\n"].concat();
        let mut size = rest.len();
        while size != size.to_string().len() + rest.len() {
            size = size.to_string().len() + rest.len();
        }
        let start = size.to_string();
        Record {
            key_start: start.len() + 1,
            value_start: start.len() + key.len() + 2,
            line: [start.as_bytes(), &rest].concat(),
        }
    }

    fn key(&self) -> &[u8] {
        &self.line[self.key_start..self.value_start - 1]
    }

    fn value(&self) -> &[u8] {
        &self.line[self.value_start..self.line.len() - 1]
    }
}

fn new_header() -> Header {
    let mut header = Header::new_ustar();
    header.as_old_mut().name[..NAME.len()].copy_from_slice(NAME);
    header.set_entry_type(EntryType::XHeader);
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header
}

/// Read records one after another, up to one that isn't valid.
fn read_lines(mut content: &[u8]) -> Vec<Record> {
    let mut records = Vec::new();
    while let Some(size) = size_of_first(content)
        && let (line, others) = content.split_at(size)
        && let Some(space) = line.iter().position(|byte| *byte == b' ')
        && let Some(key_size) = line[space + 1..].iter().position(|byte| *byte == b'=')
    {
        records.push(Record {
            line: line.to_vec(),
            key_start: space + 1,
            value_start: space + key_size + 2,
        });
        content = others;
    }
    records
}

/// Change the permissions in an access control list like `user::rw-,user:bob:r--,mask::r--` as
/// `chmod` does, which limits other users and groups by changing the mask.
fn with_mode(list: &[u8], mode: u16) -> Vec<u8> {
    let list = String::from_utf8_lossy(list);
    let has_mask = list
        .split([',', '\n'])
        .any(|entry| entry.trim_start().starts_with("mask:"));
    let entries = list.split_inclusive([',', '\n']).map(|entry| {
        let mut fields = entry.trim_start().splitn(3, ':');
        let (tag, name, permissions) = (fields.next(), fields.next(), fields.next());
        let shift = match (tag, name) {
            (Some("user"), Some("")) => 6,
            (Some("mask"), Some("")) => 3,
            (Some("group"), Some("")) if !has_mask => 3,
            (Some("other"), Some("")) => 0,
            _ => return entry.to_owned(),
        };
        let Some((old, rest)) = permissions.and_then(|text| text.split_at_checked(3)) else {
            return entry.to_owned();
        };
        let bits = mode >> shift;
        let new: String = "rwx"
            .chars()
            .zip([4, 2, 1])
            .map(|(letter, bit)| if bits & bit != 0 { letter } else { '-' })
            .collect();
        let start = entry.len() - old.len() - rest.len();
        format!("{}{new}{rest}", &entry[..start])
    });
    entries.collect::<String>().into_bytes()
}
