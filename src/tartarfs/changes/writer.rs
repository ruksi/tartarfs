use super::archive_writer::ArchiveWriter;
use super::later::{Hurry, Later};
use super::moves::{Moved, TakenPaths};
use super::place;
use super::postponed::Outdated;
use super::state::State;
use super::tidying::CHEAP_TO_MOVE;
use super::unsaved::{Unsaved, Written};
use super::Changes;
use crate::inode::Inode;
use crate::tartarfs::disk;
use crate::tartarfs::index::Location;
use crate::tartarfs::item::Content;
use crate::tartarfs::source::{Staged, MEMORY_LIMIT};
use fuser::Errno;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek};
use std::iter;
use std::mem;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, error, warn};

/// How long new items can wait for others to be saved with, which is as long as ext4 waits.
pub const SAVE_DELAY: Duration = Duration::from_secs(5);

/// How long after programs synced something they could soon do it again.
const HURRY_AFTER_SYNC: Duration = Duration::from_secs(10);

/// How long to wait before saving more, so that a program that syncs one file after another comes
/// first.
const PAUSE_BEFORE_MORE: Duration = Duration::from_millis(5);

/// How long nothing has to be saved until the archive has nothing after its end marker again.
const IDLE_DELAY: Duration = Duration::from_millis(100);

/// How much can be written before it's worth saving without a delay.
const WORTH_SAVING: u64 = 8 * 1024 * 1024;

pub enum Request {
    Save(Urgency),
    /// Saves the inode even if it's open for writing, and everything that is if there's none.
    ReplyWhenSaved(Option<Inode>, Reply),
    Finish,
}

pub type Reply = Box<dyn FnOnce(Result<(), Errno>) + Send>;

#[derive(Copy, Clone, PartialEq, PartialOrd)]
pub enum Urgency {
    Soon,
    Now,
}

/// What is saved at a time.
#[derive(Default)]
struct Round {
    waiting: Vec<(Option<Inode>, Reply)>,
    is_last: bool,
    is_soon_after_sync: bool,
    has_more: bool,           // that the next round can save
    size: u64,                // of what was written, in bytes
    disk_space: u64,          // that saving takes
    needed: HashSet<Inode>,   // even if they're open, as others would hide what they replace
    left_out: HashSet<Inode>, // as the disk has lost edits of them or can't read what they need
}

/// What the state had to save at one moment.
struct Batch {
    items: Vec<Unsaved>,
    moved: Vec<Moved>,
    uncovered: Vec<Location>, // to erase before the deleted ones
    deleted: Vec<Location>,
    size: u64, // of what was written since the last one, in bytes
}

impl Changes {
    pub(super) fn save_until_finished(
        &self,
        mut archive: ArchiveWriter,
        requests: Receiver<Request>,
    ) -> io::Result<()> {
        let mut save_at = None;
        let mut last_sync: Option<Instant> = None;
        loop {
            let mut round = wait_for_round(
                &requests,
                save_at,
                || {
                    if !self.has_recent_disk_space() {
                        self.measure_disk_space();
                    }
                },
                || {
                    if let Err(e) = archive.release_claim() {
                        debug!("Failed to tidy up the archive: {}", e);
                    }
                    archive.leave();
                },
            );
            if round.is_urgent() {
                last_sync = Some(Instant::now());
            }
            round.is_soon_after_sync =
                last_sync.is_some_and(|time| time.elapsed() < HURRY_AFTER_SYNC);
            let result = self.save(&mut archive, &mut round);
            archive.leave();
            let error = result.as_ref().err().map(error_number);
            let mut state = self.state_mut();
            state.save_error = error;
            state.archive_end = Some(archive.end());
            if error.is_some() && !round.is_last {
                state.count_all_space();
            }
            // nothing more can be written after an error, so nobody should wait for the rest
            let rest = error.map_or(0, |_| state.take_unsaved_size());
            let has_postponed = state.has_postponed();
            let open_file_due = state.next_open_file_due(self.backlog.open_file_delay);
            let not_saved = state.with_directories(&round.left_out);
            drop(state);
            self.backlog.start_saving(rest);
            self.backlog.finish_saving(round.size + rest);
            match result.is_ok() && round.is_urgent() && self.has_recent_disk_space() {
                true => self.disk_space.use_up(round.disk_space),
                false => self.measure_disk_space(),
            }
            self.disk_space.count(round.disk_space, 0);
            if round.includes_everything() {
                self.disk_space
                    .note_largest_gap(archive.largest_gap_on_disk());
            }
            let planned = save_at.filter(|_| round.is_urgent());
            for (inode, reply) in round.waiting {
                let is_lost = inode.is_some_and(|inode| not_saved.contains(&inode));
                let error = error.or(is_lost.then_some(Errno::EIO));
                reply(error.map_or(Ok(()), Err));
            }
            if let Err(e) = &result {
                error!("Failed to save to the archive: {}", e);
            }
            if round.is_last {
                archive.unlock();
                return result;
            }
            let later = Instant::now() + SAVE_DELAY;
            save_at = match result {
                Ok(()) if round.has_more => Some(Instant::now() + PAUSE_BEFORE_MORE),
                Ok(()) => {
                    let open_file_due = open_file_due.map(|due| due.max(later));
                    let next = has_postponed.then_some(later).or(open_file_due);
                    next.map(|next| planned.map_or(next, |planned| planned.min(next)))
                }
                Err(_) => Some(later),
            };
        }
    }

    fn save(&self, archive: &mut ArchiveWriter, round: &mut Round) -> io::Result<()> {
        if let Err(e) = archive.check_left_alone() {
            let state = self.state();
            let has_changes = !state.unsaved.is_empty() || !state.deleted.is_empty();
            let has_every_entry = || state.has_every_entry(&self.archive_file).unwrap_or(false);
            let is_intact = round.is_last && has_changes && has_every_entry();
            drop(state);
            return match round.is_last {
                true if has_changes => Err(self.save_changes_beside(archive, &e, is_intact, false)),
                true => Ok(()),
                false => Err(e),
            };
        }
        let is_last = round.is_last;
        if let Err(e) = self.again_if_last(is_last, || self.save_round(archive, round)) {
            if !is_last {
                return Err(e);
            }
            let is_intact = archive.check_left_alone().is_ok();
            return Err(match self.place.check_not_deleted(&self.archive_file) {
                Err(e) if is_intact => self.save_changes_beside(archive, &e, true, true),
                _ => self.save_changes_beside(archive, &e, is_intact, false),
            });
        }
        if round.is_last {
            self.again_if_last(true, || {
                archive.recover()?;
                self.finish_archive(archive, round)
            })?;
        }
        if archive.is_changed() {
            self.check_place(round.is_last)?;
        }
        match round.is_last {
            true => self.check_complete(archive, round),
            false => Ok(()),
        }
    }

    /// Try twice when no later round could, unless the archive can't be reached at all. Linux can
    /// tell about an outage of a network drive only once it's over.
    fn again_if_last(
        &self,
        is_last: bool,
        mut save: impl FnMut() -> io::Result<()>,
    ) -> io::Result<()> {
        match save() {
            Err(e) if is_last && self.place.check_not_deleted(&self.archive_file).is_ok() => {
                warn!("Failed to save the last changes, trying again: {}", e);
                save()
            }
            result => result,
        }
    }

    /// Whether it's better to go on with the last free space, which a network drive takes a while to
    /// tell. It's only too low then, unless another program has filled the disk since.
    fn has_recent_disk_space(&self) -> bool {
        !self.place.is_local() && self.disk_space.was_measured_within(SAVE_DELAY)
    }

    fn measure_disk_space(&self) {
        let measure = self.backlog.measure_free_space;
        self.disk_space.measure(measure, &self.archive_file);
    }

    /// Have the archive as it should stay.
    fn finish_archive(&self, archive: &mut ArchiveWriter, round: &Round) -> io::Result<()> {
        // entries that couldn't be replaced or erased would hide newer ones that move before them
        let can_move = round.left_out.is_empty() && !archive.has_leftovers();
        if can_move && let Err(e) = self.shrink(archive) {
            // it has everything already
            warn!("Failed to make the archive smaller: {}", e);
            archive.recover()?;
        }
        match self.move_misplaced(archive) {
            Err(e) if disk::failed_position(&e).is_some() => {
                warn!("Failed to have a better order in the archive: {}", e);
            }
            result => result?,
        }
        archive.remove_unfinished_entries()?;
        archive.release_claim()?;
        archive.finish_all_separators(
            |path| self.state().directory_entry(path),
            || self.state().directory_entries(),
        )
    }

    /// Fail if what has been saved isn't where it should be. In the end, keep it somewhere else.
    fn check_place(&self, is_last: bool) -> io::Result<()> {
        let Err(e) = self.place.check_not_deleted(&self.archive_file) else {
            return match is_last {
                true => self.place.check_not_replaced(&self.archive_file),
                false => Ok(()),
            };
        };
        if !is_last {
            return Err(e);
        }
        let copied = self
            .place
            .write_beside(|file| place::copy(&self.archive_file, file));
        Err(io::Error::other(match copied {
            Ok(name) => format!("{e}, so everything is in {} instead", name.display()),
            Err(copy_error) => format!("{e}, and saving everything beside it failed: {copy_error}"),
        }))
    }

    /// Save what the archive doesn't have to another one, as it can't be written to anymore. Moved
    /// files and parts of edited ones can still come from it if it's intact. If it's about to go
    /// away, save what it has up to its end too. Return what to tell about that.
    fn save_changes_beside(
        &self,
        archive: &ArchiveWriter,
        reason: &io::Error,
        mut is_intact: bool,
        mut is_going_away: bool,
    ) -> io::Error {
        let mut has_moved = is_intact && !self.state().moved.is_empty();
        loop {
            let (items, lost) = self
                .state_mut()
                .items_for_other_archive(is_intact, has_moved);
            let end = if is_going_away { archive.end() } else { 0 };
            let write = |file| self.write_new(file, end, &items);
            let mut message = match items.is_empty() && !is_going_away {
                true => format!("{reason}, so the last changes are lost"),
                false => match self.place.write_beside(write) {
                    Ok(name) => {
                        let changed = match has_moved {
                            true => "new, edited and moved files",
                            false => "new and edited files",
                        };
                        let saved = match is_going_away {
                            true => format!("everything from the last save, and {changed},"),
                            false => changed.to_owned(),
                        };
                        format!("{reason}, so {saved} are in {} instead", name.display())
                    }
                    // reading an edited file can be what tells that the disk has lost it
                    Err(_) if !self.state().files_with_lost_edits().is_subset(&lost) => continue,
                    Err(_) if is_going_away => {
                        is_going_away = false;
                        continue;
                    }
                    Err(_) if has_moved => {
                        has_moved = false;
                        continue;
                    }
                    Err(_) if is_intact => {
                        is_intact = false;
                        continue;
                    }
                    Err(e) => {
                        return io::Error::other(format!(
                            "{reason}, and saving new and edited files beside it failed: {e}"
                        ));
                    }
                },
            };
            if !lost.is_empty() {
                let preposition = match items.is_empty() && !is_going_away {
                    true => "including",
                    false => "except for",
                };
                let paths = self.state().describe(&lost);
                message += &format!(", {preposition} {paths}");
            }
            if is_intact && let Some(paths) = self.describe_outdated(archive) {
                let place = match is_going_away {
                    true => "it",
                    false => "the tar file",
                };
                message += &format!(". Moved or deleted, but {place} still has: {paths}");
            }
            return io::Error::other(message);
        }
    }

    fn describe_outdated(&self, archive: &ArchiveWriter) -> Option<String> {
        let paths = self
            .state()
            .describe_outdated(&self.archive_file, archive.end());
        paths.unwrap_or_else(|e| {
            warn!("Failed to read the archive again: {}", e);
            None
        })
    }

    /// Write a new archive with what this one has up to a position, and some items.
    fn write_new(&self, mut file: File, end: u64, items: &[Unsaved]) -> io::Result<()> {
        let mut source = self.archive_file.as_ref();
        source.rewind()?;
        io::copy(&mut source.take(end), &mut file)?;
        let (no_comments, no_separators) = (iter::empty(), iter::empty());
        let mut archive = ArchiveWriter::new(
            Arc::new(file),
            end,
            no_comments,
            Arc::default(),
            no_separators,
            false,
        )?;
        archive.append(|writer| {
            for item in items {
                item.write_to(writer, &self.archive_file)?;
            }
            Ok(())
        })?;
        archive.release_claim()
    }

    /// Fail if something couldn't be saved or erased.
    fn check_complete(&self, archive: &ArchiveWriter, round: &Round) -> io::Result<()> {
        let mut problems = self.state().describe_left_out(&round.left_out);
        if archive.has_leftovers() {
            let problem = "the disk can't erase some deleted files or older versions of files";
            problems.push(problem.to_owned());
        }
        match problems.is_empty() {
            true => Ok(()),
            false => Err(io::Error::other(problems.join(", and "))),
        }
    }

    /// Save everything except what can't be. Reading something to save it can be what tells.
    fn save_round(&self, archive: &mut ArchiveWriter, round: &mut Round) -> io::Result<()> {
        loop {
            round.left_out = self.state().items_to_leave_out();
            let Err(e) = self.try_save_round(archive, round) else {
                return Ok(());
            };
            let mut state = self.state_mut();
            let is_noted = state.note_bad_place(&e);
            let left_out = state.items_to_leave_out();
            if !is_noted && left_out.is_subset(&round.left_out) {
                return Err(e);
            }
            match &state.describe_left_out(&left_out)[..] {
                [] => warn!("Failed to save something, trying again: {}", e),
                problems => error!(
                    "Failed to save something: {}: {}",
                    problems.join(", and "),
                    e
                ),
            }
            state.count_all_space();
        }
    }

    fn try_save_round(&self, archive: &mut ArchiveWriter, round: &mut Round) -> io::Result<()> {
        archive.recover()?;
        let (mut batch, mut taken) = self.take_complete_batch(archive, round)?;
        self.replace_headers(archive, &mut batch.items, &mut taken)?;
        let others = self.fill_gaps(archive, batch.items, &taken, round.is_urgent())?;
        self.append(archive, &others, round.is_urgent())
    }

    /// Get what to save, and what others could hide meanwhile.
    fn take_complete_batch(
        &self,
        archive: &mut ArchiveWriter,
        round: &mut Round,
    ) -> io::Result<(Batch, TakenPaths)> {
        loop {
            self.save_detached(archive, round)?;
            let mut batch = self.take_batch(round);
            self.backlog.start_saving(batch.size);
            round.size += batch.size;
            debug!("Saving {} items", batch.items.len());
            // deleted entries come later than some that take over their path now, and would hide them
            let outdated = [
                mem::take(&mut batch.uncovered),
                mem::take(&mut batch.deleted),
            ];
            self.discard_in_order(archive, outdated)?;
            let taken = TakenPaths::new(&batch.moved, archive.has_leftovers(), &self.archive_file)?;
            let mut missing = batch.missing_owners(&taken);
            missing.retain(|i| !round.left_out.contains(i) && !round.needed.contains(i));
            if missing.is_empty() {
                return Ok((batch, taken));
            }
            // everything has to be from the same moment, so that no two items have the same path
            round.needed.extend(missing);
            self.state_mut().count_all_space();
        }
    }

    /// Save the original files that have something else over them, before it can be deleted.
    fn save_detached(&self, archive: &mut ArchiveWriter, round: &mut Round) -> io::Result<()> {
        let mut state = self.state_mut();
        let detached = state.detached.iter().copied();
        let detached: Vec<_> = detached.filter(|i| !state.is_unreadable(*i)).collect();
        let batch: Vec<_> = detached
            .into_iter()
            .filter_map(|inode| state.unsaved_without_edits(inode))
            .collect();
        if batch.is_empty() {
            return Ok(());
        }
        round.disk_space += state.take_counted_space(&batch);
        // some can be hard links to them
        let uncovered = mem::take(&mut state.uncovered);
        drop(state);
        archive.discard(uncovered)?;
        self.append(archive, &batch, false)
    }

    /// Save what new headers weren't enough for.
    fn append(
        &self,
        archive: &mut ArchiveWriter,
        batch: &[Unsaved],
        is_urgent: bool,
    ) -> io::Result<()> {
        let mut written = Vec::with_capacity(batch.len());
        if batch.iter().any(Unsaved::needs_new_entries) {
            archive.append(|writer| {
                for unsaved in batch {
                    written.push(unsaved.write_to(writer, &self.archive_file)?);
                }
                Ok(())
            })?;
        } else {
            archive.sync_changes()?;
        }
        written.resize_with(batch.len(), Written::default);
        self.discard_older(archive, batch.iter().zip(written), is_urgent)
    }

    /// Save the items that fit between others, and return the rest.
    fn fill_gaps(
        &self,
        archive: &mut ArchiveWriter,
        batch: Vec<Unsaved>,
        taken: &TakenPaths,
        is_urgent: bool,
    ) -> io::Result<Vec<Unsaved>> {
        if !archive.has_gaps() || !batch.iter().any(Unsaved::needs_new_entries) {
            return Ok(batch);
        }
        let mut gaps = archive.gaps();
        // writing to a gap takes longer than to the end, and unmounting fills this much quickly
        let can_leave_gaps = is_urgent
            && gaps.size() < CHEAP_TO_MOVE
            && self.disk_space.has_spare(2 * CHEAP_TO_MOVE);
        let mut placed = Vec::new();
        let mut others = Vec::new();
        for unsaved in batch {
            if can_leave_gaps && unsaved.is_small() {
                others.push(unsaved);
                continue;
            }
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
        self.discard_older(archive, saved, is_urgent)?;
        Ok(others)
    }

    /// Erase what isn't needed now that the archive has newer versions.
    fn discard_older<'a>(
        &self,
        archive: &mut ArchiveWriter,
        saved: impl Iterator<Item = (&'a Unsaved, Written)>,
        is_urgent: bool,
    ) -> io::Result<()> {
        let mut state = self.state_mut();
        let mut first = Vec::new();
        let mut others = Vec::new();
        for (unsaved, written) in saved {
            let erased_first = unsaved.erased_first(&written);
            let newest = written.content.as_ref().or(unsaved.entry.as_ref());
            let newest_start = newest.map_or(0, |entry| entry.start);
            let outdated = state.mark_saved(unsaved, written).into_iter();
            state.count_space(unsaved.inode);
            for entry in outdated {
                match erased_first.contains(&entry.start) {
                    true => first.push(entry),
                    false => others.push(Outdated {
                        entry,
                        newest_start,
                        saved: unsaved,
                    }),
                }
            }
        }
        drop(state);
        let (postponed, others) = match is_urgent {
            true => self.postpone(others),
            false => {
                let others = others.into_iter().map(|outdated| outdated.entry);
                (Vec::new(), others.collect())
            }
        };
        self.discard_in_order(archive, [first, others])?;
        // nobody has to wait for this, as the archive is right without it
        postponed
            .iter()
            .try_for_each(|entry| archive.mark_postponed(entry))
    }

    /// Erase entries in steps, as the disk could otherwise get the later ones first.
    pub(super) fn discard_in_order<const COUNT: usize>(
        &self,
        archive: &mut ArchiveWriter,
        steps: [Vec<Location>; COUNT],
    ) -> io::Result<()> {
        let mut steps = steps.into_iter();
        for entries in steps.by_ref() {
            if let Err(e) = archive.discard(entries) {
                self.state_mut().deleted.extend(steps.flatten());
                return Err(e);
            }
        }
        Ok(())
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
            let mut needs_sync = false;
            for position in &ready {
                needs_sync |= batch[*position].remove_old_mtime(archive, &self.archive_file)?;
            }

            let mut renamed = Vec::new();
            for position in &ready {
                renamed.extend(batch[*position].entries_to_free(archive, &self.archive_file)?);
            }
            archive.free(&renamed)?;

            for position in &ready {
                let item = &mut batch[*position];
                if item.grow(archive, &self.archive_file)? {
                    self.state_mut().mark_grown(item);
                }
                needs_sync |= item.replace_content(archive, &self.archive_file)?;
            }
            if needs_sync {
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
            if ready
                .iter()
                .any(|position| batch[*position].entry.is_some())
            {
                // the disk could otherwise get these before the ones that they wait for
                archive.sync()?;
            }
        }
        for position in waiting.into_values() {
            batch[position].needs_new_entry = true;
        }
        Ok(())
    }

    /// Whether an open file has waited for long enough. Nobody who waits for another file should
    /// have to wait for a large one too.
    fn is_open_file_due(&self, state: &State, inode: Inode, now: Instant, is_urgent: bool) -> bool {
        let due = state.open_file_due(inode, self.backlog.open_file_delay);
        due.is_some_and(|due| due <= now)
            && (!is_urgent || state.size_to_save(inode).0 <= MEMORY_LIMIT)
    }

    fn take_batch(&self, round: &mut Round) -> Batch {
        let mut state = self.state_mut();
        if round.is_last {
            state.forget_deleted();
        }
        state.requested = None;
        let mut size = state.take_unsaved_size();
        let later = match round.includes_everything() {
            true => Later::default(),
            false => {
                let synced = round
                    .waiting
                    .iter()
                    .filter_map(|(inode, _)| *inode)
                    .collect();
                let settled = &round.left_out | &round.needed;
                state.files_for_later(round.hurry(), &synced, &settled, size)
            }
        };
        round.has_more = !later.files.is_empty();
        let later_size = later.size.min(size);
        state.written += later_size;
        size -= later_size;
        let mut uncovered = mem::take(&mut state.uncovered);
        if !round.is_urgent() {
            uncovered.extend(state.take_postponed());
        }
        let deleted = mem::take(&mut state.deleted);
        let unsaved = state.unsaved.iter().copied();
        let unsaved: Vec<_> = unsaved.filter(|i| !state.is_unreadable(*i)).collect();
        let now = Instant::now();
        let items = unsaved.into_iter().filter_map(|inode| {
            let is_ready = !round.left_out.contains(&inode)
                && !later.files.contains(&inode)
                && (!state.is_open_for_writing(inode)
                    || state.is_exchanged(inode)
                    || round.includes_open_file(inode)
                    || round.needed.contains(&inode)
                    || self.is_open_file_due(&state, inode, now, round.is_urgent())
                    || state.is_growing_at_end(inode));
            match is_ready {
                true => state.unsaved(inode),
                false if state.can_be_hidden(inode) && !state.keeps_replaced(inode) => {
                    state.unsaved_without_edits(inode)
                }
                false => None,
            }
        });
        let items: Vec<_> = items.collect();
        round.disk_space += state.take_counted_space(&items);
        state.archive_end = None;
        Batch {
            items,
            moved: state.moved_items(),
            uncovered,
            deleted,
            size,
        }
    }
}

impl Batch {
    /// The items without which others would hide something for good.
    fn missing_owners(&self, taken: &TakenPaths) -> HashSet<Inode> {
        let included: HashSet<_> = self.items.iter().map(|item| item.inode).collect();
        let owners = self.items.iter().flat_map(|item| {
            let content = &item.version.attributes.content;
            let is_directory = matches!(content, Content::Directory(_));
            let owners = move |path| taken.owners_hidden_by(path, item.inode, is_directory);
            item.paths().flat_map(owners)
        });
        owners.filter(|inode| !included.contains(inode)).collect()
    }
}

impl State {
    /// How much memory the changes since the last time can take, in bytes.
    fn take_unsaved_size(&mut self) -> u64 {
        mem::take(&mut self.written) + mem::take(&mut self.loaded)
    }

    pub fn urgency(&self) -> Urgency {
        match self.written < WORTH_SAVING {
            true => Urgency::Soon,
            false => Urgency::Now,
        }
    }

    pub fn has_lost_edits(&self, inode: Inode) -> bool {
        let item = self.items.get(&inode).filter(|item| !item.is_deleted());
        let staged = item.and_then(|item| item.staged.as_ref());
        staged.is_some_and(Staged::has_lost_edits)
    }

    fn files_with_lost_edits(&self) -> HashSet<Inode> {
        let unsaved = self.unsaved.iter().copied();
        unsaved.filter(|i| self.has_lost_edits(*i)).collect()
    }

    /// Get what another archive can have, and the edited files that it can't.
    fn items_for_other_archive(
        &mut self,
        is_intact: bool,
        has_moved: bool,
    ) -> (Vec<Unsaved>, HashSet<Inode>) {
        let mut lost = self.files_with_lost_edits();
        let mut items = Vec::new();
        for inode in self.unsaved.clone() {
            let Some(unsaved) = self.unsaved(inode).filter(|_| !lost.contains(&inode)) else {
                continue;
            };
            let is_edited = unsaved.staged.is_some();
            let is_readable = is_intact && !self.is_unreadable(inode);
            let is_moved = has_moved && self.moved.contains(&inode);
            match unsaved.for_other_archive(is_readable, is_moved) {
                Some(item) => items.push(item),
                None if is_edited => {
                    lost.insert(inode);
                }
                None => {}
            }
        }
        (items, lost)
    }

    /// Whether an item needs something of the archive that the disk couldn't read. That can be over
    /// once the item changes.
    fn is_unreadable(&self, inode: Inode) -> bool {
        let item = self.items.get(&inode);
        self.unreadable
            .get(&inode)
            .is_some_and(|version| item.is_some_and(|item| item.version == *version))
    }

    pub fn items_to_leave_out(&self) -> HashSet<Inode> {
        let mut items = self.files_with_lost_edits();
        let unsaved = self.unsaved.iter().copied();
        items.extend(unsaved.filter(|i| self.is_unreadable(*i)));
        items
    }

    /// Note which item the disk failed for, so that the others can be saved. A new entry can be
    /// enough for it, unless that needs the same place. Return whether anything is new.
    fn note_bad_place(&mut self, error: &io::Error) -> bool {
        let Some(position) = disk::failed_position(error) else {
            return false;
        };
        let item = self.items.iter_mut().find(|(_, item)| {
            let links = item.names.iter().filter_map(|name| name.link.as_ref());
            let entries = item.entry.iter().chain(&item.replaced).chain(&item.hidden);
            let mut entries = entries.chain(links);
            entries.any(|entry| entry.range().contains(&position))
        });
        let Some((inode, item)) = item else {
            return false;
        };
        if item.has_bad_place {
            return self.unreadable.insert(*inode, item.version) != Some(item.version);
        }
        item.has_bad_place = true;
        item.needs_new_entry = true;
        true
    }

    /// Say why some items were left out.
    fn describe_left_out(&self, items: &HashSet<Inode>) -> Vec<String> {
        let (lost, unreadable) = items.iter().partition(|inode| self.has_lost_edits(**inode));
        let reasons = [
            ("the disk lost the changes to ", lost, ""),
            (
                "the disk can't read ",
                unreadable,
                ", so it stays as it was",
            ),
        ];
        let reasons = reasons
            .into_iter()
            .filter(|(_, items, _): &(_, HashSet<Inode>, _)| !items.is_empty());
        reasons
            .map(|(before, items, after)| format!("{before}{}{after}", self.describe(&items)))
            .collect()
    }

    fn describe(&self, files: &HashSet<Inode>) -> String {
        let paths = files.iter().filter_map(|inode| self.path(*inode));
        let mut paths: Vec<_> = paths.map(|path| path.display().to_string()).collect();
        paths.sort_unstable();
        paths.join(", ")
    }

    /// Get items with all the directories that they are in.
    fn with_directories(&self, items: &HashSet<Inode>) -> HashSet<Inode> {
        let directories = items
            .iter()
            .flat_map(|inode| self.directories_above(*inode));
        directories.chain(items.iter().copied()).collect()
    }

    /// Whether the archive has an item at a path that others can take, and would then lose it.
    pub fn can_be_hidden(&self, inode: Inode) -> bool {
        let item = self.items.get(&inode);
        self.moved.contains(&inode) && item.is_some_and(|item| item.entry.is_some())
    }

    /// Whether the archive should have what an open file has replaced until it can have all of the
    /// new one, and not only what that was before.
    fn keeps_replaced(&self, inode: Inode) -> bool {
        let item = self.items.get(&inode);
        self.is_open_for_writing(inode)
            && item.is_some_and(|item| item.before_edits.is_some() && !item.replaced.is_empty())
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
        let erased_first = saved.erased_first(&written);
        let mut links = written.links;
        let item = self.items.get_mut(&saved.inode);
        let item = item.filter(|item| !item.is_deleted() || item.needs_archive());
        let Some(item) = item else {
            let links = links.into_iter().flatten();
            return links.chain(written.content).collect();
        };
        let has_new_entry = written.content.is_some();
        let mut older = Vec::new();
        if let Some(entry) = written.content {
            older.extend(item.replace_entry(entry));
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
            let is_first = |entry: &mut Location| erased_first.contains(&entry.start);
            let first = item.replaced.extract_if(.., is_first).collect();
            if has_new_entry || has_links {
                item.needs_new_entry =
                    has_links || item.is_before_replaced() || item.exchanged_with.is_some();
            }
            self.moved.insert(saved.inode);
            return first;
        }
        for (name, link) in item.names.iter_mut().skip(1).zip(&mut links) {
            name.link = link.take().or(name.link.take());
        }
        if has_new_entry && !self.postponed.contains(&saved.inode) {
            older.append(&mut item.hidden);
        }
        older.append(&mut item.replaced);
        item.needs_new_entry = false;
        item.has_bad_place = false;
        item.exchanged_with = None;
        self.moved.remove(&saved.inode);
        self.detached.remove(&saved.inode);
        if item.version == saved.version.number {
            self.unsaved.remove(&saved.inode);
            item.unsaved_since = None;
        } else if saved.staged.is_some() {
            item.unsaved_since = Some(Instant::now());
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
    fn includes_everything(&self) -> bool {
        self.is_last || self.waiting.iter().any(|(inode, _)| inode.is_none())
    }

    /// Whether somebody waits for a file, and not for more space.
    fn is_urgent(&self) -> bool {
        !self.waiting.is_empty() && !self.includes_everything()
    }

    fn hurry(&self) -> Hurry {
        match self.is_soon_after_sync {
            _ if self.is_urgent() => Hurry::High,
            true => Hurry::Medium,
            false => Hurry::Low,
        }
    }

    fn includes_open_file(&self, inode: Inode) -> bool {
        self.includes_everything() || self.waiting.iter().any(|(other, _)| *other == Some(inode))
    }

    fn add(&mut self, request: Request) {
        match request {
            Request::Save(_) => {}
            Request::ReplyWhenSaved(inode, reply) => self.waiting.push((inode, reply)),
            Request::Finish => self.is_last = true,
        }
    }
}

fn wait_for_round(
    requests: &Receiver<Request>,
    mut save_at: Option<Instant>,
    prepare: impl Fn(),
    on_idle: impl FnOnce(),
) -> Round {
    let mut round = Round::default();
    let mut idle = Some((Instant::now() + IDLE_DELAY, on_idle));
    loop {
        let idle_at = idle.as_ref().map(|(time, _)| *time);
        let request = match save_at.into_iter().chain(idle_at).min() {
            Some(time) => requests.recv_timeout(time.saturating_duration_since(Instant::now())),
            None => requests.recv().map_err(RecvTimeoutError::from),
        };
        match request {
            Ok(Request::Save(Urgency::Soon)) => {
                let soon = Instant::now() + SAVE_DELAY;
                if save_at.is_none_or(|time| soon < time) {
                    prepare();
                    save_at = Some(soon);
                }
            }
            Ok(request) => {
                round.add(request);
                break;
            }
            Err(RecvTimeoutError::Timeout) => {
                match idle.take_if(|(idle_at, _)| save_at.is_none_or(|time| *idle_at < time)) {
                    Some((_, on_idle)) => on_idle(),
                    None => break,
                }
            }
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
