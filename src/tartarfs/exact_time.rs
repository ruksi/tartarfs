use std::iter;
use std::time::{Duration, SystemTime};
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

/// What a negative number starts with in a header. GNU tar has those for times before 1970, but the
/// tar crate would read them as large positive ones.
const NEGATIVE: [u8; 4] = [0xff; 4];

/// Set the time in a header, with the nanoseconds in the fields for device numbers.
///
/// Programs only read those for devices and pipes. Other places aren't as good: Perl's
/// `Archive::Tar` wants the end of the header to be empty, and RubyGems the fields of GNU tar.
pub fn set_exact_mtime(header: &mut Header, mtime: SystemTime) {
    let (seconds, nanoseconds) = split(mtime);
    set_seconds(header, seconds);
    let encoded = (mark_with(seconds) << NANOSECOND_BITS) | u64::from(nanoseconds);
    let (major, minor) = (encoded >> FIELD_BITS, encoded & FIELD_MASK);
    // the oldest format has no such fields, so it keeps whole seconds
    let _ = header.set_device_major(major as u32);
    let _ = header.set_device_minor(minor as u32);
}

/// Get the time from a header, if it's one with nanoseconds that are still right.
pub fn exact_mtime(header: &Header) -> Option<SystemTime> {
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
    let seconds = seconds_of(header)?;
    let nanoseconds = (encoded & NANOSECOND_MASK) as u32;
    let is_right = encoded >> NANOSECOND_BITS == mark_with(seconds) && nanoseconds < 1_000_000_000;
    join(seconds, nanoseconds).filter(|_| is_right)
}

/// Get the time from a header, which can be in whole seconds.
pub fn mtime_of_header(header: &Header) -> Option<SystemTime> {
    exact_mtime(header).or_else(|| join(seconds_of(header)?, 0))
}

/// Whether the time in a header is another one in whole seconds, which some programs round up.
pub fn has_rounded_mtime(header: &Header, mtime: SystemTime) -> bool {
    let (seconds, _) = split(mtime);
    let rest = seconds_of(header).and_then(|rounded| rounded.checked_sub(seconds));
    matches!(rest, Some(0 | 1))
}

fn seconds_of(header: &Header) -> Option<i64> {
    match header.as_old().mtime.split_last_chunk() {
        Some((start, number)) if start == NEGATIVE => Some(i64::from_be_bytes(*number)),
        _ => header.mtime().ok()?.try_into().ok(),
    }
}

fn set_seconds(header: &mut Header, seconds: i64) {
    match u64::try_from(seconds) {
        Ok(seconds) => header.set_mtime(seconds),
        Err(_) => {
            let (start, number) = header.as_old_mut().mtime.split_at_mut(NEGATIVE.len());
            start.copy_from_slice(&NEGATIVE);
            number.copy_from_slice(&seconds.to_be_bytes());
        }
    }
}

fn mark_with(seconds: i64) -> u64 {
    MARK | (seconds as u64 & (MARK - 1))
}

/// Split a time into whole seconds since 1970, which are rounded down, and nanoseconds.
fn split(time: SystemTime) -> (i64, u32) {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(after) => (after.as_secs() as i64, after.subsec_nanos()),
        Err(error) => {
            let before = error.duration();
            let seconds = 0i64.wrapping_sub_unsigned(before.as_secs());
            match before.subsec_nanos() {
                0 => (seconds, 0),
                nanoseconds => (seconds - 1, 1_000_000_000 - nanoseconds),
            }
        }
    }
}

fn join(seconds: i64, nanoseconds: u32) -> Option<SystemTime> {
    let distance = Duration::from_secs(seconds.unsigned_abs());
    let whole = match seconds < 0 {
        true => SystemTime::UNIX_EPOCH.checked_sub(distance),
        false => SystemTime::UNIX_EPOCH.checked_add(distance),
    };
    whole?.checked_add(Duration::from_nanos(nanoseconds.into()))
}

/// Write a time the way that pax records have it.
pub fn record_of_time(time: SystemTime) -> String {
    let (sign, distance) = match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(after) => ("", after),
        Err(error) => ("-", error.duration()),
    };
    let (seconds, nanoseconds) = (distance.as_secs(), distance.subsec_nanos());
    format!("{sign}{seconds}.{nanoseconds:09}")
}

/// Read the time from a pax record like `1700000000.123456789`, or `-0.5` for one before 1970.
pub fn time_of_record(time: &[u8]) -> Option<SystemTime> {
    let time = std::str::from_utf8(time).ok()?;
    let before = time.strip_prefix('-');
    let time = before.unwrap_or(time);
    let (seconds, fraction) = time.split_once('.').unwrap_or((time, ""));
    let digits = fraction.chars().chain(iter::repeat('0')).take(9);
    let nanoseconds = digits.collect::<String>().parse().unwrap_or(0);
    let distance = Duration::new(seconds.parse().ok()?, nanoseconds);
    match before {
        Some(_) => SystemTime::UNIX_EPOCH.checked_sub(distance),
        None => SystemTime::UNIX_EPOCH.checked_add(distance),
    }
}
