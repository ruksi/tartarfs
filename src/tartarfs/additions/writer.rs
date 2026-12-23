use super::entry::encode_header;
use super::tail::Tail;
use super::Additions;
use crate::inode::Inode;
use std::io::{self, Write};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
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
    header: Vec<u8>,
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
            let result = self.save(&mut tail);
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

    fn save(&self, tail: &mut Tail) -> io::Result<()> {
        let batch = self.take_batch()?;
        if batch.is_empty() {
            return Ok(());
        }
        debug!("Saving {} items", batch.len());
        tail.append(|archive| {
            batch
                .iter()
                .try_for_each(|unsaved| archive.write_all(&unsaved.header))
        })?;

        let mut state = self.state_mut();
        for unsaved in batch {
            state.unsaved.remove(&unsaved.inode);
        }
        Ok(())
    }

    fn take_batch(&self) -> io::Result<Vec<Unsaved>> {
        let mut state = self.state_mut();
        state.is_save_requested = false;
        state
            .unsaved
            .iter()
            .map(|inode| {
                let path = self.path(&state, *inode);
                Ok(Unsaved {
                    inode: *inode,
                    header: encode_header(&path, &state.items[inode].attributes)?,
                })
            })
            .collect()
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
