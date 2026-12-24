use super::archive_writer::ArchiveWriter;
use super::moves::{Moved, TakenPaths};
use super::state::State;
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

/// What the state had to save at one moment.
struct Batch {
    items: Vec<Unsaved>,
    moved: Vec<Moved>,
    uncovered: Vec<Location>, // to erase before the deleted ones
    deleted: Vec<Location>,
}

impl Changes {
    pub(super) fn save_until_finished(
        &self,
        mut archive: ArchiveWriter,
        requests: Receiver<Request>,
    ) -> io::Result<()> {
        let mut retry_at = None;
        loop {
            let round = wait_for_round(&requests, retry_at);
            let mut result = self.save_round(&mut archive, &round);
            if round.is_last {
                result = result.and_then(|()| self.move_misplaced(&mut archive));
                result = result.and_then(|()| archive.split_long_gaps());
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
                archive.unlock();
                return result;
            }
            retry_at = result.is_err().then(|| Instant::now() + SAVE_DELAY);
        }
    }

    fn save_round(&self, archive: &mut ArchiveWriter, round: &Round) -> io::Result<()> {
        self.save_detached(archive)?;
        let mut batch = self.take_batch(round);
        debug!("Saving {} items", batch.items.len());
        // deleted entries come later than some that take over their path now, and would hide them
        self.discard_in_order(archive, batch.uncovered, batch.deleted)?;
        let mut taken = TakenPaths::new(&batch.moved, &self.archive_file)?;
        self.replace_headers(archive, &mut batch.items, &mut taken)?;
        let others = self.fill_gaps(archive, batch.items, &taken)?;
        self.append(archive, &others)
    }

    /// Save the original files that have something else over them, before it can be deleted.
    fn save_detached(&self, archive: &mut ArchiveWriter) -> io::Result<()> {
        let mut state = self.state_mut();
        let detached: Vec<_> = state.detached.iter().copied().collect();
        let batch: Vec<_> = detached
            .into_iter()
            .filter_map(|inode| state.unsaved_without_edits(inode))
            .collect();
        if batch.is_empty() {
            return Ok(());
        }
        // some can be hard links to them
        let uncovered = mem::take(&mut state.uncovered);
        drop(state);
        archive.discard(uncovered)?;
        self.append(archive, &batch)
    }

    fn move_misplaced(&self, archive: &mut ArchiveWriter) -> io::Result<()> {
        let mut state = self.state_mut();
        let mut batch = Vec::new();
        for inode in state.misplaced_items() {
            if let Some(item) = state.item_mut(inode) {
                item.needs_new_entry = true;
                batch.extend(state.unsaved(inode));
            }
        }
        drop(state);
        self.append(archive, &batch)
    }

    /// Save what new headers weren't enough for.
    fn append(&self, archive: &mut ArchiveWriter, batch: &[Unsaved]) -> io::Result<()> {
        let mut written = Vec::with_capacity(batch.len());
        if batch.iter().any(Unsaved::needs_new_entries) {
            archive.append(|writer| {
                for unsaved in batch {
                    written.push(unsaved.write_to(writer, &self.archive_file)?);
                }
                Ok(())
            })?;
        } else if !batch.is_empty() {
            archive.sync()?;
        }
        written.resize_with(batch.len(), Written::default);
        self.discard_older(archive, batch.iter().zip(written))
    }

    /// Save the items that fit between others, and return the rest.
    fn fill_gaps(
        &self,
        archive: &mut ArchiveWriter,
        batch: Vec<Unsaved>,
        taken: &TakenPaths,
    ) -> io::Result<Vec<Unsaved>> {
        let mut gaps = archive.gaps();
        if gaps.is_empty() {
            return Ok(batch);
        }
        let mut placed = Vec::new();
        let mut others = Vec::new();
        for unsaved in batch {
            match unsaved.take_gap(&mut gaps, taken, &self.archive_file)? {
                Some(place) => placed.push((place, unsaved)),
                None => others.push(unsaved),
            }
        }
        if placed.is_empty() {
            return Ok(others);
        }

        placed.sort_unstable_by_key(|(place, _)| place.start);
        let mut written = Vec::with_capacity(placed.len());
        archive.fill(&placed, |unsaved, writer| {
            written.push(unsaved.write_to(writer, &self.archive_file)?);
            Ok(())
        })?;
        let saved = placed.iter().map(|(_, unsaved)| unsaved).zip(written);
        self.discard_older(archive, saved)?;
        Ok(others)
    }

    /// Erase what isn't needed now that the archive has newer versions.
    fn discard_older<'a>(
        &self,
        archive: &mut ArchiveWriter,
        saved: impl Iterator<Item = (&'a Unsaved, Written)>,
    ) -> io::Result<()> {
        let mut state = self.state_mut();
        let mut hiding = Vec::new();
        let mut others = Vec::new();
        for (unsaved, written) in saved {
            let is_hiding = unsaved.hidden_by(&written).map(|entry| entry.start);
            let outdated = state.mark_saved(unsaved, written).into_iter();
            for entry in outdated {
                match is_hiding == Some(entry.start) {
                    true => hiding.push(entry),
                    false => others.push(entry),
                }
            }
        }
        drop(state);
        self.discard_in_order(archive, hiding, others)
    }

    /// Erase entries in two steps, as the disk could otherwise get the second ones first.
    fn discard_in_order(
        &self,
        archive: &mut ArchiveWriter,
        first: Vec<Location>,
        others: Vec<Location>,
    ) -> io::Result<()> {
        if let Err(e) = archive.discard(first) {
            self.state_mut().deleted.extend(others);
            return Err(e);
        }
        archive.discard(others)
    }

    /// Save the items that differ only in a block of their headers and a part of their content.
    fn replace_headers(
        &self,
        archive: &mut ArchiveWriter,
        batch: &mut [Unsaved],
        taken: &mut TakenPaths,
    ) -> io::Result<()> {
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
            let mut has_longer_content = false;
            for position in &ready {
                let item = &mut batch[*position];
                if item.grow(archive, &self.archive_file)? {
                    self.state_mut().mark_grown(item);
                }
                has_longer_content |= item.replace_content(archive, &self.archive_file)?;
            }
            if has_longer_content {
                archive.sync()?;
            }

            let mut free = Vec::new();
            for position in ready.drain(..) {
                let item = &mut batch[position];
                if item.replace_header(archive, &self.archive_file)? {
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
                archive.sync()?;
            }
        }
        for position in waiting.into_values() {
            batch[position].needs_new_entry = true;
        }
        Ok(())
    }

    fn take_batch(&self, round: &Round) -> Batch {
        let mut state = self.state_mut();
        if round.is_last {
            state.forget_deleted();
        }
        state.requested = None;
        state.written = 0;
        let uncovered = mem::take(&mut state.uncovered);
        let deleted = mem::take(&mut state.deleted);
        let unsaved: Vec<_> = state.unsaved.iter().copied().collect();
        let items = unsaved.into_iter().filter_map(|inode| {
            let is_ready = !state.is_open_for_writing(inode) || round.includes_open_file(inode);
            match is_ready {
                true => state.unsaved(inode),
                false if state.can_be_hidden(inode) => state.unsaved_without_edits(inode),
                false => None,
            }
        });
        let items = items.collect();
        Batch {
            items,
            moved: state.moved_items(),
            uncovered,
            deleted,
        }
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

    /// Whether the archive has an item at a path that others can take, and would then lose it.
    fn can_be_hidden(&self, inode: Inode) -> bool {
        let item = self.items.get(&inode);
        self.moved.contains(&inode) && item.is_some_and(|item| item.entry.is_some())
    }

    /// Note where the entry of an item ends now, unless something else has happened to it.
    fn mark_grown(&mut self, saved: &Unsaved) {
        let item = self.items.get_mut(&saved.inode);
        if let (Some(entry), Some(grown)) = (item.and_then(|i| i.entry.as_mut()), &saved.entry)
            && entry.start == grown.start
        {
            entry.end = grown.end;
        }
    }

    /// Note what the archive has of an item now. Return the entries that nothing needs anymore.
    ///
    /// The new entries stay even if the item has changed again, as the archive can already have
    /// something else at the path of the older ones.
    fn mark_saved(&mut self, saved: &Unsaved, written: Written) -> Vec<Location> {
        let is_hiding = saved.hidden_by(&written).map(|entry| entry.start);
        let mut links = written.links;
        let Some(item) = self.items.get_mut(&saved.inode) else {
            let links = links.into_iter().flatten();
            return links.chain(written.content).collect();
        };
        let has_new_entry = written.content.is_some();
        let mut older = Vec::new();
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
            item.move_count += 1;
            older.extend(item.entry.replace(entry));
            older.extend(item.names.iter_mut().filter_map(|name| name.link.take()));
        }
        item.before_edits = match item.content_version == saved.version.content_number {
            true => {
                item.staged = None;
                None
            }
            false => {
                let staged = item.staged.as_mut().filter(|_| saved.staged.is_some());
                if let Some(staged) = staged {
                    staged.finish_saving();
                }
                Some(saved.version.clone())
            }
        };

        if item.names_version != saved.names_version {
            let has_links = links.iter().any(|link| link.is_some());
            let has_links = has_links || older.iter().any(|entry| entry.is_hard_link);
            item.replaced.extend(older);
            item.replaced.extend(links.into_iter().flatten());
            let hiding = |entry: &mut Location| Some(entry.start) == is_hiding;
            let hiding = item.replaced.extract_if(.., hiding).collect();
            if has_new_entry || has_links {
                item.needs_new_entry = has_links || item.is_before_replaced();
            }
            self.moved.insert(saved.inode);
            return hiding;
        }
        for (name, link) in item.names.iter_mut().skip(1).zip(&mut links) {
            name.link = link.take().or(name.link.take());
        }
        if has_new_entry {
            older.append(&mut item.hidden);
        }
        older.append(&mut item.replaced);
        item.needs_new_entry = false;
        self.moved.remove(&saved.inode);
        self.detached.remove(&saved.inode);
        if item.version == saved.version.number {
            self.unsaved.remove(&saved.inode);
        }
        older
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
