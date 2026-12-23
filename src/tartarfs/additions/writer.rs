use super::entry::encode_header;
use super::tail::Tail;
use super::{Additions, State};
use crate::inode::Inode;
use crate::tartarfs::item::Content;
use std::io::{self, Write};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, error};

/// How long new items can wait for others to be saved with, which is as long as ext4 waits.
const SAVE_DELAY: Duration = Duration::from_secs(5);

pub enum Request {
    SaveSoon,
    Finish,
}

/// An item as it was when saving it started.
struct Unsaved {
    inode: Inode,
    version: u64,
    header: Vec<u8>,
    content: Option<Arc<Vec<u8>>>,
}

impl Additions {
    pub(super) fn save_until_finished(
        &self,
        mut tail: Tail,
        requests: Receiver<Request>,
    ) -> io::Result<()> {
        let mut retry_at = None;
        loop {
            let is_last = wait_until_saving(&requests, retry_at);
            let result = self.save(&mut tail, is_last);
            if let Err(e) = &result {
                error!("Failed to save to the archive: {}", e);
            }
            if is_last {
                tail.unlock();
                return result;
            }
            retry_at = result.is_err().then(|| Instant::now() + SAVE_DELAY);
        }
    }

    fn save(&self, tail: &mut Tail, is_last: bool) -> io::Result<()> {
        let batch = self.take_batch(is_last)?;
        if batch.is_empty() {
            return Ok(());
        }
        debug!("Saving {} items", batch.len());
        let mut offsets = Vec::with_capacity(batch.len());
        tail.append(|archive| {
            for unsaved in &batch {
                archive.write_all(&unsaved.header)?;
                offsets.push(archive.position());
                if let Some(content) = &unsaved.content {
                    archive.write_all(content)?;
                    archive.finish_block()?;
                }
            }
            Ok(())
        })?;

        let mut state = self.state_mut();
        for (unsaved, offset) in batch.iter().zip(offsets) {
            state.mark_saved(unsaved, offset);
        }
        Ok(())
    }

    fn take_batch(&self, is_last: bool) -> io::Result<Vec<Unsaved>> {
        let mut state = self.state_mut();
        state.is_save_requested = false;
        state
            .unsaved
            .iter()
            .map(|inode| (*inode, &state.items[inode]))
            .filter(|(_, item)| item.writers == 0 || is_last)
            .map(|(inode, item)| {
                Ok(Unsaved {
                    inode,
                    version: item.version,
                    header: encode_header(&self.path(&state, inode), &item.attributes)?,
                    content: item.staged.clone(),
                })
            })
            .collect()
    }
}

impl State {
    /// Note where the archive has an item now, unless it has changed since.
    fn mark_saved(&mut self, saved: &Unsaved, new_offset: u64) {
        let item = self.items.get_mut(&saved.inode);
        if let Some(item) = item.filter(|item| item.version == saved.version) {
            if let Content::File { offset, .. } = &mut item.attributes.content {
                *offset = new_offset;
            }
            item.staged = None;
            self.unsaved.remove(&saved.inode);
        }
    }
}

/// Wait until it's time to save, and return whether it's for the last time.
fn wait_until_saving(requests: &Receiver<Request>, mut save_at: Option<Instant>) -> bool {
    loop {
        let request = match save_at {
            Some(time) => requests.recv_timeout(time.saturating_duration_since(Instant::now())),
            None => requests.recv().map_err(RecvTimeoutError::from),
        };
        match request {
            Ok(Request::SaveSoon) => {
                save_at.get_or_insert_with(|| Instant::now() + SAVE_DELAY);
            }
            Ok(Request::Finish) | Err(RecvTimeoutError::Disconnected) => return true,
            Err(RecvTimeoutError::Timeout) => return false,
        }
    }
}
