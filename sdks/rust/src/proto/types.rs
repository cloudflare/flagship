//! Strongly typed protocol primitives that make invalid states unrepresentable.
//!
//! Includes redacted secret wrappers ([`Secret`]), move-only single-use SSE
//! tickets ([`EventTicket`]), validated identifier/version newtypes, and
//! explicit resource limit constants enforced across the protocol layer.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// Maximum accepted HTTP response body size in bytes for single-flag responses (1 MiB).
pub const MAX_RESPONSE_BODY_BYTES: usize = 1024 * 1024;

/// Maximum accepted HTTP response body size in bytes for `/definitions` and OFREP bulk
/// responses (32 MiB).
pub const MAX_DEFINITIONS_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Maximum error response body bytes inspected for diagnostics (64 KiB).
pub const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// Maximum length in bytes of a single SSE line excluding line terminator (16 KiB).
pub const MAX_SSE_LINE_BYTES: usize = 16 * 1024;

/// Maximum accumulated byte size of a single SSE event payload (64 KiB).
pub const MAX_SSE_EVENT_BYTES: usize = 64 * 1024;

/// Maximum number of top-level attributes permitted in an evaluation context.
pub const MAX_CONTEXT_ATTRIBUTES: usize = 100;

/// Maximum length in UTF-16 code units of any top-level context attribute key.
///
/// Enforces key length bounds (matching JavaScript `key.length`) on top-level
/// context attributes only.
pub const MAX_CONTEXT_KEY_LEN: usize = 256;

/// Legacy cap on Unicode scalar length of a single string value in an evaluation context.
#[deprecated(
    note = "no longer enforced individually; Flagship enforces MAX_CONTEXT_PAYLOAD_BYTES and MAX_CONTEXT_NODES"
)]
pub const MAX_CONTEXT_STRING_LEN: usize = 16 * 1024;

/// Maximum nesting depth of values in an evaluation context (top-level values are depth 1).
pub const MAX_CONTEXT_DEPTH: usize = 10;

/// Legacy cap on elements in a single array inside an evaluation context.
#[deprecated(
    note = "no longer enforced individually; Flagship enforces MAX_CONTEXT_PAYLOAD_BYTES and MAX_CONTEXT_NODES"
)]
pub const MAX_CONTEXT_ARRAY_LEN: usize = 1_000;

/// Maximum total visited nodes across an evaluation context tree.
pub const MAX_CONTEXT_NODES: usize = 10_000;

/// Maximum serialized UTF-8 JSON size of an evaluation context in bytes (32 KiB).
pub const MAX_CONTEXT_PAYLOAD_BYTES: usize = 32 * 1024;

/// Maximum number of flags accepted in a single definitions or bulk response.
pub const MAX_FLAGS_COUNT: usize = 10_000;

/// Maximum length of a Flagship flag key.
pub const MAX_FLAG_KEY_LEN: usize = 64;

/// Canonical length of a Flagship SHA-256 hex configuration version.
pub const CONFIG_VERSION_LEN: usize = 64;

/// Maximum permitted length in bytes of an opaque Flagship configuration version.
pub const MAX_CONFIG_VERSION_LEN: usize = 256;

/// Canonical length of a Flagship base64url single-use SSE ticket.
pub const EVENT_TICKET_LEN: usize = 43;

const MAX_IDENTIFIER_LEN: usize = 256;
const MAX_ETAG_LEN: usize = 512;
const MAX_TICKET_LEN: usize = 512;

/// Validation error returned when constructing a protocol newtype fails.
///
/// Never echoes raw untrusted or sensitive values in `Display` or `Debug`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    /// The input string was empty.
    Empty {
        /// Name of the validated field.
        field: &'static str,
    },
    /// The input exceeded its maximum permitted length.
    TooLong {
        /// Name of the validated field.
        field: &'static str,
        /// Maximum permitted length in bytes/characters.
        max: usize,
    },
    /// The input contained leading or trailing whitespace.
    SurroundingWhitespace {
        /// Name of the validated field.
        field: &'static str,
    },
    /// The input contained an ASCII or Unicode control character.
    ControlCharacter {
        /// Name of the validated field.
        field: &'static str,
    },
    /// The input contained a path traversal sequence or disallowed URL delimiter.
    PathTraversal {
        /// Name of the validated field.
        field: &'static str,
    },
    /// The input contained characters not allowed by the field's wire grammar.
    InvalidFormat {
        /// Name of the validated field.
        field: &'static str,
        /// Static description of the violated constraint.
        reason: &'static str,
    },
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty { field } => write!(f, "{field} must not be empty"),
            Self::TooLong { field, max } => {
                write!(f, "{field} exceeds maximum length of {max}")
            }
            Self::SurroundingWhitespace { field } => {
                write!(f, "{field} must not have leading or trailing whitespace")
            }
            Self::ControlCharacter { field } => {
                write!(f, "{field} must not contain control characters")
            }
            Self::PathTraversal { field } => {
                write!(
                    f,
                    "{field} must not contain path traversal or URL delimiter characters"
                )
            }
            Self::InvalidFormat { field, reason } => write!(f, "{field} is invalid: {reason}"),
        }
    }
}

impl std::error::Error for ValidationError {}

/// Redacted wrapper for secrets such as bearer tokens and API keys.
///
/// Both [`fmt::Debug`] and [`fmt::Display`] unconditionally emit `"[REDACTED]"`,
/// and `Secret<T>` intentionally does **not** implement [`serde::Serialize`] so
/// secrets cannot accidentally leak into JSON logs or telemetry payloads.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret<T> {
    inner: T,
}

impl<T> Secret<T> {
    /// Wraps `value` inside a redacted [`Secret`].
    #[must_use]
    pub const fn new(value: T) -> Self {
        Self { inner: value }
    }

    /// Borrows the underlying secret value explicitly.
    #[must_use]
    pub const fn expose(&self) -> &T {
        &self.inner
    }

    /// Consumes the wrapper and returns the inner secret value.
    #[must_use]
    pub fn into_inner(self) -> T {
        self.inner
    }
}

impl<T> From<T> for Secret<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T> fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl<T> fmt::Display for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Move-only wrapper for a single-use Flagship SSE event stream ticket.
///
/// Intentionally does **not** implement [`Clone`], [`Copy`], or [`serde::Serialize`]:
/// calling [`EventTicket::consume`] moves the ticket out so accidental double-use
/// is prevented at compile time. Both [`fmt::Debug`] and [`fmt::Display`] emit
/// `"[REDACTED]"`.
#[derive(PartialEq, Eq)]
pub struct EventTicket(String);

impl EventTicket {
    /// Validates and wraps a raw opaque single-use SSE ticket string.
    ///
    /// Accepts non-empty, URL-safe ASCII tokens up to 512 bytes, including
    /// Flagship's canonical 43-character base64url tickets and `.`-separated
    /// signed tokens.
    ///
    /// # Errors
    ///
    /// Returns [`ValidationError`] if `raw` is empty, exceeds the maximum ticket
    /// length, contains control characters, or contains characters outside the
    /// allowed URL-safe ASCII token set.
    pub fn new(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() {
            return Err(ValidationError::Empty { field: "ticket" });
        }
        if value.len() > MAX_TICKET_LEN {
            return Err(ValidationError::TooLong {
                field: "ticket",
                max: MAX_TICKET_LEN,
            });
        }
        if value.chars().any(char::is_control) {
            return Err(ValidationError::ControlCharacter { field: "ticket" });
        }
        if !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'='))
        {
            return Err(ValidationError::InvalidFormat {
                field: "ticket",
                reason: "must contain only URL-safe ASCII token characters",
            });
        }
        Ok(Self(value))
    }

    /// Consumes this single-use ticket and returns the underlying token string.
    #[must_use]
    pub fn consume(self) -> String {
        self.0
    }
}

impl fmt::Debug for EventTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for EventTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Validated opaque Flagship configuration version identifier.
///
/// Server-issued versions are treated as bounded, URL-safe ASCII strings
/// (up to `MAX_CONFIG_VERSION_LEN` bytes). Canonical 64-character lowercase
/// SHA-256 hex digests are accepted and detected via [`ConfigVersion::is_sha256_hex`].
///
/// Intentionally does **not** implement [`Ord`] or [`PartialOrd`] because
/// opaque versions and SHA-256 content hashes carry no chronological ordering.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConfigVersion(String);

impl ConfigVersion {
    /// Validates and constructs an opaque [`ConfigVersion`].
    ///
    /// Accepts non-empty, URL-safe ASCII version strings up to
    /// `MAX_CONFIG_VERSION_LEN` bytes, including Flagship's canonical
    /// 64-character lowercase SHA-256 hex digest format.
    ///
    /// # Errors
    ///
    /// Returns [`ValidationError`] if `raw` is empty, exceeds
    /// `MAX_CONFIG_VERSION_LEN` bytes, contains control characters, or
    /// contains characters outside the allowed URL-safe ASCII set.
    pub fn new(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() {
            return Err(ValidationError::Empty {
                field: "config_version",
            });
        }
        if value.len() > MAX_CONFIG_VERSION_LEN {
            return Err(ValidationError::TooLong {
                field: "config_version",
                max: MAX_CONFIG_VERSION_LEN,
            });
        }
        if value.chars().any(char::is_control) {
            return Err(ValidationError::ControlCharacter {
                field: "config_version",
            });
        }
        if !value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':' | b'=')
        }) {
            return Err(ValidationError::InvalidFormat {
                field: "config_version",
                reason: "must contain only URL-safe ASCII characters",
            });
        }
        Ok(Self(value))
    }

    /// Returns `true` if this version matches Flagship's canonical 64-character
    /// lowercase hexadecimal SHA-256 digest format, or `false` for other opaque
    /// version identifiers.
    #[must_use]
    pub fn is_sha256_hex(&self) -> bool {
        self.0.len() == CONFIG_VERSION_LEN
            && self
                .0
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    }

    /// Returns the version string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes this wrapper and returns the inner string.
    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl AsRef<str> for ConfigVersion {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for ConfigVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for ConfigVersion {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ConfigVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(de::Error::custom)
    }
}

/// Validated HTTP `ETag` validator value (strong or weak).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Etag(String);

impl Etag {
    /// Validates and constructs an [`Etag`].
    ///
    /// # Errors
    ///
    /// Returns [`ValidationError`] if `raw` is empty, exceeds 512 bytes, has
    /// surrounding whitespace, or contains control/non-visible HTTP header bytes.
    pub fn new(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() {
            return Err(ValidationError::Empty { field: "etag" });
        }
        if value.len() > MAX_ETAG_LEN {
            return Err(ValidationError::TooLong {
                field: "etag",
                max: MAX_ETAG_LEN,
            });
        }
        if value.trim() != value {
            return Err(ValidationError::SurroundingWhitespace { field: "etag" });
        }
        if value.chars().any(char::is_control) {
            return Err(ValidationError::ControlCharacter { field: "etag" });
        }
        if !value.bytes().all(|b| matches!(b, 0x20..=0x7e)) {
            return Err(ValidationError::InvalidFormat {
                field: "etag",
                reason: "must contain only printable ASCII header bytes",
            });
        }
        Ok(Self(value))
    }

    /// Returns the raw `ETag` header string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes this wrapper and returns the inner string.
    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }

    /// Performs RFC 9110 weak comparison against `other` (ignoring optional `W/` prefix).
    #[must_use]
    pub fn matches_weak(&self, other: &Self) -> bool {
        let left = self.0.strip_prefix("W/").unwrap_or(&self.0);
        let right = other.0.strip_prefix("W/").unwrap_or(&other.0);
        left == right
    }
}

impl AsRef<str> for Etag {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for Etag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Monotonic generation token identifying a single provider fetch or lifecycle epoch.
///
/// Used by lifecycle reducers to discard stale in-flight responses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProviderGeneration(u64);

impl ProviderGeneration {
    /// Initial generation (`0`) before any request has been issued.
    pub const INITIAL: Self = Self(0);

    /// Creates a [`ProviderGeneration`] from a raw integer value.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Returns the numeric generation value.
    #[must_use]
    pub const fn value(self) -> u64 {
        self.0
    }

    /// Advances to the next generation token.
    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

impl fmt::Display for ProviderGeneration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Validated Cloudflare account identifier safe for URL path interpolation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AccountId(String);

impl AccountId {
    /// Validates and constructs an [`AccountId`].
    ///
    /// Rejects empty strings, surrounding whitespace, control characters,
    /// path-traversal sequences (`..`, `.`), and URL delimiters (`/`, `\`, `?`, `#`).
    ///
    /// # Errors
    ///
    /// Returns [`ValidationError`] if validation fails.
    pub fn new(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = validate_path_identifier(raw.into(), "account_id")?;
        Ok(Self(value))
    }

    /// Returns the validated account ID slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes this wrapper and returns the inner string.
    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl AsRef<str> for AccountId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Validated Flagship application identifier safe for URL path interpolation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AppId(String);

impl AppId {
    /// Validates and constructs an [`AppId`].
    ///
    /// Rejects empty strings, surrounding whitespace, control characters,
    /// path-traversal sequences (`..`, `.`), and URL delimiters (`/`, `\`, `?`, `#`).
    ///
    /// # Errors
    ///
    /// Returns [`ValidationError`] if validation fails.
    pub fn new(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = validate_path_identifier(raw.into(), "app_id")?;
        Ok(Self(value))
    }

    /// Returns the validated application ID slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes this wrapper and returns the inner string.
    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl AsRef<str> for AppId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for AppId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn validate_path_identifier(value: String, field: &'static str) -> Result<String, ValidationError> {
    if value.is_empty() {
        return Err(ValidationError::Empty { field });
    }
    if value.len() > MAX_IDENTIFIER_LEN {
        return Err(ValidationError::TooLong {
            field,
            max: MAX_IDENTIFIER_LEN,
        });
    }
    if value.trim() != value {
        return Err(ValidationError::SurroundingWhitespace { field });
    }
    if value.chars().any(char::is_control) {
        return Err(ValidationError::ControlCharacter { field });
    }
    if value == "."
        || value.contains("..")
        || value
            .bytes()
            .any(|b| matches!(b, b'/' | b'\\' | b'?' | b'#'))
    {
        return Err(ValidationError::PathTraversal { field });
    }
    Ok(value)
}
