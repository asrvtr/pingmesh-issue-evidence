//! The timestamp conversions the vendored `time` module keeps crate-private, exposed as they
//! are, so a caller can turn the four STAMP timestamps into times it can subtract.

use crate::ClockFormat;
use crate::vendored::time::{timestamp_from_parts, timestamp_to_unix_nanos};

/// Encodes Unix `secs` and `nanos` as a 64-bit STAMP timestamp in `format`.
///
/// NTP keeps only the low 32 bits of the seconds, so it wraps at the era rollover (2036-02-07);
/// [`unix_nanos`] puts the era back.
#[must_use]
pub fn wire_timestamp(secs: i64, nanos: u32, format: ClockFormat) -> u64 {
    timestamp_from_parts(secs, nanos, format)
}

/// Decodes a 64-bit STAMP timestamp to Unix nanoseconds.
///
/// The wire format holds 32 bits of seconds, so the era is taken to be the one nearest
/// `reference_unix_seconds`, within about 68 years either side: pass the local clock. A PTP
/// timestamp whose nanoseconds field is a billion or more is not valid and returns `None`.
#[must_use]
pub fn unix_nanos(wire: u64, format: ClockFormat, reference_unix_seconds: i64) -> Option<i128> {
    timestamp_to_unix_nanos(wire, format, reference_unix_seconds)
}
