use super::changes::{is_blank, Records};
use super::index::Location;
use std::fs::File;
use std::io::{self, Read};
use tar::Entry;

/// What a header for the whole archive can say about the entries.
const ATTRIBUTES: [&str; 5] = ["uid", "gid", "uname", "gname", "mtime"];

/// How much of such a header is read. Older versions of libarchive refuse any that are longer.
const MOST_READ: u64 = 1024 * 1024;

/// The records in headers for the whole archive. They apply to all entries after them, except to
/// those that have their own.
#[derive(Clone, Default)]
pub struct GlobalRecords {
    headers: Vec<GlobalHeader>,
}

#[derive(Clone)]
struct GlobalHeader {
    start: u64,
    records: Records,    // except comments
    attributes: Records, // also from the headers before it, unlike in GNU tar
}

impl GlobalRecords {
    pub fn add(
        &mut self,
        entry: &mut Entry<impl Read>,
        location: &Location,
        archive_file: &File,
    ) -> io::Result<()> {
        let start = location.start;
        if is_blank(archive_file, &location.range(), &self.content_before(start))? {
            return Ok(());
        }
        let mut content = Vec::new();
        entry.take(MOST_READ).read_to_end(&mut content)?;
        let mut records = Records::parse(&content);
        records.remove(b"comment");
        if records.is_empty() && self.headers.is_empty() {
            return Ok(()); // like the one from `git archive`
        }
        let last = self.headers.last();
        let mut attributes = last.map_or(Records::default(), |last| last.attributes.clone());
        for key in ATTRIBUTES {
            if let Some(value) = records.get(key) {
                attributes.remove(key.as_bytes());
                attributes.add(key, value);
            }
        }
        self.headers.push(GlobalHeader {
            start,
            records,
            attributes,
        });
        Ok(())
    }

    /// Where the last of the headers starts.
    pub fn last_start(&self) -> Option<u64> {
        self.headers.last().map(|last| last.start)
    }

    /// The attributes that any of the headers have.
    pub fn attributes(&self) -> impl Iterator<Item = &'static str> {
        let last = self.headers.last();
        let attributes = ATTRIBUTES.into_iter();
        attributes.filter(move |key| last.is_some_and(|last| last.attributes.has(key)))
    }

    /// The attributes that entries after a position have unless they have their own.
    pub fn attributes_before(&self, position: u64) -> Records {
        let last = self.last_before(position);
        last.map_or(Records::default(), |last| last.attributes.clone())
    }

    /// What applies to an entry, going by where it starts.
    pub fn attributes_for(&self, entry: &mut Entry<impl Read>, start: u64) -> io::Result<Records> {
        let mut attributes = self.attributes_before(start);
        if !attributes.is_empty() {
            let records = entry.pax_extensions()?.into_iter().flatten();
            for record in records.flatten() {
                attributes.remove(record.key_bytes());
            }
        }
        Ok(attributes)
    }

    /// The records of the last header before a position. GNU tar forgets them at the next header for
    /// the whole archive, so that has to have them too.
    pub fn content_before(&self, position: u64) -> Vec<u8> {
        let last = self.last_before(position);
        last.map_or(Vec::new(), |last| last.records.content())
    }

    pub fn longest_content(&self) -> usize {
        let contents = self.headers.iter().map(|header| header.records.content());
        contents.map(|content| content.len()).max().unwrap_or(0)
    }

    fn last_before(&self, position: u64) -> Option<&GlobalHeader> {
        let count = self
            .headers
            .partition_point(|header| header.start < position);
        self.headers[..count].last()
    }
}
