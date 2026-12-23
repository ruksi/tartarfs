use super::content::Source;
use super::entry::encode_header;
use super::tail::Tail;
use super::{Additions, State};
use crate::inode::Inode;
use crate::tartarfs::item::Content;
use fuser::Errno;
use std::io::{self, Write};
use std::mem;
use std::ops::Range;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use tracing::{debug, error};

/// How long new items can wait for others to be saved with, which is as long as ext4 waits.
const SAVE_DELAY: Duration = Duration::from_secs(5);

/// How much can be written before it's worth saving without a delay.
const WORTH_SAVING: u64 = 8 * 1024 * 1024;

/// How much can be written before programs have to wait for the disk.
const MOST_UNSAVED: u64 = 64 * 1024 * 1024;

pub enum Request {
    Save(Urgency),
    Reply(Waiting),
    Finish,
}

#[derive(Copy, Clone, PartialEq, PartialOrd)]
pub enum Urgency {
    Soon,
    Now,
}

/// A program that waits until the archive has what has been added.
pub struct Waiting {
    pub inode: Option<Inode>, // saved even if it's open for writing
    pub reply: Box<dyn FnOnce(Result<(), Errno>) + Send>,
}

/// What is saved at a time.
#[derive(Default)]
struct Round {
    waiting: Vec<Waiting>,
    is_last: bool,
}

/// An item as it was when saving it started.
struct Unsaved {
    inode: Inode,
    version: u64,
    header: Vec<u8>,
    content: Option<Source>, // only files have one
}

impl Additions {
    pub(super) fn save_until_finished(
        &self,
        mut tail: Tail,
        requests: Receiver<Request>,
    ) -> io::Result<()> {
        let mut retry_at = None;
        loop {
            let round = wait_for_round(&requests, retry_at);
            let result = self.save_round(&mut tail, &round);
            let error = result.as_ref().err().map(error_number);
            self.state_mut().save_error = error;
            for waiting in round.waiting {
                (waiting.reply)(error.map_or(Ok(()), Err));
            }
            if let Err(e) = &result {
                error!("Failed to save to the archive: {}", e);
            }
            if round.is_last {
                tail.unlock();
                return result;
            }
            retry_at = result.is_err().then(|| Instant::now() + SAVE_DELAY);
        }
    }

    fn save_round(&self, tail: &mut Tail, round: &Round) -> io::Result<()> {
        let batch = self.take_batch(round)?;
        debug!("Saving {} items", batch.len());
        let mut entries = Vec::with_capacity(batch.len());
        if !batch.is_empty() {
            tail.append(|archive| {
                for unsaved in &batch {
                    let start = archive.position();
                    archive.write_all(&unsaved.header)?;
                    if let Some(content) = &unsaved.content {
                        content.copy_to(archive, &self.archive_file)?;
                    }
                    entries.push(start..archive.position());
                }
                Ok(())
            })?;
        }

        // older versions have to stay until the archive has the newer ones
        let outdated = {
            let mut state = self.state_mut();
            for (unsaved, entry) in batch.iter().zip(entries) {
                state.mark_saved(unsaved, entry);
            }
            mem::take(&mut state.outdated)
        };
        tail.discard(outdated)
    }

    fn take_batch(&self, round: &Round) -> io::Result<Vec<Unsaved>> {
        let mut state = self.state_mut();
        if round.is_last {
            state.forget_deleted();
        }
        state.requested = None;
        state.written = 0;
        state
            .unsaved
            .iter()
            .map(|inode| (*inode, &state.items[inode]))
            .filter(|(inode, item)| item.writers == 0 || round.includes_open_file(*inode))
            .filter_map(|(inode, item)| {
                let path = self.path(&state, inode)?;
                Some(
                    encode_header(&path, &item.attributes).map(|header| Unsaved {
                        inode,
                        version: item.version,
                        header,
                        content: state.source(inode).ok(),
                    }),
                )
            })
            .collect()
    }
}

impl State {
    pub fn urgency(&self) -> Urgency {
        match self.written < WORTH_SAVING {
            true => Urgency::Soon,
            false => Urgency::Now,
        }
    }

    pub fn has_too_much_unsaved(&self) -> bool {
        self.written >= MOST_UNSAVED
    }

    /// Note where the archive has an item now, unless it has changed since.
    fn mark_saved(&mut self, saved: &Unsaved, entry: Range<u64>) {
        let item = self.items.get_mut(&saved.inode);
        let Some(item) = item.filter(|item| item.version == saved.version) else {
            self.outdated.push(entry);
            return;
        };
        if let Content::File { offset, .. } = &mut item.attributes.content {
            *offset = entry.start + saved.header.len() as u64;
        }
        item.staged = None;
        self.outdated.extend(item.entry.replace(entry));
        self.unsaved.remove(&saved.inode);
    }

    /// Forget the files that are deleted but still open.
    fn forget_deleted(&mut self) {
        let deleted = self.items.extract_if(|_, item| item.place.is_none());
        self.outdated
            .extend(deleted.filter_map(|(_, item)| item.entry));
    }
}

fn error_number(error: &io::Error) -> Errno {
    error.raw_os_error().map_or(Errno::EIO, Errno::from_i32)
}

impl Round {
    fn includes_open_file(&self, inode: Inode) -> bool {
        self.is_last
            || self
                .waiting
                .iter()
                .any(|waiting| waiting.inode == Some(inode))
    }

    fn add(&mut self, request: Request) {
        match request {
            Request::Save(_) => {}
            Request::Reply(waiting) => self.waiting.push(waiting),
            Request::Finish => self.is_last = true,
        }
    }
}

fn wait_for_round(requests: &Receiver<Request>, mut save_at: Option<Instant>) -> Round {
    let mut round = Round::default();
    loop {
        let request = match save_at {
            Some(time) => requests.recv_timeout(time.saturating_duration_since(Instant::now())),
            None => requests.recv().map_err(RecvTimeoutError::from),
        };
        match request {
            Ok(Request::Save(Urgency::Soon)) => {
                save_at.get_or_insert_with(|| Instant::now() + SAVE_DELAY);
            }
            Ok(request) => {
                round.add(request);
                break;
            }
            Err(RecvTimeoutError::Timeout) => break,
            Err(RecvTimeoutError::Disconnected) => {
                round.is_last = true;
                break;
            }
        }
    }
    // everyone who already waits can wait for the same round
    requests.try_iter().for_each(|request| round.add(request));
    round
}
