use super::blanks::MIN_COMMENT_SIZE;
use std::collections::BTreeSet;
use std::ops::{Range, RangeBounds};

/// The space between entries that new ones can take.
pub struct Gaps {
    by_size: BTreeSet<(u64, u64)>, // and by where they start
}

impl Gaps {
    pub fn new(ranges: impl Iterator<Item = Range<u64>>) -> Self {
        Gaps {
            by_size: ranges
                .map(|range| (range.end - range.start, range.start))
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.by_size.is_empty()
    }

    pub fn size(&self) -> u64 {
        self.by_size.iter().map(|(size, _)| size).sum()
    }

    /// Take the start of the smallest gap that is large enough and starts at one of some positions.
    /// The rest has to have room for a comment.
    pub fn take(&mut self, size: u64, starts: impl RangeBounds<u64>) -> Option<Range<u64>> {
        let exact = self.by_size.range((size, 0)..=(size, u64::MAX));
        let larger = self.by_size.range((size + MIN_COMMENT_SIZE, 0)..);
        let mut large_enough = exact.chain(larger);
        let (gap_size, start) = *large_enough.find(|(_, start)| starts.contains(start))?;
        self.by_size.remove(&(gap_size, start));
        if gap_size > size {
            self.by_size.insert((gap_size - size, start + size));
        }
        Some(start..start + size)
    }
}
