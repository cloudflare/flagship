//! Domain types for local flag evaluation: reasons, errors, outcomes, and rollout RNG.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::Value;

const MAX_ERROR_FIELD_LENGTH: usize = 128;

/// Reason explaining how a flag evaluation reached its result.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EvaluationReason {
    /// Enabled flag with no targeting rules served its static default variation.
    Static,
    /// A targeting rule matched without a partial percentage split.
    TargetingMatch,
    /// A targeting rule matched via a partial percentage rollout (`percentage < 100`).
    Split,
    /// No targeting rule matched; fell back to the flag's default variation.
    Default,
    /// The flag is disabled and served its default variation.
    Disabled,
    /// The result was served from a cache.
    Cached,
    /// Evaluation failed with an error.
    Error,
    /// The result was served from stale configuration.
    Stale,
    /// The reason could not be determined.
    Unknown,
    /// A custom or forward-compatible reason string.
    Other(String),
}

impl EvaluationReason {
    /// Returns the canonical OpenFeature / Flagship uppercase wire string for this reason.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Static => "STATIC",
            Self::TargetingMatch => "TARGETING_MATCH",
            Self::Split => "SPLIT",
            Self::Default => "DEFAULT",
            Self::Disabled => "DISABLED",
            Self::Cached => "CACHED",
            Self::Error => "ERROR",
            Self::Stale => "STALE",
            Self::Unknown => "UNKNOWN",
            Self::Other(custom) => custom.as_str(),
        }
    }
}

impl From<&str> for EvaluationReason {
    fn from(value: &str) -> Self {
        match value {
            "STATIC" => Self::Static,
            "TARGETING_MATCH" => Self::TargetingMatch,
            "SPLIT" => Self::Split,
            "DEFAULT" => Self::Default,
            "DISABLED" => Self::Disabled,
            "CACHED" => Self::Cached,
            "ERROR" => Self::Error,
            "STALE" => Self::Stale,
            "UNKNOWN" => Self::Unknown,
            other => Self::Other(other.to_owned()),
        }
    }
}

impl From<String> for EvaluationReason {
    fn from(value: String) -> Self {
        match value.as_str() {
            "STATIC" => Self::Static,
            "TARGETING_MATCH" => Self::TargetingMatch,
            "SPLIT" => Self::Split,
            "DEFAULT" => Self::Default,
            "DISABLED" => Self::Disabled,
            "CACHED" => Self::Cached,
            "ERROR" => Self::Error,
            "STALE" => Self::Stale,
            "UNKNOWN" => Self::Unknown,
            _ => Self::Other(value),
        }
    }
}

impl fmt::Display for EvaluationReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for EvaluationReason {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for EvaluationReason {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::from(raw))
    }
}

/// Error returned when local flag evaluation cannot produce a valid outcome.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvalError {
    /// The requested flag key does not exist in the snapshot.
    FlagNotFound {
        /// Bounded, escaped flag key that was requested.
        flag_key: String,
    },
    /// The evaluated flag value did not match the requested Rust type.
    TypeMismatch {
        /// Bounded, escaped flag key.
        flag_key: String,
        /// Expected type name (for example, `"boolean"` or `"string"`).
        expected: &'static str,
        /// Actual dynamic value kind.
        actual: &'static str,
    },
    /// The definitions payload or an individual flag definition is malformed or inconsistent.
    ParseError {
        /// Bounded, sanitized description without sensitive context values.
        message: String,
    },
    /// The evaluation context is invalid.
    InvalidContext {
        /// Description of the invalid context condition.
        message: String,
    },
    /// A general evaluation error.
    General {
        /// Human-readable error message.
        message: String,
    },
}

impl EvalError {
    /// Creates a [`EvalError::FlagNotFound`] with a bounded, escaped flag key.
    #[must_use]
    pub fn flag_not_found(flag_key: &str) -> Self {
        Self::FlagNotFound {
            flag_key: bounded_error_field(flag_key),
        }
    }

    /// Creates a [`EvalError::TypeMismatch`] with a bounded, escaped flag key.
    #[must_use]
    pub fn type_mismatch(flag_key: &str, expected: &'static str, actual: &'static str) -> Self {
        Self::TypeMismatch {
            flag_key: bounded_error_field(flag_key),
            expected,
            actual,
        }
    }

    /// Creates a [`EvalError::ParseError`].
    #[must_use]
    pub fn parse_error(message: impl Into<String>) -> Self {
        Self::ParseError {
            message: message.into(),
        }
    }

    /// Creates a [`EvalError::ParseError`] for an undefined variation reference.
    #[must_use]
    pub(super) fn undefined_variation(flag_key: &str, variant: &str) -> Self {
        let safe_key = bounded_error_field(flag_key);
        let safe_variant = bounded_error_field(variant);

        Self::ParseError {
            message: format!("Flag '{safe_key}' variation '{safe_variant}' is not defined"),
        }
    }

    /// Creates a [`EvalError::ParseError`] for an unparseable raw flag entry.
    #[must_use]
    pub(super) fn malformed_flag_entry(flag_key: &str) -> Self {
        let safe_key = bounded_error_field(flag_key);

        Self::ParseError {
            message: format!("flag definition for key \"{safe_key}\" could not be parsed"),
        }
    }

    /// Creates an [`EvalError::InvalidContext`].
    #[must_use]
    pub fn invalid_context(message: impl Into<String>) -> Self {
        Self::InvalidContext {
            message: message.into(),
        }
    }

    /// Creates a [`EvalError::General`].
    #[must_use]
    pub fn general(message: impl Into<String>) -> Self {
        Self::General {
            message: message.into(),
        }
    }

    /// Returns the canonical OpenFeature error code string for this error.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::FlagNotFound { .. } => "FLAG_NOT_FOUND",
            Self::TypeMismatch { .. } => "TYPE_MISMATCH",
            Self::ParseError { .. } => "PARSE_ERROR",
            Self::InvalidContext { .. } => "INVALID_CONTEXT",
            Self::General { .. } => "GENERAL",
        }
    }
}

impl fmt::Display for EvalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FlagNotFound { flag_key } => write!(f, "flag '{flag_key}' not found"),
            Self::TypeMismatch {
                flag_key,
                expected,
                actual,
            } => write!(
                f,
                "flag '{flag_key}' has type '{actual}', expected '{expected}'"
            ),
            Self::ParseError { message }
            | Self::InvalidContext { message }
            | Self::General { message } => f.write_str(message),
        }
    }
}

impl std::error::Error for EvalError {}

/// Successful local evaluation outcome for a flag.
///
/// Defaults to dynamic [`Value`], and supports typed outcomes such as
/// `EvalOutcome<bool>` or `EvalOutcome<String>`.
///
/// `variant` and `flag_metadata` are reference-counted (`Arc`) so serving a flag
/// from a compiled [`super::ValidatedSnapshot`] avoids cloning strings and metadata maps
/// on every evaluation.
///
/// # Debug formatting
///
/// Unlike [`super::WireDefinitions`] and [`super::ValidatedSnapshot`] (whose `Debug`
/// implementations redact flag names and values), `EvalOutcome`'s derived `Debug` prints
/// the resolved `value`, `variant`, `reason`, and `flag_metadata` directly for diagnostics.
/// Avoid logging formatted outcomes verbatim if flag values or metadata are sensitive.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub struct EvalOutcome<T = Value> {
    /// The resolved flag value.
    pub value: T,
    /// The resolved variation key, when present.
    pub variant: Option<Arc<str>>,
    /// The reason explaining how evaluation reached this outcome.
    pub reason: EvaluationReason,
    /// Flag-level metadata attached to the definition.
    pub flag_metadata: Arc<BTreeMap<String, Value>>,
}

impl<T> EvalOutcome<T> {
    /// Creates a new [`EvalOutcome`] from its resolved value, optional variation key,
    /// evaluation reason, and flag metadata.
    #[must_use]
    pub const fn new(
        value: T,
        variant: Option<Arc<str>>,
        reason: EvaluationReason,
        flag_metadata: Arc<BTreeMap<String, Value>>,
    ) -> Self {
        Self {
            value,
            variant,
            reason,
            flag_metadata,
        }
    }

    /// Maps the resolved value while preserving `variant`, `reason`, and `flag_metadata`.
    pub fn map_value<U>(self, f: impl FnOnce(T) -> U) -> EvalOutcome<U> {
        EvalOutcome {
            value: f(self.value),
            variant: self.variant,
            reason: self.reason,
            flag_metadata: self.flag_metadata,
        }
    }

    /// Fallibly transforms the resolved value while preserving `variant`, `reason`, and
    /// `flag_metadata`.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `f`.
    pub fn try_map_value<U, E>(
        self,
        f: impl FnOnce(T) -> Result<U, E>,
    ) -> Result<EvalOutcome<U>, E> {
        Ok(EvalOutcome {
            value: f(self.value)?,
            variant: self.variant,
            reason: self.reason,
            flag_metadata: self.flag_metadata,
        })
    }
}

/// Supplies a random rollout bucket in `[0.0, 100.0)` when a rollout attribute is absent or `null`.
pub trait BucketRandom {
    /// Returns a bucket value in `[0.0, 100.0)`.
    fn bucket(&mut self) -> f64;
}

impl<F> BucketRandom for F
where
    F: FnMut() -> f64,
{
    fn bucket(&mut self) -> f64 {
        self()
    }
}

/// Default runtime-free random bucket source backed by `std::collections::hash_map::RandomState`.
///
/// Rust's `RandomState::new()` seeds a thread-local SipHash-1-3 state once per thread from OS
/// entropy and increments an internal counter on each subsequent call. This provides fast,
/// non-cryptographic randomness without pulling in an external RNG crate, which is sufficient
/// for percentage rollout bucketing when a rollout attribute is absent or `null`.
///
/// # WebAssembly and entropy-less targets
///
/// On targets without an OS entropy source such as `wasm32-unknown-unknown`,
/// `std::collections::hash_map::RandomState::new()` is not seeded from OS entropy and may
/// produce predictable rollout buckets across fresh instances. WebAssembly callers evaluating
/// percentage rollouts that may run without a rollout attribute should pass a custom
/// [`BucketRandom`] implementation (for example, backed by `crypto.getRandomValues` or a host
/// RNG) via [`ValidatedSnapshot::evaluate_with_random`](super::ValidatedSnapshot::evaluate_with_random)
/// or [`FlagRef::evaluate_with_random`](super::FlagRef::evaluate_with_random).
#[derive(Debug, Default, Clone, Copy)]
pub struct ProductionBucketRandom;

impl BucketRandom for ProductionBucketRandom {
    fn bucket(&mut self) -> f64 {
        use std::hash::{BuildHasher, Hasher, RandomState};

        // `RandomState::new()` uses a per-thread OS-seeded SipHash state stepped by a thread-local
        // counter (non-cryptographic, fast, zero extra dependencies), sufficient for rollouts.
        let bits = RandomState::new().build_hasher().finish() >> 11;
        #[expect(
            clippy::cast_precision_loss,
            reason = "53-bit integer fits in IEEE-754 f64 significand exactly"
        )]
        let unit = bits as f64 / (1_u64 << 53) as f64;
        unit * 100.0
    }
}

/// Escapes control characters and truncates untrusted error fields to a safe byte bound.
pub(super) fn bounded_error_field(value: &str) -> String {
    const TRUNCATION_MARKER: &str = "…";
    const _: () = assert!(TRUNCATION_MARKER.len() <= MAX_ERROR_FIELD_LENGTH);

    let mut escaped = String::new();
    let mut sequence_lengths = Vec::new();
    for character in value.chars() {
        let sequence: String = character.escape_default().collect();
        if escaped.len() + sequence.len() > MAX_ERROR_FIELD_LENGTH {
            while escaped.len() + TRUNCATION_MARKER.len() > MAX_ERROR_FIELD_LENGTH {
                let Some(sequence_length) = sequence_lengths.pop() else {
                    return TRUNCATION_MARKER.to_owned();
                };
                escaped.truncate(escaped.len() - sequence_length);
            }
            escaped.push_str(TRUNCATION_MARKER);
            break;
        }
        sequence_lengths.push(sequence.len());
        escaped.push_str(&sequence);
    }

    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reason_roundtrips_known_and_custom_strings() {
        let known = [
            (EvaluationReason::Static, "STATIC"),
            (EvaluationReason::TargetingMatch, "TARGETING_MATCH"),
            (EvaluationReason::Split, "SPLIT"),
            (EvaluationReason::Default, "DEFAULT"),
            (EvaluationReason::Disabled, "DISABLED"),
            (EvaluationReason::Cached, "CACHED"),
            (EvaluationReason::Error, "ERROR"),
            (EvaluationReason::Stale, "STALE"),
            (EvaluationReason::Unknown, "UNKNOWN"),
        ];

        for (reason, wire) in known {
            assert_eq!(reason.as_str(), wire);
            assert_eq!(EvaluationReason::from(wire), reason);
            assert_eq!(EvaluationReason::from(wire.to_owned()), reason);
            let encoded = serde_json::to_string(&reason).unwrap();
            assert_eq!(encoded, format!("\"{wire}\""));
            let decoded: EvaluationReason = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, reason);
        }

        let custom = EvaluationReason::from("CUSTOM_REASON");
        assert_eq!(custom, EvaluationReason::Other("CUSTOM_REASON".to_owned()));
        assert_eq!(custom.as_str(), "CUSTOM_REASON");
        let encoded = serde_json::to_string(&custom).unwrap();
        assert_eq!(
            serde_json::from_str::<EvaluationReason>(&encoded).unwrap(),
            custom
        );
    }

    #[test]
    fn error_fields_are_escaped_and_bounded() {
        let fitting = "x".repeat(MAX_ERROR_FIELD_LENGTH);
        assert_eq!(bounded_error_field(&fitting), fitting);

        let overflowing = format!("{fitting}x");
        assert_eq!(
            bounded_error_field(&overflowing),
            format!("{}…", "x".repeat(MAX_ERROR_FIELD_LENGTH - "…".len()))
        );

        let near_escape = format!("{}\u{202e}", "a".repeat(121));
        let sanitized = bounded_error_field(&near_escape);
        assert_eq!(sanitized, format!("{}…", "a".repeat(121)));
        assert!(sanitized.len() <= MAX_ERROR_FIELD_LENGTH);
    }

    #[test]
    fn production_random_buckets_stay_in_range() {
        let mut rng = ProductionBucketRandom;
        for _ in 0..10_000 {
            let bucket = rng.bucket();
            assert!((0.0..100.0).contains(&bucket), "bucket {bucket}");
        }
    }

    #[test]
    fn eval_outcome_constructor_and_mappers() {
        let mut metadata = BTreeMap::new();
        metadata.insert("owner".to_owned(), Value::string("platform"));
        let outcome = EvalOutcome::new(
            21_i64,
            Some(Arc::from("v1")),
            EvaluationReason::TargetingMatch,
            Arc::new(metadata),
        );

        let doubled = outcome.clone().map_value(|n| n * 2);
        assert_eq!(doubled.value, 42);
        assert_eq!(doubled.variant.as_deref(), Some("v1"));
        assert_eq!(doubled.reason, EvaluationReason::TargetingMatch);
        assert_eq!(
            doubled.flag_metadata.get("owner"),
            Some(&Value::String("platform".to_owned()))
        );

        let mapped_ok: Result<EvalOutcome<u32>, _> = outcome.clone().try_map_value(u32::try_from);
        assert_eq!(mapped_ok.unwrap().value, 21);

        let mapped_err: Result<EvalOutcome<u8>, &str> = outcome.try_map_value(|_| Err("boom"));
        assert_eq!(mapped_err.unwrap_err(), "boom");
    }
}
