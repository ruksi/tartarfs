use std::iter;
use std::time::Duration;
use tar::{EntryType, Header};

/// How many octal digits each of the two fields for a device number has.
const FIELD_DIGITS: usize = 7;
const FIELD_BITS: u32 = 3 * FIELD_DIGITS as u32;
const FIELD_MASK: u64 = (1 << FIELD_BITS) - 1;

const NANOSECOND_BITS: u32 = 30;
const NANOSECOND_MASK: u64 = (1 << NANOSECOND_BITS) - 1;

/// How many bits of the seconds are with the nanoseconds, which other programs don't update when
/// they change the seconds.
const SECOND_BITS: u32 = 2 * FIELD_BITS - NANOSECOND_BITS - 1;

/// What tells nanoseconds from the number of a device, as Linux has none that large.
const MARK: u64 = 1 << SECOND_BITS;

/// Set the time in a header, with the nanoseconds in the fields for device numbers.
///
/// Programs only read those for devices and pipes. Other places aren't as good: Perl's
/// `Archive::Tar` wants the end of the header to be empty, and RubyGems the fields of GNU tar.
pub fn set_exact_mtime(header: &mut Header, mtime: Duration) {
    header.set_mtime(mtime.as_secs());
    let nanoseconds = u64::from(mtime.subsec_nanos());
    let encoded = (mark_with(mtime.as_secs()) << NANOSECOND_BITS) | nanoseconds;
    let (major, minor) = (encoded >> FIELD_BITS, encoded & FIELD_MASK);
    // the oldest format has no such fields, so it keeps whole seconds
    let _ = header.set_device_major(major as u32);
    let _ = header.set_device_minor(minor as u32);
}

/// Get the time from a header, if it's one with nanoseconds that are still right.
pub fn exact_mtime(header: &Header) -> Option<Duration> {
    if let EntryType::Char | EntryType::Block | EntryType::Fifo = header.entry_type() {
        return None;
    }
    // parsing them with the tar crate is slow when they are empty, which they usually are
    let ustar = header.as_ustar().map(|h| [h.dev_major, h.dev_minor]);
    let fields = ustar.or_else(|| header.as_gnu().map(|h| [h.dev_major, h.dev_minor]))?;
    let mut digits = fields.iter().flat_map(|field| &field[..FIELD_DIGITS]);
    let encoded = digits.try_fold(0, |number, digit| {
        let digit = digit.checked_sub(b'0').filter(|digit| *digit < 8)?;
        Some((number << 3) | u64::from(digit))
    })?;
    let seconds = header.mtime().ok()?;
    let nanoseconds = (encoded & NANOSECOND_MASK) as u32;
    let is_right = encoded >> NANOSECOND_BITS == mark_with(seconds) && nanoseconds < 1_000_000_000;
    is_right.then(|| Duration::new(seconds, nanoseconds))
}

/// Get the time from a header, which can be in whole seconds.
pub fn mtime_of_header(header: &Header) -> Option<Duration> {
    let rounded = || header.mtime().ok().map(Duration::from_secs);
    exact_mtime(header).or_else(rounded)
}

fn mark_with(seconds: u64) -> u64 {
    MARK | (seconds & (MARK - 1))
}

/// Read the time from a pax record like `1700000000.123456789`, unless a header can't have it.
pub fn time_of_record(time: &[u8]) -> Option<Duration> {
    let time = std::str::from_utf8(time).ok()?;
    let (seconds, fraction) = time.split_once('.').unwrap_or((time, ""));
    let digits = fraction.chars().chain(iter::repeat('0')).take(9);
    let nanoseconds = digits.collect::<String>().parse().unwrap_or(0);
    Some(Duration::new(seconds.parse().ok()?, nanoseconds))
}
