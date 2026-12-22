//! Explicit conversions from Hermes timestamp encodings to epoch milliseconds.

use jiff::Timestamp;
use thiserror::Error;

/// A timestamp cannot be represented as signed epoch milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TimeError {
    /// A floating-point timestamp was infinite or NaN.
    #[error("timestamp must be finite")]
    NonFinite,
    /// The converted timestamp exceeds the signed 64-bit range.
    #[error("timestamp is outside the millisecond range")]
    OutOfRange,
    /// The string was not an accepted ISO datetime.
    #[error("invalid ISO timestamp")]
    InvalidIso,
}

/// Convert REAL epoch seconds, truncating sub-millisecond fractions toward zero.
pub fn real_seconds_to_millis(seconds: f64) -> Result<i64, TimeError> {
    if !seconds.is_finite() {
        return Err(TimeError::NonFinite);
    }
    let millis = (seconds * 1000.0).trunc();
    // i64::MAX rounds up to 2^63 in f64, so the upper bound must be exclusive.
    if millis < i64::MIN as f64 || millis >= -(i64::MIN as f64) {
        return Err(TimeError::OutOfRange);
    }
    Ok(millis as i64)
}

/// Convert integer epoch seconds with checked multiplication.
pub fn seconds_to_millis(seconds: i64) -> Result<i64, TimeError> {
    seconds.checked_mul(1000).ok_or(TimeError::OutOfRange)
}

/// Preserve a timestamp already encoded as epoch milliseconds.
pub fn millis_to_millis(millis: i64) -> i64 {
    millis
}

/// Parse RFC 3339 offsets or a timezone-free ISO datetime interpreted as UTC.
pub fn iso_to_millis(timestamp: &str) -> Result<i64, TimeError> {
    let parsed = timestamp
        .parse::<Timestamp>()
        .or_else(|_| {
            // A timezone-free Hermes record is UTC. Appending Z keeps an
            // invalid explicit offset from being discarded by a civil parser.
            format!("{timestamp}Z").parse::<Timestamp>()
        })
        .map_err(|_| TimeError::InvalidIso)?;
    // Round toward the preceding millisecond, including before 1970.
    i64::try_from(parsed.as_nanosecond().div_euclid(1_000_000)).map_err(|_| TimeError::OutOfRange)
}
