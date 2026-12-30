use super::disk_space::{measure_free_space, DiskSpace, MeasureFreeSpace};
use super::NOT_POISONED;
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::mem;
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How much can be written before programs have to wait for the disk. As much can be waiting while
/// earlier changes are saved.
const MOST_WAITING: u64 = 256 * 1024 * 1024;

/// What part of the memory that can take at most, which matters if there's less than 8 GB of it.
const MOST_WAITING_PART: u64 = 32;

/// How long changes to open files wait to be saved, which is about as long as Linux waits to write
/// them to a disk.
const OPEN_FILE_DELAY: Duration = Duration::from_secs(30);

/// How much there is to save to all the archives, as it takes up the same memory, and the same disk
/// if they are on one.
pub struct Backlog {
    most_waiting: u64,
    unsaved: Mutex<Unsaved>,
    pub(super) measure_free_space: MeasureFreeSpace,
    pub(super) open_file_delay: Duration,
    disks: Mutex<HashMap<u64, Arc<DiskSpace>>>, // by the number of the device
}

#[derive(Default)]
struct Unsaved {
    waiting: u64, // in bytes
    being_saved: u64,
    waiting_for_room: Vec<Box<dyn FnOnce() + Send>>,
}

impl Backlog {
    pub(super) fn new(most_waiting: u64) -> Self {
        Backlog {
            most_waiting,
            unsaved: Mutex::default(),
            measure_free_space,
            open_file_delay: OPEN_FILE_DELAY,
            disks: Mutex::default(),
        }
    }

    #[cfg(test)]
    pub fn with_free_space(measure_free_space: MeasureFreeSpace) -> Self {
        Backlog {
            measure_free_space,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub fn with_open_file_delay(open_file_delay: Duration) -> Self {
        Backlog {
            open_file_delay,
            ..Self::default()
        }
    }

    /// Get what the disk of an archive has room for.
    pub fn disk_space_of(&self, archive_file: &File) -> io::Result<Arc<DiskSpace>> {
        let device = archive_file.metadata()?.dev();
        let mut disks = self.disks.lock().expect(NOT_POISONED);
        Ok(Arc::clone(disks.entry(device).or_default()))
    }

    pub fn add(&self, size: u64) {
        self.unsaved.lock().expect(NOT_POISONED).waiting += size;
    }

    pub fn has_room(&self) -> bool {
        self.has_room_after(&self.unsaved.lock().expect(NOT_POISONED))
    }

    pub fn call_when_there_is_room(&self, callback: impl FnOnce() + Send + 'static) {
        self.update(|unsaved| unsaved.waiting_for_room.push(Box::new(callback)));
    }

    pub fn start_saving(&self, size: u64) {
        self.update(|unsaved| {
            unsaved.waiting -= size;
            unsaved.being_saved += size;
        });
    }

    pub fn finish_saving(&self, size: u64) {
        self.update(|unsaved| unsaved.being_saved -= size);
    }

    fn update(&self, change: impl FnOnce(&mut Unsaved)) {
        let mut unsaved = self.unsaved.lock().expect(NOT_POISONED);
        change(&mut unsaved);
        let callbacks = match self.has_room_after(&unsaved) {
            true => mem::take(&mut unsaved.waiting_for_room),
            false => Vec::new(),
        };
        drop(unsaved);
        callbacks.into_iter().for_each(|callback| callback());
    }

    fn has_room_after(&self, unsaved: &Unsaved) -> bool {
        unsaved.waiting < self.most_waiting
            && unsaved.waiting + unsaved.being_saved < 2 * self.most_waiting
    }
}

impl Default for Backlog {
    fn default() -> Self {
        let [pages, page_size] = [libc::_SC_PHYS_PAGES, libc::_SC_PAGESIZE]
            .map(|name| u64::try_from(unsafe { libc::sysconf(name) }).unwrap_or(0));
        Self::new(MOST_WAITING.min(pages * page_size / MOST_WAITING_PART))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn test_room_is_shared_by_archives() {
        let backlog = Backlog::new(100);
        let (sender, calls) = mpsc::channel();
        backlog.add(100);
        backlog.start_saving(100); // to one archive
        assert!(backlog.has_room());

        backlog.add(100); // to another
        backlog.call_when_there_is_room(move || sender.send(()).unwrap());
        backlog.start_saving(100);
        assert!(calls.try_recv().is_err(), "twice the limit is unsaved");

        backlog.finish_saving(100);
        assert!(calls.try_recv().is_ok());
    }
}
