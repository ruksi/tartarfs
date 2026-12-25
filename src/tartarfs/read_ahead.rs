use std::fs::File;
use std::ops::Range;
use std::os::fd::AsRawFd;

/// How far ahead to load. Twice as much is not any faster.
const LARGEST_WINDOW: u64 = 4 * 1024 * 1024;

/// The kernel ignores the rest of a request that is larger than what the disk takes at once, in
/// `force_page_cache_ra`.
const REQUEST_SIZE: u64 = 128 * 1024;

/// How much can be skipped between reads. Loading that too is faster than waiting for each read, but
/// if it was much more than what is read, a slow disk would take longer.
const LARGEST_GAP: u64 = 128 * 1024;

/// Decides what to load of an archive before it's needed. That's what comes next as long as files
/// are small, and nothing when most of the archive is skipped.
#[derive(Default)]
pub struct ReadAhead {
    last_end: u64,
    window: u64,
    loaded_to: u64,
}

impl ReadAhead {
    /// Get what to start loading when a range is about to be read.
    pub fn advance(&mut self, read: Range<u64>) -> Range<u64> {
        let gap = read.start.checked_sub(self.last_end);
        self.last_end = read.end;
        if gap.is_none_or(|gap| gap > LARGEST_GAP) {
            self.window = 0;
            self.loaded_to = 0;
            return read.start..read.start;
        }

        self.window = (self.window * 2).clamp(REQUEST_SIZE, LARGEST_WINDOW);
        let start = self.loaded_to.max(read.start);
        let size = (read.end + self.window).saturating_sub(start);
        self.loaded_to = start + size / REQUEST_SIZE * REQUEST_SIZE;
        start..self.loaded_to
    }
}

/// Have the kernel load a part of a file in the background. Nothing depends on whether it does.
pub fn load(file: &File, range: Range<u64>) {
    for start in range.step_by(REQUEST_SIZE as usize) {
        let (start, size) = (start as libc::off64_t, REQUEST_SIZE as libc::off64_t);
        // SAFETY: the file stays open for the call, which uses no memory of the program
        unsafe {
            libc::posix_fadvise64(file.as_raw_fd(), start, size, libc::POSIX_FADV_WILLNEED);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KB: u64 = 1024;

    #[test]
    fn test_loading_only_around_small_files() {
        let mut ahead = ReadAhead::default();
        let mut end = 0;
        let mut load_with_gaps = |gap| {
            let run_start = end;
            let mut loaded = 0;
            for _ in 0..1000 {
                let start = end + gap;
                end = start + 64 * KB;
                let range = ahead.advance(start..end);
                loaded += range.end - range.start;
            }
            (loaded, end - run_start)
        };

        let (loaded, passed) = load_with_gaps(0);
        assert!((passed..=passed + LARGEST_WINDOW).contains(&loaded));
        let (loaded, _) = load_with_gaps(300 * KB);
        assert_eq!(loaded, 0);
        let (loaded, passed) = load_with_gaps(100 * KB);
        assert!((passed..=passed + LARGEST_WINDOW).contains(&loaded));
    }
}
