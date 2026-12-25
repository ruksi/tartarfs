use super::entry::{encode_label, BLOCK_SIZE};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

const BUFFER_SIZE: u64 = 1024 * 1024;

/// How much more than needed is claimed, as every claim has to be on the disk before it's used.
const SPARE: u64 = 256 * 1024;

/// The space after the end of an archive that new entries can be written to, up to a block that
/// says so. The disk can get the parts of entries in any order, and without that block, there'd be
/// no telling unfinished ones from another archive that follows the first one.
pub struct Claim {
    archive_file: Arc<File>,
    position: Option<u64>, // of the block
}

impl Claim {
    pub fn new(archive_file: Arc<File>) -> Self {
        Claim {
            archive_file,
            position: None,
        }
    }

    pub fn is_held(&self) -> bool {
        self.position.is_some()
    }

    /// Claim the space from one position to another, and more for what comes next.
    pub fn extend(&mut self, start: u64, end: u64) -> io::Result<()> {
        if self.has(end) {
            return Ok(());
        }
        // as nothing tells how much more an entry has, this doubles
        let spare = SPARE.max(end - start);
        // there can be a limit on the size of files or space for only what's needed
        self.claim_until(end + spare)
            .or_else(|_| self.claim_until(end))
    }

    fn claim_until(&mut self, end: u64) -> io::Result<()> {
        let position = end.max(self.archive_file.metadata()?.len());
        let position = position.next_multiple_of(BLOCK_SIZE as u64);
        self.archive_file
            .write_all_at(&encode_claim(position)?, position)?;
        self.archive_file.sync_data()?;
        self.position = Some(position);
        Ok(())
    }

    fn has(&self, end: u64) -> bool {
        self.position.is_some_and(|position| end <= position)
    }

    /// Have the file end at a position, unless what comes after it is claimed.
    pub fn cut_unclaimed(&mut self, end: u64) -> io::Result<()> {
        match self.has(end) {
            true => Ok(()),
            false => self.cut(end),
        }
    }

    /// Have the file end at a position if it has a claim.
    pub fn release(&mut self, end: u64) -> io::Result<()> {
        match self.position {
            Some(_) => self.cut(end),
            None => Ok(()),
        }
    }

    pub fn cut(&mut self, end: u64) -> io::Result<()> {
        self.position = None;
        self.archive_file.set_len(end)
    }
}

/// The block that claims everything before it, which is a label as Perl reads on after the end. It
/// has its own position so that it means nothing in a file that several archives were joined to.
fn encode_claim(position: u64) -> io::Result<Vec<u8>> {
    let name = format!("claimed by tartarfs up to {position}");
    encode_label(&name, BLOCK_SIZE as u64)
}

/// Whether everything after the end of an archive is claimed, which makes the claim the last thing
/// that the file has.
pub fn is_claimed(archive_file: &File, archive_end: u64) -> io::Result<bool> {
    let mut end = archive_file.metadata()?.len();
    while end > archive_end {
        let start = archive_end.max(end.saturating_sub(BUFFER_SIZE));
        let mut buffer = vec![0; (end - start) as usize];
        archive_file.read_exact_at(&mut buffer, start)?;
        if let Some(last) = buffer.iter().rposition(|byte| *byte != 0) {
            let position = (start + last as u64) / BLOCK_SIZE as u64 * BLOCK_SIZE as u64;
            let mut block = vec![0; BLOCK_SIZE];
            let count = archive_file.read_at(&mut block, position)?;
            return Ok(block[..count] == encode_claim(position)?);
        }
        end = start;
    }
    Ok(false)
}
