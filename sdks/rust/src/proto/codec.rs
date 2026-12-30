//! Pure Sans-I/O HTTP request builders and response parsers for Flagship's
//! `/evaluate`, `/definitions`, OFREP, and SSE configuration-event endpoints.
//!
//! Uses only `http`, `url`, `serde_json`, and `flagship_eval` — zero network
//! clients, zero async runtime dependencies, zero wall-clock calls.

use std::fmt;
use std::time::Duration;

use crate::eval::{ValidatedSnapshot, Value, WireDefinitions};
use http::header::{
    ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, ETAG, IF_NONE_MATCH, USER_AGENT,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use serde::Deserialize;
use serde_json::{Map as JsonMap, Value as JsonValue};
use url::Url;

use super::context::NormalizedContext;
use super::retry::{is_retryable_status, parse_retry_after};
use super::sanitize::{REDACTED, sanitize_error_body, sanitize_error_message, sanitize_url};
use super::types::{
    AccountId, AppId, ConfigVersion, Etag, EventTicket, MAX_DEFINITIONS_BODY_BYTES,
    MAX_FLAG_KEY_LEN, MAX_FLAGS_COUNT, MAX_RESPONSE_BODY_BYTES, Secret,
};

/// Minimum server-advised SSE inactivity delay (10 seconds) to prevent tight reconnect storms.
pub const MIN_SSE_INACTIVITY_DELAY: Duration = Duration::from_secs(10);

/// Maximum server-advised SSE inactivity delay (24 hours).
pub const MAX_SSE_INACTIVITY_DELAY: Duration = Duration::from_secs(86_400);

/// Hop-by-hop, framing, and reserved protocol headers disallowed in user-supplied header layers.
const FORBIDDEN_USER_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "te",
    "upgrade",
    "trailer",
    EVENT_STREAM_CAPABILITY_HEADER,
];

/// Credential headers unconditionally stripped from public ticket-authenticated SSE requests.
const STRIPPED_SSE_CREDENTIAL_HEADERS: &[&str] = &[
    "authorization",
    "x-auth-key",
    "x-auth-email",
    "x-api-key",
    "cookie",
    "proxy-authorization",
];

/// Default Cloudflare Flagship API base URL.
pub const DEFAULT_BASE_URL: &str = "https://api.cloudflare.com";

/// Default SDK `User-Agent` header value.
pub const DEFAULT_USER_AGENT: &str =
    concat!("cloudflare-flagship-rust/", env!("CARGO_PKG_VERSION"));

/// Request header identifying the SDK and its version, e.g. `Flagship-SDK: rust/0.8.0`.
const SDK_HEADER: &str = "flagship-sdk";
const SDK_HEADER_VALUE: &str = concat!("rust/", env!("CARGO_PKG_VERSION"));

/// Request header advertising Flagship SSE configuration-event capability.
pub const EVENT_STREAM_CAPABILITY_HEADER: &str = "flagship-event-stream";

/// Header value for [`EVENT_STREAM_CAPABILITY_HEADER`] requesting SSE notifications.
pub const EVENT_STREAM_CAPABILITY_SSE: &str = "sse";

/// Query parameter carrying the SSE configuration version hint on follow-up fetches.
pub const FLAG_CONFIG_ETAG_PARAM: &str = "flagConfigEtag";

/// URL path prefix style for constructing Flagship endpoint URLs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApiPathStyle {
    /// Cloudflare public API gateway path:
    /// `/client/v4/accounts/{account_id}/flagship/apps/{app_id}/...`.
    #[default]
    CloudflareClientV4,
    /// Direct Flagship v1 API path:
    /// `/v1/{account_id}/apps/{app_id}/...`.
    DataPlaneV1,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EndpointTarget {
    App {
        base_url: Url,
        account_id: AccountId,
        app_id: AppId,
        path_style: ApiPathStyle,
    },
    Explicit {
        url: Url,
        account_id: Option<AccountId>,
    },
}

/// Validated endpoint base combining either a `(base_url, account_id, app_id)`
/// triple or an explicit full endpoint URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointBase {
    target: EndpointTarget,
}

impl EndpointBase {
    /// Creates a validated [`EndpointBase`] using [`ApiPathStyle::CloudflareClientV4`].
    #[must_use]
    pub const fn new(base_url: Url, account_id: AccountId, app_id: AppId) -> Self {
        Self {
            target: EndpointTarget::App {
                base_url,
                account_id,
                app_id,
                path_style: ApiPathStyle::CloudflareClientV4,
            },
        }
    }

    /// Creates an [`EndpointBase`] targeting an explicit full endpoint URL
    /// (for example, a custom Cloudflare Worker or API gateway proxy).
    #[must_use]
    pub const fn explicit(url: Url, account_id: Option<AccountId>) -> Self {
        Self {
            target: EndpointTarget::Explicit { url, account_id },
        }
    }

    /// Selects the URL path prefix style (Cloudflare v4 gateway vs direct v1 API).
    ///
    /// Has no effect when constructed via [`Self::explicit`].
    #[must_use]
    pub const fn with_path_style(mut self, path_style: ApiPathStyle) -> Self {
        if let EndpointTarget::App {
            path_style: style, ..
        } = &mut self.target
        {
            *style = path_style;
        }
        self
    }

    /// Returns the validated base or explicit [`Url`].
    #[must_use]
    pub const fn base_url(&self) -> &Url {
        match &self.target {
            EndpointTarget::App { base_url, .. } => base_url,
            EndpointTarget::Explicit { url, .. } => url,
        }
    }

    /// Returns the validated [`AccountId`], if configured.
    #[must_use]
    pub const fn account_id(&self) -> Option<&AccountId> {
        match &self.target {
            EndpointTarget::App { account_id, .. } => Some(account_id),
            EndpointTarget::Explicit { account_id, .. } => account_id.as_ref(),
        }
    }

    /// Returns the validated [`AppId`], if constructed from `(account_id, app_id)`.
    #[must_use]
    pub const fn app_id(&self) -> Option<&AppId> {
        match &self.target {
            EndpointTarget::App { app_id, .. } => Some(app_id),
            EndpointTarget::Explicit { .. } => None,
        }
    }

    /// Resolves the app-scoped URL for `resource_path` (e.g. `"evaluate"`,
    /// `"definitions"`, `"ofrep/v1/evaluate/flags"`).
    #[must_use]
    pub fn endpoint_url(&self, resource_path: &str) -> Url {
        match &self.target {
            EndpointTarget::App {
                base_url,
                account_id,
                app_id,
                path_style,
            } => {
                let mut url = base_url.clone();
                let base_path = url.path().trim_end_matches('/');
                let acct = escape_path_segment(account_id.as_str());
                let app = escape_path_segment(app_id.as_str());
                let resource = resource_path.trim_start_matches('/');

                let full_path = match path_style {
                    ApiPathStyle::CloudflareClientV4 => {
                        format!(
                            "{base_path}/client/v4/accounts/{acct}/flagship/apps/{app}/{resource}"
                        )
                    }
                    ApiPathStyle::DataPlaneV1 => {
                        format!("{base_path}/v1/{acct}/apps/{app}/{resource}")
                    }
                };

                url.set_path(&full_path);
                url.set_query(None);
                url.set_fragment(None);
                url
            }
            EndpointTarget::Explicit { url, .. } => {
                let mut resolved = url.clone();
                resolved.set_query(None);
                resolved.set_fragment(None);

                if resource_path == "definitions" {
                    let trimmed = resolved.path().trim_end_matches('/');
                    if let Some(prefix) = trimmed.strip_suffix("/evaluate") {
                        let new_path = format!("{prefix}/definitions");
                        resolved.set_path(&new_path);
                    }
                } else if let Some(flag_suffix) =
                    resource_path.strip_prefix("ofrep/v1/evaluate/flags/")
                {
                    let trimmed = resolved.path().trim_end_matches('/');
                    let new_path = format!("{trimmed}/{flag_suffix}");
                    resolved.set_path(&new_path);
                }

                resolved
            }
        }
    }
}

/// Returns `true` when an explicit server endpoint path can serve or derive `/definitions`
/// (i.e. its path ends in `/evaluate` or `/definitions`).
#[must_use]
pub(crate) fn explicit_endpoint_supports_definitions(url: &Url) -> bool {
    let trimmed = url.path().trim_end_matches('/');
    trimmed.ends_with("/evaluate") || trimmed.ends_with("/definitions")
}

/// Shared request header configuration applied to outbound Flagship HTTP requests.
#[derive(Clone, Default)]
pub struct RequestOptions {
    /// Optional bearer token applied as `Authorization: Bearer <token>`.
    pub auth_token: Option<Secret<String>>,
    /// Static user-configured headers (override SDK defaults and `auth_token`).
    pub static_headers: Vec<(String, String)>,
    /// Per-request dynamic headers (e.g. from a `HeaderFactory`; override static headers).
    pub dynamic_headers: Vec<(String, String)>,
    /// Optional custom `User-Agent` header value; defaults to [`DEFAULT_USER_AGENT`].
    pub user_agent: Option<String>,
}

impl fmt::Debug for RequestOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestOptions")
            .field("has_auth_token", &self.auth_token.is_some())
            .field("static_header_count", &self.static_headers.len())
            .field("dynamic_header_count", &self.dynamic_headers.len())
            .field("has_user_agent", &self.user_agent.is_some())
            .finish()
    }
}

/// Parameters for a `GET /definitions` request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DefinitionsRequestParams {
    /// Optional `If-None-Match` validator for conditional polling.
    pub if_none_match: Option<Etag>,
    /// Optional SSE configuration version hint sent as `?flagConfigEtag=<version>`.
    pub flag_config_etag: Option<ConfigVersion>,
    /// Whether to advertise `flagship-event-stream: sse` to discover an SSE ticket.
    pub enable_event_stream: bool,
}

/// Parameters for a `POST /ofrep/v1/evaluate/flags` bulk request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OfrepBulkRequestParams {
    /// Optional `If-None-Match` validator for conditional polling.
    pub if_none_match: Option<Etag>,
    /// Optional SSE configuration version hint sent as `?flagConfigEtag=<version>`.
    pub flag_config_etag: Option<ConfigVersion>,
    /// Whether to advertise `flagship-event-stream: sse` to discover an SSE ticket.
    pub enable_event_stream: bool,
}

/// Advertised SSE configuration stream extracted from a definitions or OFREP bulk response.
///
/// Intentionally does **not** implement [`Clone`] because it holds a move-only [`EventTicket`].
/// Its `stream_url` always has the secret `ticket` query parameter stripped so it cannot leak.
pub struct EventStreamAdvertisement {
    /// Base SSE endpoint URL with the `ticket` query parameter stripped.
    pub stream_url: Url,
    /// Move-only single-use SSE ticket extracted from the server advertisement.
    pub ticket: EventTicket,
    /// Optional server-advised inactivity timeout before reconnecting.
    pub inactivity_delay: Option<Duration>,
}

impl fmt::Debug for EventStreamAdvertisement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventStreamAdvertisement")
            .field("stream_url", &sanitize_url(&self.stream_url))
            .field("ticket", &self.ticket)
            .field("inactivity_delay", &self.inactivity_delay)
            .finish()
    }
}

/// Ticket-authenticated SSE connection request whose `Debug` and `Display`
/// implementations redact `?ticket=...` so the single-use ticket never leaks.
///
/// Intentionally does **not** implement [`Clone`] because it wraps a consumed
/// single-use [`EventTicket`].
///
/// # I/O Driver Security Requirements
///
/// Any transport driver (such as M5 `reqwest`) executing this request MUST:
/// - **Disable HTTP redirects** (e.g., `reqwest::redirect::Policy::none()`) so
///   the `?ticket=` query parameter is never forwarded to a redirect target.
/// - **Strip URLs from transport errors** (e.g., `reqwest::Error::without_url()`)
///   before logging, formatting, or returning errors.
pub struct SseConnectRequest {
    request: Request<()>,
    redacted_url: String,
}

impl SseConnectRequest {
    /// Returns the HTTP method (`GET`).
    #[must_use]
    pub fn method(&self) -> &Method {
        self.request.method()
    }

    /// Returns the sanitized SSE request headers.
    #[must_use]
    pub fn headers(&self) -> &HeaderMap {
        self.request.headers()
    }

    /// Returns the SSE URL with `?ticket=[REDACTED]` for safe diagnostics.
    #[must_use]
    pub fn redacted_url(&self) -> &str {
        &self.redacted_url
    }

    /// Consumes this wrapper and returns the underlying [`http::Request<()>`]
    /// containing the raw `?ticket=<token>` URI for immediate transport execution.
    ///
    /// Callers MUST disable redirects and call `reqwest::Error::without_url()`
    /// on any transport failure.
    #[must_use]
    pub fn into_http_request(self) -> Request<()> {
        self.request
    }
}

impl fmt::Debug for SseConnectRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SseConnectRequest")
            .field("method", self.request.method())
            .field("url", &self.redacted_url)
            .field("header_count", &self.request.headers().len())
            .finish()
    }
}

impl fmt::Display for SseConnectRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.request.method(), self.redacted_url)
    }
}

/// Classification of an HTTP response to an SSE `GET .../configuration-events` handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseConnectOutcome {
    /// HTTP `200 OK` with `Content-Type: text/event-stream` (stream ready to read).
    Connected,
    /// HTTP `401 Unauthorized` (expired or rejected single-use ticket).
    ///
    /// Transition SSE to backoff and rediscover a fresh ticket on the next bulk
    /// fetch without revoking provider auth.
    TicketRejected {
        /// Sanitized status description.
        message: String,
    },
    /// HTTP `403 Forbidden` (SSE notifications disabled / policy rollback).
    ///
    /// Fall back to periodic polling and retry SSE discovery on the poll cadence
    /// without revoking provider auth.
    NotificationsDisabled {
        /// Sanitized status description.
        message: String,
    },
    /// Transient rejection eligible for SSE backoff (`429`, `503`, `408`, `5xx`).
    RetryableError {
        /// HTTP status code.
        status: StatusCode,
        /// Optional parsed and clamped `Retry-After` delay.
        retry_after: Option<Duration>,
        /// Sanitized status description.
        message: String,
    },
    /// Non-retryable SSE endpoint failure (`404`, `405`, `426`, wrong `Content-Type`,
    /// `3xx` redirects, or other non-retryable `4xx`).
    NonRetryableError {
        /// HTTP status code.
        status: StatusCode,
        /// Sanitized status description.
        message: String,
    },
}

/// Parsed response from `POST /evaluate` or `GET /evaluate`.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteEvaluationResponse {
    /// Evaluated flag key.
    pub flag_key: String,
    /// Resolved JSON value (`None` permitted when `reason` is `"DISABLED"`).
    pub value: Option<Value>,
    /// Selected variant name, if present.
    pub variant: Option<String>,
    /// Flagship evaluation reason string (e.g. `"TARGETING_MATCH"`, `"STATIC"`).
    pub reason: String,
    /// Optional flag metadata key-value map.
    pub metadata: JsonMap<String, JsonValue>,
}

/// Parsed response from `GET /definitions`.
#[derive(Debug)]
pub enum DefinitionsResponse {
    /// HTTP `200 OK` carrying a validated snapshot and metadata.
    Updated {
        /// Pre-compiled immutable local evaluation snapshot.
        snapshot: ValidatedSnapshot,
        /// Optional response `ETag` header for subsequent `If-None-Match` requests.
        etag: Option<Etag>,
        /// Optional configuration version from `metadata.version`.
        version: Option<ConfigVersion>,
        /// Optional SSE stream advertisement with a move-only ticket.
        event_stream: Option<EventStreamAdvertisement>,
    },
    /// HTTP `304 Not Modified` confirming the cached snapshot is still current.
    NotModified {
        /// Optional refreshed `ETag` header returned with the `304` response.
        etag: Option<Etag>,
    },
}

/// Successful per-flag outcome inside an OFREP single or bulk evaluation response.
#[derive(Debug, Clone, PartialEq)]
pub struct OfrepFlagSuccess {
    /// Evaluated flag key.
    pub key: String,
    /// Evaluation reason (e.g. `"STATIC"`, `"TARGETING_MATCH"`, `"DISABLED"`).
    pub reason: String,
    /// Resolved value (`None` for disabled flags per OFREP `codeDefaultFlag` contract).
    pub value: Option<Value>,
    /// Resolved variation key, if present.
    pub variant: Option<String>,
    /// Optional flag metadata map.
    pub metadata: JsonMap<String, JsonValue>,
}

/// Per-flag error item inside an OFREP bulk evaluation response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfrepFlagError {
    /// Flag key that failed to evaluate, if reported.
    pub key: Option<String>,
    /// OpenFeature / OFREP error code string (e.g. `"PARSE_ERROR"`, `"FLAG_NOT_FOUND"`).
    pub error_code: String,
    /// Optional sanitized diagnostic details.
    pub error_details: Option<String>,
}

/// Individual flag entry in an OFREP bulk response.
#[derive(Debug, Clone, PartialEq)]
pub enum OfrepFlagOutcome {
    /// Flag evaluated cleanly.
    Success(OfrepFlagSuccess),
    /// Flag failed with an isolated per-flag OFREP error.
    Error(OfrepFlagError),
}

/// Decoded HTTP `200 OK` payload from `POST /ofrep/v1/evaluate/flags`.
#[derive(Debug)]
pub struct OfrepBulkPayload {
    /// Evaluated flag outcomes (both successes and isolated per-flag errors).
    pub flags: Vec<OfrepFlagOutcome>,
    /// Optional configuration version from `metadata.version`.
    pub version: Option<ConfigVersion>,
    /// Optional `ETag` response header over the evaluated results.
    pub etag: Option<Etag>,
    /// Optional SSE stream advertisement with a move-only ticket.
    pub event_stream: Option<EventStreamAdvertisement>,
}

/// Parsed response from `POST /ofrep/v1/evaluate/flags`.
#[derive(Debug)]
pub enum OfrepBulkResponse {
    /// HTTP `200 OK` with evaluated flags, version, `ETag`, and optional SSE stream.
    Evaluated(OfrepBulkPayload),
    /// HTTP `304 Not Modified` confirming previously evaluated results are unchanged.
    NotModified {
        /// Optional `ETag` header returned with the `304` response.
        etag: Option<Etag>,
    },
}

/// Error returned by pure HTTP request builders and response parsers.
///
/// All diagnostic strings are sanitized and bounded so untrusted server bodies,
/// tokens, and tickets never leak into `Display` or `Debug`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecError {
    /// Invalid base URL or stream URL configuration.
    InvalidUrl(String),
    /// Invalid header name, header value, or attempted CRLF injection.
    InvalidHeader(String),
    /// Invalid flag key or request parameter.
    InvalidInput(String),
    /// Response body exceeded the safety cap.
    ResponseTooLarge {
        /// HTTP status code of the oversized response.
        status: StatusCode,
        /// Configured byte limit.
        limit: usize,
    },
    /// Response payload exceeded the maximum permitted number of flags.
    TooManyFlags {
        /// Observed flag count.
        count: usize,
        /// Configured flag count limit.
        limit: usize,
    },
    /// Malformed or unexpected response JSON/schema.
    ParseError {
        /// HTTP status code of the response.
        status: StatusCode,
        /// Sanitized error message.
        message: String,
    },
    /// Authentication or authorization failure (`401` / `403`).
    Auth {
        /// `401 Unauthorized` or `403 Forbidden`.
        status: StatusCode,
        /// Sanitized non-sensitive status description.
        message: String,
    },
    /// Rate limit response (`429 Too Many Requests`).
    RateLimited {
        /// Optional parsed and clamped `Retry-After` delay.
        retry_after: Option<Duration>,
        /// Sanitized status message.
        message: String,
    },
    /// Other non-2xx HTTP status response.
    HttpStatus {
        /// HTTP status code.
        status: StatusCode,
        /// Optional sanitized server `errorCode` (e.g. `"FLAG_NOT_FOUND"`, `"PARSE_ERROR"`).
        error_code: Option<String>,
        /// Sanitized diagnostic message.
        message: String,
        /// Whether this status is eligible for retry.
        retryable: bool,
        /// Optional parsed and clamped `Retry-After` delay.
        retry_after: Option<Duration>,
    },
}

impl CodecError {
    /// Returns the HTTP status code associated with this error, if any.
    #[must_use]
    pub const fn status(&self) -> Option<StatusCode> {
        match self {
            Self::ResponseTooLarge { status, .. }
            | Self::ParseError { status, .. }
            | Self::Auth { status, .. }
            | Self::HttpStatus { status, .. } => Some(*status),
            Self::RateLimited { .. } => Some(StatusCode::TOO_MANY_REQUESTS),
            Self::InvalidUrl(_)
            | Self::InvalidHeader(_)
            | Self::InvalidInput(_)
            | Self::TooManyFlags { .. } => None,
        }
    }

    /// Returns `true` if this failure is transient and eligible for retry.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        match self {
            Self::RateLimited { .. } => true,
            Self::HttpStatus { retryable, .. } => *retryable,
            Self::InvalidUrl(_)
            | Self::InvalidHeader(_)
            | Self::InvalidInput(_)
            | Self::ResponseTooLarge { .. }
            | Self::TooManyFlags { .. }
            | Self::ParseError { .. }
            | Self::Auth { .. } => false,
        }
    }

    /// Returns any parsed `Retry-After` delay attached to this error.
    #[must_use]
    pub const fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::RateLimited { retry_after, .. } | Self::HttpStatus { retry_after, .. } => {
                *retry_after
            }
            _ => None,
        }
    }
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(msg)
            | Self::InvalidHeader(msg)
            | Self::InvalidInput(msg)
            | Self::ParseError { message: msg, .. }
            | Self::Auth { message: msg, .. }
            | Self::RateLimited { message: msg, .. }
            | Self::HttpStatus { message: msg, .. } => f.write_str(msg),
            Self::ResponseTooLarge { limit, .. } => {
                write!(f, "response body exceeded the {limit}-byte safety limit")
            }
            Self::TooManyFlags { count, limit } => {
                write!(
                    f,
                    "response contained {count} flags, exceeding maximum limit of {limit}"
                )
            }
        }
    }
}

impl std::error::Error for CodecError {}

/// Validates and parses an API base URL.
///
/// Requires `https://` unless `allow_insecure_http` is `true`. Rejects empty
/// strings, control characters, embedded credentials (`user:pass@host`),
/// invalid hosts, queries, and fragments.
///
/// # Errors
///
/// Returns [`CodecError::InvalidUrl`] if any constraint is violated.
pub fn parse_base_url(raw: &str, allow_insecure_http: bool) -> Result<Url, CodecError> {
    if raw.is_empty() {
        return Err(CodecError::InvalidUrl(
            "base URL must not be empty".to_owned(),
        ));
    }
    if raw.chars().any(char::is_control) {
        return Err(CodecError::InvalidUrl(
            "base URL must not contain control characters".to_owned(),
        ));
    }

    let url = Url::parse(raw)
        .map_err(|_| CodecError::InvalidUrl("base URL must be a valid absolute URL".to_owned()))?;

    validate_scheme_and_host(&url, allow_insecure_http, "base URL")?;

    if url.query().is_some() || url.fragment().is_some() {
        return Err(CodecError::InvalidUrl(
            "base URL must not contain a query or fragment".to_owned(),
        ));
    }

    Ok(url)
}

fn validate_scheme_and_host(
    url: &Url,
    allow_insecure_http: bool,
    label: &str,
) -> Result<(), CodecError> {
    let scheme_ok = match url.scheme() {
        "https" => true,
        "http" => allow_insecure_http,
        _ => false,
    };
    if !scheme_ok {
        let requirement = if allow_insecure_http {
            "http or https"
        } else {
            "https"
        };
        return Err(CodecError::InvalidUrl(format!(
            "{label} must use the {requirement} scheme"
        )));
    }

    if !url.has_host() || has_invalid_host(url) {
        return Err(CodecError::InvalidUrl(format!(
            "{label} must have a valid host"
        )));
    }

    if !url.username().is_empty() || url.password().is_some() {
        return Err(CodecError::InvalidUrl(format!(
            "{label} must not contain embedded credentials"
        )));
    }

    Ok(())
}

fn has_invalid_host(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return true;
    };
    let lower = host.to_ascii_lowercase();
    host.chars()
        .any(|c| c.is_control() || matches!(c, '{' | '}' | '"' | '`'))
        || lower.contains("%7b")
        || lower.contains("%7d")
        || lower.contains("%22")
        || lower.contains("%60")
}

/// Percent-encodes a single URL path segment safely without panicking or indexing.
#[must_use]
pub fn escape_path_segment(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for byte in value.bytes() {
        if is_path_escape_safe(byte) {
            escaped.push(char::from(byte));
        } else {
            escaped.push('%');
            escaped.push(hex_upper(byte >> 4));
            escaped.push(hex_upper(byte & 0x0f));
        }
    }
    escaped
}

const fn is_path_escape_safe(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'-' | b'_' | b'.' | b'~' | b'$' | b'&' | b'+' | b':' | b'=' | b'@'
        )
}

const fn hex_upper(nibble: u8) -> char {
    match nibble & 0x0f {
        0 => '0',
        1 => '1',
        2 => '2',
        3 => '3',
        4 => '4',
        5 => '5',
        6 => '6',
        7 => '7',
        8 => '8',
        9 => '9',
        10 => 'A',
        11 => 'B',
        12 => 'C',
        13 => 'D',
        14 => 'E',
        _ => 'F',
    }
}

/// Validates a header name/value pair and rejects any CRLF or control-character injection.
///
/// # Errors
///
/// Returns [`CodecError::InvalidHeader`] if `name` or `value` contains CR, LF,
/// NUL, or invalid HTTP header characters.
pub fn validate_header_pair(
    name: &str,
    value: &str,
) -> Result<(HeaderName, HeaderValue), CodecError> {
    if name.is_empty() || name.chars().any(char::is_control) {
        return Err(CodecError::InvalidHeader(
            "header name must be non-empty and free of control characters".to_owned(),
        ));
    }
    if value.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0'))
        || value.bytes().any(|b| b < 0x20 && b != b'\t' || b == 0x7f)
    {
        return Err(CodecError::InvalidHeader(
            "header value must not contain CR, LF, or control characters".to_owned(),
        ));
    }

    let header_name = HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| CodecError::InvalidHeader("invalid HTTP header name".to_owned()))?;
    let mut header_value = HeaderValue::from_str(value)
        .map_err(|_| CodecError::InvalidHeader("invalid HTTP header value".to_owned()))?;

    if header_name == AUTHORIZATION {
        header_value.set_sensitive(true);
    }

    Ok((header_name, header_value))
}

/// Merges headers with deterministic precedence:
/// `SDK defaults < auth_token < static_headers < dynamic_headers < protocol_headers`.
///
/// Replaces any existing entries for overridden header names while preserving
/// multi-value headers within a single layer. Marks `Authorization` and user
/// headers as sensitive.
///
/// # Errors
///
/// Returns [`CodecError::InvalidHeader`] if any header name, value, or auth token
/// is invalid or attempts CRLF injection.
pub fn merge_request_headers(
    options: &RequestOptions,
    include_auth: bool,
    has_json_body: bool,
    protocol_headers: &[(HeaderName, HeaderValue)],
) -> Result<HeaderMap, CodecError> {
    let mut headers = HeaderMap::new();

    // 1. SDK defaults.
    let ua_str = options.user_agent.as_deref().unwrap_or(DEFAULT_USER_AGENT);
    let (_, ua_val) = validate_header_pair("user-agent", ua_str)?;
    headers.insert(USER_AGENT, ua_val);
    headers.insert(SDK_HEADER, HeaderValue::from_static(SDK_HEADER_VALUE));
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    if has_json_body {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }

    // 2. Bearer auth header (when enabled and configured).
    if include_auth
        && let Some(token) = &options.auth_token
        && !token.expose().is_empty()
    {
        let raw = token.expose();
        if !raw.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(CodecError::InvalidHeader(
                "auth token must contain only visible ASCII characters without whitespace"
                    .to_owned(),
            ));
        }
        let mut val = HeaderValue::from_str(&format!("Bearer {raw}")).map_err(|_| {
            CodecError::InvalidHeader("auth token could not be encoded as header".to_owned())
        })?;
        val.set_sensitive(true);
        headers.insert(AUTHORIZATION, val);
    }

    // 3. Static user headers.
    apply_header_layer(&mut headers, &options.static_headers, true)?;

    // 4. Dynamic user headers (e.g. HeaderFactory).
    apply_header_layer(&mut headers, &options.dynamic_headers, true)?;

    // 5. Protocol-specific headers (If-None-Match, SSE headers, etc.).
    let mut cleared = Vec::new();
    for (name, value) in protocol_headers {
        if !cleared.contains(name) {
            headers.remove(name);
            cleared.push(name.clone());
        }
        headers.append(name.clone(), value.clone());
    }

    Ok(headers)
}

fn apply_header_layer(
    dest: &mut HeaderMap,
    layer: &[(String, String)],
    mark_sensitive: bool,
) -> Result<(), CodecError> {
    let mut parsed = Vec::with_capacity(layer.len());
    for (name, value) in layer {
        let (hn, mut hv) = validate_header_pair(name, value)?;
        if FORBIDDEN_USER_HEADERS.contains(&hn.as_str()) {
            return Err(CodecError::InvalidHeader(format!(
                "user header '{}' is not permitted",
                hn.as_str()
            )));
        }
        if mark_sensitive {
            hv.set_sensitive(true);
        }
        parsed.push((hn, hv));
    }

    let mut cleared = Vec::new();
    for (name, value) in parsed {
        if !cleared.contains(&name) {
            dest.remove(&name);
            cleared.push(name.clone());
        }
        dest.append(name, value);
    }

    Ok(())
}

/// Validates a Flagship flag key slug (1..=64 ASCII alphanumeric, `_`, `-` characters)
/// without silently trimming surrounding whitespace.
fn validate_flag_key(flag_key: &str) -> Result<&str, CodecError> {
    if flag_key.is_empty() {
        return Err(CodecError::InvalidInput(
            "flag_key must not be empty".to_owned(),
        ));
    }
    if flag_key.len() > MAX_FLAG_KEY_LEN {
        return Err(CodecError::InvalidInput(format!(
            "flag_key must contain at most {MAX_FLAG_KEY_LEN} characters"
        )));
    }
    if !flag_key
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(CodecError::InvalidInput(
            "flag_key must contain only alphanumeric characters, hyphens, and underscores"
                .to_owned(),
        ));
    }
    Ok(flag_key)
}

/// Builds a `POST .../evaluate` request with a JSON body `{"flagKey": ..., "context": ...}`.
///
/// # Errors
///
/// Returns [`CodecError`] if `flag_key` is invalid, headers are invalid, or
/// JSON serialization fails.
pub fn build_evaluate_request(
    endpoint: &EndpointBase,
    flag_key: &str,
    context: &NormalizedContext,
    options: &RequestOptions,
) -> Result<Request<Vec<u8>>, CodecError> {
    let flag_key = validate_flag_key(flag_key)?;
    let url = endpoint.endpoint_url("evaluate");
    let body = context
        .to_evaluate_body(flag_key)
        .map_err(|err| CodecError::InvalidInput(err.to_string()))?;
    let headers = merge_request_headers(options, true, true, &[])?;

    assemble_request(Method::POST, &url, headers, body)
}

/// Builds a `GET .../evaluate?flagKey=...` request for primitive-only contexts.
///
/// # Errors
///
/// Returns [`CodecError`] if `flag_key` is invalid, the context requires `POST`,
/// or headers are invalid.
pub fn build_evaluate_get_request(
    endpoint: &EndpointBase,
    flag_key: &str,
    context: &NormalizedContext,
    options: &RequestOptions,
) -> Result<Request<Vec<u8>>, CodecError> {
    let flag_key = validate_flag_key(flag_key)?;
    let pairs = context
        .query_pairs(flag_key)
        .map_err(|err| CodecError::InvalidInput(err.to_string()))?;

    let mut url = endpoint.endpoint_url("evaluate");
    url.query_pairs_mut().extend_pairs(pairs);
    let headers = merge_request_headers(options, true, false, &[])?;

    assemble_request(Method::GET, &url, headers, Vec::new())
}

/// Builds a `GET .../definitions` request with optional `If-None-Match`,
/// `?flagConfigEtag=<version>`, and `flagship-event-stream: sse`.
///
/// # Errors
///
/// Returns [`CodecError`] if header construction or HTTP request assembly fails.
pub fn build_definitions_request(
    endpoint: &EndpointBase,
    params: &DefinitionsRequestParams,
    options: &RequestOptions,
) -> Result<Request<Vec<u8>>, CodecError> {
    let mut url = endpoint.endpoint_url("definitions");
    if let Some(version) = &params.flag_config_etag {
        url.query_pairs_mut()
            .append_pair(FLAG_CONFIG_ETAG_PARAM, version.as_str());
    }

    let mut proto_headers = Vec::new();
    if let Some(etag) = &params.if_none_match {
        let val = HeaderValue::from_str(etag.as_str())
            .map_err(|_| CodecError::InvalidHeader("invalid If-None-Match header".to_owned()))?;
        proto_headers.push((IF_NONE_MATCH, val));
    }
    if params.enable_event_stream {
        proto_headers.push((
            HeaderName::from_static(EVENT_STREAM_CAPABILITY_HEADER),
            HeaderValue::from_static(EVENT_STREAM_CAPABILITY_SSE),
        ));
    }

    let headers = merge_request_headers(options, true, false, &proto_headers)?;
    assemble_request(Method::GET, &url, headers, Vec::new())
}

/// Builds a `POST .../ofrep/v1/evaluate/flags` bulk evaluation request.
///
/// # Errors
///
/// Returns [`CodecError`] if header construction, body serialization, or request
/// assembly fails.
pub fn build_ofrep_bulk_request(
    endpoint: &EndpointBase,
    context: &NormalizedContext,
    params: &OfrepBulkRequestParams,
    options: &RequestOptions,
) -> Result<Request<Vec<u8>>, CodecError> {
    let mut url = endpoint.endpoint_url("ofrep/v1/evaluate/flags");
    if let Some(version) = &params.flag_config_etag {
        url.query_pairs_mut()
            .append_pair(FLAG_CONFIG_ETAG_PARAM, version.as_str());
    }

    let body = context
        .to_ofrep_body()
        .map_err(|err| CodecError::InvalidInput(err.to_string()))?;

    let mut proto_headers = Vec::new();
    if let Some(etag) = &params.if_none_match {
        let val = HeaderValue::from_str(etag.as_str())
            .map_err(|_| CodecError::InvalidHeader("invalid If-None-Match header".to_owned()))?;
        proto_headers.push((IF_NONE_MATCH, val));
    }
    if params.enable_event_stream {
        proto_headers.push((
            HeaderName::from_static(EVENT_STREAM_CAPABILITY_HEADER),
            HeaderValue::from_static(EVENT_STREAM_CAPABILITY_SSE),
        ));
    }

    let headers = merge_request_headers(options, true, true, &proto_headers)?;
    assemble_request(Method::POST, &url, headers, body)
}

/// Builds a `POST .../ofrep/v1/evaluate/flags/{flag_key}` single-flag OFREP request.
///
/// # Errors
///
/// Returns [`CodecError`] if `flag_key` is invalid, serialization fails, or
/// headers are invalid.
pub fn build_ofrep_single_request(
    endpoint: &EndpointBase,
    flag_key: &str,
    context: &NormalizedContext,
    options: &RequestOptions,
) -> Result<Request<Vec<u8>>, CodecError> {
    let flag_key = validate_flag_key(flag_key)?;
    let escaped_key = escape_path_segment(flag_key);
    let url = endpoint.endpoint_url(&format!("ofrep/v1/evaluate/flags/{escaped_key}"));
    let body = context
        .to_ofrep_body()
        .map_err(|err| CodecError::InvalidInput(err.to_string()))?;
    let headers = merge_request_headers(options, true, true, &[])?;

    assemble_request(Method::POST, &url, headers, body)
}

/// Builds an SSE connection `GET` request by **consuming** a move-only [`EventTicket`].
///
/// Drops any non-ticket query parameters (Flagship's SSE endpoint returns `401`
/// if `searchParams.size !== 1`), attaches `?ticket=<consumed_ticket>`, sets
/// `Accept: text/event-stream` and `Cache-Control: no-cache`, and strips all
/// credential headers (`Authorization`, `X-Auth-Key`, `X-Auth-Email`,
/// `X-Api-Key`, `Cookie`, `Proxy-Authorization`, and any `cf-access-*` header).
///
/// Returns a redacted [`SseConnectRequest`] whose `Debug` and `Display` never
/// expose the raw ticket.
///
/// # Errors
///
/// Returns [`CodecError`] if `stream_url` fails scheme/host/credential validation
/// or if any extra header is invalid or forbidden.
pub fn build_sse_connect_request(
    stream_url: &Url,
    ticket: EventTicket,
    allow_insecure_http: bool,
    extra_headers: &[(String, String)],
) -> Result<SseConnectRequest, CodecError> {
    validate_scheme_and_host(stream_url, allow_insecure_http, "SSE stream URL")?;

    let consumed_ticket = ticket.consume();

    let mut url = stream_url.clone();
    url.set_fragment(None);
    // Drop ALL non-ticket query params; Flagship's SSE Worker requires `searchParams.size === 1`.
    url.set_query(None);

    let mut redacted_url = url.to_string();
    redacted_url.push_str("?ticket=");
    redacted_url.push_str(REDACTED);

    url.query_pairs_mut()
        .append_pair("ticket", &consumed_ticket);

    let options = RequestOptions {
        auth_token: None,
        static_headers: extra_headers.to_vec(),
        dynamic_headers: Vec::new(),
        user_agent: None,
    };

    let proto_headers = [
        (ACCEPT, HeaderValue::from_static("text/event-stream")),
        (CACHE_CONTROL, HeaderValue::from_static("no-cache")),
    ];

    let mut headers = merge_request_headers(&options, false, false, &proto_headers)?;
    strip_sse_credential_headers(&mut headers);

    let mut builder = Request::builder().method(Method::GET).uri(url.as_str());
    if let Some(map) = builder.headers_mut() {
        *map = headers;
    }
    let request = builder
        .body(())
        .map_err(|_| CodecError::InvalidUrl("failed to construct SSE HTTP request".to_owned()))?;

    Ok(SseConnectRequest {
        request,
        redacted_url,
    })
}

fn strip_sse_credential_headers(headers: &mut HeaderMap) {
    let to_remove: Vec<HeaderName> = headers
        .keys()
        .filter(|name| {
            let s = name.as_str();
            STRIPPED_SSE_CREDENTIAL_HEADERS.contains(&s) || s.starts_with("cf-access-")
        })
        .cloned()
        .collect();
    for name in to_remove {
        headers.remove(&name);
    }
}

/// Classifies an HTTP response received from Flagship's public SSE endpoint
/// (`GET .../configuration-events?ticket=...`).
///
/// Handles `200` (verifying `Content-Type` starts with `text/event-stream`),
/// `401` (expired/invalid ticket), `403` (policy rollback / notifications disabled),
/// `404`, `405`, `426`, `429` (with `Retry-After`), `503`, and other statuses.
#[must_use]
pub fn classify_sse_connect_response(
    status: StatusCode,
    headers: &HeaderMap,
    now_epoch_secs: u64,
) -> SseConnectOutcome {
    if status == StatusCode::OK {
        let is_event_stream = headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|ct| ct.split(';').next())
            .is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case("text/event-stream"));
        if is_event_stream {
            return SseConnectOutcome::Connected;
        }
        return SseConnectOutcome::NonRetryableError {
            status,
            message: "SSE response did not return Content-Type: text/event-stream".to_owned(),
        };
    }

    let retry_after = headers
        .get(http::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| parse_retry_after(s, now_epoch_secs));

    match status {
        StatusCode::UNAUTHORIZED => SseConnectOutcome::TicketRejected {
            message: "HTTP 401: Unauthorized (SSE ticket expired or rejected)".to_owned(),
        },
        StatusCode::FORBIDDEN => SseConnectOutcome::NotificationsDisabled {
            message: "HTTP 403: Forbidden (SSE notifications unavailable)".to_owned(),
        },
        StatusCode::NOT_FOUND => SseConnectOutcome::NonRetryableError {
            status,
            message: "HTTP 404: Not Found".to_owned(),
        },
        StatusCode::METHOD_NOT_ALLOWED => SseConnectOutcome::NonRetryableError {
            status,
            message: "HTTP 405: Method Not Allowed".to_owned(),
        },
        StatusCode::UPGRADE_REQUIRED => SseConnectOutcome::NonRetryableError {
            status,
            message: "HTTP 426: Upgrade Required".to_owned(),
        },
        StatusCode::TOO_MANY_REQUESTS => SseConnectOutcome::RetryableError {
            status,
            retry_after,
            message: "HTTP 429: Too Many Requests".to_owned(),
        },
        StatusCode::SERVICE_UNAVAILABLE => SseConnectOutcome::RetryableError {
            status,
            retry_after,
            message: "HTTP 503: Service Unavailable".to_owned(),
        },
        other if is_retryable_status(other) => SseConnectOutcome::RetryableError {
            status: other,
            retry_after,
            message: format!(
                "HTTP {}: {}",
                other.as_u16(),
                other.canonical_reason().unwrap_or("Retryable Error")
            ),
        },
        other => SseConnectOutcome::NonRetryableError {
            status: other,
            message: format!(
                "HTTP {}: {}",
                other.as_u16(),
                other.canonical_reason().unwrap_or("Error")
            ),
        },
    }
}

fn assemble_request(
    method: Method,
    url: &Url,
    headers: HeaderMap,
    body: Vec<u8>,
) -> Result<Request<Vec<u8>>, CodecError> {
    let mut builder = Request::builder().method(method).uri(url.as_str());
    if let Some(map) = builder.headers_mut() {
        *map = headers;
    }
    builder
        .body(body)
        .map_err(|_| CodecError::InvalidUrl("failed to construct HTTP request".to_owned()))
}

/// Deserializes a JSON field that is **present** on the wire, preserving explicit
/// JSON `null` as `Some(JsonValue::Null)` so callers can distinguish it from an
/// absent field (`None` via `#[serde(default)]`).
fn deserialize_present_json_value<'de, D>(deserializer: D) -> Result<Option<JsonValue>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    JsonValue::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireEvalResponse {
    flag_key: String,
    #[serde(default, deserialize_with = "deserialize_present_json_value")]
    value: Option<JsonValue>,
    #[serde(default)]
    variant: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    metadata: Option<JsonValue>,
}

fn is_json_object_bytes(body: &[u8]) -> bool {
    body.iter()
        .copied()
        .find(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        == Some(b'{')
}

/// Parses an HTTP response from `POST /evaluate` or `GET /evaluate`.
///
/// # Errors
///
/// Returns [`CodecError`] on non-200 statuses, oversized bodies, or malformed JSON.
pub fn parse_evaluate_response(
    response: &Response<Vec<u8>>,
    now_epoch_secs: u64,
) -> Result<RemoteEvaluationResponse, CodecError> {
    let status = response.status();
    let body = response.body();

    if status != StatusCode::OK {
        return Err(classify_http_error(
            status,
            response.headers(),
            body,
            now_epoch_secs,
        ));
    }

    check_body_size(status, body, MAX_RESPONSE_BODY_BYTES)?;

    if !is_json_object_bytes(body) {
        return Err(CodecError::ParseError {
            status,
            message: "evaluation response JSON must be an object".to_owned(),
        });
    }

    let wire: WireEvalResponse =
        serde_json::from_slice(body).map_err(|_| CodecError::ParseError {
            status,
            message: "evaluation response JSON could not be parsed".to_owned(),
        })?;

    let reason = wire.reason.unwrap_or_else(|| "DEFAULT".to_owned());
    let value = match wire.value {
        Some(v) => Some(Value::from(v)),
        None if reason.eq_ignore_ascii_case("DISABLED") => None,
        None => {
            return Err(CodecError::ParseError {
                status,
                message: "evaluation response JSON is missing required 'value' field".to_owned(),
            });
        }
    };

    let metadata = match wire.metadata {
        Some(JsonValue::Object(map)) => map,
        _ => JsonMap::new(),
    };

    Ok(RemoteEvaluationResponse {
        flag_key: wire.flag_key,
        value,
        variant: wire.variant.filter(|v| !v.is_empty()),
        reason,
        metadata,
    })
}

/// Parses an HTTP response from `GET /definitions`.
///
/// Handles `304 Not Modified`, `200 OK` (with `ETag`, `metadata.version`, and
/// optional `eventStreams`), enforces [`MAX_DEFINITIONS_BODY_BYTES`] and
/// [`MAX_FLAGS_COUNT`], and sanitizes error responses.
///
/// # Errors
///
/// Returns [`CodecError`] on non-200/304 statuses, oversized bodies, excessive
/// flag counts, or invalid definitions JSON.
pub fn parse_definitions_response(
    response: &Response<Vec<u8>>,
    now_epoch_secs: u64,
) -> Result<DefinitionsResponse, CodecError> {
    parse_definitions_response_with_scheme_policy(response, now_epoch_secs, true)
}

/// Parses an HTTP response from `GET /definitions`, applying `allow_insecure_http`
/// when selecting an SSE advertisement from `eventStreams`.
///
/// # Errors
///
/// Returns [`CodecError`] on non-200/304 statuses, oversized bodies, excessive
/// flag counts, or invalid definitions JSON.
pub fn parse_definitions_response_with_scheme_policy(
    response: &Response<Vec<u8>>,
    now_epoch_secs: u64,
    allow_insecure_http: bool,
) -> Result<DefinitionsResponse, CodecError> {
    let status = response.status();
    let etag = extract_etag(response.headers());

    if status == StatusCode::NOT_MODIFIED {
        return Ok(DefinitionsResponse::NotModified { etag });
    }

    let body = response.body();
    if status != StatusCode::OK {
        return Err(classify_http_error(
            status,
            response.headers(),
            body,
            now_epoch_secs,
        ));
    }

    check_body_size(status, body, MAX_DEFINITIONS_BODY_BYTES)?;

    let wire = WireDefinitions::from_json_bytes(body).map_err(|err| CodecError::ParseError {
        status,
        message: sanitize_error_message(&err.to_string()),
    })?;

    if wire.len() > MAX_FLAGS_COUNT {
        return Err(CodecError::TooManyFlags {
            count: wire.len(),
            limit: MAX_FLAGS_COUNT,
        });
    }

    // Reuse `wire.version()` directly to avoid re-parsing `metadata`, and only
    // scan for `eventStreams` when that key appears in the response payload.
    let version = wire.version().and_then(|raw| ConfigVersion::new(raw).ok());
    let event_stream = if contains_subslice(body, b"eventStreams") {
        serde_json::from_slice::<EventStreamsEnvelopeOnly>(body)
            .ok()
            .and_then(|env| extract_event_stream(env.event_streams.as_ref(), allow_insecure_http))
    } else {
        None
    };
    let snapshot = wire.compile();

    Ok(DefinitionsResponse::Updated {
        snapshot,
        etag,
        version,
        event_stream,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireBulkResponse {
    flags: Vec<JsonValue>,
    #[serde(default)]
    metadata: Option<JsonValue>,
    #[serde(default)]
    event_streams: Option<JsonValue>,
}

/// Parses an HTTP response from `POST /ofrep/v1/evaluate/flags`.
///
/// Handles `304 Not Modified`, `200 OK` (`flags`, `metadata.version`, `ETag`,
/// optional `eventStreams` ticket), `429` with `Retry-After`, `401`/`403` auth
/// errors, and sanitized `4xx`/`5xx` responses.
///
/// # Errors
///
/// Returns [`CodecError`] on error statuses, oversized bodies, excessive flag
/// counts, or malformed OFREP JSON.
pub fn parse_ofrep_bulk_response(
    response: &Response<Vec<u8>>,
    now_epoch_secs: u64,
) -> Result<OfrepBulkResponse, CodecError> {
    parse_ofrep_bulk_response_with_scheme_policy(response, now_epoch_secs, true)
}

/// Parses an HTTP response from `POST /ofrep/v1/evaluate/flags`, applying
/// `allow_insecure_http` when selecting an SSE advertisement from `eventStreams`.
///
/// # Errors
///
/// Returns [`CodecError`] on error statuses, oversized bodies, excessive flag
/// counts, or malformed OFREP JSON.
pub fn parse_ofrep_bulk_response_with_scheme_policy(
    response: &Response<Vec<u8>>,
    now_epoch_secs: u64,
    allow_insecure_http: bool,
) -> Result<OfrepBulkResponse, CodecError> {
    let status = response.status();
    let etag = extract_etag(response.headers());

    if status == StatusCode::NOT_MODIFIED {
        return Ok(OfrepBulkResponse::NotModified { etag });
    }

    let body = response.body();
    if status != StatusCode::OK {
        return Err(classify_http_error(
            status,
            response.headers(),
            body,
            now_epoch_secs,
        ));
    }

    check_body_size(status, body, MAX_DEFINITIONS_BODY_BYTES)?;

    if !is_json_object_bytes(body) {
        return Err(CodecError::ParseError {
            status,
            message: "OFREP bulk response JSON must be an object".to_owned(),
        });
    }

    let wire: WireBulkResponse =
        serde_json::from_slice(body).map_err(|_| CodecError::ParseError {
            status,
            message: "OFREP bulk response JSON could not be parsed".to_owned(),
        })?;

    if wire.flags.len() > MAX_FLAGS_COUNT {
        return Err(CodecError::TooManyFlags {
            count: wire.flags.len(),
            limit: MAX_FLAGS_COUNT,
        });
    }

    let mut flags = Vec::with_capacity(wire.flags.len());
    for item in wire.flags {
        let outcome = match parse_ofrep_flag_item(status, item) {
            Ok(outcome) => outcome,
            Err(err) => OfrepFlagOutcome::Error(OfrepFlagError {
                key: None,
                error_code: "PARSE_ERROR".to_owned(),
                error_details: Some(err.to_string()),
            }),
        };
        flags.push(outcome);
    }

    let version = extract_version(wire.metadata.as_ref());
    let event_stream = extract_event_stream(wire.event_streams.as_ref(), allow_insecure_http);

    Ok(OfrepBulkResponse::Evaluated(OfrepBulkPayload {
        flags,
        version,
        etag,
        event_stream,
    }))
}

/// Parses an HTTP response from `POST /ofrep/v1/evaluate/flags/{flag_key}`.
///
/// # Errors
///
/// Returns [`CodecError`] on non-200 statuses, oversized bodies, or malformed OFREP JSON.
pub fn parse_ofrep_single_response(
    response: &Response<Vec<u8>>,
    now_epoch_secs: u64,
) -> Result<OfrepFlagSuccess, CodecError> {
    let status = response.status();
    let body = response.body();

    if status != StatusCode::OK {
        return Err(classify_http_error(
            status,
            response.headers(),
            body,
            now_epoch_secs,
        ));
    }

    check_body_size(status, body, MAX_RESPONSE_BODY_BYTES)?;

    let raw: JsonValue = serde_json::from_slice(body).map_err(|_| CodecError::ParseError {
        status,
        message: "OFREP single response JSON could not be parsed".to_owned(),
    })?;

    match parse_ofrep_flag_item(status, raw)? {
        OfrepFlagOutcome::Success(ok) => Ok(ok),
        OfrepFlagOutcome::Error(err) => Err(CodecError::ParseError {
            status,
            message: err
                .error_details
                .unwrap_or_else(|| format!("OFREP flag error: {}", err.error_code)),
        }),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventStreamsEnvelopeOnly {
    #[serde(default)]
    event_streams: Option<JsonValue>,
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn extract_etag(headers: &HeaderMap) -> Option<Etag> {
    let raw = headers.get(ETAG)?.to_str().ok()?.trim();
    Etag::new(raw).ok()
}

fn extract_version(metadata: Option<&JsonValue>) -> Option<ConfigVersion> {
    let raw = metadata?.as_object()?.get("version")?.as_str()?;
    ConfigVersion::new(raw).ok()
}

fn parse_inactivity_delay(value: Option<&JsonValue>) -> Option<Duration> {
    let val = value?;
    if let Some(secs) = val.as_u64() {
        return Some(
            Duration::from_secs(secs).clamp(MIN_SSE_INACTIVITY_DELAY, MAX_SSE_INACTIVITY_DELAY),
        );
    }
    if let Some(secs_f) = val.as_f64()
        && secs_f.is_finite()
        && secs_f >= 0.0
    {
        let clamped = secs_f.clamp(
            MIN_SSE_INACTIVITY_DELAY.as_secs_f64(),
            MAX_SSE_INACTIVITY_DELAY.as_secs_f64(),
        );
        return Duration::try_from_secs_f64(clamped).ok();
    }
    None
}

fn extract_event_stream(
    streams: Option<&JsonValue>,
    allow_insecure_http: bool,
) -> Option<EventStreamAdvertisement> {
    let entries = streams?.as_array()?;
    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(stream_type) = obj.get("type").and_then(JsonValue::as_str) else {
            continue;
        };
        if !stream_type.eq_ignore_ascii_case("sse") {
            continue;
        }
        let Some(raw_url) = obj.get("url").and_then(JsonValue::as_str) else {
            tracing::warn!(
                reason = "missing_url",
                "skipping SSE eventStreams entry without a string url"
            );
            continue;
        };
        let Ok(mut parsed_url) = Url::parse(raw_url) else {
            tracing::warn!(
                reason = "invalid_url",
                "skipping SSE eventStreams entry with unparseable url"
            );
            continue;
        };
        let scheme_allowed = parsed_url.scheme() == "https"
            || (allow_insecure_http && parsed_url.scheme() == "http");
        if !scheme_allowed || !parsed_url.has_host() || has_invalid_host(&parsed_url) {
            tracing::warn!(
                reason = if parsed_url.scheme() == "http" && !allow_insecure_http {
                    "insecure_http_disallowed"
                } else {
                    "unsafe_url"
                },
                "skipping SSE eventStreams entry with disallowed scheme or invalid host"
            );
            continue;
        }
        if !parsed_url.username().is_empty() || parsed_url.password().is_some() {
            tracing::warn!(
                reason = "url_contains_credentials",
                "skipping SSE eventStreams entry whose url contains embedded credentials"
            );
            continue;
        }

        // Extract `ticket` from query string (Flagship SSE wire format),
        // falling back to an explicit JSON `ticket` field if present.
        let mut extracted_ticket: Option<String> = None;
        for (k, v) in parsed_url.query_pairs() {
            if k.eq_ignore_ascii_case("ticket") && extracted_ticket.is_none() {
                extracted_ticket = Some(v.into_owned());
            }
        }
        let json_ticket = obj
            .get("ticket")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);

        let Some(raw_ticket) = extracted_ticket.or(json_ticket) else {
            tracing::warn!(
                reason = "missing_ticket",
                "skipping SSE eventStreams entry without a ticket"
            );
            continue;
        };
        let ticket = match EventTicket::new(raw_ticket) {
            Ok(ticket) => ticket,
            Err(err) => {
                tracing::warn!(
                    reason = %err,
                    "skipping SSE eventStreams entry with invalid ticket"
                );
                continue;
            }
        };

        // Strip secret ticket and all query/fragment components from stored stream URL.
        parsed_url.set_query(None);
        parsed_url.set_fragment(None);

        let inactivity_delay = parse_inactivity_delay(obj.get("inactivityDelaySec"));

        return Some(EventStreamAdvertisement {
            stream_url: parsed_url,
            ticket,
            inactivity_delay,
        });
    }
    None
}

fn parse_ofrep_flag_item(
    status: StatusCode,
    item: JsonValue,
) -> Result<OfrepFlagOutcome, CodecError> {
    let JsonValue::Object(mut obj) = item else {
        return Err(CodecError::ParseError {
            status,
            message: "OFREP flag item must be a JSON object".to_owned(),
        });
    };

    if let Some(code_json) = obj.get("errorCode")
        && !code_json.is_null()
    {
        let key = obj
            .get("key")
            .and_then(JsonValue::as_str)
            .filter(|k| !k.is_empty())
            .map(str::to_owned);
        let error_code = code_json
            .as_str()
            .and_then(sanitize_server_code)
            .unwrap_or_else(|| "GENERAL".to_owned());
        let error_details = obj
            .get("errorDetails")
            .and_then(JsonValue::as_str)
            .map(sanitize_error_message);
        return Ok(OfrepFlagOutcome::Error(OfrepFlagError {
            key,
            error_code,
            error_details,
        }));
    }

    let key = obj
        .remove("key")
        .and_then(|v| match v {
            JsonValue::String(s) if !s.is_empty() => Some(s),
            _ => None,
        })
        .ok_or_else(|| CodecError::ParseError {
            status,
            message: "OFREP flag item is missing required non-empty string 'key'".to_owned(),
        })?;

    let reason = obj
        .remove("reason")
        .and_then(|v| match v {
            JsonValue::String(s) => Some(s),
            _ => None,
        })
        .unwrap_or_else(|| "DEFAULT".to_owned());

    let value = obj.remove("value").map(Value::from);
    let variant = obj.remove("variant").and_then(|v| match v {
        JsonValue::String(s) if !s.is_empty() => Some(s),
        _ => None,
    });
    let metadata = match obj.remove("metadata") {
        Some(JsonValue::Object(map)) => map,
        _ => JsonMap::new(),
    };

    Ok(OfrepFlagOutcome::Success(OfrepFlagSuccess {
        key,
        reason,
        value,
        variant,
        metadata,
    }))
}

fn check_body_size(status: StatusCode, body: &[u8], limit: usize) -> Result<(), CodecError> {
    if body.len() > limit {
        return Err(CodecError::ResponseTooLarge { status, limit });
    }
    Ok(())
}

fn classify_http_error(
    status: StatusCode,
    headers: &HeaderMap,
    body: &[u8],
    now_epoch_secs: u64,
) -> CodecError {
    let retry_after = headers
        .get(http::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| parse_retry_after(s, now_epoch_secs));

    // Auth errors never expose raw response bodies (may contain internal auth details).
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return CodecError::Auth {
            status,
            message: format!(
                "HTTP {}: {}",
                status.as_u16(),
                status.canonical_reason().unwrap_or("Auth Error")
            ),
        };
    }

    if status == StatusCode::TOO_MANY_REQUESTS {
        return CodecError::RateLimited {
            retry_after,
            message: "HTTP 429: Too Many Requests".to_owned(),
        };
    }

    let server_code = extract_server_error_code(body);
    let body_msg = if matches!(status, StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND) {
        sanitize_error_body(body)
    } else {
        None
    };

    let message = body_msg.unwrap_or_else(|| {
        format!(
            "HTTP {}: {}",
            status.as_u16(),
            status.canonical_reason().unwrap_or("Error")
        )
    });

    // Server-reported PARSE_ERROR (invalid flag configuration) is deterministic, never retry.
    let retryable = if server_code.as_deref() == Some("PARSE_ERROR") {
        false
    } else {
        is_retryable_status(status)
    };

    CodecError::HttpStatus {
        status,
        error_code: server_code,
        message,
        retryable,
        retry_after,
    }
}

fn extract_server_error_code(body: &[u8]) -> Option<String> {
    let bounded = body
        .get(..super::types::MAX_ERROR_BODY_BYTES)
        .unwrap_or(body);
    let value: JsonValue = serde_json::from_slice(bounded).ok()?;
    let raw = value.as_object()?.get("errorCode")?.as_str()?;
    sanitize_server_code(raw)
}

fn sanitize_server_code(code: &str) -> Option<String> {
    if code.is_empty() || code.len() > 64 || !code.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    Some(code.to_owned())
}
