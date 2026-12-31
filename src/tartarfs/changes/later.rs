use super::state::State;
use super::writer::SAVE_DELAY;
use crate::inode::Inode;
use std::collections::HashSet;

/// How much a program that syncs a file can have to wait for others, in bytes.
const MOST_WITH_SYNCED: u64 = 1024 * 1024;

/// What part of all changes that can be if it's more, so that they don't pile up if programs never
/// stop syncing.
const PART_WITH_SYNCED: u64 = 64;

/// How much to save at a time while programs sync now and then, as the next one could have to wait
/// for it. Less would slow down programs that write a lot meanwhile.
const MOST_BETWEEN_SYNCS: u64 = 4 * 1024 * 1024;

/// How much to save at a time otherwise. Less would slow down copying.
const MOST_AT_ONCE: u64 = 64 * 1024 * 1024;

/// How soon saving has to be over.
#[derive(Copy, Clone, PartialEq)]
pub enum Hurry {
    High,   // as somebody waits for it
    Medium, // as somebody could soon wait for the next time
    Low,
}

/// Closed files that the next round can save.
#[derive(Default)]
pub struct Later {
    pub files: HashSet<Inode>,
    pub size: u64, // in bytes
}

impl State {
    /// Choose which closed files can wait for the next round, as saving everything at once would
    /// take too long. The ones that have waited for the longest are saved first. Some files are
    /// settled already, as they have to be saved now, or can't be.
    pub fn files_for_later(
        &self,
        hurry: Hurry,
        synced: &HashSet<Inode>,
        settled: &HashSet<Inode>,
        unsaved_size: u64,
    ) -> Later {
        let most = match hurry {
            Hurry::High => MOST_WITH_SYNCED.max(unsaved_size / PART_WITH_SYNCED),
            Hurry::Medium => MOST_BETWEEN_SYNCS,
            Hurry::Low => MOST_AT_ONCE,
        };
        let has_synced_directory = synced.iter().any(|inode| self.is_directory(*inode));
        let is_in_synced = |inode| {
            let mut above = self.directories_above(inode);
            has_synced_directory && above.any(|directory| synced.contains(&directory))
        };
        let can_wait = |inode| {
            !settled.contains(&inode)
                && !self.is_open_for_writing(inode)
                && !self.is_growing_at_end(inode)
                && !self.can_be_hidden(inode)
                && !self.is_exchanged(inode)
                && !synced.contains(&inode)
                && !is_in_synced(inode)
        };
        let files = self.unsaved.iter().filter_map(|inode| {
            let since = self.items.get(inode)?.unsaved_since?;
            let size = self.size_to_save(*inode).0;
            (size > 0 && can_wait(*inode)).then_some((since, *inode, size))
        });
        let mut files: Vec<_> = files.collect();
        if files.iter().map(|(_, _, size)| size).sum::<u64>() <= most {
            return Later::default();
        }

        files.sort_unstable();
        let mut room = most;
        // however large the first one is, it has to be saved at some point
        if let Some((since, _, size)) = files.first()
            && (hurry != Hurry::High || since.elapsed() >= SAVE_DELAY)
        {
            room = room.max(*size);
        }
        let mut later = Later::default();
        for (_, inode, size) in files {
            if size <= room {
                room -= size;
            } else {
                later.files.insert(inode);
                later.size += size;
            }
        }
        later
    }
}
