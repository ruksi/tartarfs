use super::state::{Place, State};
use super::tail::Tail;
use super::unsaved::Unsaved;
use super::Changes;
use crate::inode::Inode;
use crate::tartarfs::index::Location;
use crate::tartarfs::item::{Content, Piece};
use fuser::Errno;
use std::collections::HashMap;
use std::io;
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

impl Changes {
    pub(super) fn save_until_finished(
        &self,
        mut tail: Tail,
        requests: Receiver<Request>,
    ) -> io::Result<()> {
        let mut retry_at = None;
        loop {
            let round = wait_for_round(&requests, retry_at);
            let mut result = self.save_round(&mut tail, &round);
            if round.is_last {
                result = result.and_then(|()| self.move_misplaced(&mut tail));
            }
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
        let (batch, deleted) = self.take_batch(round);
        debug!("Saving {} items", batch.len());
        // deleted entries come later than some that take over their path now, and would hide them
        tail.discard(deleted)?;
        let (saved, unsaved) = self.replace_headers(tail, batch)?;
        self.append(tail, &unsaved)?;
        if unsaved.is_empty() && !saved.is_empty() {
            tail.sync()?;
        }

        let mut state = self.state_mut();
        let outdated = saved.iter();
        let outdated = outdated.flat_map(|saved| state.mark_header_saved(saved));
        let outdated = outdated.collect();
        drop(state);
        tail.discard(outdated)
    }

    fn move_misplaced(&self, tail: &mut Tail) -> io::Result<()> {
        let mut state = self.state_mut();
        let mut batch = Vec::new();
        for inode in state.misplaced_items() {
            if state.item_mut(inode).is_some() {
                batch.extend(state.unsaved(inode));
            }
        }
        drop(state);
        self.append(tail, &batch)
    }

    fn append(&self, tail: &mut Tail, batch: &[Unsaved]) -> io::Result<()> {
        let mut entries = Vec::with_capacity(batch.len());
        if !batch.is_empty() {
            tail.append(|archive| {
                for unsaved in batch {
                    entries.push(unsaved.write_to(archive, &self.archive_file)?);
                }
                Ok(())
            })?;
        }

        // older versions have to stay until the archive has the newer ones
        let mut state = self.state_mut();
        let saved = batch.iter().zip(entries);
        let outdated = saved.flat_map(|(unsaved, entry)| state.mark_saved(unsaved, entry));
        let outdated = outdated.collect();
        drop(state);
        tail.discard(outdated)
    }

    /// Save the items that differ only in a block of their header, and return them and the rest.
    fn replace_headers(
        &self,
        tail: &Tail,
        batch: Vec<Unsaved>,
    ) -> io::Result<(Vec<Unsaved>, Vec<Unsaved>)> {
        let mut taken = self.taken_paths()?;
        let mut waiting = HashMap::new();
        let mut ready = Vec::new();
        for item in batch {
            match taken.is_free_for(&item.path, item.inode) {
                true => ready.push(item),
                false => {
                    waiting.insert(item.path.clone(), item);
                }
            }
        }

        let mut saved = Vec::new();
        let mut unsaved = Vec::new();
        while let Some(item) = ready.pop() {
            let is_replaced = match item.entry_to_keep() {
                Some(entry) => {
                    tail.replace_header(entry, &item.encode_header(&self.archive_file)?)?
                }
                None => false,
            };
            if !is_replaced {
                unsaved.push(item);
                continue;
            }
            if let Some(path) = taken.release(item.inode)
                && let Some(next) = waiting.get(&path)
                && taken.is_free_for(&path, next.inode)
            {
                ready.extend(waiting.remove(&path));
            }
            saved.push(item);
        }
        unsaved.extend(waiting.into_values());
        unsaved.sort_unstable_by_key(|item| item.inode);
        Ok((saved, unsaved))
    }

    /// Get the items to save, and the entries to erase, none of which belongs to those items.
    fn take_batch(&self, round: &Round) -> (Vec<Unsaved>, Vec<Range<u64>>) {
        let mut state = self.state_mut();
        if round.is_last {
            state.forget_deleted();
        }
        state.requested = None;
        state.written = 0;
        let deleted = mem::take(&mut state.deleted);
        let unsaved = state.unsaved.iter();
        let batch = unsaved
            .filter(|inode| {
                !state.is_open_for_writing(**inode) || round.includes_open_file(**inode)
            })
            .filter_map(|inode| state.unsaved(*inode))
            .collect();
        (batch, deleted)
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

    /// Note that the archive has the new header of an item. Return the entries that nothing needs
    /// anymore.
    fn mark_header_saved(&mut self, saved: &Unsaved) -> Vec<Range<u64>> {
        let Some(item) = self.items.get_mut(&saved.inode) else {
            return Vec::new();
        };
        let is_outdated = |range: &mut Range<u64>| saved.replaced.contains(range);
        let outdated = item.replaced.extract_if(.., is_outdated).collect();
        if item.version == saved.version {
            self.unsaved.remove(&saved.inode);
            self.moved.remove(&saved.inode);
        }
        outdated
    }

    /// Note where the archive has an item now, unless it has changed since. Return the entries
    /// that nothing needs anymore.
    fn mark_saved(&mut self, saved: &Unsaved, entry: Location) -> Vec<Range<u64>> {
        let item = self.items.get_mut(&saved.inode);
        let Some(item) = item.filter(|item| item.version == saved.version) else {
            return vec![entry.range()];
        };
        match (&mut item.attributes.content, &saved.entry) {
            (Content::File { offset, .. }, _) => *offset = entry.content,
            (Content::SparseFile { pieces, .. }, Some(old_entry)) => {
                let moved = pieces.iter().map(|piece| Piece {
                    offset: piece.offset - old_entry.content + entry.content,
                    ..*piece
                });
                *pieces = moved.collect();
            }
            _ => {}
        }
        item.staged = None;
        self.unsaved.remove(&saved.inode);
        self.moved.remove(&saved.inode);
        let mut outdated = mem::take(&mut item.replaced);
        outdated.append(&mut item.hidden);
        outdated.extend(item.entry.replace(entry).map(|entry| entry.range()));
        outdated
    }

    /// Forget the files that are deleted but still open.
    fn forget_deleted(&mut self) {
        let items = self.items.iter();
        let deleted: Vec<_> = items
            .filter(|(_, item)| matches!(item.place, Place::Deleted))
            .map(|(inode, _)| *inode)
            .collect();
        deleted.into_iter().for_each(|inode| self.forget(inode));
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
