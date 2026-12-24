//! OpenFeature v0.9.0 evaluation error codes and error types.

use std::fmt;

/// Standard OpenFeature v0.9.0 evaluation error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EvaluationErrorCode {
    /// The value was resolved before the provider was initialized.
    ProviderNotReady,
    /// The provider has entered an irrecoverable fatal error state.
    ProviderFatal,
    /// The flag could not be found.
    FlagNotFound,
    /// An error was encountered parsing data, such as a flag configuration.
    ParseError,
    /// The type of the flag value does not match the expected type.
    TypeMismatch,
    /// The provider requires a targeting key and one was not provided.
    TargetingKeyMissing,
    /// The evaluation context does not meet provider requirements.
    InvalidContext,
    /// The error was for a reason not enumerated above.
    General,
}

impl EvaluationErrorCode {
    /// Returns the canonical OpenFeature wire string representation.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::ProviderNotReady => "PROVIDER_NOT_READY",
            Self::ProviderFatal => "PROVIDER_FATAL",
            Self::FlagNotFound => "FLAG_NOT_FOUND",
            Self::ParseError => "PARSE_ERROR",
            Self::TypeMismatch => "TYPE_MISMATCH",
            Self::TargetingKeyMissing => "TARGETING_KEY_MISSING",
            Self::InvalidContext => "INVALID_CONTEXT",
            Self::General => "GENERAL",
        }
    }
}

impl fmt::Display for EvaluationErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured error produced during flag evaluation, hook execution, or provider lifecycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvaluationError {
    /// Categorized OpenFeature error code.
    pub code: EvaluationErrorCode,
    /// Optional human-readable diagnostic message.
    pub message: Option<String>,
}

impl EvaluationError {
    /// Creates an [`EvaluationError`] with the given `code` and no message.
    #[must_use]
    pub const fn new(code: EvaluationErrorCode) -> Self {
        Self {
            code,
            message: None,
        }
    }

    /// Creates an [`EvaluationError`] with the given `code` and diagnostic `message`.
    #[must_use]
    pub fn with_message(code: EvaluationErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: Some(message.into()),
        }
    }

    /// Creates a [`EvaluationErrorCode::ProviderNotReady`] error.
    #[must_use]
    pub fn provider_not_ready(message: impl Into<String>) -> Self {
        Self::with_message(EvaluationErrorCode::ProviderNotReady, message)
    }

    /// Creates a [`EvaluationErrorCode::ProviderFatal`] error.
    #[must_use]
    pub fn provider_fatal(message: impl Into<String>) -> Self {
        Self::with_message(EvaluationErrorCode::ProviderFatal, message)
    }

    /// Creates a [`EvaluationErrorCode::FlagNotFound`] error for `flag_key`.
    #[must_use]
    pub fn flag_not_found(flag_key: &str) -> Self {
        Self::with_message(
            EvaluationErrorCode::FlagNotFound,
            format!("flag '{flag_key}' not found"),
        )
    }

    /// Creates a [`EvaluationErrorCode::ParseError`] error.
    #[must_use]
    pub fn parse_error(message: impl Into<String>) -> Self {
        Self::with_message(EvaluationErrorCode::ParseError, message)
    }

    /// Creates a [`EvaluationErrorCode::TypeMismatch`] error.
    #[must_use]
    pub fn type_mismatch(message: impl Into<String>) -> Self {
        Self::with_message(EvaluationErrorCode::TypeMismatch, message)
    }

    /// Creates a [`EvaluationErrorCode::TargetingKeyMissing`] error.
    #[must_use]
    pub fn targeting_key_missing(message: impl Into<String>) -> Self {
        Self::with_message(EvaluationErrorCode::TargetingKeyMissing, message)
    }

    /// Creates a [`EvaluationErrorCode::InvalidContext`] error.
    #[must_use]
    pub fn invalid_context(message: impl Into<String>) -> Self {
        Self::with_message(EvaluationErrorCode::InvalidContext, message)
    }

    /// Creates a [`EvaluationErrorCode::General`] error.
    #[must_use]
    pub fn general(message: impl Into<String>) -> Self {
        Self::with_message(EvaluationErrorCode::General, message)
    }
}

impl fmt::Display for EvaluationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.message {
            Some(msg) if !msg.is_empty() => write!(f, "{}: {msg}", self.code),
            _ => fmt::Display::fmt(&self.code, f),
        }
    }
}

impl std::error::Error for EvaluationError {}
