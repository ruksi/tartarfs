use std::collections::BTreeMap;
use std::ops::Range;

/// The positions that some ranges cover.
#[derive(Clone, Default)]
pub struct Ranges {
    ends: BTreeMap<u64, u64>, // by where they start, and never next to each other
    size: u64,                // of all of them
}

impl From<Range<u64>> for Ranges {
    fn from(range: Range<u64>) -> Self {
        let mut ranges = Ranges::default();
        ranges.add(range);
        ranges
    }
}

impl Ranges {
    pub fn add(&mut self, range: Range<u64>) {
        if range.is_empty() {
            return;
        }
        let Range { mut start, mut end } = range;
        while let Some((other_start, other_end)) = self.last_before(end)
            && other_end >= start
        {
            self.ends.remove(&other_start);
            self.size -= other_end - other_start;
            start = start.min(other_start);
            end = end.max(other_end);
        }
        self.ends.insert(start, end);
        self.size += end - start;
    }

    /// Remove everything after a position.
    pub fn cut(&mut self, position: u64) {
        let removed = self.ends.split_off(&position);
        self.size -= removed.iter().map(|(start, end)| end - start).sum::<u64>();
        if let Some(mut last) = self.ends.last_entry() {
            let end = position.min(*last.get());
            self.size -= *last.get() - end;
            last.insert(end);
        }
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn iter(&self) -> impl Iterator<Item = Range<u64>> {
        self.ends.iter().map(|(start, end)| *start..*end)
    }

    /// Split a range into parts that are either covered or not.
    pub fn split(&self, range: Range<u64>) -> Vec<(Range<u64>, bool)> {
        let mut parts = Vec::new();
        let mut position = range.start;
        let first = self.last_before(range.start).map_or(0, |(start, _)| start);
        for (start, end) in self.ends.range(first..) {
            let covered = position.max(*start)..range.end.min(*end);
            if covered.start >= range.end {
                break;
            }
            if covered.is_empty() {
                continue;
            }
            if position < covered.start {
                parts.push((position..covered.start, false));
            }
            position = covered.end;
            parts.push((covered, true));
        }
        if position < range.end {
            parts.push((position..range.end, false));
        }
        parts
    }

    /// Get only what is covered of a range.
    pub fn part(&self, range: Range<u64>) -> Self {
        let parts = self.split(range).into_iter();
        let covered = parts.filter(|(_, is_covered)| *is_covered);
        let mut ranges = Ranges::default();
        covered.for_each(|(part, _)| ranges.add(part));
        ranges
    }

    /// The last range that starts at a position or before it.
    fn last_before(&self, position: u64) -> Option<(u64, u64)> {
        let (start, end) = self.ends.range(..=position).next_back()?;
        Some((*start, *end))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ranges_that_overlap() {
        let mut ranges = Ranges::default();
        for range in [10..20, 40..50, 20..25, 45..60, 5..8, 70..80, 58..75, 90..90] {
            ranges.add(range);
        }
        assert_eq!(ranges.iter().collect::<Vec<_>>(), [5..8, 10..25, 40..80]);
        assert_eq!(ranges.size(), 58);

        ranges.cut(50);
        assert_eq!(
            ranges.split(7..100),
            [
                (7..8, true),
                (8..10, false),
                (10..25, true),
                (25..40, false),
                (40..50, true),
                (50..100, false)
            ]
        );
        assert_eq!(ranges.size(), 28);
        assert_eq!(ranges.part(12..45).size(), 18);
        assert_eq!(ranges.split(12..20), [(12..20, true)]);
        assert_eq!(ranges.split(30..35), [(30..35, false)]);
        ranges.cut(5);
        assert_eq!(ranges.iter().next(), None);
    }
}
