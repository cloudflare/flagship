//! Production `reqwest`-backed HTTP and SSE transport driver shared by server
//! and client Flagship providers.
//!
//! # Security & Resource Guarantees
//!
//! - **No HTTP redirects**: configured unconditionally with
//!   [`reqwest::redirect::Policy::none()`] so `Authorization` headers and
//!   single-use `?ticket=` query parameters can never leak cross-origin.
//! - **No ambient proxy interception by default**: configured with `.no_proxy()`
//!   unless explicitly opted in via [`HttpTransport::with_env_proxy`], so ambient
//!   `HTTP(S)_PROXY` environment variables cannot silently intercept bearer tokens.
//! - **URL-stripped errors**: every [`reqwest::Error`] has `.without_url()`
//!   applied before formatting and passes through [`crate::proto::sanitize::sanitize_error_message`].
//! - **Bounded streaming reads**: buffered responses are read chunk-by-chunk
//!   with `resp.chunk().await` and abort immediately with
//!   [`TransportError::ResponseTooLarge`] the instant cumulative bytes exceed
//!   `max_body_bytes` (default [`MAX_RESPONSE_BODY_BYTES`] = 1 MiB, hard ceiling
//!   [`MAX_DEFINITIONS_BODY_BYTES`] = 32 MiB; error bodies are always capped at
//!   [`MAX_ERROR_BODY_BYTES`] = 64 KiB).
//! - **Bounded retry deadline**: [`HttpTransport::execute_with_retry`] enforces an
//!   overall wall-clock deadline (`total_timeout`, defaulting to a bounded budget
//!   covering `retry_policy.max_retries + 1` attempts of `request_timeout` plus
//!   worst-case exponential backoff delays, or `request_timeout` when retries are
//!   disabled), clamping per-attempt timeouts and failing fast without sleeping
//!   whenever retry backoff or `Retry-After` would exceed the remaining budget
//!   while preserving the actual HTTP response or terminal transport error.
//! - **HTTPS by default**: `http://` endpoints are rejected unless
//!   `allow_insecure_http` is explicitly enabled.

use std::collections::hash_map::RandomState;
use std::fmt;
#[cfg(test)]
use std::future::Future;
use std::hash::{BuildHasher, Hasher};
#[cfg(test)]
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
#[cfg(test)]
use http::header::CONTENT_LENGTH;
use http::header::{HeaderName, HeaderValue, IF_NONE_MATCH, RETRY_AFTER, USER_AGENT};
use http::{HeaderMap, Request, Response, StatusCode, Uri};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::proto::codec::{
    DEFAULT_USER_AGENT, EVENT_STREAM_CAPABILITY_HEADER, SseConnectRequest, validate_header_pair,
};
use crate::proto::retry::{RetryPolicy, is_retryable_status, parse_retry_after};
use crate::proto::sanitize::sanitize_error_message;
use crate::proto::types::{
    MAX_DEFINITIONS_BODY_BYTES, MAX_ERROR_BODY_BYTES, MAX_RESPONSE_BODY_BYTES,
};
use crate::runtime::clock::{self, Clock};

/// Default per-request HTTP timeout (10 seconds).
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Default TCP/TLS connection timeout (5 seconds).
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Computes the bounded default overall deadline (`total_timeout`) for a
/// request with `request_timeout` and `retry_policy`.
///
/// Covers `retry_policy.max_retries + 1` attempts of `request_timeout` plus the
/// worst-case exponential backoff delays between retries, using saturating
/// arithmetic. When `retry_policy.max_retries == 0`, returns `request_timeout`.
#[must_use]
pub(crate) fn default_total_timeout(
    request_timeout: Duration,
    retry_policy: &RetryPolicy,
) -> Duration {
    let attempts = retry_policy.max_retries.saturating_add(1);
    let mut total = request_timeout.saturating_mul(attempts);
    let capped_steps = retry_policy.max_retries.min(30);
    for attempt in 0..capped_steps {
        if let Some(delay) = retry_policy.next_delay(attempt, None, 1.0) {
            total = total.saturating_add(delay);
        }
    }
    if retry_policy.max_retries > 30
        && let Some(delay) = retry_policy.next_delay(30, None, 1.0)
    {
        let remaining = retry_policy.max_retries.saturating_sub(30);
        total = total.saturating_add(delay.saturating_mul(remaining));
    }
    total
}

/// SDK-level HTTP request timeout policy.
///
/// Controls whether the SDK enforces per-attempt and overall retry deadlines
/// around HTTP requests.
///
/// [`TimeoutPolicy::Disabled`] is supported only for remote server evaluations
/// (`ServerEvaluationMode::Remote`), where callers can wrap each evaluation
/// future in an outer deadline such as `tokio::time::timeout` or a Tower
/// timeout layer. Background polling modes (`ServerEvaluationMode::Local` and
/// `FlagshipClientConfig`) reject [`TimeoutPolicy::Disabled`] at config build
/// time so background tasks always have bounded deadlines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TimeoutPolicy {
    /// Enforce this non-zero per-attempt request timeout (defaults to 10 seconds).
    Duration(Duration),
    /// Disable SDK-managed per-attempt and overall retry timeouts in remote
    /// server mode.
    ///
    /// Always wrap remote evaluations in an outer deadline (for example,
    /// `tokio::time::timeout` or a Tower timeout layer) when using `Disabled`:
    /// otherwise retry backoffs and `Retry-After` waits will run until retries
    /// exhaust or the evaluation future is dropped.
    Disabled,
}

impl Default for TimeoutPolicy {
    fn default() -> Self {
        Self::Duration(DEFAULT_REQUEST_TIMEOUT)
    }
}

/// Initial allocation cap when pre-sizing response body buffers from `Content-Length`.
const MAX_INITIAL_BODY_ALLOC: usize = 64 * 1024;

/// Hop-by-hop, framing, and reserved protocol headers disallowed from [`HeaderFactory`].
const FORBIDDEN_FACTORY_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "te",
    "upgrade",
    "trailer",
    EVENT_STREAM_CAPABILITY_HEADER,
];

/// Dynamic per-request header provider invoked before every HTTP attempt.
///
/// Useful for rotating short-lived bearer tokens or injecting per-request
/// authentication headers. Returned errors are sanitized and redacted before
/// surfacing.
pub type HeaderFactory = Arc<dyn Fn() -> Result<HeaderMap, String> + Send + Sync>;

/// Configuration for [`HttpTransport`].
#[derive(Debug, Clone, PartialEq)]
pub struct HttpTransportConfig {
    /// Maximum wall time permitted for a single HTTP attempt (including reading the body).
    pub request_timeout: Duration,
    /// Maximum time permitted to establish a TCP/TLS connection.
    pub connect_timeout: Duration,
    /// Exponential backoff and retry policy for transient failures.
    pub retry_policy: RetryPolicy,
    /// Hard maximum response body size in bytes for buffered HTTP responses
    /// (defaults to [`MAX_RESPONSE_BODY_BYTES`] = 1 MiB; must be in
    /// `1..=MAX_DEFINITIONS_BODY_BYTES`, i.e., at most 32 MiB).
    pub max_body_bytes: usize,
    /// Whether plaintext `http://` endpoints are permitted (default `false`; HTTPS required).
    pub allow_insecure_http: bool,
    /// Optional custom `User-Agent` header value; defaults to [`DEFAULT_USER_AGENT`].
    pub user_agent: Option<String>,
}

impl Default for HttpTransportConfig {
    fn default() -> Self {
        Self {
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            retry_policy: RetryPolicy::default(),
            max_body_bytes: MAX_RESPONSE_BODY_BYTES,
            allow_insecure_http: false,
            user_agent: Some(DEFAULT_USER_AGENT.to_owned()),
        }
    }
}

/// Sanitized transport-layer error returned by [`HttpTransport`].
///
/// Never echoes raw URLs, query parameters, bearer tokens, or SSE tickets.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransportError {
    /// Failed to build the underlying `reqwest` HTTP client.
    ClientBuild(String),
    /// Request URL, scheme, or method failed validation.
    InvalidRequest(String),
    /// A request header name or value was invalid or forbidden.
    InvalidHeader(String),
    /// Dynamic [`HeaderFactory`] returned an error (sanitized).
    HeaderFactory(String),
    /// Per-request or connection timeout elapsed.
    Timeout {
        /// Timeout duration that expired.
        duration: Duration,
    },
    /// Underlying network, DNS, TLS, or stream I/O failure (URL stripped and sanitized).
    Network(String),
    /// Response body exceeded the configured hard byte cap while streaming.
    ResponseTooLarge {
        /// HTTP status code of the oversized response.
        status: StatusCode,
        /// Configured hard byte limit.
        limit: usize,
    },
    /// Request or retry backoff was cancelled via [`CancellationToken`].
    Cancelled,
}

impl TransportError {
    /// Returns `true` if this transport failure is transient and eligible for retry.
    ///
    /// [`TransportError::HeaderFactory`] is intentionally non-retryable so a
    /// broken credential callback fails fast instead of burning retry attempts.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(self, Self::Timeout { .. } | Self::Network(_))
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ClientBuild(msg)
            | Self::InvalidRequest(msg)
            | Self::InvalidHeader(msg)
            | Self::HeaderFactory(msg)
            | Self::Network(msg) => f.write_str(msg),
            Self::Timeout { duration } => {
                if duration.is_zero() {
                    f.write_str("HTTP request timed out")
                } else {
                    write!(f, "HTTP request timed out after {}ms", duration.as_millis())
                }
            }
            Self::ResponseTooLarge { status, limit } => {
                write!(
                    f,
                    "HTTP {} response body exceeded the {limit}-byte safety limit",
                    status.as_u16()
                )
            }
            Self::Cancelled => f.write_str("HTTP request cancelled"),
        }
    }
}

impl std::error::Error for TransportError {}

/// In-process mock SSE streaming response returned by [`MockHttpBackend::open_sse`].
#[cfg(test)]
#[doc(hidden)]
pub struct MockSseResponse {
    /// HTTP status code returned by the mock SSE server.
    pub status: StatusCode,
    /// HTTP response headers returned by the mock SSE server.
    pub headers: HeaderMap,
    /// Channel delivering raw SSE byte chunks or transport errors to the stream reader.
    pub chunks: tokio::sync::mpsc::Receiver<Result<Bytes, TransportError>>,
}

#[cfg(test)]
impl fmt::Debug for MockSseResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MockSseResponse")
            .field("status", &self.status)
            .field("header_count", &self.headers.len())
            .finish_non_exhaustive()
    }
}

/// In-process HTTP and SSE backend seam for deterministic zero-socket testing.
///
/// Requests delivered to this backend have already passed scheme validation,
/// URL parsing, default `User-Agent` injection, and [`HeaderFactory`]
/// application (for buffered requests only; SSE streams never invoke
/// [`HeaderFactory`]). Responses returned from [`Self::send_buffered`] pass
/// through buffered `max_body_bytes` / error-body truncation caps, `401`
/// single-retry logic, `Retry-After` parsing, jittered backoff sleeps,
/// per-attempt / total / SSE-connect timeouts, and cooperative cancellation.
/// Because no real TCP/TLS socket is opened, buffered `connect_timeout`
/// splitting and `allow_env_proxy` proxy routing are not modeled by this seam.
#[cfg(test)]
#[doc(hidden)]
pub trait MockHttpBackend: Send + Sync + fmt::Debug {
    /// Executes a single buffered HTTP request in-process.
    #[allow(clippy::type_complexity)]
    fn send_buffered(
        &self,
        req: Request<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Response<Vec<u8>>, TransportError>> + Send + '_>>;

    /// Opens an in-process streaming SSE response.
    #[allow(clippy::type_complexity)]
    fn open_sse(
        &self,
        req: Request<()>,
    ) -> Pin<Box<dyn Future<Output = Result<MockSseResponse, TransportError>> + Send + '_>>;
}

enum SseStreamInner {
    Reqwest(reqwest::Response),
    #[cfg(test)]
    Mock(tokio::sync::mpsc::Receiver<Result<Bytes, TransportError>>),
}

/// Streaming HTTP response returned by [`HttpTransport::open_sse_stream`].
///
/// Never buffers the full response body in memory; callers pull raw chunks
/// incrementally via [`SseResponseStream::next_chunk`].
pub struct SseResponseStream {
    status: StatusCode,
    headers: HeaderMap,
    inner: SseStreamInner,
}

impl fmt::Debug for SseResponseStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SseResponseStream")
            .field("status", &self.status)
            .field("header_count", &self.headers.len())
            .finish_non_exhaustive()
    }
}

impl SseResponseStream {
    /// Returns the HTTP response status code.
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        self.status
    }

    /// Returns the HTTP response headers.
    #[must_use]
    pub const fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// Reads the next raw byte chunk from the open SSE stream.
    ///
    /// Returns `Ok(None)` cleanly on EOF.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError::Network`] (with URL stripped and sanitized) if
    /// reading from the underlying stream fails.
    pub async fn next_chunk(&mut self) -> Result<Option<Bytes>, TransportError> {
        match &mut self.inner {
            SseStreamInner::Reqwest(response) => response
                .chunk()
                .await
                .map_err(|err| map_reqwest_error(err, None, None)),
            #[cfg(test)]
            SseStreamInner::Mock(chunks) => match chunks.recv().await {
                Some(Ok(chunk)) => Ok(Some(chunk)),
                Some(Err(err)) => Err(err),
                None => Ok(None),
            },
        }
    }
}

#[derive(Clone)]
enum TransportBackend {
    Reqwest(reqwest::Client),
    #[cfg(test)]
    Mock(Arc<dyn MockHttpBackend>),
}

enum PreparedBufferedRequest {
    Reqwest(reqwest::Request),
    #[cfg(test)]
    Mock(Request<Vec<u8>>),
}

/// Reusable, redacted HTTP and SSE transport driver backed by [`reqwest::Client`].
///
/// By default, [`Self::new`] computes a bounded overall retry deadline
/// (`total_timeout`) covering `config.retry_policy.max_retries + 1` attempts of
/// `config.request_timeout` plus worst-case exponential backoff delays (equal
/// to `config.request_timeout` when `max_retries == 0`). Call
/// [`Self::with_total_timeout`] to impose a strict wall-clock cap across retries.
#[derive(Clone)]
pub struct HttpTransport {
    backend: TransportBackend,
    config: HttpTransportConfig,
    total_timeout: Duration,
    timeout_disabled: bool,
    uses_custom_client: bool,
    allow_env_proxy: bool,
    clock: Arc<dyn Clock>,
    header_factory: Option<HeaderFactory>,
    jitter_counter: Arc<AtomicU64>,
}

impl fmt::Debug for HttpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpTransport")
            .field("config", &self.config)
            .field("total_timeout", &self.total_timeout)
            .field("timeout_disabled", &self.timeout_disabled)
            .field("uses_custom_client", &self.uses_custom_client)
            .field("allow_env_proxy", &self.allow_env_proxy)
            .field("has_header_factory", &self.header_factory.is_some())
            .finish_non_exhaustive()
    }
}

impl HttpTransport {
    /// Constructs a new [`HttpTransport`] with redirects disabled, ambient
    /// `HTTP(S)_PROXY` environment proxies disabled, explicit connect timeout,
    /// a bounded default overall retry deadline covering
    /// `config.retry_policy.max_retries + 1` attempts of `config.request_timeout`
    /// plus worst-case exponential backoff delays, and sanitized `User-Agent`.
    ///
    /// Use [`Self::with_total_timeout`] to impose a strict wall-clock cap across
    /// retries and [`Self::with_env_proxy`] to opt into environment proxy resolution.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError::InvalidHeader`] if `config.user_agent` is invalid,
    /// [`TransportError::InvalidRequest`] if timeouts are zero or `max_body_bytes`
    /// is outside `1..=MAX_DEFINITIONS_BODY_BYTES` (32 MiB), or
    /// [`TransportError::ClientBuild`] if the underlying `reqwest::Client` cannot be built.
    pub fn new(
        config: HttpTransportConfig,
        clock: Arc<dyn Clock>,
        header_factory: Option<HeaderFactory>,
    ) -> Result<Self, TransportError> {
        let total_timeout = default_total_timeout(config.request_timeout, &config.retry_policy);
        Self::new_with_options(config, total_timeout, false, clock, header_factory)
    }

    pub(crate) fn new_with_options(
        config: HttpTransportConfig,
        total_timeout: Duration,
        allow_env_proxy: bool,
        clock: Arc<dyn Clock>,
        header_factory: Option<HeaderFactory>,
    ) -> Result<Self, TransportError> {
        Self::new_with_client_and_options(
            config,
            total_timeout,
            false,
            allow_env_proxy,
            None,
            clock,
            header_factory,
        )
    }

    pub(crate) fn new_with_client_and_options(
        config: HttpTransportConfig,
        total_timeout: Duration,
        timeout_disabled: bool,
        allow_env_proxy: bool,
        custom_client: Option<reqwest::Client>,
        clock: Arc<dyn Clock>,
        header_factory: Option<HeaderFactory>,
    ) -> Result<Self, TransportError> {
        validate_transport_config(&config, total_timeout, timeout_disabled)?;

        let (client, uses_custom_client) = if let Some(client) = custom_client {
            let ua_str = config.user_agent.as_deref().unwrap_or(DEFAULT_USER_AGENT);
            let _ = validate_header_pair("user-agent", ua_str)
                .map_err(|err| TransportError::InvalidHeader(err.to_string()))?;
            (client, true)
        } else {
            (build_reqwest_client(&config, allow_env_proxy)?, false)
        };

        Ok(Self {
            backend: TransportBackend::Reqwest(client),
            config,
            total_timeout,
            timeout_disabled,
            uses_custom_client,
            allow_env_proxy,
            clock,
            header_factory,
            jitter_counter: Arc::new(AtomicU64::new(random_jitter_seed())),
        })
    }

    /// Constructs an [`HttpTransport`] backed by an in-process [`MockHttpBackend`]
    /// for zero-socket deterministic testing.
    ///
    /// Mirrors configuration validation, scheme enforcement, default `User-Agent`
    /// injection, dynamic [`HeaderFactory`] execution (buffered requests only),
    /// buffered `max_body_bytes` / error-body truncation caps, `401` single-retry
    /// behavior, `Retry-After` parsing, jittered backoff sleeps, per-attempt /
    /// total / SSE-connect timeouts, and cooperative cancellation. Because no
    /// socket is opened, buffered `connect_timeout` splitting and `allow_env_proxy`
    /// proxy routing are not exercised by the mock backend.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError::InvalidHeader`] if `config.user_agent` is invalid,
    /// or [`TransportError::InvalidRequest`] if timeouts are zero or `max_body_bytes`
    /// is outside `1..=MAX_DEFINITIONS_BODY_BYTES`.
    #[cfg(test)]
    #[doc(hidden)]
    pub fn with_mock_backend(
        config: HttpTransportConfig,
        clock: Arc<dyn Clock>,
        header_factory: Option<HeaderFactory>,
        backend: Arc<dyn MockHttpBackend>,
    ) -> Result<Self, TransportError> {
        let total_timeout = default_total_timeout(config.request_timeout, &config.retry_policy);
        validate_transport_config(&config, total_timeout, false)?;
        let ua_str = config.user_agent.as_deref().unwrap_or(DEFAULT_USER_AGENT);
        let _ = validate_header_pair("user-agent", ua_str)
            .map_err(|err| TransportError::InvalidHeader(err.to_string()))?;

        Ok(Self {
            backend: TransportBackend::Mock(backend),
            config,
            total_timeout,
            timeout_disabled: false,
            uses_custom_client: false,
            allow_env_proxy: false,
            clock,
            header_factory,
            jitter_counter: Arc::new(AtomicU64::new(random_jitter_seed())),
        })
    }

    /// Applies a [`TimeoutPolicy`] to this transport.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError::InvalidRequest`] if [`TimeoutPolicy::Duration`]
    /// contains a zero duration.
    pub fn with_timeout_policy(mut self, policy: TimeoutPolicy) -> Result<Self, TransportError> {
        match policy {
            TimeoutPolicy::Duration(dur) => {
                if dur.is_zero() {
                    return Err(TransportError::InvalidRequest(
                        "request_timeout must be greater than zero".to_owned(),
                    ));
                }
                self.config.request_timeout = dur;
                self.timeout_disabled = false;
            }
            TimeoutPolicy::Disabled => {
                self.timeout_disabled = true;
            }
        }
        Ok(self)
    }

    /// Overrides the transport's internal jitter PRNG seed so retry backoff and
    /// `401` auth-refresh jitter delays are 100% reproducible in tests.
    #[cfg(test)]
    #[doc(hidden)]
    #[must_use]
    pub fn with_jitter_seed(mut self, seed: u64) -> Self {
        self.jitter_counter = Arc::new(AtomicU64::new(seed));
        self
    }

    /// Sets the overall wall-clock deadline enforced across buffered request
    /// execution ([`Self::execute_buffered`]) and all retry attempts and
    /// backoff / `Retry-After` sleeps in [`Self::execute_with_retry`].
    ///
    /// # Errors
    ///
    /// Returns [`TransportError::InvalidRequest`] if `timeout` is zero.
    pub fn with_total_timeout(mut self, timeout: Duration) -> Result<Self, TransportError> {
        if timeout.is_zero() {
            return Err(TransportError::InvalidRequest(
                "total_timeout must be greater than zero".to_owned(),
            ));
        }
        self.total_timeout = timeout;
        Ok(self)
    }

    /// Returns the overall deadline enforced by [`Self::execute_buffered`] and
    /// [`Self::execute_with_retry`].
    #[must_use]
    pub const fn total_timeout(&self) -> Duration {
        self.total_timeout
    }

    /// Configures whether ambient `HTTP(S)_PROXY` environment variables are honored
    /// (default `false`; `.no_proxy()` is applied unless explicitly opted in).
    ///
    /// # Errors
    ///
    /// Returns [`TransportError::InvalidHeader`] or [`TransportError::ClientBuild`]
    /// if rebuilding the underlying `reqwest::Client` fails.
    pub fn with_env_proxy(mut self, allow: bool) -> Result<Self, TransportError> {
        if self.allow_env_proxy != allow {
            if !self.uses_custom_client && matches!(self.backend, TransportBackend::Reqwest(_)) {
                self.backend =
                    TransportBackend::Reqwest(build_reqwest_client(&self.config, allow)?);
            }
            self.allow_env_proxy = allow;
        }
        Ok(self)
    }

    /// Returns `true` if ambient `HTTP(S)_PROXY` environment proxies are enabled.
    #[must_use]
    pub const fn allows_env_proxy(&self) -> bool {
        self.allow_env_proxy
    }

    /// Returns the transport's immutable configuration.
    #[must_use]
    pub const fn config(&self) -> &HttpTransportConfig {
        &self.config
    }

    /// Returns the injected [`Clock`].
    #[must_use]
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// Produces a bounded jitter scalar in `[0.0, 1.0)` seeded per transport
    /// instance without pulling in an external RNG crate.
    #[must_use]
    pub fn next_jitter_unit(&self) -> f64 {
        let seq = self.jitter_counter.fetch_add(1, Ordering::Relaxed);
        // SplitMix64 finalizer produces well-distributed bits in [0, 2^53).
        let mut z = seq.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        let bits = z >> 11;
        #[expect(
            clippy::cast_precision_loss,
            reason = "53-bit integer fits in IEEE-754 f64 significand without precision loss"
        )]
        let unit = bits as f64 / (1_u64 << 53) as f64;
        unit.clamp(0.0, 0.999_999_999_999)
    }

    /// Executes a single HTTP request with per-request timeout, dynamic
    /// [`HeaderFactory`] application, and hard-capped chunk-by-chunk response reading.
    ///
    /// When a dynamic [`HeaderFactory`] is configured and the server responds
    /// with HTTP `401 Unauthorized`, re-invokes the factory once after a short
    /// jittered delay (`100..=250ms`) and retries the request once if the
    /// [`Self::total_timeout`] deadline allows. Static bearer tokens (`header_factory`
    /// absent) perform zero retries on `401`.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] if scheme validation, [`HeaderFactory`], timeout,
    /// network I/O, or body-cap enforcement fails.
    pub async fn execute_buffered(
        &self,
        request: Request<Vec<u8>>,
    ) -> Result<Response<Vec<u8>>, TransportError> {
        let total_timeout = self.total_timeout;
        if self.header_factory.is_none() {
            let prepared = self.prepare_buffered_request(request)?;
            let attempt_timeout =
                (!self.timeout_disabled).then(|| self.config.request_timeout.min(total_timeout));
            return self
                .send_buffered_with_timeout(prepared, attempt_timeout)
                .await;
        }

        let deadline = (!self.timeout_disabled)
            .then(|| self.clock.now().checked_add(total_timeout))
            .flatten();
        let retry_request = clone_buffered_request(&request);
        let prepared = self.prepare_buffered_request(request)?;

        let remaining = remaining_budget(self.clock.as_ref(), deadline);
        if !self.timeout_disabled && remaining.is_zero() {
            return Err(TransportError::Timeout {
                duration: total_timeout,
            });
        }
        let attempt_timeout =
            (!self.timeout_disabled).then(|| self.config.request_timeout.min(remaining));
        let response = self
            .send_buffered_with_timeout(prepared, attempt_timeout)
            .await?;

        if response.status() == StatusCode::UNAUTHORIZED {
            let delay = auth_refresh_retry_delay(self.next_jitter_unit());
            let remaining_after = remaining_budget(self.clock.as_ref(), deadline);
            if self.timeout_disabled || remaining_after > delay {
                clock::sleep(delay).await;
                if self.timeout_disabled
                    || !remaining_budget(self.clock.as_ref(), deadline).is_zero()
                {
                    let retry_prepared = match self.prepare_buffered_request(retry_request) {
                        Ok(prepared) => prepared,
                        Err(TransportError::HeaderFactory(_)) => return Ok(response),
                        Err(err) => return Err(err),
                    };
                    // Recompute remaining budget after HeaderFactory runs so a slow
                    // factory cannot overrun `total_timeout`.
                    let remaining_retry = remaining_budget(self.clock.as_ref(), deadline);
                    if self.timeout_disabled || !remaining_retry.is_zero() {
                        let retry_timeout = (!self.timeout_disabled)
                            .then(|| self.config.request_timeout.min(remaining_retry));
                        return self
                            .send_buffered_with_timeout(retry_prepared, retry_timeout)
                            .await;
                    }
                }
            }
        }

        Ok(response)
    }

    fn prepare_buffered_request(
        &self,
        request: Request<Vec<u8>>,
    ) -> Result<PreparedBufferedRequest, TransportError> {
        let (mut parts, body) = request.into_parts();
        validate_uri_scheme(&parts.uri, self.config.allow_insecure_http)?;

        if let Some(factory) = &self.header_factory {
            let dynamic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| factory()))
                .map_err(|_| TransportError::HeaderFactory("header factory panicked".to_owned()))?
                .map_err(|err| {
                    TransportError::HeaderFactory(sanitize_error_message(&format!(
                        "header factory failed: {err}"
                    )))
                })?;
            apply_factory_headers(&mut parts.headers, &dynamic)?;
        }

        let url = Url::parse(&parts.uri.to_string())
            .map_err(|_| TransportError::InvalidRequest("invalid HTTP request URL".to_owned()))?;

        match &self.backend {
            TransportBackend::Reqwest(_) => {
                if self.uses_custom_client && !parts.headers.contains_key(USER_AGENT) {
                    let ua_str = self
                        .config
                        .user_agent
                        .as_deref()
                        .unwrap_or(DEFAULT_USER_AGENT);
                    let (_, ua_val) = validate_header_pair("user-agent", ua_str)
                        .map_err(|err| TransportError::InvalidHeader(err.to_string()))?;
                    parts.headers.insert(USER_AGENT, ua_val);
                }
                let mut req = reqwest::Request::new(parts.method, url);
                *req.headers_mut() = parts.headers;
                if !body.is_empty() {
                    *req.body_mut() = Some(reqwest::Body::from(body));
                }
                Ok(PreparedBufferedRequest::Reqwest(req))
            }
            #[cfg(test)]
            TransportBackend::Mock(_) => {
                if !parts.headers.contains_key(USER_AGENT) {
                    let ua_str = self
                        .config
                        .user_agent
                        .as_deref()
                        .unwrap_or(DEFAULT_USER_AGENT);
                    let (_, ua_val) = validate_header_pair("user-agent", ua_str)
                        .map_err(|err| TransportError::InvalidHeader(err.to_string()))?;
                    parts.headers.insert(USER_AGENT, ua_val);
                }
                Ok(PreparedBufferedRequest::Mock(Request::from_parts(
                    parts, body,
                )))
            }
        }
    }

    async fn send_buffered_with_timeout(
        &self,
        req: PreparedBufferedRequest,
        attempt_timeout: Option<Duration>,
    ) -> Result<Response<Vec<u8>>, TransportError> {
        if let Some(timeout) = attempt_timeout {
            clock::timeout(timeout, self.send_buffered_inner(req, Some(timeout)))
                .await
                .map_err(|_| TransportError::Timeout { duration: timeout })?
        } else {
            self.send_buffered_inner(req, None).await
        }
    }

    async fn send_buffered_inner(
        &self,
        req: PreparedBufferedRequest,
        attempt_timeout: Option<Duration>,
    ) -> Result<Response<Vec<u8>>, TransportError> {
        let connect_timeout = attempt_timeout.map_or(self.config.connect_timeout, |t| {
            self.config.connect_timeout.min(t)
        });
        match (&self.backend, req) {
            (TransportBackend::Reqwest(client), PreparedBufferedRequest::Reqwest(req)) => {
                let expected_url = self.uses_custom_client.then(|| req.url().clone());
                let (req_hint, conn_hint) = if self.uses_custom_client {
                    (None, None)
                } else {
                    (attempt_timeout, Some(connect_timeout))
                };
                let response = client
                    .execute(req)
                    .await
                    .map_err(|err| map_reqwest_error(err, req_hint, conn_hint))?;

                if let Some(expected) = expected_url
                    && response.url() != &expected
                {
                    return Err(TransportError::InvalidRequest(
                        "HTTP redirects are not permitted".to_owned(),
                    ));
                }

                read_bounded_response(response, self.config.max_body_bytes).await
            }
            #[cfg(test)]
            (TransportBackend::Mock(backend), PreparedBufferedRequest::Mock(req)) => {
                let response = backend.send_buffered(req).await?;
                enforce_bounded_mock_response(response, self.config.max_body_bytes)
            }
            #[cfg(test)]
            _ => Err(TransportError::InvalidRequest(
                "transport backend mismatch".to_owned(),
            )),
        }
    }

    async fn sleep_within_deadline(
        &self,
        delay: Duration,
        deadline: Option<tokio::time::Instant>,
        cancel: Option<&CancellationToken>,
    ) -> Result<bool, TransportError> {
        if !self.timeout_disabled {
            let remaining = remaining_budget(self.clock.as_ref(), deadline);
            if remaining.is_zero() || delay >= remaining {
                return Ok(false);
            }
        }
        sleep_cancellable(delay, cancel).await?;
        Ok(self.timeout_disabled || !remaining_budget(self.clock.as_ref(), deadline).is_zero())
    }

    async fn send_buffered_cancellable(
        &self,
        prepared: PreparedBufferedRequest,
        attempt_timeout: Option<Duration>,
        cancel: Option<&CancellationToken>,
    ) -> Result<Response<Vec<u8>>, TransportError> {
        if let Some(token) = cancel {
            let Some(res) = token
                .run_until_cancelled(self.send_buffered_with_timeout(prepared, attempt_timeout))
                .await
            else {
                return Err(TransportError::Cancelled);
            };
            res
        } else {
            self.send_buffered_with_timeout(prepared, attempt_timeout)
                .await
        }
    }

    /// Waits a short jittered delay (`100..=250ms`) before retrying once after
    /// an HTTP `401 Unauthorized` when a dynamic [`HeaderFactory`] is configured.
    /// Returns `Ok(true)` if the caller should execute the retry within `deadline`.
    async fn maybe_wait_for_auth_refresh_retry(
        &self,
        deadline: Option<tokio::time::Instant>,
        cancel: Option<&CancellationToken>,
    ) -> Result<bool, TransportError> {
        let delay = auth_refresh_retry_delay(self.next_jitter_unit());
        if !self.timeout_disabled {
            let remaining = remaining_budget(self.clock.as_ref(), deadline);
            if remaining <= delay {
                return Ok(false);
            }
        }
        sleep_cancellable(delay, cancel).await?;
        Ok(self.timeout_disabled || !remaining_budget(self.clock.as_ref(), deadline).is_zero())
    }

    async fn maybe_wait_for_status_retry(
        &self,
        response: &Response<Vec<u8>>,
        attempt: &mut u32,
        deadline: Option<tokio::time::Instant>,
        cancel: Option<&CancellationToken>,
    ) -> Result<bool, TransportError> {
        if !is_retryable_status(response.status()) || is_server_parse_error(response.body()) {
            return Ok(false);
        }
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|val| val.to_str().ok())
            .and_then(|raw| parse_retry_after(raw, self.clock.unix_epoch_secs()));
        if let Some(delay) =
            self.config
                .retry_policy
                .next_delay(*attempt, retry_after, self.next_jitter_unit())
            && self.sleep_within_deadline(delay, deadline, cancel).await?
        {
            *attempt = attempt.saturating_add(1);
            return Ok(true);
        }
        Ok(false)
    }

    async fn maybe_retry_error(
        &self,
        err: TransportError,
        attempt: &mut u32,
        deadline: Option<tokio::time::Instant>,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), TransportError> {
        if err.is_retryable()
            && let Some(delay) =
                self.config
                    .retry_policy
                    .next_delay(*attempt, None, self.next_jitter_unit())
            && self.sleep_within_deadline(delay, deadline, cancel).await?
        {
            *attempt = attempt.saturating_add(1);
            return Ok(());
        }
        Err(err)
    }

    fn check_deadline_or_fallback(
        &self,
        deadline: Option<tokio::time::Instant>,
        total_timeout: Duration,
        pending_auth_fallback: &mut Option<Response<Vec<u8>>>,
        pending_retry_fallback: &mut Option<Response<Vec<u8>>>,
    ) -> Result<Option<Response<Vec<u8>>>, TransportError> {
        if !self.timeout_disabled && remaining_budget(self.clock.as_ref(), deadline).is_zero() {
            if let Some(resp) = pending_auth_fallback
                .take()
                .or_else(|| pending_retry_fallback.take())
            {
                return Ok(Some(resp));
            }
            return Err(TransportError::Timeout {
                duration: total_timeout,
            });
        }
        Ok(None)
    }

    /// Executes a request built freshly on each attempt with bounded retries,
    /// `Retry-After` support, jittered backoff, an overall [`Self::total_timeout`]
    /// deadline, and optional cooperative cancellation.
    ///
    /// Invokes `build_request` (and any configured [`HeaderFactory`]) fresh on every
    /// attempt so rotating credentials take effect automatically on retries. When
    /// a dynamic [`HeaderFactory`] is configured and a response returns HTTP `401`,
    /// re-invokes the factory once after a short jittered delay (`100..=250ms`) if
    /// the remaining deadline permits. Static bearer tokens (`header_factory`
    /// absent) perform zero retries on `401`.
    /// Each attempt's timeout is clamped to the remaining overall deadline; if a
    /// retry backoff or `Retry-After` delay would meet or exceed the remaining
    /// deadline, this method fails fast immediately without sleeping and returns
    /// the last HTTP response (e.g. `429`/`5xx`) or terminal [`TransportError`].
    ///
    /// # Errors
    ///
    /// Returns [`TransportError::Cancelled`] if `cancel` is triggered before or during
    /// the request or retry backoff, [`TransportError::Timeout`] if an attempt or the
    /// overall deadline expires before sending, or the terminal [`TransportError`]
    /// once retries are exhausted, a retry backoff exceeds the remaining deadline, or
    /// a non-retryable error occurs.
    pub async fn execute_with_retry<F>(
        &self,
        build_request: F,
        cancel: Option<&CancellationToken>,
    ) -> Result<Response<Vec<u8>>, TransportError>
    where
        F: Fn() -> Result<Request<Vec<u8>>, TransportError>,
    {
        let total_timeout = self.total_timeout;
        let deadline = (!self.timeout_disabled)
            .then(|| self.clock.now().checked_add(total_timeout))
            .flatten();
        let mut attempt: u32 = 0;
        let mut auth_refresh_retried = false;
        let mut pending_auth_fallback: Option<Response<Vec<u8>>> = None;
        let mut pending_retry_fallback: Option<Response<Vec<u8>>> = None;

        loop {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(TransportError::Cancelled);
            }
            if let Some(resp) = self.check_deadline_or_fallback(
                deadline,
                total_timeout,
                &mut pending_auth_fallback,
                &mut pending_retry_fallback,
            )? {
                return Ok(resp);
            }

            let request = match build_request() {
                Ok(req) => req,
                Err(err) => {
                    pending_auth_fallback = None;
                    pending_retry_fallback = None;
                    self.maybe_retry_error(err, &mut attempt, deadline, cancel)
                        .await?;
                    continue;
                }
            };

            let prepared = match self.prepare_buffered_request(request) {
                Ok(prepared) => prepared,
                Err(err) => {
                    if matches!(err, TransportError::HeaderFactory(_))
                        && let Some(auth_resp) = pending_auth_fallback.take()
                    {
                        return Ok(auth_resp);
                    }
                    return Err(err);
                }
            };

            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(TransportError::Cancelled);
            }

            // Recompute remaining deadline immediately before sending the HTTP
            // attempt so slow request builders or HeaderFactory calls cannot
            // overrun `total_timeout` or issue a request past the deadline.
            if let Some(resp) = self.check_deadline_or_fallback(
                deadline,
                total_timeout,
                &mut pending_auth_fallback,
                &mut pending_retry_fallback,
            )? {
                return Ok(resp);
            }

            pending_auth_fallback = None;
            pending_retry_fallback = None;
            let remaining = remaining_budget(self.clock.as_ref(), deadline);
            let attempt_timeout =
                (!self.timeout_disabled).then(|| self.config.request_timeout.min(remaining));
            let outcome = self
                .send_buffered_cancellable(prepared, attempt_timeout, cancel)
                .await;

            match outcome {
                Ok(response) => {
                    let status = response.status();
                    if status == StatusCode::UNAUTHORIZED
                        && self.header_factory.is_some()
                        && !auth_refresh_retried
                    {
                        auth_refresh_retried = true;
                        if self
                            .maybe_wait_for_auth_refresh_retry(deadline, cancel)
                            .await?
                        {
                            pending_auth_fallback = Some(response);
                            continue;
                        }
                        return Ok(response);
                    }
                    if self
                        .maybe_wait_for_status_retry(&response, &mut attempt, deadline, cancel)
                        .await?
                    {
                        pending_retry_fallback = Some(response);
                        continue;
                    }
                    return Ok(response);
                }
                Err(err) => {
                    self.maybe_retry_error(err, &mut attempt, deadline, cancel)
                        .await?;
                }
            }
        }
    }

    /// Opens a streaming ticket-authenticated SSE connection without invoking
    /// [`HeaderFactory`], following redirects, or buffering the response body.
    ///
    /// Consumes the redacted [`SseConnectRequest`] so the single-use `?ticket=`
    /// cannot be reused or logged.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] if scheme validation fails, `connect_timeout`
    /// elapses, or establishing the HTTP response stream fails.
    pub async fn open_sse_stream(
        &self,
        request: SseConnectRequest,
        connect_timeout: Duration,
    ) -> Result<SseResponseStream, TransportError> {
        if connect_timeout.is_zero() {
            return Err(TransportError::InvalidRequest(
                "SSE connect_timeout must be greater than zero".to_owned(),
            ));
        }

        let (parts, ()) = request.into_http_request().into_parts();
        validate_uri_scheme(&parts.uri, self.config.allow_insecure_http)?;

        let url = Url::parse(&parts.uri.to_string()).map_err(|_| {
            TransportError::InvalidRequest("invalid SSE stream request URL".to_owned())
        })?;

        let effective_connect_timeout = self.config.connect_timeout.min(connect_timeout);

        match &self.backend {
            TransportBackend::Reqwest(client) => {
                let mut parts = parts;
                if self.uses_custom_client && !parts.headers.contains_key(USER_AGENT) {
                    let ua_str = self
                        .config
                        .user_agent
                        .as_deref()
                        .unwrap_or(DEFAULT_USER_AGENT);
                    let (_, ua_val) = validate_header_pair("user-agent", ua_str)
                        .map_err(|err| TransportError::InvalidHeader(err.to_string()))?;
                    parts.headers.insert(USER_AGENT, ua_val);
                }
                let expected_url = self.uses_custom_client.then(|| url.clone());
                let mut req = reqwest::Request::new(parts.method, url);
                // Preserve the credential-stripped headers built by `build_sse_connect_request`;
                // NEVER invoke `header_factory` for public ticket-authenticated SSE streams.
                *req.headers_mut() = parts.headers;

                let (req_hint, conn_hint) = if self.uses_custom_client {
                    (None, None)
                } else {
                    (Some(connect_timeout), Some(effective_connect_timeout))
                };
                let response = clock::timeout(connect_timeout, client.execute(req))
                    .await
                    .map_err(|_| TransportError::Timeout {
                        duration: connect_timeout,
                    })?
                    .map_err(|err| map_reqwest_error(err, req_hint, conn_hint))?;

                if let Some(expected) = expected_url
                    && response.url() != &expected
                {
                    return Err(TransportError::InvalidRequest(
                        "HTTP redirects are not permitted".to_owned(),
                    ));
                }

                let status = response.status();
                let headers = response.headers().clone();

                Ok(SseResponseStream {
                    status,
                    headers,
                    inner: SseStreamInner::Reqwest(response),
                })
            }
            #[cfg(test)]
            TransportBackend::Mock(backend) => {
                // Preserve the credential-stripped headers built by `build_sse_connect_request`;
                // NEVER invoke `header_factory` for public ticket-authenticated SSE streams.
                let mut parts = parts;
                if !parts.headers.contains_key(USER_AGENT) {
                    let ua_str = self
                        .config
                        .user_agent
                        .as_deref()
                        .unwrap_or(DEFAULT_USER_AGENT);
                    let (_, ua_val) = validate_header_pair("user-agent", ua_str)
                        .map_err(|err| TransportError::InvalidHeader(err.to_string()))?;
                    parts.headers.insert(USER_AGENT, ua_val);
                }
                let req = Request::from_parts(parts, ());
                let mock_resp = clock::timeout(connect_timeout, backend.open_sse(req))
                    .await
                    .map_err(|_| TransportError::Timeout {
                        duration: connect_timeout,
                    })??;

                Ok(SseResponseStream {
                    status: mock_resp.status,
                    headers: mock_resp.headers,
                    inner: SseStreamInner::Mock(mock_resp.chunks),
                })
            }
        }
    }
}

fn validate_transport_config(
    config: &HttpTransportConfig,
    total_timeout: Duration,
    timeout_disabled: bool,
) -> Result<(), TransportError> {
    if !timeout_disabled && config.request_timeout.is_zero() {
        return Err(TransportError::InvalidRequest(
            "request_timeout must be greater than zero".to_owned(),
        ));
    }
    if config.connect_timeout.is_zero() {
        return Err(TransportError::InvalidRequest(
            "connect_timeout must be greater than zero".to_owned(),
        ));
    }
    if !timeout_disabled && total_timeout.is_zero() {
        return Err(TransportError::InvalidRequest(
            "total_timeout must be greater than zero".to_owned(),
        ));
    }
    if config.max_body_bytes == 0 || config.max_body_bytes > MAX_DEFINITIONS_BODY_BYTES {
        return Err(TransportError::InvalidRequest(format!(
            "max_body_bytes must be between 1 and {MAX_DEFINITIONS_BODY_BYTES} bytes"
        )));
    }
    Ok(())
}

fn random_jitter_seed() -> u64 {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(0x9e37_79b9_7f4a_7c15);
    hasher.finish()
}

pub(crate) fn build_reqwest_client_from_builder(
    builder: reqwest::ClientBuilder,
    connect_timeout: Duration,
    user_agent: Option<&str>,
) -> Result<reqwest::Client, TransportError> {
    let ua_str = user_agent.unwrap_or(DEFAULT_USER_AGENT);
    let (_, ua_val) = validate_header_pair("user-agent", ua_str)
        .map_err(|err| TransportError::InvalidHeader(err.to_string()))?;

    // Security invariant: unconditionally disable HTTP redirects even on a
    // caller-provided ClientBuilder so Authorization headers, custom headers,
    // and single-use SSE tickets can never be forwarded cross-origin.
    builder
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout)
        .user_agent(ua_val)
        .build()
        .map_err(|err| {
            let stripped = err.without_url();
            TransportError::ClientBuild(sanitize_error_message(&stripped.to_string()))
        })
}

fn build_reqwest_client(
    config: &HttpTransportConfig,
    allow_env_proxy: bool,
) -> Result<reqwest::Client, TransportError> {
    let mut builder = reqwest::Client::builder();
    if !allow_env_proxy {
        builder = builder.no_proxy();
    }
    build_reqwest_client_from_builder(
        builder,
        config.connect_timeout,
        config.user_agent.as_deref(),
    )
}

fn clone_buffered_request(request: &Request<Vec<u8>>) -> Request<Vec<u8>> {
    let mut cloned = Request::new(request.body().clone());
    *cloned.method_mut() = request.method().clone();
    *cloned.uri_mut() = request.uri().clone();
    *cloned.version_mut() = request.version();
    *cloned.headers_mut() = request.headers().clone();
    cloned
}

/// Computes a short jittered delay in `[100ms, 250ms]` before re-invoking a
/// dynamic [`HeaderFactory`] once on an HTTP `401 Unauthorized` response.
fn auth_refresh_retry_delay(jitter_unit: f64) -> Duration {
    let unit = if jitter_unit.is_finite() {
        jitter_unit.clamp(0.0, 1.0)
    } else {
        0.0
    };
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "unit is clamped to [0.0, 1.0] so (unit * 150.0) fits cleanly in 0..=150"
    )]
    let extra_ms = (unit * 150.0) as u64;
    Duration::from_millis(100 + extra_ms)
}

fn remaining_budget(clock: &dyn Clock, deadline: Option<tokio::time::Instant>) -> Duration {
    deadline.map_or(Duration::MAX, |dl| {
        dl.saturating_duration_since(clock.now())
    })
}

async fn sleep_cancellable(
    delay: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<(), TransportError> {
    if delay.is_zero() {
        return Ok(());
    }
    if let Some(token) = cancel {
        token
            .run_until_cancelled(clock::sleep(delay))
            .await
            .ok_or(TransportError::Cancelled)
    } else {
        clock::sleep(delay).await;
        Ok(())
    }
}

fn validate_uri_scheme(uri: &Uri, allow_insecure_http: bool) -> Result<(), TransportError> {
    let scheme_ok = match uri.scheme_str() {
        Some("https") => true,
        Some("http") => allow_insecure_http,
        _ => false,
    };
    if !scheme_ok {
        let requirement = if allow_insecure_http {
            "http or https"
        } else {
            "https"
        };
        return Err(TransportError::InvalidRequest(format!(
            "request URL must use the {requirement} scheme"
        )));
    }
    Ok(())
}

fn apply_factory_headers(dest: &mut HeaderMap, dynamic: &HeaderMap) -> Result<(), TransportError> {
    // Validate every header from the factory before mutating `dest`.
    for (name, value) in dynamic {
        if FORBIDDEN_FACTORY_HEADERS.contains(&name.as_str()) {
            return Err(TransportError::InvalidHeader(format!(
                "dynamic header '{}' is not permitted",
                name.as_str()
            )));
        }
        if value
            .as_bytes()
            .iter()
            .any(|&b| matches!(b, b'\r' | b'\n' | b'\0'))
        {
            return Err(TransportError::InvalidHeader(
                "dynamic header value contains forbidden control characters".to_owned(),
            ));
        }
    }

    // Replace existing keys (e.g., rotating Authorization) while preserving
    // protocol-managed conditional headers (e.g., If-None-Match) when already set.
    let mut cleared: Vec<HeaderName> = Vec::new();
    for name in dynamic.keys() {
        if *name == IF_NONE_MATCH && dest.contains_key(IF_NONE_MATCH) {
            continue;
        }
        if !cleared.contains(name) {
            dest.remove(name);
            cleared.push(name.clone());
        }
        for val in dynamic.get_all(name) {
            let mut sensitive: HeaderValue = val.clone();
            sensitive.set_sensitive(true);
            dest.append(name.clone(), sensitive);
        }
    }

    Ok(())
}

fn is_error_or_redirect_status(status: StatusCode) -> bool {
    status.as_u16() >= 400 || (status.is_redirection() && status != StatusCode::NOT_MODIFIED)
}

#[cfg(test)]
fn enforce_bounded_mock_response(
    mut response: Response<Vec<u8>>,
    max_body_bytes: usize,
) -> Result<Response<Vec<u8>>, TransportError> {
    let status = response.status();
    let is_error = is_error_or_redirect_status(status);
    let limit = if is_error {
        MAX_ERROR_BODY_BYTES.min(max_body_bytes)
    } else {
        max_body_bytes
    };

    if !is_error
        && response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|val| val.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .is_some_and(|len| usize::try_from(len).map_or(true, |len| len > limit))
    {
        return Err(TransportError::ResponseTooLarge { status, limit });
    }

    if response.body().len() > limit {
        if is_error {
            response.body_mut().truncate(limit);
        } else {
            return Err(TransportError::ResponseTooLarge { status, limit });
        }
    }

    Ok(response)
}

async fn read_bounded_response(
    mut response: reqwest::Response,
    max_body_bytes: usize,
) -> Result<Response<Vec<u8>>, TransportError> {
    let status = response.status();
    let headers = response.headers().clone();
    let is_error = is_error_or_redirect_status(status);
    let limit = if is_error {
        MAX_ERROR_BODY_BYTES.min(max_body_bytes)
    } else {
        max_body_bytes
    };

    // Fast reject if Content-Length on a non-error response already exceeds the hard cap.
    if !is_error
        && response
            .content_length()
            .is_some_and(|len| usize::try_from(len).map_or(true, |len| len > limit))
    {
        return Err(TransportError::ResponseTooLarge { status, limit });
    }

    let initial_cap = response
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .unwrap_or(0)
        .min(limit)
        .min(MAX_INITIAL_BODY_ALLOC);
    let mut body = Vec::with_capacity(initial_cap);

    loop {
        let next_chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            // Preserve HTTP status classification on truncated 4xx/5xx/3xx error bodies.
            Err(_) if is_error => break,
            Err(err) => return Err(map_reqwest_error(err, None, None)),
        };

        let remaining = limit.saturating_sub(body.len());
        if next_chunk.len() > remaining {
            if is_error {
                if let Some(prefix) = next_chunk.get(..remaining) {
                    body.extend_from_slice(prefix);
                }
                break;
            }
            return Err(TransportError::ResponseTooLarge { status, limit });
        }

        body.extend_from_slice(&next_chunk);
    }

    let mut builder = Response::builder().status(status);
    if let Some(map) = builder.headers_mut() {
        *map = headers;
    }
    builder
        .body(body)
        .map_err(|_| TransportError::Network("failed to assemble HTTP response".to_owned()))
}

fn is_server_parse_error(body: &[u8]) -> bool {
    let bounded = body.get(..MAX_ERROR_BODY_BYTES).unwrap_or(body);
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(bounded) else {
        return false;
    };
    val.as_object()
        .and_then(|obj| obj.get("errorCode"))
        .and_then(serde_json::Value::as_str)
        == Some("PARSE_ERROR")
}

fn map_reqwest_error(
    err: reqwest::Error,
    request_timeout_hint: Option<Duration>,
    connect_timeout_hint: Option<Duration>,
) -> TransportError {
    let is_timeout = err.is_timeout();
    let is_connect = err.is_connect();
    // Security invariant: ALWAYS strip URL before inspecting or formatting reqwest::Error.
    let stripped = err.without_url();
    if is_timeout {
        let duration = if is_connect {
            connect_timeout_hint.or(request_timeout_hint)
        } else {
            request_timeout_hint
        };
        return TransportError::Timeout {
            duration: duration.unwrap_or(Duration::ZERO),
        };
    }
    TransportError::Network(sanitize_error_message(&stripped.to_string()))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use bytes::Bytes;
    use http::header::{AUTHORIZATION, CONTENT_LENGTH, HeaderValue, RETRY_AFTER};
    use http::{HeaderMap, Request, Response, StatusCode};
    use tokio::sync::mpsc;
    use url::Url;

    use super::{
        DEFAULT_REQUEST_TIMEOUT, HeaderFactory, HttpTransport, HttpTransportConfig,
        MockHttpBackend, MockSseResponse, TransportError, default_total_timeout,
    };
    use crate::proto::codec::build_sse_connect_request;
    use crate::proto::retry::RetryPolicy;
    use crate::proto::types::EventTicket;
    use crate::runtime::clock::{Clock, TokioVirtualClock};

    type BufferedReply = Result<Response<Vec<u8>>, TransportError>;

    #[derive(Debug, Default)]
    struct ScriptedBackend {
        buffered: Mutex<VecDeque<BufferedReply>>,
        sse: Mutex<VecDeque<Result<MockSseResponse, TransportError>>>,
        seen_auth: Mutex<Vec<Option<String>>>,
        stall_buffered: Mutex<bool>,
    }

    impl ScriptedBackend {
        fn push_buffered(&self, reply: BufferedReply) {
            self.buffered.lock().unwrap().push_back(reply);
        }

        fn push_sse(&self, reply: Result<MockSseResponse, TransportError>) {
            self.sse.lock().unwrap().push_back(reply);
        }
    }

    impl MockHttpBackend for ScriptedBackend {
        fn send_buffered(
            &self,
            req: Request<Vec<u8>>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<Response<Vec<u8>>, TransportError>>
                    + Send
                    + '_,
            >,
        > {
            let auth = req
                .headers()
                .get(AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            self.seen_auth.lock().unwrap().push(auth);
            let stall = *self.stall_buffered.lock().unwrap();
            let reply = self.buffered.lock().unwrap().pop_front();
            Box::pin(async move {
                if stall {
                    std::future::pending::<()>().await;
                }
                reply.unwrap_or_else(|| Err(TransportError::Network("no mock reply".to_owned())))
            })
        }

        fn open_sse(
            &self,
            req: Request<()>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<MockSseResponse, TransportError>>
                    + Send
                    + '_,
            >,
        > {
            assert!(
                req.headers().get(AUTHORIZATION).is_none(),
                "SSE request must never carry Authorization header"
            );
            assert!(
                req.headers().get(super::USER_AGENT).is_some(),
                "SSE request must carry configured User-Agent header"
            );
            let reply = self.sse.lock().unwrap().pop_front();
            Box::pin(async move {
                reply
                    .unwrap_or_else(|| Err(TransportError::Network("no mock sse reply".to_owned())))
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn mock_backend_enforces_scheme_and_body_caps() {
        let clock = TokioVirtualClock::at_epoch(1_700_000_000).shared();
        let backend = Arc::new(ScriptedBackend::default());

        let cfg = HttpTransportConfig {
            max_body_bytes: 16,
            ..HttpTransportConfig::default()
        };
        let transport = HttpTransport::with_mock_backend(
            cfg,
            Arc::clone(&clock),
            None,
            Arc::clone(&backend) as Arc<dyn MockHttpBackend>,
        )
        .unwrap()
        .with_jitter_seed(42);

        // Scheme validation rejects plaintext http:// by default.
        let bad_req = Request::get("http://example.com/test")
            .body(Vec::new())
            .unwrap();
        assert!(matches!(
            transport.execute_buffered(bad_req).await,
            Err(TransportError::InvalidRequest(_))
        ));

        // 200 body larger than max_body_bytes fails with ResponseTooLarge.
        backend.push_buffered(Ok(Response::builder()
            .status(StatusCode::OK)
            .body(vec![b'a'; 32])
            .unwrap()));
        let req = Request::get("https://example.com/test")
            .body(Vec::new())
            .unwrap();
        assert_eq!(
            transport.execute_buffered(req).await.unwrap_err(),
            TransportError::ResponseTooLarge {
                status: StatusCode::OK,
                limit: 16
            }
        );

        // 200 Content-Length header exceeding limit also fails fast.
        backend.push_buffered(Ok(Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_LENGTH, "100")
            .body(vec![b'a'; 4])
            .unwrap()));
        let req = Request::get("https://example.com/test")
            .body(Vec::new())
            .unwrap();
        assert_eq!(
            transport.execute_buffered(req).await.unwrap_err(),
            TransportError::ResponseTooLarge {
                status: StatusCode::OK,
                limit: 16
            }
        );

        // 500 error body larger than cap is truncated instead of failing ResponseTooLarge.
        backend.push_buffered(Ok(Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(vec![b'x'; 64])
            .unwrap()));
        let req = Request::get("https://example.com/test")
            .body(Vec::new())
            .unwrap();
        let err_resp = transport.execute_buffered(req).await.unwrap();
        assert_eq!(err_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(err_resp.body().len(), 16);
    }

    #[tokio::test(start_paused = true)]
    async fn mock_backend_supports_401_retry_sse_and_deterministic_jitter() {
        let clock = TokioVirtualClock::at_epoch(1_700_000_000).shared();
        let backend = Arc::new(ScriptedBackend::default());

        // 401 single retry with dynamic HeaderFactory.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let factory: HeaderFactory = Arc::new(move || {
            let n = calls_ref.fetch_add(1, Ordering::SeqCst) + 1;
            let mut map = HeaderMap::new();
            map.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer tok-{n}")).unwrap(),
            );
            Ok(map)
        });
        let auth_transport = HttpTransport::with_mock_backend(
            HttpTransportConfig::default(),
            Arc::clone(&clock),
            Some(factory),
            Arc::clone(&backend) as Arc<dyn MockHttpBackend>,
        )
        .unwrap()
        .with_jitter_seed(7);

        backend.push_buffered(Ok(Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .body(Vec::new())
            .unwrap()));
        backend.push_buffered(Ok(Response::builder()
            .status(StatusCode::OK)
            .body(b"ok".to_vec())
            .unwrap()));
        let req = Request::get("https://example.com/protected")
            .body(Vec::new())
            .unwrap();
        let ok = auth_transport.execute_buffered(req).await.unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let seen = backend.seen_auth.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![
                Some("Bearer tok-1".to_owned()),
                Some("Bearer tok-2".to_owned())
            ]
        );

        // SSE streaming works without invoking HeaderFactory.
        let (tx, rx) = mpsc::channel(4);
        tx.send(Ok(Bytes::from_static(b": keepalive\n\n")))
            .await
            .unwrap();
        drop(tx);
        backend.push_sse(Ok(MockSseResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            chunks: rx,
        }));
        let url = Url::parse("https://example.com/sse").unwrap();
        let ticket = EventTicket::new("a".repeat(43)).unwrap();
        let sse_req = build_sse_connect_request(&url, ticket, false, &[]).unwrap();
        let mut stream = auth_transport
            .open_sse_stream(sse_req, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(stream.status(), StatusCode::OK);
        assert_eq!(
            stream.next_chunk().await.unwrap(),
            Some(Bytes::from_static(b": keepalive\n\n"))
        );
        assert_eq!(stream.next_chunk().await.unwrap(), None);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Deterministic jitter seed produces identical sequences.
        let t1 = HttpTransport::with_mock_backend(
            HttpTransportConfig::default(),
            Arc::clone(&clock),
            None,
            Arc::clone(&backend) as Arc<dyn MockHttpBackend>,
        )
        .unwrap()
        .with_jitter_seed(12345);
        let t2 = HttpTransport::with_mock_backend(
            HttpTransportConfig::default(),
            Arc::clone(&clock),
            None,
            Arc::clone(&backend) as Arc<dyn MockHttpBackend>,
        )
        .unwrap()
        .with_jitter_seed(12345);
        for _ in 0..8 {
            assert!((t1.next_jitter_unit() - t2.next_jitter_unit()).abs() < f64::EPSILON);
        }
    }

    #[test]
    fn default_total_timeout_covers_attempts_and_worst_case_backoff() {
        let no_retries =
            RetryPolicy::new(0, Duration::from_millis(200), Duration::from_secs(30), 0.25);
        assert_eq!(
            default_total_timeout(Duration::from_secs(7), &no_retries),
            Duration::from_secs(7)
        );

        let default_policy = RetryPolicy::default();
        let mut expected =
            DEFAULT_REQUEST_TIMEOUT.saturating_mul(default_policy.max_retries.saturating_add(1));
        for attempt in 0..default_policy.max_retries {
            if let Some(delay) = default_policy.next_delay(attempt, None, 1.0) {
                expected = expected.saturating_add(delay);
            }
        }
        let actual = default_total_timeout(DEFAULT_REQUEST_TIMEOUT, &default_policy);
        assert_eq!(actual, expected);
        assert!(actual > DEFAULT_REQUEST_TIMEOUT);

        // Large max_retries saturates cleanly in O(1) without hanging or overflowing.
        let huge_retries = RetryPolicy::new(
            u32::MAX,
            Duration::from_secs(1),
            Duration::from_secs(5),
            0.0,
        );
        assert_eq!(
            default_total_timeout(Duration::from_secs(1), &huge_retries),
            Duration::from_secs(u64::from(u32::MAX))
                .saturating_add(Duration::from_secs(5).saturating_mul(u32::MAX - 30))
                .saturating_add(Duration::from_secs(1 + 2 + 4 + 27 * 5))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn execute_with_retry_preserves_http_status_and_network_error_when_backoff_exceeds_budget()
     {
        let clock = TokioVirtualClock::at_epoch(1_700_000_000).shared();
        let backend = Arc::new(ScriptedBackend::default());

        let cfg = HttpTransportConfig {
            request_timeout: Duration::from_secs(5),
            retry_policy: RetryPolicy::new(3, Duration::from_secs(1), Duration::from_secs(60), 0.0),
            ..HttpTransportConfig::default()
        };
        let transport = HttpTransport::with_mock_backend(
            cfg,
            Arc::clone(&clock),
            None,
            Arc::clone(&backend) as Arc<dyn MockHttpBackend>,
        )
        .unwrap()
        .with_total_timeout(Duration::from_millis(250))
        .unwrap();

        // 1. 429 with Retry-After exceeding remaining budget fails fast returning the 429 response.
        backend.push_buffered(Ok(Response::builder()
            .status(StatusCode::TOO_MANY_REQUESTS)
            .header(RETRY_AFTER, "60")
            .body(b"rate limited".to_vec())
            .unwrap()));
        let start = clock.now();
        let resp_429 = transport
            .execute_with_retry(
                || {
                    Request::get("https://example.com/eval")
                        .body(Vec::new())
                        .map_err(|_| TransportError::InvalidRequest("bad".to_owned()))
                },
                None,
            )
            .await
            .expect("429 response must be preserved instead of replaced with Timeout");
        assert_eq!(resp_429.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            clock.now().saturating_duration_since(start),
            Duration::ZERO,
            "must not sleep when Retry-After >= remaining budget"
        );

        // 2. 503 whose backoff (1s) exceeds remaining budget (250ms) returns the 503 response.
        backend.push_buffered(Ok(Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .body(b"overloaded".to_vec())
            .unwrap()));
        let start = clock.now();
        let resp_503 = transport
            .execute_with_retry(
                || {
                    Request::get("https://example.com/eval")
                        .body(Vec::new())
                        .map_err(|_| TransportError::InvalidRequest("bad".to_owned()))
                },
                None,
            )
            .await
            .expect("503 response must be preserved when backoff exceeds remaining budget");
        assert_eq!(resp_503.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            clock.now().saturating_duration_since(start),
            Duration::ZERO,
            "must not sleep when backoff >= remaining budget"
        );

        // 3. Network error whose backoff (1s) exceeds remaining budget preserves TransportError::Network.
        backend.push_buffered(Err(TransportError::Network("connection reset".to_owned())));
        let start = clock.now();
        let net_err = transport
            .execute_with_retry(
                || {
                    Request::get("https://example.com/eval")
                        .body(Vec::new())
                        .map_err(|_| TransportError::InvalidRequest("bad".to_owned()))
                },
                None,
            )
            .await
            .expect_err("network error must fail fast");
        assert_eq!(
            net_err,
            TransportError::Network("connection reset".to_owned())
        );
        assert_eq!(
            clock.now().saturating_duration_since(start),
            Duration::ZERO,
            "must not sleep when network retry backoff >= remaining budget"
        );
    }
}
