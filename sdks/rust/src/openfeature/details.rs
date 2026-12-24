//! Evaluation and provider resolution detail structures for OpenFeature v0.9.0.

use std::fmt;
use std::sync::Arc;

use super::error::{EvaluationError, EvaluationErrorCode};
use super::metadata::FlagMetadata;

/// Reason explaining how a flag value was determined.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EvaluationReason {
    /// The resolved value is static (no dynamic evaluation).
    Static,
    /// The resolved value fell back to a pre-configured default.
    Default,
    /// The resolved value was the result of a dynamic targeting evaluation.
    TargetingMatch,
    /// The resolved value was the result of pseudorandom assignment.
    Split,
    /// The resolved value was retrieved from cache.
    Cached,
    /// The resolved value was the result of the flag being disabled.
    Disabled,
    /// The reason for the resolved value could not be determined.
    Unknown,
    /// The resolved value was served from stale cached configuration.
    Stale,
    /// The resolved value was the result of an error.
    Error,
    /// A custom provider-specific reason string.
    Other(Arc<str>),
}

impl EvaluationReason {
    /// Returns the canonical OpenFeature string representation of the reason.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Static => "STATIC",
            Self::Default => "DEFAULT",
            Self::TargetingMatch => "TARGETING_MATCH",
            Self::Split => "SPLIT",
            Self::Cached => "CACHED",
            Self::Disabled => "DISABLED",
            Self::Unknown => "UNKNOWN",
            Self::Stale => "STALE",
            Self::Error => "ERROR",
            Self::Other(custom) => custom,
        }
    }
}

impl fmt::Display for EvaluationReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Output returned by a provider when resolving a flag value.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolutionDetails<T> {
    /// Resolved typed value.
    pub value: T,
    /// Optional variant identifier associated with `value`.
    pub variant: Option<Arc<str>>,
    /// Optional reason describing how `value` was selected.
    pub reason: Option<EvaluationReason>,
    /// Arbitrary immutable metadata describing the flag.
    pub flag_metadata: FlagMetadata,
}

impl<T> ResolutionDetails<T> {
    /// Creates a [`ResolutionDetails`] containing `value` with empty metadata.
    #[must_use]
    pub const fn new(value: T) -> Self {
        Self {
            value,
            variant: None,
            reason: None,
            flag_metadata: FlagMetadata::empty(),
        }
    }

    /// Sets the `variant` identifier.
    #[must_use]
    pub fn with_variant(mut self, variant: impl Into<Arc<str>>) -> Self {
        self.variant = Some(variant.into());
        self
    }

    /// Sets the [`EvaluationReason`].
    #[must_use]
    pub fn with_reason(mut self, reason: EvaluationReason) -> Self {
        self.reason = Some(reason);
        self
    }

    /// Sets the [`FlagMetadata`].
    #[must_use]
    pub fn with_flag_metadata(mut self, flag_metadata: FlagMetadata) -> Self {
        self.flag_metadata = flag_metadata;
        self
    }
}

/// Full result of an OpenFeature flag evaluation.
///
/// Always contains a usable `value` (falling back to the caller's default on error).
#[derive(Debug, Clone, PartialEq)]
pub struct EvaluationDetails<T> {
    /// Evaluated flag key.
    pub flag_key: String,
    /// Resolved value, or the caller-supplied default value if an error occurred.
    pub value: T,
    /// Optional variant name selected during evaluation.
    pub variant: Option<Arc<str>>,
    /// Reason explaining how `value` was produced.
    pub reason: EvaluationReason,
    /// Error code if evaluation failed; `None` on success.
    pub error_code: Option<EvaluationErrorCode>,
    /// Optional diagnostic message when `error_code` is `Some`.
    pub error_message: Option<String>,
    /// Immutable flag metadata propagated from the provider.
    pub flag_metadata: FlagMetadata,
}

impl<T> EvaluationDetails<T> {
    /// Constructs an error [`EvaluationDetails`] returning `default_value`.
    #[must_use]
    pub fn from_error(flag_key: impl Into<String>, default_value: T, err: EvaluationError) -> Self {
        Self {
            flag_key: flag_key.into(),
            value: default_value,
            variant: None,
            reason: EvaluationReason::Error,
            error_code: Some(err.code),
            error_message: err.message,
            flag_metadata: FlagMetadata::empty(),
        }
    }

    /// Constructs a successful [`EvaluationDetails`] from provider [`ResolutionDetails`].
    #[must_use]
    pub fn from_resolution(flag_key: impl Into<String>, resolution: ResolutionDetails<T>) -> Self {
        Self {
            flag_key: flag_key.into(),
            value: resolution.value,
            variant: resolution.variant,
            reason: resolution.reason.unwrap_or(EvaluationReason::Unknown),
            error_code: None,
            error_message: None,
            flag_metadata: resolution.flag_metadata,
        }
    }

    /// Returns `true` if this evaluation ended in an error.
    #[must_use]
    pub const fn is_error(&self) -> bool {
        self.error_code.is_some()
    }

    /// Converts these details into `Ok(value)` on success or `Err(EvaluationError)` on error.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] when `error_code` is `Some`.
    pub fn into_result(self) -> Result<T, EvaluationError> {
        match self.error_code {
            Some(code) => Err(EvaluationError {
                code,
                message: self.error_message,
            }),
            None => Ok(self.value),
        }
    }

    /// Transforms the contained `value` while preserving all other fields.
    #[must_use]
    pub fn map_value<U>(self, f: impl FnOnce(T) -> U) -> EvaluationDetails<U> {
        EvaluationDetails {
            flag_key: self.flag_key,
            value: f(self.value),
            variant: self.variant,
            reason: self.reason,
            error_code: self.error_code,
            error_message: self.error_message,
            flag_metadata: self.flag_metadata,
        }
    }
}
