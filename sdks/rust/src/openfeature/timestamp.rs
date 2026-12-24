//! Lightweight UTC timestamp newtype with RFC 3339 formatting and parsing.
//!
//! Avoids leaking external date/time crates (`time`, `chrono`) into the public API
//! while providing exact second + nanosecond precision and conversions from
//! [`std::time::SystemTime`].

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

const NANOS_PER_SEC: u32 = 1_000_000_000;
const NANOS_PER_MILLI: u32 = 1_000_000;
const SECS_PER_DAY: i64 = 86_400;
const SECS_PER_HOUR: i64 = 3_600;
const SECS_PER_MINUTE: i64 = 60;
/// Maximum absolute ECMAScript `Date` timestamp in whole seconds (`8.64e15 ms / 1000`).
const MAX_JS_DATE_SECS: i64 = 8_640_000_000_000;
/// Minimum ECMAScript `Date` timestamp in whole seconds (`-8.64e15 ms / 1000`).
const MIN_JS_DATE_SECS: i64 = -MAX_JS_DATE_SECS;

/// Fixed-capacity stack buffer holding an ECMAScript `Date.prototype.toISOString()` string.
///
/// Capacity of 40 ASCII bytes accommodates the entire `i64` second range
/// (`-292277022657-01-27T08:29:52.000Z` is 33 bytes).
pub(crate) struct JsIsoBuf {
    bytes: [u8; 40],
    len: usize,
}

impl JsIsoBuf {
    const fn new() -> Self {
        Self {
            bytes: [0; 40],
            len: 0,
        }
    }

    fn push_byte(&mut self, byte: u8) {
        if let Some(slot) = self.bytes.get_mut(self.len) {
            *slot = byte;
            self.len += 1;
        }
    }

    fn push_u32_padded(&mut self, mut value: u32, width: usize) {
        let mut digits = [b'0'; 10];
        let mut count = 0_usize;
        while value > 0 {
            let d = u8::try_from(value % 10).unwrap_or(0);
            if let Some(slot) = digits.get_mut(count) {
                *slot = b'0' + d;
                count += 1;
            }
            value /= 10;
        }
        for _ in count..width {
            self.push_byte(b'0');
        }
        for idx in (0..count).rev() {
            if let Some(&b) = digits.get(idx) {
                self.push_byte(b);
            }
        }
    }

    fn push_u64_padded(&mut self, mut value: u64, min_width: usize) {
        let mut digits = [b'0'; 20];
        let mut count = 0_usize;
        while value > 0 {
            let d = u8::try_from(value % 10).unwrap_or(0);
            if let Some(slot) = digits.get_mut(count) {
                *slot = b'0' + d;
                count += 1;
            }
            value /= 10;
        }
        for _ in count..min_width {
            self.push_byte(b'0');
        }
        for idx in (0..count).rev() {
            if let Some(&b) = digits.get(idx) {
                self.push_byte(b);
            }
        }
    }

    /// Borrows the formatted ASCII timestamp string without allocating.
    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        self.bytes
            .get(..self.len)
            .and_then(|slice| std::str::from_utf8(slice).ok())
            .unwrap_or("")
    }
}

/// Error returned when constructing or parsing a [`Timestamp`] fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimestampError {
    message: Cow<'static, str>,
}

impl TimestampError {
    fn new(message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Returns the human-readable error description.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for TimestampError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TimestampError {}

/// A UTC timestamp represented as seconds since the Unix epoch plus subsecond nanoseconds.
///
/// Negative `seconds` represent instants prior to `1970-01-01T00:00:00Z`.
/// `nanos` is always strictly less than `1_000_000_000` and always adds forward
/// from `seconds` (so `-1` second + `500_000_000` nanos represents `-0.5s`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Timestamp {
    seconds: i64,
    nanos: u32,
}

impl Timestamp {
    /// The Unix epoch (`1970-01-01T00:00:00Z`).
    pub const UNIX_EPOCH: Self = Self {
        seconds: 0,
        nanos: 0,
    };

    /// Creates a new [`Timestamp`] from Unix epoch seconds and subsecond nanoseconds.
    ///
    /// # Errors
    ///
    /// Returns [`TimestampError`] if `nanos >= 1_000_000_000`.
    pub const fn new(seconds: i64, nanos: u32) -> Result<Self, TimestampError> {
        if nanos >= NANOS_PER_SEC {
            return Err(TimestampError {
                message: Cow::Borrowed("nanoseconds must be less than 1_000_000_000"),
            });
        }
        Ok(Self { seconds, nanos })
    }

    /// Creates a new [`Timestamp`] from whole Unix epoch seconds (`nanos = 0`).
    #[must_use]
    pub const fn from_unix_seconds(seconds: i64) -> Self {
        Self { seconds, nanos: 0 }
    }

    /// Returns whole seconds since (or before) the Unix epoch.
    #[must_use]
    pub const fn seconds(&self) -> i64 {
        self.seconds
    }

    /// Returns the subsecond nanoseconds component (`0..1_000_000_000`).
    #[must_use]
    pub const fn nanos(&self) -> u32 {
        self.nanos
    }

    /// Returns `true` if this timestamp (floored to whole milliseconds via
    /// `nanos / 1_000_000`) falls within the valid ECMAScript `Date` range
    /// (`[-8_640_000_000_000_000, +8_640_000_000_000_000]` milliseconds since the
    /// Unix epoch).
    ///
    /// Because `nanos` always adds forward from `seconds`, sub-millisecond nanoseconds
    /// are floored toward `−∞` (matching UTC wall-clock millisecond truncation rather
    /// than ECMAScript `TimeClip`'s truncation-toward-zero for negative sub-millisecond
    /// instants).
    #[must_use]
    pub const fn is_valid_js_date(&self) -> bool {
        self.seconds >= MIN_JS_DATE_SECS
            && (self.seconds < MAX_JS_DATE_SECS
                || (self.seconds == MAX_JS_DATE_SECS && self.nanos < NANOS_PER_MILLI))
    }

    /// Formats this timestamp as an RFC 3339 UTC string (for example,
    /// `2026-01-02T03:04:05Z` or `2026-01-02T03:04:05.123Z`).
    ///
    /// Standard 4-digit years (`0000..=9999`) use canonical RFC 3339 formatting;
    /// timestamps outside that range use signed/expanded ISO 8601 years
    /// (`-YYYY` or `YYYYY+`) that round-trip cleanly through [`Timestamp::parse_rfc3339`].
    #[must_use]
    pub fn to_rfc3339(&self) -> String {
        let days = self.seconds.div_euclid(SECS_PER_DAY);
        let secs_of_day = self.seconds.rem_euclid(SECS_PER_DAY);

        let (year, month, day) = civil_from_days(days);
        let hour = secs_of_day / SECS_PER_HOUR;
        let minute = (secs_of_day % SECS_PER_HOUR) / SECS_PER_MINUTE;
        let second = secs_of_day % SECS_PER_MINUTE;

        let year_str = if year < 0 {
            format!("-{:04}", year.unsigned_abs())
        } else {
            format!("{year:04}")
        };

        if self.nanos == 0 {
            format!("{year_str}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
        } else {
            let mut frac = format!("{:09}", self.nanos);
            while frac.ends_with('0') {
                frac.pop();
            }
            format!("{year_str}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{frac}Z")
        }
    }

    /// Formats this timestamp onto a stack buffer matching JavaScript
    /// `Date.prototype.toISOString()` with zero heap allocations:
    ///
    /// - Years `0..=9999`: `YYYY-MM-DDTHH:mm:ss.sssZ`
    /// - Years `< 0` or `> 9999`: `±YYYYYY-MM-DDTHH:mm:ss.sssZ`
    ///
    /// Sub-millisecond nanoseconds are floored toward `−∞` (`nanos / 1_000_000`)
    /// so every pre-epoch and post-epoch instant truncates its UTC sub-millisecond
    /// fractional digits identically to wall-clock millisecond formatting.
    #[must_use]
    pub(crate) fn format_js_iso_stack(&self) -> JsIsoBuf {
        let days = self.seconds.div_euclid(SECS_PER_DAY);
        let secs_of_day = self.seconds.rem_euclid(SECS_PER_DAY);

        let (year, month, day) = civil_from_days(days);
        let hour = u32::try_from(secs_of_day / SECS_PER_HOUR).unwrap_or(0);
        let minute = u32::try_from((secs_of_day % SECS_PER_HOUR) / SECS_PER_MINUTE).unwrap_or(0);
        let second = u32::try_from(secs_of_day % SECS_PER_MINUTE).unwrap_or(0);
        let millis = self.nanos / 1_000_000;

        let mut buf = JsIsoBuf::new();
        if year < 0 {
            buf.push_byte(b'-');
            buf.push_u64_padded(year.unsigned_abs(), 6);
        } else if year > 9_999 {
            buf.push_byte(b'+');
            buf.push_u64_padded(year.unsigned_abs(), 6);
        } else {
            buf.push_u64_padded(year.unsigned_abs(), 4);
        }
        buf.push_byte(b'-');
        buf.push_u32_padded(month, 2);
        buf.push_byte(b'-');
        buf.push_u32_padded(day, 2);
        buf.push_byte(b'T');
        buf.push_u32_padded(hour, 2);
        buf.push_byte(b':');
        buf.push_u32_padded(minute, 2);
        buf.push_byte(b':');
        buf.push_u32_padded(second, 2);
        buf.push_byte(b'.');
        buf.push_u32_padded(millis, 3);
        buf.push_byte(b'Z');
        buf
    }

    /// Formats this timestamp identically to JavaScript `Date.prototype.toISOString()`.
    ///
    /// Always emits 3 millisecond digits (`YYYY-MM-DDTHH:mm:ss.sssZ` for years
    /// `0..=9999`, or `±YYYYYY-MM-DDTHH:mm:ss.sssZ` for extended years), flooring
    /// sub-millisecond nanoseconds toward `−∞` (`nanos / 1_000_000`).
    #[must_use]
    pub fn to_js_iso_string(&self) -> String {
        self.format_js_iso_stack().as_str().to_owned()
    }

    /// Parses an RFC 3339 timestamp string into a UTC [`Timestamp`].
    ///
    /// Supports standard 4-digit years (`0000..=9999`), signed/expanded ISO 8601
    /// years (`-YYYY` / `±YYYYY+`) for round-trip compatibility with
    /// [`Timestamp::to_rfc3339`], `Z`/`z` or numeric `±HH:MM` timezone offsets,
    /// `T`/`t`/space date-time separators, and optional fractional seconds.
    ///
    /// # Errors
    ///
    /// Returns [`TimestampError`] if `input` is not a valid RFC 3339 timestamp.
    pub fn parse_rfc3339(input: &str) -> Result<Self, TimestampError> {
        let bytes = input.as_bytes();
        // Minimum length: YYYY-MM-DDTHH:MM:SSZ (20 bytes)
        if bytes.len() < 20 {
            return Err(TimestampError::new("invalid RFC 3339 timestamp: too short"));
        }

        let (year, pos) = parse_year_i64(bytes)?;
        expect_byte(bytes, pos, b'-')?;
        let month = parse_digits_u32(bytes, pos + 1, 2, "month")?;
        expect_byte(bytes, pos + 3, b'-')?;
        let day = parse_digits_u32(bytes, pos + 4, 2, "day")?;

        let sep = bytes
            .get(pos + 6)
            .copied()
            .ok_or_else(|| TimestampError::new("missing date-time separator"))?;
        if sep != b'T' && sep != b't' && sep != b' ' {
            return Err(TimestampError::new("invalid RFC 3339 date-time separator"));
        }

        let hour = parse_digits_u32(bytes, pos + 7, 2, "hour")?;
        expect_byte(bytes, pos + 9, b':')?;
        let minute = parse_digits_u32(bytes, pos + 10, 2, "minute")?;
        expect_byte(bytes, pos + 12, b':')?;
        let second = parse_digits_u32(bytes, pos + 13, 2, "second")?;

        validate_date_time(year, month, day, hour, minute, second)?;

        let mut pos = pos + 15;
        let nanos = if bytes.get(pos) == Some(&b'.') {
            pos += 1;
            let frac_start = pos;
            let mut value: u32 = 0;
            let mut digits: u32 = 0;
            while let Some(&b) = bytes.get(pos) {
                if !b.is_ascii_digit() {
                    break;
                }
                if digits < 9 {
                    value = value * 10 + u32::from(b - b'0');
                    digits += 1;
                }
                pos += 1;
            }
            if pos == frac_start {
                return Err(TimestampError::new(
                    "expected fractional digits after '.' in RFC 3339 timestamp",
                ));
            }
            while digits < 9 {
                value *= 10;
                digits += 1;
            }
            value
        } else {
            0
        };

        let tz_offset_secs = parse_tz_offset(bytes, pos)?;

        let days = days_from_civil(year, month, day)
            .ok_or_else(|| TimestampError::new("timestamp year out of i64 range"))?;
        let time_secs = i64::from(hour) * SECS_PER_HOUR
            + i64::from(minute) * SECS_PER_MINUTE
            + i64::from(second);

        let local_secs = days
            .checked_mul(SECS_PER_DAY)
            .and_then(|d| d.checked_add(time_secs))
            .ok_or_else(|| TimestampError::new("timestamp out of i64 range"))?;
        let utc_secs = local_secs
            .checked_sub(tz_offset_secs)
            .ok_or_else(|| TimestampError::new("timestamp out of i64 range"))?;

        Ok(Self {
            seconds: utc_secs,
            nanos,
        })
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_rfc3339())
    }
}

impl FromStr for Timestamp {
    type Err = TimestampError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_rfc3339(s)
    }
}

impl From<SystemTime> for Timestamp {
    fn from(time: SystemTime) -> Self {
        match time.duration_since(UNIX_EPOCH) {
            Ok(dur) => {
                let seconds = i64::try_from(dur.as_secs()).unwrap_or(i64::MAX);
                Self {
                    seconds,
                    nanos: dur.subsec_nanos(),
                }
            }
            Err(err) => {
                let dur = err.duration();
                let whole_secs = i64::try_from(dur.as_secs()).unwrap_or(i64::MAX);
                let sub_nanos = dur.subsec_nanos();
                if sub_nanos == 0 {
                    Self {
                        seconds: whole_secs.saturating_neg(),
                        nanos: 0,
                    }
                } else {
                    Self {
                        seconds: whole_secs.saturating_neg().saturating_sub(1),
                        nanos: NANOS_PER_SEC - sub_nanos,
                    }
                }
            }
        }
    }
}

impl TryFrom<Timestamp> for SystemTime {
    type Error = TimestampError;

    fn try_from(ts: Timestamp) -> Result<Self, Self::Error> {
        if ts.seconds >= 0 {
            let secs = u64::try_from(ts.seconds)
                .map_err(|_| TimestampError::new("negative timestamp conversion overflow"))?;
            UNIX_EPOCH
                .checked_add(Duration::new(secs, ts.nanos))
                .ok_or_else(|| TimestampError::new("timestamp exceeds SystemTime range"))
        } else if ts.nanos == 0 {
            let secs = ts.seconds.unsigned_abs();
            UNIX_EPOCH
                .checked_sub(Duration::from_secs(secs))
                .ok_or_else(|| TimestampError::new("timestamp precedes SystemTime range"))
        } else {
            let secs = ts.seconds.saturating_add(1).unsigned_abs();
            let sub = NANOS_PER_SEC - ts.nanos;
            UNIX_EPOCH
                .checked_sub(Duration::new(secs, sub))
                .ok_or_else(|| TimestampError::new("timestamp precedes SystemTime range"))
        }
    }
}

impl Serialize for Timestamp {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_rfc3339())
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse_rfc3339(&raw).map_err(de::Error::custom)
    }
}

fn expect_byte(bytes: &[u8], idx: usize, expected: u8) -> Result<(), TimestampError> {
    match bytes.get(idx) {
        Some(&b) if b == expected => Ok(()),
        _ => Err(TimestampError::new(format!(
            "invalid RFC 3339 timestamp: expected '{}' at index {idx}",
            char::from(expected)
        ))),
    }
}

fn parse_digits_u32(
    bytes: &[u8],
    start: usize,
    len: usize,
    field: &str,
) -> Result<u32, TimestampError> {
    let slice = bytes
        .get(start..start + len)
        .ok_or_else(|| TimestampError::new(format!("missing {field} digits")))?;
    let mut acc: u32 = 0;
    for &b in slice {
        if !b.is_ascii_digit() {
            return Err(TimestampError::new(format!(
                "invalid non-digit byte in {field}"
            )));
        }
        acc = acc * 10 + u32::from(b - b'0');
    }
    Ok(acc)
}

fn parse_year_i64(bytes: &[u8]) -> Result<(i64, usize), TimestampError> {
    let mut pos = 0;
    let negative = match bytes.first().copied() {
        Some(b'-') => {
            pos = 1;
            true
        }
        Some(b'+') => {
            pos = 1;
            false
        }
        _ => false,
    };

    let digit_start = pos;
    let mut acc: i64 = 0;
    while let Some(&b) = bytes.get(pos) {
        if !b.is_ascii_digit() {
            break;
        }
        let digit = i64::from(b - b'0');
        acc = acc
            .checked_mul(10)
            .and_then(|v| v.checked_add(digit))
            .ok_or_else(|| TimestampError::new("year out of i64 range"))?;
        pos += 1;
    }

    if pos - digit_start < 4 {
        return Err(TimestampError::new(
            "invalid RFC 3339 timestamp: year must have at least 4 digits",
        ));
    }

    let year = if negative {
        if acc == 0 {
            return Err(TimestampError::new(
                "invalid RFC 3339 timestamp: negative zero year",
            ));
        }
        acc.checked_neg()
            .ok_or_else(|| TimestampError::new("year out of i64 range"))?
    } else {
        acc
    };

    Ok((year, pos))
}

fn parse_tz_offset(bytes: &[u8], pos: usize) -> Result<i64, TimestampError> {
    let Some(&sign_byte) = bytes.get(pos) else {
        return Err(TimestampError::new(
            "missing timezone designator in RFC 3339 timestamp",
        ));
    };
    match sign_byte {
        b'Z' | b'z' => {
            if pos + 1 != bytes.len() {
                return Err(TimestampError::new(
                    "unexpected trailing characters in RFC 3339 timestamp",
                ));
            }
            Ok(0)
        }
        b'+' | b'-' => {
            if pos + 6 != bytes.len() {
                return Err(TimestampError::new(
                    "invalid timezone offset length in RFC 3339 timestamp",
                ));
            }
            let tz_hour = parse_digits_u32(bytes, pos + 1, 2, "timezone hour")?;
            expect_byte(bytes, pos + 3, b':')?;
            let tz_min = parse_digits_u32(bytes, pos + 4, 2, "timezone minute")?;
            if tz_hour > 23 || tz_min > 59 {
                return Err(TimestampError::new(
                    "timezone offset out of range in RFC 3339 timestamp",
                ));
            }
            let offset = i64::from(tz_hour) * SECS_PER_HOUR + i64::from(tz_min) * SECS_PER_MINUTE;
            if sign_byte == b'-' {
                Ok(-offset)
            } else {
                Ok(offset)
            }
        }
        _ => Err(TimestampError::new(
            "invalid timezone designator in RFC 3339 timestamp",
        )),
    }
}

fn validate_date_time(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Result<(), TimestampError> {
    if !(1..=12).contains(&month) {
        return Err(TimestampError::new(format!("month {month} out of range")));
    }
    let max_day = days_in_month(year, month);
    if day < 1 || day > max_day {
        return Err(TimestampError::new(format!(
            "day {day} out of range for {year:04}-{month:02}"
        )));
    }
    if hour > 23 {
        return Err(TimestampError::new(format!("hour {hour} out of range")));
    }
    if minute > 59 {
        return Err(TimestampError::new(format!("minute {minute} out of range")));
    }
    if second > 59 {
        return Err(TimestampError::new(format!("second {second} out of range")));
    }
    Ok(())
}

const fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

const fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
const fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    // Reject years far outside `i64` second range before multiplying so arithmetic cannot overflow.
    if year < -300_000_000_000 || year > 300_000_000_000 {
        return None;
    }
    let adjusted_year = if month <= 2 { year - 1 } else { year };
    let era = if adjusted_year >= 0 {
        adjusted_year
    } else {
        adjusted_year - 399
    } / 400;
    let year_of_era = adjusted_year - era * 400;
    let month_i64 = month as i64;
    let day_of_year =
        (153 * (if month_i64 > 2 {
            month_i64 - 3
        } else {
            month_i64 + 9
        }) + 2)
            / 5
            + (day as i64)
            - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146_097 + day_of_era - 719_468)
}

/// Howard Hinnant's days-to-civil algorithm (from days since 1970-01-01).
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
const fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let shifted = z + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let adjusted_year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let march_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * march_month + 2) / 5 + 1;
    let month = if march_month < 10 {
        march_month + 3
    } else {
        march_month - 9
    };
    let year = if month <= 2 {
        adjusted_year + 1
    } else {
        adjusted_year
    };
    (year, month as u32, day as u32)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use super::Timestamp;

    #[test]
    fn rfc3339_roundtrip_and_offsets() {
        let epoch = Timestamp::parse_rfc3339("1970-01-01T00:00:00Z").unwrap();
        assert_eq!(epoch, Timestamp::UNIX_EPOCH);
        assert_eq!(epoch.to_rfc3339(), "1970-01-01T00:00:00Z");

        let leap = Timestamp::parse_rfc3339("2024-02-29T23:59:59.123456Z").unwrap();
        assert_eq!(leap.nanos(), 123_456_000);
        assert_eq!(leap.to_rfc3339(), "2024-02-29T23:59:59.123456Z");

        let with_offset = Timestamp::parse_rfc3339("2026-06-15T12:30:00+02:30").unwrap();
        assert_eq!(with_offset.to_rfc3339(), "2026-06-15T10:00:00Z");

        let neg_offset = Timestamp::parse_rfc3339("2026-06-15T08:00:00-04:00").unwrap();
        assert_eq!(neg_offset.to_rfc3339(), "2026-06-15T12:00:00Z");

        let pre_epoch = Timestamp::parse_rfc3339("1969-12-31T23:59:59.5Z").unwrap();
        assert_eq!(pre_epoch.seconds(), -1);
        assert_eq!(pre_epoch.nanos(), 500_000_000);
        assert_eq!(pre_epoch.to_rfc3339(), "1969-12-31T23:59:59.5Z");

        // Boundary 4-digit years and expanded ISO 8601 years round-trip cleanly.
        for sample in [
            "0000-01-01T00:00:00Z",
            "9999-12-31T23:59:59.999999999Z",
            "-0001-12-31T23:59:59Z",
            "10000-01-01T00:00:00Z",
        ] {
            let parsed = Timestamp::parse_rfc3339(sample).unwrap();
            assert_eq!(parsed.to_rfc3339(), sample);
        }
        assert_eq!(
            Timestamp::parse_rfc3339("+10000-01-01T00:00:00Z")
                .unwrap()
                .to_rfc3339(),
            "10000-01-01T00:00:00Z"
        );
    }

    #[test]
    fn js_iso_string_formatting_matches_ecmascript_date_to_iso_string() {
        assert_eq!(
            Timestamp::UNIX_EPOCH.to_js_iso_string(),
            "1970-01-01T00:00:00.000Z"
        );
        // Sub-millisecond nanoseconds truncate to whole milliseconds.
        let sub_ms = Timestamp::new(1_700_000_000, 123_999_999).unwrap();
        assert_eq!(sub_ms.to_js_iso_string(), "2023-11-14T22:13:20.123Z");

        // Pre-epoch negative timestamp (-0.5s).
        let pre_epoch = Timestamp::new(-1, 500_000_000).unwrap();
        assert_eq!(pre_epoch.to_js_iso_string(), "1969-12-31T23:59:59.500Z");

        // Boundary 4-digit years.
        let year_zero = Timestamp::parse_rfc3339("0000-01-01T00:00:00Z").unwrap();
        assert_eq!(year_zero.to_js_iso_string(), "0000-01-01T00:00:00.000Z");
        let year_9999 = Timestamp::parse_rfc3339("9999-12-31T23:59:59.999999999Z").unwrap();
        assert_eq!(year_9999.to_js_iso_string(), "9999-12-31T23:59:59.999Z");

        // Extended years (< 0 and > 9999) use signed 6-digit ±YYYYYY format.
        let neg_year = Timestamp::parse_rfc3339("-0001-12-31T23:59:59Z").unwrap();
        assert_eq!(neg_year.to_js_iso_string(), "-000001-12-31T23:59:59.000Z");
        let ext_year = Timestamp::parse_rfc3339("10000-01-01T00:00:00.042900Z").unwrap();
        assert_eq!(ext_year.to_js_iso_string(), "+010000-01-01T00:00:00.042Z");
        let max_js_date = Timestamp::parse_rfc3339("+275760-09-13T00:00:00Z").unwrap();
        assert_eq!(
            max_js_date.to_js_iso_string(),
            "+275760-09-13T00:00:00.000Z"
        );
    }

    #[test]
    fn system_time_conversions() {
        let st = UNIX_EPOCH + Duration::new(1_700_000_000, 42_000);
        let ts = Timestamp::from(st);
        assert_eq!(ts.seconds(), 1_700_000_000);
        assert_eq!(ts.nanos(), 42_000);
        assert_eq!(SystemTime::try_from(ts).unwrap(), st);

        let before = UNIX_EPOCH - Duration::new(5, 250_000_000);
        let ts_before = Timestamp::from(before);
        assert_eq!(ts_before.seconds(), -6);
        assert_eq!(ts_before.nanos(), 750_000_000);
        assert_eq!(SystemTime::try_from(ts_before).unwrap(), before);
    }

    #[test]
    fn rejects_invalid_timestamps() {
        assert!(Timestamp::new(0, 1_000_000_000).is_err());
        let err = Timestamp::parse_rfc3339("SECRET_TOKEN_CANARY").unwrap_err();
        assert!(!err.message().contains("SECRET_TOKEN_CANARY"));
        let err_tz = Timestamp::parse_rfc3339("2025-01-01T00:00:00ZSECRET_CANARY").unwrap_err();
        assert!(!err_tz.message().contains("SECRET_CANARY"));
        assert!(Timestamp::parse_rfc3339("2025-02-29T00:00:00Z").is_err());
        assert!(Timestamp::parse_rfc3339("2025-13-01T00:00:00Z").is_err());
        assert!(Timestamp::parse_rfc3339("2025-01-01T24:00:00Z").is_err());
        assert!(Timestamp::parse_rfc3339("2025-01-01T00:00:00.Z").is_err());
        assert!(Timestamp::parse_rfc3339("2025-01-01T00:00:00+25:00").is_err());
        assert!(Timestamp::parse_rfc3339("202-01-01T00:00:00Z").is_err());
        assert!(Timestamp::parse_rfc3339("-0000-01-01T00:00:00Z").is_err());
        assert!(Timestamp::parse_rfc3339("99999999999999999999-01-01T00:00:00Z").is_err());
    }

    #[test]
    fn validates_ecmascript_date_range_boundaries() {
        // Exact ±8.64e15 ms boundaries are valid.
        let min_valid = Timestamp::new(-8_640_000_000_000, 0).unwrap();
        let max_valid = Timestamp::new(8_640_000_000_000, 0).unwrap();
        let max_sub_ms = Timestamp::new(8_640_000_000_000, 999_999).unwrap();
        assert!(min_valid.is_valid_js_date());
        assert!(max_valid.is_valid_js_date());
        assert!(max_sub_ms.is_valid_js_date());
        assert!(Timestamp::UNIX_EPOCH.is_valid_js_date());

        // 1 ms past either boundary is invalid.
        let below_min = Timestamp::new(-8_640_000_000_001, 999_000_000).unwrap();
        let above_max = Timestamp::new(8_640_000_000_000, 1_000_000).unwrap();
        let year_300k = Timestamp::parse_rfc3339("+300000-01-01T00:00:00Z").unwrap();
        let neg_year_300k = Timestamp::parse_rfc3339("-300000-01-01T00:00:00Z").unwrap();
        assert!(!below_min.is_valid_js_date());
        assert!(!above_max.is_valid_js_date());
        assert!(!year_300k.is_valid_js_date());
        assert!(!neg_year_300k.is_valid_js_date());
        assert!(!Timestamp::from_unix_seconds(i64::MAX).is_valid_js_date());
        assert!(!Timestamp::from_unix_seconds(i64::MIN).is_valid_js_date());
    }
}
