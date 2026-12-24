use super::state::State;
use super::tail::Tail;
use super::unsaved::{Unsaved, Written};
use super::Changes;
use crate::inode::Inode;
use crate::tartarfs::index::Location;
use crate::tartarfs::item::{Content, Piece};
use fuser::Errno;
use std::collections::HashMap;
use std::io;
use std::mem;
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
        let (mut batch, uncovered, deleted) = self.take_batch(round);
        debug!("Saving {} items", batch.len());
        if let Err(e) = tail.discard(uncovered) {
            self.state_mut().deleted.extend(deleted);
            return Err(e);
        }
        // deleted entries come later than some that take over their path now, and would hide them
        tail.discard(deleted)?;
        self.replace_headers(tail, &mut batch)?;
        self.append(tail, &batch)
    }

    fn move_misplaced(&self, tail: &mut Tail) -> io::Result<()> {
        let mut state = self.state_mut();
        let mut batch = Vec::new();
        for inode in state.misplaced_items() {
            if let Some(item) = state.item_mut(inode) {
                item.needs_new_entry = true;
                batch.extend(state.unsaved(inode));
            }
        }
        drop(state);
        self.append(tail, &batch)
    }

    /// Save what new headers weren't enough for.
    fn append(&self, tail: &mut Tail, batch: &[Unsaved]) -> io::Result<()> {
        let mut written = Vec::with_capacity(batch.len());
        if batch.iter().any(Unsaved::needs_new_entries) {
            tail.append(|archive| {
                for unsaved in batch {
                    written.push(unsaved.write_to(archive, &self.archive_file)?);
                }
                Ok(())
            })?;
        } else if !batch.is_empty() {
            tail.sync()?;
        }
        written.resize_with(batch.len(), Written::default);

        // older versions have to stay until the archive has the newer ones
        let mut state = self.state_mut();
        let saved = batch.iter().zip(written);
        let outdated = saved.flat_map(|(unsaved, written)| state.mark_saved(unsaved, written));
        let outdated = outdated.collect();
        drop(state);
        tail.discard(outdated)
    }

    /// Save the items that differ only in a block of their headers.
    fn replace_headers(&self, tail: &Tail, batch: &mut [Unsaved]) -> io::Result<()> {
        let mut taken = self.taken_paths()?;
        let mut waiting = HashMap::new();
        let mut ready = Vec::new();
        for (position, item) in batch.iter().enumerate() {
            match taken.is_free_for(&item.path, item.inode) {
                true => ready.push(position),
                false => {
                    waiting.insert(item.path.clone(), position);
                }
            }
        }

        while !ready.is_empty() {
            let mut free = Vec::new();
            for position in ready.drain(..) {
                let item = &mut batch[position];
                if item.replace_header(tail, &self.archive_file)? {
                    free.extend(taken.release(item.inode));
                }
            }
            for path in free {
                if let Some(next) = waiting.get(&path)
                    && taken.is_free_for(&path, batch[*next].inode)
                {
                    ready.extend(waiting.remove(&path));
                }
            }
            if !ready.is_empty() {
                // the disk could otherwise get these before the ones that they wait for
                tail.sync()?;
            }
        }
        for position in waiting.into_values() {
            batch[position].needs_new_entry = true;
        }
        Ok(())
    }

    /// Get the items to save, and the entries to erase in two parts, none of which belongs to those
    /// items.
    fn take_batch(&self, round: &Round) -> (Vec<Unsaved>, Vec<Location>, Vec<Location>) {
        let mut state = self.state_mut();
        if round.is_last {
            state.forget_deleted();
        }
        state.requested = None;
        state.written = 0;
        let uncovered = mem::take(&mut state.uncovered);
        let deleted = mem::take(&mut state.deleted);
        let unsaved = state.unsaved.iter();
        let batch = unsaved
            .filter(|inode| {
                !state.is_open_for_writing(**inode) || round.includes_open_file(**inode)
            })
            .filter_map(|inode| state.unsaved(*inode))
            .collect();
        (batch, uncovered, deleted)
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

    /// Note what the archive has of an item now, unless it has changed since. Return the entries
    /// that nothing needs anymore.
    fn mark_saved(&mut self, saved: &Unsaved, written: Written) -> Vec<Location> {
        let item = self.items.get_mut(&saved.inode);
        let Some(item) = item.filter(|item| item.version == saved.version) else {
            let links = written.links.into_iter().flatten();
            return written.content.into_iter().chain(links).collect();
        };

        let mut outdated = mem::take(&mut item.replaced);
        if let Some(entry) = written.content {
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
            outdated.append(&mut item.hidden);
            outdated.extend(item.entry.replace(entry));
        }
        let links = item.names.iter_mut().skip(1).zip(written.links);
        outdated.extend(links.filter_map(|(name, link)| name.link.replace(link?)));

        item.staged = None;
        item.needs_new_entry = false;
        self.unsaved.remove(&saved.inode);
        self.moved.remove(&saved.inode);
        outdated
    }

    /// Forget the files that are deleted but still open.
    fn forget_deleted(&mut self) {
        let items = self.items.iter();
        let deleted: Vec<_> = items
            .filter(|(_, item)| item.is_deleted())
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
