use super::tail::TailWriter;
use std::fs::File;
use std::io::{self, Write};
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;

/// Files larger than this don't stay in memory.
pub const MEMORY_LIMIT: u64 = 1024 * 1024;

const COPY_SIZE: usize = 1024 * 1024;

/// The content of a file that the archive doesn't have yet. When it changes, clones of it stay
/// as they were only if it's in memory.
#[derive(Clone)]
pub enum Staged {
    InMemory(Arc<Vec<u8>>),
    OnDisk(Arc<File>),
}

/// Where the content of a file was when somebody looked.
pub struct Source {
    pub staged: Option<Staged>,
    pub location: Range<u64>, // in the archive, but only the size matters when there's a staged one
}

impl Source {
    pub fn size(&self) -> u64 {
        self.location.end - self.location.start
    }

    pub fn read(&self, archive_file: &File, range: Range<u64>) -> io::Result<Vec<u8>> {
        match &self.staged {
            Some(Staged::InMemory(content)) => {
                Ok(content[range.start as usize..range.end as usize].to_vec())
            }
            Some(Staged::OnDisk(file)) => read_range(file, range),
            None => {
                let start = self.location.start;
                read_range(archive_file, start + range.start..start + range.end)
            }
        }
    }

    /// Copy the content to where it can be written to, with room for the wanted size.
    pub fn stage(
        &self,
        archive_file: &File,
        directory: &Path,
        wanted_size: u64,
    ) -> io::Result<Staged> {
        let size = self.size();
        if size.max(wanted_size) <= MEMORY_LIMIT {
            let content = self.read(archive_file, 0..size)?;
            return Ok(Staged::InMemory(Arc::new(content)));
        }

        // without a name, so that it goes away with the program
        let file = tempfile::tempfile_in(directory).or_else(|_| tempfile::tempfile())?;
        for start in (0..size).step_by(COPY_SIZE) {
            let end = size.min(start + COPY_SIZE as u64);
            file.write_all_at(&self.read(archive_file, start..end)?, start)?;
        }
        Ok(Staged::OnDisk(Arc::new(file)))
    }

    pub fn copy_to(&self, archive: &mut TailWriter, archive_file: &File) -> io::Result<()> {
        match &self.staged {
            Some(Staged::InMemory(content)) => archive.write_all(content)?,
            Some(Staged::OnDisk(file)) => archive.copy_from(file, 0..self.size())?,
            None => archive.copy_from(archive_file, self.location.clone())?,
        }
        archive.finish_block()
    }

    pub fn is_same_as(&self, other: &Self) -> bool {
        match (&self.staged, &other.staged) {
            (None, None) => self.location == other.location,
            (Some(Staged::InMemory(one)), Some(Staged::InMemory(other))) => Arc::ptr_eq(one, other),
            (Some(Staged::OnDisk(one)), Some(Staged::OnDisk(other))) => Arc::ptr_eq(one, other),
            _ => false,
        }
    }
}

fn read_range(file: &File, range: Range<u64>) -> io::Result<Vec<u8>> {
    let mut data = vec![0; (range.end - range.start) as usize];
    file.read_exact_at(&mut data, range.start)?;
    Ok(data)
}
