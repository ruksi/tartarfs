use super::archive_file::ArchiveFile;
use super::entry::{encode_label, BLOCK_SIZE};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

const BUFFER_SIZE: u64 = 1024 * 1024;

/// How much more than needed is claimed, as every claim has to be on the disk before it's used.
const SPARE: u64 = 256 * 1024;

/// The space after the end of an archive that new entries can be written to, up to a block that
/// says so. The disk can get the parts of entries in any order, and without that block, there'd be
/// no telling unfinished ones from another archive that follows the first one.
#[derive(Default)]
pub struct Claim {
    position: Option<u64>, // of the block
}

impl Claim {
    pub fn is_held(&self) -> bool {
        self.position.is_some()
    }

    /// Claim the space from one position to another, and more for what comes next.
    pub fn extend(&mut self, archive_file: &ArchiveFile, start: u64, end: u64) -> io::Result<()> {
        if self.has(end) {
            return Ok(());
        }
        // as nothing tells how much more an entry has, this doubles
        let spare = SPARE.max(end - start);
        match self.claim_until(archive_file, end + spare) {
            // there can be a limit on the size of files or space for only what's needed
            Err(_) if !archive_file.has_failed() => self.claim_until(archive_file, end),
            result => result,
        }
    }

    fn claim_until(&mut self, archive_file: &ArchiveFile, end: u64) -> io::Result<()> {
        let position = end.max(archive_file.as_file().metadata()?.len());
        let position = position.next_multiple_of(BLOCK_SIZE as u64);
        archive_file.write(&encode_claim(position)?, position)?;
        archive_file.sync()?;
        self.position = Some(position);
        Ok(())
    }

    /// Claim everything between a new end of the archive and the end of the file, before it's cut.
    pub fn claim_rest(&self, archive_file: &ArchiveFile, archive_end: u64) -> io::Result<()> {
        let blocks = archive_file.as_file().metadata()?.len() / BLOCK_SIZE as u64;
        let position = blocks.saturating_sub(1) * BLOCK_SIZE as u64;
        if self.is_held() || position <= archive_end {
            return Ok(());
        }
        match archive_file.write(&encode_claim(position)?, position) {
            Ok(()) => archive_file.sync(),
            // it only matters if the computer stops before the file is cut
            Err(_) => Ok(()),
        }
    }

    fn has(&self, end: u64) -> bool {
        self.position.is_some_and(|position| end <= position)
    }

    /// Have the file end at a position, unless what comes after it is claimed.
    pub fn cut_unclaimed(&mut self, archive_file: &ArchiveFile, end: u64) -> io::Result<()> {
        match self.has(end) {
            true => Ok(()),
            false => self.cut(archive_file, end),
        }
    }

    /// Have the file end at a position if it has a claim.
    pub fn release(&mut self, archive_file: &ArchiveFile, end: u64) -> io::Result<()> {
        match self.position {
            Some(_) => self.cut(archive_file, end),
            None => Ok(()),
        }
    }

    pub fn cut(&mut self, archive_file: &ArchiveFile, end: u64) -> io::Result<()> {
        self.position = None;
        archive_file.set_len(end)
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
