use std::iter;
use std::time::Duration;

/// Read the time from a pax record like `1700000000.123456789`, unless a header can't have it.
pub fn time_of_record(time: &[u8]) -> Option<Duration> {
    let time = std::str::from_utf8(time).ok()?;
    let (seconds, fraction) = time.split_once('.').unwrap_or((time, ""));
    let digits = fraction.chars().chain(iter::repeat('0')).take(9);
    let nanoseconds = digits.collect::<String>().parse().unwrap_or(0);
    Some(Duration::new(seconds.parse().ok()?, nanoseconds))
}
