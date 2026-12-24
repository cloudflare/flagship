//! Pure retry policy, status classification, and `Retry-After` header parsing.
//!
//! Contains zero RNG or wall-clock I/O: callers pass explicit `now_epoch_secs`
//! and `jitter_unit` inputs so backoff decisions are 100% deterministic.

use std::time::Duration;

use http::StatusCode;

/// Hard upper bound applied to server-supplied `Retry-After` headers (5 minutes).
pub const MAX_RETRY_AFTER_CAP: Duration = Duration::from_secs(300);

const SECS_PER_DAY: i64 = 86_400;
const SECS_PER_HOUR: i64 = 3_600;
const SECS_PER_MINUTE: i64 = 60;

/// Exponential backoff and retry policy with deterministic jitter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RetryPolicy {
    /// Maximum number of retry attempts after the initial request (`0` disables retries).
    pub max_retries: u32,
    /// Base delay before the first retry (`attempt == 0`).
    pub base_delay: Duration,
    /// Upper bound on computed exponential backoff delays.
    pub max_delay: Duration,
    /// Fractional jitter in `[0.0, 1.0]` applied to backoff delays.
    pub jitter_factor: f64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            base_delay: Duration::from_millis(200),
            max_delay: Duration::from_secs(30),
            jitter_factor: 0.25,
        }
    }
}

impl RetryPolicy {
    /// Creates a [`RetryPolicy`] with `jitter_factor` clamped to `[0.0, 1.0]`
    /// and `max_delay >= base_delay`.
    #[must_use]
    pub fn new(
        max_retries: u32,
        base_delay: Duration,
        max_delay: Duration,
        jitter_factor: f64,
    ) -> Self {
        let sanitized_jitter = if jitter_factor.is_finite() {
            jitter_factor.clamp(0.0, 1.0)
        } else {
            0.0
        };
        Self {
            max_retries,
            base_delay,
            max_delay: max_delay.max(base_delay),
            jitter_factor: sanitized_jitter,
        }
    }

    /// Computes the next retry delay for zero-based `attempt`, honoring an
    /// optional server `retry_after` hint and deterministic `jitter_unit` in `[0.0, 1.0)`.
    ///
    /// Returns `None` once `attempt >= self.max_retries`.
    #[must_use]
    pub fn next_delay(
        &self,
        attempt: u32,
        retry_after: Option<Duration>,
        jitter_unit: f64,
    ) -> Option<Duration> {
        if attempt >= self.max_retries {
            return None;
        }

        if let Some(server_delay) = retry_after {
            return Some(server_delay.min(MAX_RETRY_AFTER_CAP));
        }

        let shift = attempt.min(30);
        let multiplier = 1_u32.checked_shl(shift).unwrap_or(u32::MAX);
        let raw_delay = self
            .base_delay
            .saturating_mul(multiplier)
            .min(self.max_delay);

        Some(apply_jitter(raw_delay, self.jitter_factor, jitter_unit))
    }

    /// Computes an unbounded backoff delay for persistent reconnect loops (such as
    /// SSE reconnects or polling retries after transient errors), never returning `None`.
    #[must_use]
    pub fn backoff_delay(
        &self,
        attempt: u32,
        retry_after: Option<Duration>,
        jitter_unit: f64,
    ) -> Duration {
        if let Some(server_delay) = retry_after {
            return server_delay.min(MAX_RETRY_AFTER_CAP);
        }

        let shift = attempt.min(30);
        let multiplier = 1_u32.checked_shl(shift).unwrap_or(u32::MAX);
        let raw_delay = self
            .base_delay
            .saturating_mul(multiplier)
            .min(self.max_delay);

        apply_jitter(raw_delay, self.jitter_factor, jitter_unit)
    }
}

fn apply_jitter(delay: Duration, jitter_factor: f64, jitter_unit: f64) -> Duration {
    if delay.is_zero() || !jitter_factor.is_finite() || jitter_factor <= 0.0 {
        return delay;
    }

    let factor = jitter_factor.clamp(0.0, 1.0);
    let unit = if jitter_unit.is_finite() {
        jitter_unit.clamp(0.0, 0.999_999_999_999)
    } else {
        0.0
    };

    // Keeps result in `[(1 - factor) * delay, delay]`, never exceeding `max_delay`.
    let scale = (1.0 - factor) + factor * unit;
    let secs = delay.as_secs_f64() * scale;
    if !secs.is_finite() || secs <= 0.0 {
        Duration::ZERO
    } else {
        Duration::try_from_secs_f64(secs).unwrap_or(delay)
    }
}

/// Returns `true` if `status` represents a transient HTTP failure eligible for retry.
///
/// Retryable statuses: `408`, `425`, `429`, and all `5xx` (`500..=599`).
/// Client errors such as `400`, `401`, `403`, and `404` are never retried.
#[must_use]
pub const fn is_retryable_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 425 | 429 | 500..=599)
}

/// Parses an HTTP `Retry-After` header value into a bounded [`Duration`].
///
/// Supports both RFC 9110 §10.2.3 formats:
/// - `delay-seconds` (non-negative integer seconds, e.g. `"30"`).
/// - `HTTP-date` in IMF-fixdate format (e.g. `"Wed, 21 Oct 2015 07:28:00 GMT"`).
///
/// Past dates resolve to [`Duration::ZERO`]. All parsed durations are clamped
/// to [`MAX_RETRY_AFTER_CAP`].
#[must_use]
pub fn parse_retry_after(header_value: &str, now_epoch_secs: u64) -> Option<Duration> {
    let trimmed = header_value.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let secs = trimmed.parse::<u64>().unwrap_or(u64::MAX);
        return Some(Duration::from_secs(secs).min(MAX_RETRY_AFTER_CAP));
    }

    let target_epoch_secs = parse_imf_fixdate(trimmed)?;
    let delta = target_epoch_secs.saturating_sub(now_epoch_secs);
    Some(Duration::from_secs(delta).min(MAX_RETRY_AFTER_CAP))
}

/// Parses an RFC 9110 IMF-fixdate (`"Sun, 06 Nov 1994 08:49:37 GMT"`) into UTC epoch seconds.
fn parse_imf_fixdate(input: &str) -> Option<u64> {
    // Exact length of IMF-fixdate is 29 ASCII bytes: "DDD, DD MMM YYYY HH:MM:SS GMT"
    let bytes = input.as_bytes();
    if bytes.len() != 29 {
        return None;
    }

    let day_name = bytes.get(0..3)?;
    if !matches!(
        day_name,
        b"Mon" | b"Tue" | b"Wed" | b"Thu" | b"Fri" | b"Sat" | b"Sun"
    ) {
        return None;
    }

    if bytes.get(3..5) != Some(b", ")
        || bytes.get(7) != Some(&b' ')
        || bytes.get(11) != Some(&b' ')
        || bytes.get(16) != Some(&b' ')
        || bytes.get(19) != Some(&b':')
        || bytes.get(22) != Some(&b':')
        || bytes.get(25..29) != Some(b" GMT")
    {
        return None;
    }

    let day = parse_two_digits(bytes, 5)?;
    let month = parse_month(bytes.get(8..11)?)?;
    let year = parse_four_digits(bytes, 12)?;
    let hour = parse_two_digits(bytes, 17)?;
    let minute = parse_two_digits(bytes, 20)?;
    let second = parse_two_digits(bytes, 23)?;

    let max_day = days_in_month(year, month)?;
    if day < 1 || day > max_day || hour > 23 || minute > 59 || second > 59 {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let total_secs = days
        .checked_mul(SECS_PER_DAY)?
        .checked_add(hour * SECS_PER_HOUR)?
        .checked_add(minute * SECS_PER_MINUTE)?
        .checked_add(second)?;

    u64::try_from(total_secs).ok()
}

fn parse_two_digits(bytes: &[u8], start: usize) -> Option<i64> {
    let d1 = *bytes.get(start)?;
    let d2 = *bytes.get(start.checked_add(1)?)?;
    if !d1.is_ascii_digit() || !d2.is_ascii_digit() {
        return None;
    }
    Some(i64::from(d1 - b'0') * 10 + i64::from(d2 - b'0'))
}

fn parse_four_digits(bytes: &[u8], start: usize) -> Option<i64> {
    let high = parse_two_digits(bytes, start)?;
    let low = parse_two_digits(bytes, start.checked_add(2)?)?;
    Some(high * 100 + low)
}

const fn parse_month(month: &[u8]) -> Option<i64> {
    match month {
        b"Jan" => Some(1),
        b"Feb" => Some(2),
        b"Mar" => Some(3),
        b"Apr" => Some(4),
        b"May" => Some(5),
        b"Jun" => Some(6),
        b"Jul" => Some(7),
        b"Aug" => Some(8),
        b"Sep" => Some(9),
        b"Oct" => Some(10),
        b"Nov" => Some(11),
        b"Dec" => Some(12),
        _ => None,
    }
}

const fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

const fn days_in_month(year: i64, month: i64) -> Option<i64> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 if is_leap_year(year) => Some(29),
        2 => Some(28),
        _ => None,
    }
}

const fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let adjusted_year = year - if month <= 2 { 1 } else { 0 };
    let era = adjusted_year.div_euclid(400);
    let year_of_era = adjusted_year - era * 400;
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}
