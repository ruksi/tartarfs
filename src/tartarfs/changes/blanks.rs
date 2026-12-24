use super::entry::MAX_COMMENT_SIZE;
use std::collections::BTreeMap;
use std::ops::Range;

/// How many comments can follow each other. Python calls itself for every one of them, and gives up
/// at about 330, or earlier if the program is deep in calls already.
const MOST_COMMENTS: usize = 100;

/// How many comments there are between separators, so that more can follow the last ones.
const COMMENTS_AT_ONCE: usize = MOST_COMMENTS / 2;

/// Where ranges end by where they start.
pub type Ranges = BTreeMap<u64, u64>;

/// The parts of an archive that have nothing for anyone: comments that erased entries have become,
/// and separators between them, which are older versions of entries that come later.
#[derive(Default)]
pub struct Blanks {
    parts: Ranges,
    separators: BTreeMap<u64, Later>, // by where they start
}

/// What a separator is an older version of.
#[derive(Copy, Clone)]
pub struct Later {
    pub header: u64,
    pub is_temporary: bool,
}

impl Blanks {
    pub fn add_comment(&mut self, range: Range<u64>) {
        self.parts.insert(range.start, range.end);
    }

    pub fn add_separator(&mut self, range: Range<u64>, later: Later) {
        self.parts.insert(range.start, range.end);
        self.separators.insert(range.start, later);
    }

    /// Have other parts in some ranges. Return the ones that were there.
    pub fn replace(&mut self, ranges: &Ranges, blanks: Blanks) -> Blanks {
        let mut old = Blanks::default();
        for (start, end) in ranges {
            let parts = self.parts.extract_if(start..end, |_, _| true);
            old.parts.extend(parts);
            let separators = self.separators.extract_if(start..end, |_, _| true);
            old.separators.extend(separators);
        }
        self.parts.extend(blanks.parts);
        self.separators.extend(blanks.separators);
        old
    }

    pub fn cut(&mut self, end: u64) {
        self.parts.split_off(&end);
        self.separators.split_off(&end);
    }

    pub fn parts(&self) -> &Ranges {
        &self.parts
    }

    /// The parts that follow each other as one.
    pub fn gaps(&self) -> Ranges {
        join_adjacent(self.parts.iter())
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

    pub fn has_separators(&self) -> bool {
        !self.separators.is_empty()
    }

    pub fn is_in_separator(&self, position: u64) -> bool {
        let part = self.parts.range(..=position).next_back();
        part.is_some_and(|(start, end)| position < *end && self.separators.contains_key(start))
    }

    /// Add the gaps next to outdated ranges to them, where there would otherwise be too many
    /// comments after each other, or separators without the later version.
    pub fn widen(&self, outdated: Ranges) -> Ranges {
        let mut all = self.parts.clone();
        all.extend(&outdated);
        let mut widened = Ranges::new();
        for (start, end) in join_adjacent(all.iter()) {
            let mut inside = outdated.range(start..end).peekable();
            if inside.peek().is_none() {
                continue;
            }
            let mut separators = self.separators.range(start..end);
            let is_later_inside = separators.any(|(_, later)| (start..end).contains(&later.header));
            if is_later_inside || self.is_long(all.range(start..end)) {
                widened.insert(start, end);
            } else {
                widened.extend(inside);
            }
        }
        widened
    }

    /// Whether some parts of a gap have too many comments after each other. Those that are too
    /// large for one comment count as if they were divided already.
    fn is_long<'a>(&self, parts: impl Iterator<Item = (&'a u64, &'a u64)>) -> bool {
        let mut count = 0;
        for (start, end) in parts {
            if self.separators.contains_key(start) {
                count = 0;
                continue;
            }
            let more = divide(*start..*end, None).len();
            if count + more.min(COMMENTS_AT_ONCE) > MOST_COMMENTS {
                return true;
            }
            count = match more <= COMMENTS_AT_ONCE {
                true => count + more,
                false => COMMENTS_AT_ONCE,
            };
        }
        false
    }

    /// The gaps with separators that are older versions of something in some ranges.
    pub fn gaps_before(&self, later: &Ranges) -> Ranges {
        let gaps = self.gaps();
        let separators = self.separators.iter();
        separators
            .filter(|(_, separator)| is_inside(later, separator.header))
            .filter_map(|(start, _)| gaps.range(..=start).next_back())
            .map(|(start, end)| (*start, *end))
            .collect()
    }

    /// The gaps with too many comments after each other or with temporary separators.
    pub fn unfinished_gaps(&self) -> Vec<Unfinished> {
        if self.parts.len() <= MOST_COMMENTS && self.separators.is_empty() {
            return Vec::new();
        }
        let unfinished = self.gaps().into_iter().filter_map(|(start, end)| {
            let mut separators = self.separators.range(start..end);
            let is_long = self.is_long(self.parts.range(start..end));
            if !is_long && !separators.any(|(_, later)| later.is_temporary) {
                return None;
            }
            let count = self.parts.range(start..end).count();
            Some(Unfinished {
                gap: start..end,
                is_long,
                can_merge: is_long && count > divide(start..end, None).len(),
            })
        });
        unfinished.collect()
    }
}

/// A gap that should be written again.
pub struct Unfinished {
    pub gap: Range<u64>,
    pub is_long: bool,
    pub can_merge: bool, // so that it takes fewer comments
}

/// Divide a range into comments, and separators if there are too many. Return which is which.
pub fn divide(range: Range<u64>, separator_size: Option<u64>) -> Vec<(Range<u64>, bool)> {
    let mut parts = Vec::new();
    let mut start = range.start;
    while start < range.end {
        let is_after_many = parts.len() % (COMMENTS_AT_ONCE + 1) == COMMENTS_AT_ONCE;
        let separator_size =
            separator_size.filter(|size| is_after_many && start + size < range.end);
        let end = range
            .end
            .min(start + separator_size.unwrap_or(MAX_COMMENT_SIZE));
        parts.push((start..end, separator_size.is_some()));
        start = end;
    }
    parts
}

/// Whether a range takes more comments than there should be without separators.
pub fn needs_separators(range: &Range<u64>) -> bool {
    range.end - range.start > COMMENTS_AT_ONCE as u64 * MAX_COMMENT_SIZE
}

pub fn is_inside(ranges: &Ranges, position: u64) -> bool {
    let range = ranges.range(..=position).next_back();
    range.is_some_and(|(_, end)| position < *end)
}

/// Join ranges that follow each other or overlap.
pub fn join_adjacent<'a>(ranges: impl Iterator<Item = (&'a u64, &'a u64)>) -> Ranges {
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
