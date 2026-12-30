use super::entry::{BLOCK_SIZE, MAX_COMMENT_SIZE};
use std::collections::{BTreeMap, BTreeSet};
use std::mem;
use std::ops::Range;

const BLOCK: u64 = BLOCK_SIZE as u64;

/// How large the smallest comment is that every version of libarchive reads, as it needs some text.
pub const MIN_COMMENT_SIZE: u64 = 2 * BLOCK;

/// Where ranges end by where they start.
pub type Ranges = BTreeMap<u64, u64>;

/// The parts of an archive that have nothing for anyone. Most are comments, which can't follow each
/// other: libarchive reads only one of them before each entry, and Python calls itself for every
/// one. That's why there are separators in between, and where a gap has room for a header only.
#[derive(Default)]
pub struct Blanks {
    parts: Ranges,
    separators: BTreeMap<u64, Later>, // by where they start
    starts_by_later: BTreeSet<(u64, u64)>,
    unchecked: BTreeSet<u64>, // blocks that could have a better separator
}

/// What a separator is another version of.
#[derive(Copy, Clone)]
pub struct Later {
    pub header: u64,
    pub is_temporary: bool,
}

impl Blanks {
    /// Add a comment, which has no text if it's only a block.
    pub fn add_comment(&mut self, range: Range<u64>) {
        self.remove_separator(range.start);
        if !has_room_for_comment(&range) {
            self.unchecked.insert(range.start);
        }
        self.parts.insert(range.start, range.end);
    }

    pub fn add_separator(&mut self, start: u64, later: Later) {
        self.remove_separator(start);
        if later.is_temporary {
            self.unchecked.insert(start);
        }
        self.starts_by_later.insert((later.header, start));
        self.separators.insert(start, later);
        self.parts.insert(start, start + BLOCK);
    }

    fn remove_separator(&mut self, start: u64) {
        self.unchecked.remove(&start);
        if let Some(later) = self.separators.remove(&start) {
            self.starts_by_later.remove(&(later.header, start));
        }
    }

    /// Have other parts in some ranges.
    pub fn replace(&mut self, ranges: &Ranges, blanks: Blanks) {
        for (start, end) in ranges {
            let removed: Vec<_> = self.parts.extract_if(start..end, |_, _| true).collect();
            for (start, _) in removed {
                self.remove_separator(start);
            }
        }
        self.parts.extend(blanks.parts);
        self.separators.extend(blanks.separators);
        self.starts_by_later.extend(blanks.starts_by_later);
        self.unchecked.extend(blanks.unchecked);
    }

    pub fn cut(&mut self, end: u64) {
        self.replace(&Ranges::from([(end, u64::MAX)]), Blanks::default());
    }

    pub fn parts(&self) -> &Ranges {
        &self.parts
    }

    /// The parts that have something of a range.
    pub fn parts_in(&self, range: Range<u64>) -> impl Iterator<Item = (u64, u64)> {
        let parts = self.parts.range(..range.end).rev();
        let parts = parts.take_while(move |(_, end)| **end > range.start);
        parts.map(|(start, end)| (*start, *end))
    }

    /// The parts that follow each other as one.
    pub fn gaps(&self) -> Ranges {
        join_adjacent(&self.parts)
    }

    pub fn gap_around(&self, part_start: u64) -> Range<u64> {
        let mut gap = part_start..self.end_of_parts(part_start, u64::MAX);
        while let Some(start) = start_of_last(&self.parts, gap.start) {
            gap.start = start;
        }
        gap
    }

    /// Where the parts end that it takes to get from one position to another, as far as they go.
    pub fn end_of_parts(&self, start: u64, needed: u64) -> u64 {
        let mut position = start;
        while position < needed
            && let Some(end) = self.parts.get(&position)
        {
            position = *end;
        }
        position
    }

    pub fn separator_at(&self, start: u64) -> Option<Later> {
        self.separators.get(&start).copied()
    }

    /// Where the separators are that are versions of an entry.
    pub fn separators_for(&self, entry: Range<u64>) -> impl Iterator<Item = u64> {
        let starts = self.starts_by_later.range((entry.start, 0)..(entry.end, 0));
        starts.map(|(_, start)| *start)
    }

    pub fn separators_for_all(&self, entries: &Ranges) -> impl Iterator<Item = u64> {
        let entries = entries.iter();
        entries.flat_map(|(start, end)| self.separators_for(*start..*end))
    }

    /// Take the blocks that could have a better separator than when they were added.
    pub fn take_unchecked(&mut self) -> BTreeSet<u64> {
        mem::take(&mut self.unchecked)
    }

    /// All the blocks that a separator can be in.
    pub fn blocks(&self) -> BTreeSet<u64> {
        let parts = self.parts.iter();
        let blocks = parts.filter(|(start, end)| !has_room_for_comment(&(**start..**end)));
        blocks.map(|(start, _)| *start).collect()
    }

    /// Whether two comments would follow each other if a new one started or ended at a position.
    pub fn has_comment_until(&self, end: u64) -> bool {
        start_of_last(&self.parts, end).is_some_and(|start| has_room_for_comment(&(start..end)))
    }

    pub fn has_comment_from(&self, start: u64) -> bool {
        let end = self.parts.get(&start);
        end.is_some_and(|end| has_room_for_comment(&(start..*end)))
    }

    /// Where comments follow each other, which archives can have from elsewhere.
    pub fn adjacent_comments(&self) -> Ranges {
        let comments = self.parts.iter();
        let comments = comments.filter(|(start, end)| {
            has_room_for_comment(&(**start..**end))
                && (self.has_comment_until(**start) || self.has_comment_from(**end))
        });
        join_adjacent(&comments.map(|(start, end)| (*start, *end)).collect())
    }

    /// Add the parts next to outdated ranges to them that have separators for an entry in one of
    /// the ranges.
    pub fn widen_to_separators(&self, ranges: Ranges, outdated: &Ranges) -> Ranges {
        let mut ranges = ranges;
        loop {
            let widened = ranges.iter().map(|(start, end)| {
                let outdated = outdated.range(start..end);
                let separators =
                    outdated.flat_map(|(start, end)| self.separators_for(*start..*end));
                let separators: BTreeSet<_> = separators.collect();
                (
                    self.first_next_to(*start, &separators),
                    self.end_of_last_next_to(*end, &separators),
                )
            });
            let widened = join_adjacent(&widened.collect());
            if widened == ranges {
                return ranges;
            }
            ranges = widened;
        }
    }

    /// Where the first of some separators starts that there are only parts after until a position.
    fn first_next_to(&self, position: u64, separators: &BTreeSet<u64>) -> u64 {
        let mut first = position;
        let mut start = position;
        while separators.range(..start).next().is_some()
            && let Some(before) = start_of_last(&self.parts, start)
        {
            start = before;
            if separators.contains(&start) {
                first = start;
            }
        }
        first
    }

    /// Where the last of some separators ends that there are only parts before from a position on.
    fn end_of_last_next_to(&self, position: u64, separators: &BTreeSet<u64>) -> u64 {
        let mut last_end = position;
        let mut start = position;
        while separators.range(start..).next().is_some()
            && let Some(end) = self.parts.get(&start)
        {
            if separators.contains(&start) {
                last_end = *end;
            }
            start = *end;
        }
        last_end
    }

    /// Add the parts next to ranges to them, up to a comment that it can be one with.
    pub fn widen(&self, ranges: &Ranges) -> Ranges {
        let widened = ranges.iter().map(|(start, end)| {
            let (mut start, mut end) = (*start, *end);
            while let Some(before) = start_of_last(&self.parts, start)
                && start - before < MAX_COMMENT_SIZE
            {
                let is_comment = has_room_for_comment(&(before..start));
                start = before;
                if is_comment {
                    break;
                }
            }
            while let Some(after) = self.parts.get(&end)
                && after - end < MAX_COMMENT_SIZE
            {
                let is_comment = has_room_for_comment(&(end..*after));
                end = *after;
                if is_comment {
                    break;
                }
            }
            (start, end)
        });
        join_adjacent(&widened.collect())
    }
}

/// Divide a range into comments with blocks for separators between them. Those are also needed next
/// to comments that come right before or after the range.
pub fn divide(
    range: Range<u64>,
    is_after_comment: bool,
    is_before_comment: bool,
) -> Vec<Range<u64>> {
    let mut parts = Vec::new();
    let mut start = range.start;
    let mut needs_separator = is_after_comment;
    let end = match is_before_comment && range.end - range.start > BLOCK {
        true => range.end - BLOCK,
        false => range.end,
    };
    while start < end {
        let size = match needs_separator {
            true => BLOCK,
            false => MAX_COMMENT_SIZE.min(end - start),
        };
        parts.push(start..start + size);
        needs_separator = size > BLOCK;
        start += size;
    }
    if end < range.end {
        parts.push(end..range.end);
    }
    parts
}

pub fn has_room_for_comment(range: &Range<u64>) -> bool {
    range.end - range.start >= MIN_COMMENT_SIZE
}

pub fn is_inside(ranges: &Ranges, position: u64) -> bool {
    let range = ranges.range(..=position).next_back();
    range.is_some_and(|(_, end)| position < *end)
}

/// Where the last range before a position starts, if it ends there.
pub fn start_of_last(ranges: &Ranges, end: u64) -> Option<u64> {
    let (start, range_end) = ranges.range(..end).next_back()?;
    (*range_end == end).then_some(*start)
}

/// Join ranges that follow each other or overlap.
pub fn join_adjacent(ranges: &Ranges) -> Ranges {
    let mut joined = Ranges::new();
    for (start, end) in ranges {
        match joined.last_entry() {
            Some(mut last) if last.get() >= start => {
                let end = *last.get().max(end);
                last.insert(end);
            }
            _ => {
                joined.insert(*start, *end);
            }
        }
    }
    joined
}
