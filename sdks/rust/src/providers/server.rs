//! Production [`FlagshipServerProvider`] supporting both remote `/evaluate`
//! (with optional LRU+TTL caching) and local `/definitions` evaluation
//! (wait-free [`ArcSwap`] atomic status+snapshot state driven
//! by a single-writer background polling task).

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::eval::{
    ContextLookup, EvalError, EvalOutcome, EvaluationReason as EvalReason, ValidatedSnapshot,
    Value, ValueRef,
};
use arc_swap::ArcSwap;
use http::StatusCode;
use serde_json::{Map as JsonMap, Value as JsonValue};
use tokio::sync::watch;
use tokio::time::Instant;
use url::Url;

use crate::cache::EvaluationCache;
use crate::openfeature::context::EffectiveTargetingKey;
use crate::openfeature::events::{EventSinkFn, ProviderEventEmitter, SinkId};
use crate::openfeature::{
    ContextValue, ContextView, EvaluationError, EvaluationErrorCode, EvaluationReason,
    EventDetails, FlagMetadata, FlagMetadataValue, Hook, ProviderEvent, ProviderMetadata,
    ProviderStatus, ResolutionDetails,
};
use crate::proto::codec::{
    ApiPathStyle, CodecError, DEFAULT_BASE_URL, DefinitionsRequestParams, DefinitionsResponse,
    EndpointBase, RemoteEvaluationResponse, RequestOptions, build_definitions_request,
    build_evaluate_get_request, build_evaluate_request, explicit_endpoint_supports_definitions,
    parse_base_url, parse_definitions_response, parse_evaluate_response, validate_header_pair,
};
use crate::proto::context::{
    EvaluationCacheKey, ExpectedFlagType, normalize_context_view, validate_context_view,
};
use crate::proto::lifecycle::{
    AuthFailurePolicy, PollingEffect, PollingEvent, PollingFetchOutcome, PollingPhase, PollingState,
};
use crate::proto::retry::RetryPolicy;
use crate::proto::sanitize::sanitize_url;
use crate::proto::types::{
    AccountId, AppId, MAX_DEFINITIONS_BODY_BYTES, MAX_RESPONSE_BODY_BYTES, Secret,
};
use crate::runtime::clock::{self, Clock, SystemClock};
use crate::runtime::tasks::{RuntimeError, TaskTracker};

#[cfg(test)]
use super::transport::MockHttpBackend;
use super::transport::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_REQUEST_TIMEOUT, HeaderFactory, HttpTransport,
    HttpTransportConfig, TimeoutPolicy, TransportError, build_reqwest_client_from_builder,
    default_total_timeout,
};

/// Canonical provider name reported in [`ProviderMetadata`].
pub const SERVER_PROVIDER_NAME: &str = "cloudflare-flagship-server";

/// Default local definitions polling interval (30 seconds).
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Default remote evaluation cache capacity (1,000 entries).
pub const DEFAULT_CACHE_CAPACITY: usize = 1_000;

/// Maximum complete percent-encoded URL length in bytes permitted for
/// `GET /evaluate` requests before automatically falling back to `POST /evaluate`.
///
/// Cloudflare Workers enforces a 16 KiB URL limit; 8 KiB leaves ample headroom
/// for intermediate proxies and gateways.
const MAX_EVALUATE_GET_URL_BYTES: usize = 8 * 1024;

/// Evaluation execution mode for [`FlagshipServerProvider`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ServerEvaluationMode {
    /// Evaluates flags remotely against Flagship's `/evaluate` endpoint,
    /// optionally backed by an in-memory clock-injected LRU+TTL response cache.
    #[default]
    Remote,
    /// Polls `/definitions` in a single-writer background task and evaluates
    /// flags locally in-process using wait-free atomic snapshots.
    Local,
}

/// Configuration error returned when validating [`FlagshipServerConfig`].
///
/// Never echoes API tokens, secret headers, or raw untrusted inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfigError {
    message: String,
}

impl ServerConfigError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Returns the human-readable configuration validation error message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ServerConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ServerConfigError {}

/// Validated configuration for constructing a [`FlagshipServerProvider`].
///
/// Supports both [`ServerEvaluationMode::Remote`] (`/evaluate` with optional
/// clock-injected LRU+TTL caching) and [`ServerEvaluationMode::Local`]
/// (`/definitions` background polling with wait-free local evaluation).
///
/// In [`ServerEvaluationMode::Local`]:
/// - Background polling defaults to 30 seconds ([`DEFAULT_POLL_INTERVAL`]) with
///   conditional `If-None-Match` / `304 Not Modified` support and exponential
///   backoff on transient errors (including startup self-healing when the
///   initial fetch fails transiently).
/// - Post-initialization `401`/`403` authentication failures follow
///   [`Self::auth_failure_policy`] (default: [`AuthFailurePolicy::Grace`] with
///   3 consecutive failures and a 120-second active grace period before
///   escalating to [`ProviderStatus::Fatal`]). Initial startup before the first
///   snapshot always fails fast to [`ProviderStatus::Fatal`] (after a single
///   transport retry when a dynamic [`HeaderFactory`] is configured).
///
/// Its [`fmt::Debug`] implementation redacts API tokens and header values.
#[derive(Clone)]
pub struct FlagshipServerConfig {
    account_id: Option<AccountId>,
    app_id: Option<AppId>,
    api_token: Option<Secret<String>>,
    base_url: Url,
    endpoint: Option<Url>,
    path_style: ApiPathStyle,
    mode: ServerEvaluationMode,
    poll_interval: Duration,
    stale_after_failures: u32,
    auth_failure_policy: AuthFailurePolicy,
    request_timeout: Duration,
    connect_timeout: Duration,
    total_timeout: Duration,
    timeout_policy: TimeoutPolicy,
    retry_policy: RetryPolicy,
    max_body_bytes: usize,
    cache_capacity: usize,
    cache_ttl: Duration,
    allow_insecure_http: bool,
    allow_env_proxy: bool,
    http_client: Option<reqwest::Client>,
    clock: Arc<dyn Clock>,
    header_factory: Option<HeaderFactory>,
    static_headers: Vec<(String, String)>,
    user_agent: Option<String>,
    hooks: Vec<Arc<dyn Hook>>,
    #[cfg(test)]
    mock_transport: Option<Arc<dyn MockHttpBackend>>,
    #[cfg(test)]
    jitter_seed: Option<u64>,
}

impl fmt::Debug for FlagshipServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlagshipServerConfig")
            .field("account_id", &self.account_id)
            .field("app_id", &self.app_id)
            .field("api_token", &self.api_token)
            .field("base_url", &sanitize_url(&self.base_url))
            .field("endpoint", &self.endpoint.as_ref().map(sanitize_url))
            .field("path_style", &self.path_style)
            .field("mode", &self.mode)
            .field("poll_interval", &self.poll_interval)
            .field("stale_after_failures", &self.stale_after_failures)
            .field("auth_failure_policy", &self.auth_failure_policy)
            .field("request_timeout", &self.request_timeout)
            .field("connect_timeout", &self.connect_timeout)
            .field("total_timeout", &self.total_timeout)
            .field("timeout_policy", &self.timeout_policy)
            .field("retry_policy", &self.retry_policy)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("cache_capacity", &self.cache_capacity)
            .field("cache_ttl", &self.cache_ttl)
            .field("allow_insecure_http", &self.allow_insecure_http)
            .field("allow_env_proxy", &self.allow_env_proxy)
            .field("has_http_client", &self.http_client.is_some())
            .field("has_header_factory", &self.header_factory.is_some())
            .field("static_header_count", &self.static_headers.len())
            .field("hook_count", &self.hooks.len())
            .finish_non_exhaustive()
    }
}

impl FlagshipServerConfig {
    /// Creates a fluent [`FlagshipServerConfigBuilder`] with required
    /// `account_id` and `app_id` identifiers.
    #[must_use]
    pub fn builder(
        account_id: impl Into<String>,
        app_id: impl Into<String>,
    ) -> FlagshipServerConfigBuilder {
        FlagshipServerConfigBuilder::new(account_id, app_id)
    }

    /// Creates a fluent [`FlagshipServerConfigBuilder`] targeting an explicit
    /// full endpoint URL (for example, a custom Cloudflare Worker or API gateway
    /// fronting Flagship).
    ///
    /// In [`ServerEvaluationMode::Remote`] no `account_id` or `app_id` is
    /// required. In [`ServerEvaluationMode::Local`], also supply
    /// [`FlagshipServerConfigBuilder::account_id`] so percentage-rollout hashing
    /// matches Flagship's Data Plane, and ensure the endpoint path ends in
    /// `/evaluate` or `/definitions`.
    #[must_use]
    pub fn builder_for_endpoint(endpoint: impl Into<String>) -> FlagshipServerConfigBuilder {
        FlagshipServerConfigBuilder::for_endpoint(endpoint)
    }

    /// Returns the validated [`AccountId`], if configured.
    #[must_use]
    pub const fn account_id(&self) -> Option<&AccountId> {
        self.account_id.as_ref()
    }

    /// Returns the validated [`AppId`], if configured.
    #[must_use]
    pub const fn app_id(&self) -> Option<&AppId> {
        self.app_id.as_ref()
    }

    /// Returns the validated API base [`Url`] (or the explicit endpoint URL when
    /// configured via [`Self::builder_for_endpoint`] / `.endpoint(...)`).
    #[must_use]
    pub const fn base_url(&self) -> &Url {
        &self.base_url
    }

    /// Returns the explicit endpoint [`Url`], if overridden.
    #[must_use]
    pub const fn endpoint(&self) -> Option<&Url> {
        self.endpoint.as_ref()
    }

    /// Returns the configured [`ServerEvaluationMode`].
    #[must_use]
    pub const fn mode(&self) -> ServerEvaluationMode {
        self.mode
    }

    /// Returns the configured local definitions poll interval.
    #[must_use]
    pub const fn poll_interval(&self) -> Duration {
        self.poll_interval
    }

    /// Alias for [`Self::poll_interval`], returning the configured local definitions refresh interval.
    #[must_use]
    pub const fn refresh_interval(&self) -> Duration {
        self.poll_interval
    }

    /// Returns the configured [`AuthFailurePolicy`] governing post-initialization
    /// `401`/`403` escalation in local evaluation mode.
    #[must_use]
    pub const fn auth_failure_policy(&self) -> AuthFailurePolicy {
        self.auth_failure_policy
    }

    /// Returns the configured per-request HTTP timeout.
    #[must_use]
    pub const fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// Returns the configured overall evaluation deadline across retries.
    #[must_use]
    pub const fn total_timeout(&self) -> Duration {
        self.total_timeout
    }

    /// Returns the configured [`TimeoutPolicy`].
    #[must_use]
    pub const fn timeout_policy(&self) -> TimeoutPolicy {
        self.timeout_policy
    }

    /// Returns the configured [`RetryPolicy`].
    #[must_use]
    pub const fn retry_policy(&self) -> RetryPolicy {
        self.retry_policy
    }

    /// Returns the configured remote evaluation cache capacity.
    #[must_use]
    pub const fn cache_capacity(&self) -> usize {
        self.cache_capacity
    }

    /// Returns the configured remote evaluation cache TTL.
    #[must_use]
    pub const fn cache_ttl(&self) -> Duration {
        self.cache_ttl
    }

    /// Returns whether plaintext `http://` endpoints are permitted.
    #[must_use]
    pub const fn allow_insecure_http(&self) -> bool {
        self.allow_insecure_http
    }

    /// Returns whether ambient `HTTP(S)_PROXY` environment proxies are enabled.
    #[must_use]
    pub const fn allow_env_proxy(&self) -> bool {
        self.allow_env_proxy
    }
}

/// Fluent builder for [`FlagshipServerConfig`].
///
/// Defaults to [`ServerEvaluationMode::Remote`], a 30-second local poll
/// interval ([`DEFAULT_POLL_INTERVAL`]), and [`AuthFailurePolicy::default`]
/// (`Grace { min_consecutive_failures: 3, active_grace_period: 120s }`) for
/// post-initialization `401`/`403` handling in local mode.
///
/// Its [`fmt::Debug`] implementation redacts API tokens and header values.
pub struct FlagshipServerConfigBuilder {
    account_id: Option<String>,
    app_id: Option<String>,
    api_token: Option<Secret<String>>,
    base_url: Option<String>,
    endpoint: Option<String>,
    path_style: Option<ApiPathStyle>,
    mode: ServerEvaluationMode,
    poll_interval: Duration,
    stale_after_failures: u32,
    auth_failure_policy: AuthFailurePolicy,
    request_timeout: Duration,
    connect_timeout: Duration,
    total_timeout: Option<Duration>,
    timeout_policy: TimeoutPolicy,
    retry_policy: RetryPolicy,
    max_body_bytes: Option<usize>,
    cache_capacity: usize,
    cache_ttl: Duration,
    allow_insecure_http: bool,
    allow_env_proxy: bool,
    http_client: Option<reqwest::Client>,
    http_client_builder: Option<reqwest::ClientBuilder>,
    clock: Arc<dyn Clock>,
    header_factory: Option<HeaderFactory>,
    static_headers: Vec<(String, String)>,
    user_agent: Option<String>,
    hooks: Vec<Arc<dyn Hook>>,
    #[cfg(test)]
    mock_transport: Option<Arc<dyn MockHttpBackend>>,
    #[cfg(test)]
    jitter_seed: Option<u64>,
}

impl fmt::Debug for FlagshipServerConfigBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlagshipServerConfigBuilder")
            .field("account_id", &self.account_id)
            .field("app_id", &self.app_id)
            .field("api_token", &self.api_token)
            .field("has_endpoint", &self.endpoint.is_some())
            .field("mode", &self.mode)
            .field("poll_interval", &self.poll_interval)
            .field("auth_failure_policy", &self.auth_failure_policy)
            .field("request_timeout", &self.request_timeout)
            .field("connect_timeout", &self.connect_timeout)
            .field("total_timeout", &self.total_timeout)
            .field("timeout_policy", &self.timeout_policy)
            .field("cache_capacity", &self.cache_capacity)
            .field("cache_ttl", &self.cache_ttl)
            .field("allow_insecure_http", &self.allow_insecure_http)
            .field("allow_env_proxy", &self.allow_env_proxy)
            .field(
                "has_http_client",
                &(self.http_client.is_some() || self.http_client_builder.is_some()),
            )
            .field("has_header_factory", &self.header_factory.is_some())
            .field("static_header_count", &self.static_headers.len())
            .field("hook_count", &self.hooks.len())
            .finish_non_exhaustive()
    }
}

struct ValidatedServerEndpoint {
    account_id: Option<AccountId>,
    app_id: Option<AppId>,
    base_url: Url,
    endpoint: Option<Url>,
}

impl FlagshipServerConfigBuilder {
    fn empty() -> Self {
        Self {
            account_id: None,
            app_id: None,
            api_token: None,
            base_url: None,
            endpoint: None,
            path_style: None,
            mode: ServerEvaluationMode::Remote,
            poll_interval: DEFAULT_POLL_INTERVAL,
            stale_after_failures: 1,
            auth_failure_policy: AuthFailurePolicy::default(),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            total_timeout: None,
            timeout_policy: TimeoutPolicy::default(),
            retry_policy: RetryPolicy::default(),
            max_body_bytes: None,
            cache_capacity: DEFAULT_CACHE_CAPACITY,
            cache_ttl: Duration::ZERO,
            allow_insecure_http: false,
            allow_env_proxy: false,
            http_client: None,
            http_client_builder: None,
            clock: SystemClock::shared(),
            header_factory: None,
            static_headers: Vec::new(),
            user_agent: None,
            hooks: Vec::new(),
            #[cfg(test)]
            mock_transport: None,
            #[cfg(test)]
            jitter_seed: None,
        }
    }

    /// Starts a new builder for `account_id` and `app_id` defaulting to
    /// [`ServerEvaluationMode::Remote`] against [`DEFAULT_BASE_URL`].
    #[must_use]
    pub fn new(account_id: impl Into<String>, app_id: impl Into<String>) -> Self {
        let mut builder = Self::empty();
        builder.account_id = Some(account_id.into());
        builder.app_id = Some(app_id.into());
        builder
    }

    /// Starts a new builder targeting an explicit full endpoint URL (for example,
    /// a custom Cloudflare Worker or API gateway proxy).
    ///
    /// No `account_id` or `app_id` is required in [`ServerEvaluationMode::Remote`].
    /// For [`ServerEvaluationMode::Local`], also call [`Self::account_id`] and
    /// provide an endpoint whose path ends in `/evaluate` or `/definitions`.
    #[must_use]
    pub fn for_endpoint(endpoint: impl Into<String>) -> Self {
        let mut builder = Self::empty();
        builder.endpoint = Some(endpoint.into());
        builder
    }

    /// Sets or overrides the Cloudflare account identifier.
    ///
    /// Required in [`ServerEvaluationMode::Local`] even when using an explicit
    /// [`Self::endpoint`], so percentage-rollout hashing matches Flagship's Data Plane.
    #[must_use]
    pub fn account_id(mut self, account_id: impl Into<String>) -> Self {
        self.account_id = Some(account_id.into());
        self
    }

    /// Configures a static bearer API token (stored inside a redacted [`Secret`]).
    ///
    /// Alias: [`Self::auth_token`].
    #[must_use]
    pub fn api_token(mut self, token: impl Into<String>) -> Self {
        self.api_token = Some(Secret::new(token.into()));
        self
    }

    /// Configures a static bearer authentication token (alias for [`Self::api_token`]).
    #[must_use]
    pub fn auth_token(self, token: impl Into<String>) -> Self {
        self.api_token(token)
    }

    /// Configures a pre-wrapped [`Secret<String>`] bearer API token.
    ///
    /// Alias: [`Self::auth_token_secret`].
    #[must_use]
    pub fn api_token_secret(mut self, token: Secret<String>) -> Self {
        self.api_token = Some(token);
        self
    }

    /// Configures a pre-wrapped [`Secret<String>`] bearer authentication token
    /// (alias for [`Self::api_token_secret`]).
    #[must_use]
    pub fn auth_token_secret(self, token: Secret<String>) -> Self {
        self.api_token_secret(token)
    }

    /// Overrides the Flagship API base URL (defaults to `https://api.cloudflare.com`).
    ///
    /// Cannot be combined with [`Self::endpoint`] / [`Self::for_endpoint`].
    #[must_use]
    pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    /// Overrides the resolved Flagship URL with an explicit full endpoint URL
    /// (must use `https://` unless [`Self::allow_insecure_http`] is enabled, and
    /// must not contain query parameters or fragments).
    ///
    /// Cannot be combined with explicit [`Self::base_url`] or [`Self::path_style`].
    /// In [`ServerEvaluationMode::Local`], the path must end in `/evaluate` (from
    /// which `/definitions` is derived) or `/definitions`.
    #[must_use]
    pub fn endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }

    /// Selects the Flagship API URL path style (Cloudflare v4 gateway vs direct v1 API).
    ///
    /// Cannot be combined with [`Self::endpoint`] / [`Self::for_endpoint`].
    #[must_use]
    pub const fn path_style(mut self, path_style: ApiPathStyle) -> Self {
        self.path_style = Some(path_style);
        self
    }

    /// Sets the [`ServerEvaluationMode`] explicitly.
    #[must_use]
    pub const fn mode(mut self, mode: ServerEvaluationMode) -> Self {
        self.mode = mode;
        self
    }

    /// Enables [`ServerEvaluationMode::Local`] with the specified `poll_interval`.
    #[must_use]
    pub const fn with_local_evaluation(mut self, poll_interval: Duration) -> Self {
        self.mode = ServerEvaluationMode::Local;
        self.poll_interval = poll_interval;
        self
    }

    /// Sets the definitions polling interval used in [`ServerEvaluationMode::Local`].
    ///
    /// Alias: [`Self::refresh_interval`].
    #[must_use]
    pub const fn poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// Sets the definitions refresh interval used in [`ServerEvaluationMode::Local`]
    /// (alias for [`Self::poll_interval`]).
    #[must_use]
    pub const fn refresh_interval(self, interval: Duration) -> Self {
        self.poll_interval(interval)
    }

    /// Configures how many consecutive background poll failures transition a ready
    /// local provider to [`ProviderStatus::Stale`] (minimum `1`).
    #[must_use]
    pub fn stale_after_failures(mut self, threshold: u32) -> Self {
        self.stale_after_failures = threshold.max(1);
        self
    }

    /// Configures how post-initialization HTTP `401`/`403` responses escalate to
    /// [`ProviderStatus::Fatal`] in [`ServerEvaluationMode::Local`].
    ///
    /// Defaults to [`AuthFailurePolicy::Grace`] (`min_consecutive_failures: 3`,
    /// `active_grace_period: 120s`), which requires **both** consecutive-failure
    /// count and active elapsed grace time to be satisfied before escalating to
    /// `Fatal` (stopping background polling and clearing the cached snapshot).
    /// Initial startup before the first snapshot always escalates immediately to
    /// [`ProviderStatus::Fatal`] (after a single transport retry if a dynamic
    /// [`HeaderFactory`] is configured).
    ///
    /// Has no effect in [`ServerEvaluationMode::Remote`], where per-request
    /// `401`/`403` responses surface directly on the evaluation result without
    /// changing provider lifecycle status.
    ///
    /// Passing [`AuthFailurePolicy::Grace`] with `min_consecutive_failures == 0`
    /// is rejected by [`Self::build`].
    #[must_use]
    pub const fn auth_failure_policy(mut self, policy: AuthFailurePolicy) -> Self {
        self.auth_failure_policy = policy;
        self
    }

    /// Sets the per-request HTTP timeout (default 10s) and enables
    /// [`TimeoutPolicy::Duration`].
    ///
    /// Unless [`Self::total_timeout`] is also configured explicitly, the default
    /// overall retry deadline is derived from `timeout` and [`Self::retry_policy`]
    /// to cover `max_retries + 1` attempts plus worst-case exponential backoff
    /// delays.
    #[must_use]
    pub const fn request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self.timeout_policy = TimeoutPolicy::Duration(timeout);
        self
    }

    /// Configures the SDK-level HTTP [`TimeoutPolicy`].
    ///
    /// [`TimeoutPolicy::Disabled`] is supported **only** in
    /// [`ServerEvaluationMode::Remote`] (passing it in [`ServerEvaluationMode::Local`]
    /// is rejected by [`Self::build`] because background `/definitions` polling
    /// has no outer caller `.await` deadline). When using
    /// [`TimeoutPolicy::Disabled`] in remote mode, wrap evaluation futures in an
    /// outer deadline (such as `tokio::time::timeout` or a Tower timeout layer),
    /// because retry backoffs and `Retry-After` waits will otherwise run until
    /// retries exhaust or the future is dropped.
    #[must_use]
    pub const fn timeout_policy(mut self, policy: TimeoutPolicy) -> Self {
        self.timeout_policy = policy;
        if let TimeoutPolicy::Duration(dur) = policy {
            self.request_timeout = dur;
        }
        self
    }

    /// Sets the TCP/TLS connect timeout (default 5s).
    #[must_use]
    pub const fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Sets the overall wall-clock deadline enforced across all remote evaluation
    /// retries and backoff / `Retry-After` waits.
    ///
    /// By default, this is derived from `request_timeout` and `retry_policy` to
    /// cover `retry_policy.max_retries + 1` attempts plus worst-case exponential
    /// backoff delays (equal to `request_timeout` when `max_retries == 0`), so a
    /// timed-out attempt can still be retried while remaining strictly bounded.
    /// Call this method explicitly to impose a stricter wall-clock cap across
    /// retries.
    ///
    /// Ignored when [`TimeoutPolicy::Disabled`] is active.
    #[must_use]
    pub const fn total_timeout(mut self, timeout: Duration) -> Self {
        self.total_timeout = Some(timeout);
        self
    }

    /// Sets the exponential backoff [`RetryPolicy`].
    #[must_use]
    pub const fn retry_policy(mut self, retry_policy: RetryPolicy) -> Self {
        self.retry_policy = retry_policy;
        self
    }

    /// Sets the hard maximum response body size in bytes.
    ///
    /// Defaults to [`MAX_RESPONSE_BODY_BYTES`] (1 MiB) in [`ServerEvaluationMode::Remote`]
    /// and [`MAX_DEFINITIONS_BODY_BYTES`] (32 MiB) in [`ServerEvaluationMode::Local`].
    /// Values outside `1..=ceiling` for the selected mode are rejected by [`Self::build`].
    #[must_use]
    pub const fn max_body_bytes(mut self, max_bytes: usize) -> Self {
        self.max_body_bytes = Some(max_bytes);
        self
    }

    /// Configures remote evaluation LRU cache capacity (default 1,000 entries).
    #[must_use]
    pub const fn cache_capacity(mut self, capacity: usize) -> Self {
        self.cache_capacity = capacity;
        self
    }

    /// Configures remote evaluation LRU cache fixed TTL (`Duration::ZERO` disables caching).
    #[must_use]
    pub const fn cache_ttl(mut self, ttl: Duration) -> Self {
        self.cache_ttl = ttl;
        self
    }

    /// Permits plaintext `http://` base URLs (default `false`; intended only for
    /// local/loopback development and testing).
    #[must_use]
    pub const fn allow_insecure_http(mut self, allow: bool) -> Self {
        self.allow_insecure_http = allow;
        self
    }

    /// Configures whether ambient `HTTP(S)_PROXY` environment variables are honored
    /// by the default SDK-constructed HTTP client (default `false` so ambient proxies
    /// cannot silently intercept bearer tokens).
    ///
    /// Ignored when [`Self::http_client`] or [`Self::http_client_builder`] is
    /// supplied: `reqwest::Client::builder()` honors `HTTP(S)_PROXY` by default, so
    /// call `.no_proxy()` or `.proxy(...)` directly on your builder.
    #[must_use]
    pub const fn allow_env_proxy(mut self, allow: bool) -> Self {
        self.allow_env_proxy = allow;
        self
    }

    /// Customizes the underlying `reqwest` HTTP client via a [`reqwest::ClientBuilder`]
    /// (recommended for custom root CAs, mTLS certificates, custom DNS, or proxies).
    ///
    /// During [`Self::build`], the SDK unconditionally applies
    /// [`reqwest::redirect::Policy::none()`], [`Self::connect_timeout`], and the
    /// configured `User-Agent` to the builder before calling `.build()`, ensuring
    /// HTTP redirects can never forward headers or evaluation contexts cross-origin.
    ///
    /// # Proxy Note
    ///
    /// Proxy settings are owned by the caller-supplied builder
    /// ([`Self::allow_env_proxy`] is not applied so explicit `.proxy(...)` rules
    /// are never overwritten). Because `reqwest::Client::builder()` honors ambient
    /// `HTTP(S)_PROXY` environment variables by default, call `.no_proxy()` on the
    /// builder unless you want ambient or explicit proxy routing.
    ///
    /// Cannot be combined with [`Self::http_client`].
    #[must_use]
    pub fn http_client_builder(mut self, builder: reqwest::ClientBuilder) -> Self {
        self.http_client_builder = Some(builder);
        self
    }

    /// Injects a pre-built [`reqwest::Client`] (for example, to share an existing
    /// connection pool across services).
    ///
    /// Prefer [`Self::http_client_builder`] when customizing TLS/mTLS/DNS/proxies
    /// so the SDK can enforce [`reqwest::redirect::Policy::none()`] before any
    /// network hop occurs.
    ///
    /// # Security & Precedence Notes
    ///
    /// - **Redirects**: Always configure [`reqwest::redirect::Policy::none()`] on
    ///   the injected client so custom headers and evaluation contexts are never
    ///   sent to a redirect target on the wire. As defense-in-depth, the SDK also
    ///   rejects any response whose final URL differs from the requested URL.
    /// - **Proxies**: Configure `.no_proxy()` or explicit `.proxy(...)` on the
    ///   injected client.
    /// - **Precedence**: `.connect_timeout(...)` and `.allow_env_proxy(...)` apply
    ///   only to the default SDK-constructed client; the SDK still enforces HTTPS
    ///   scheme validation, response body byte caps, URL-stripped error redaction,
    ///   `User-Agent` injection, and [`TimeoutPolicy`].
    /// - Cannot be combined with [`Self::http_client_builder`].
    #[must_use]
    pub fn http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = Some(client);
        self
    }

    /// Injects a custom [`Clock`] for deterministic cache TTL and `Retry-After` tests.
    #[cfg(test)]
    #[doc(hidden)]
    #[must_use]
    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Installs a dynamic per-request [`HeaderFactory`].
    #[must_use]
    pub fn header_factory(mut self, factory: HeaderFactory) -> Self {
        self.header_factory = Some(factory);
        self
    }

    /// Appends a static custom HTTP header sent on every API request.
    #[must_use]
    pub fn static_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.static_headers.push((name.into(), value.into()));
        self
    }

    /// Overrides the outbound `User-Agent` header value.
    #[must_use]
    pub fn user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = Some(user_agent.into());
        self
    }

    /// Attaches a provider-scoped OpenFeature [`Hook`].
    #[must_use]
    pub fn hook(mut self, hook: Arc<dyn Hook>) -> Self {
        self.hooks.push(hook);
        self
    }

    /// Injects an in-process [`MockHttpBackend`] for zero-socket testing.
    #[cfg(test)]
    #[doc(hidden)]
    #[must_use]
    pub fn mock_transport(mut self, backend: Arc<dyn MockHttpBackend>) -> Self {
        self.mock_transport = Some(backend);
        self
    }

    /// Overrides the internal HTTP transport jitter PRNG seed for deterministic tests.
    #[cfg(test)]
    #[doc(hidden)]
    #[must_use]
    pub const fn jitter_seed(mut self, seed: u64) -> Self {
        self.jitter_seed = Some(seed);
        self
    }

    fn validate_endpoint_and_ids(
        raw_account_id: Option<String>,
        raw_app_id: Option<String>,
        raw_base_url: Option<&str>,
        raw_endpoint: Option<&str>,
        path_style: Option<ApiPathStyle>,
        mode: ServerEvaluationMode,
        allow_insecure_http: bool,
    ) -> Result<ValidatedServerEndpoint, ServerConfigError> {
        let account_id = raw_account_id
            .map(AccountId::new)
            .transpose()
            .map_err(|err| ServerConfigError::new(err.to_string()))?;
        let app_id = raw_app_id
            .map(AppId::new)
            .transpose()
            .map_err(|err| ServerConfigError::new(err.to_string()))?;

        if let Some(raw_endpoint) = raw_endpoint {
            if raw_base_url.is_some() {
                return Err(ServerConfigError::new(
                    "endpoint cannot be combined with base_url",
                ));
            }
            if path_style.is_some() {
                return Err(ServerConfigError::new(
                    "endpoint cannot be combined with path_style",
                ));
            }
            let url = parse_base_url(raw_endpoint, allow_insecure_http)
                .map_err(|err| ServerConfigError::new(err.to_string()))?;
            if mode == ServerEvaluationMode::Local {
                if !explicit_endpoint_supports_definitions(&url) {
                    return Err(ServerConfigError::new(
                        "explicit endpoint path must end in /evaluate or /definitions in local evaluation mode",
                    ));
                }
                if account_id.is_none() {
                    return Err(ServerConfigError::new(
                        "account_id is required in local evaluation mode even when using an explicit endpoint",
                    ));
                }
            }
            return Ok(ValidatedServerEndpoint {
                account_id,
                app_id,
                base_url: url.clone(),
                endpoint: Some(url),
            });
        }

        if account_id.is_none() || app_id.is_none() {
            return Err(ServerConfigError::new(
                "account_id and app_id are required unless an explicit endpoint is configured",
            ));
        }
        let base_url = parse_base_url(
            raw_base_url.unwrap_or(DEFAULT_BASE_URL),
            allow_insecure_http,
        )
        .map_err(|err| ServerConfigError::new(err.to_string()))?;
        Ok(ValidatedServerEndpoint {
            account_id,
            app_id,
            base_url,
            endpoint: None,
        })
    }

    fn validate_options(&self) -> Result<(Duration, usize), ServerConfigError> {
        if self.mode == ServerEvaluationMode::Local && self.poll_interval.is_zero() {
            return Err(ServerConfigError::new(
                "poll_interval must be greater than zero in local evaluation mode",
            ));
        }
        if self.mode == ServerEvaluationMode::Local
            && matches!(self.timeout_policy, TimeoutPolicy::Disabled)
        {
            return Err(ServerConfigError::new(
                "TimeoutPolicy::Disabled is only supported in ServerEvaluationMode::Remote",
            ));
        }
        if self.http_client.is_some() && self.http_client_builder.is_some() {
            return Err(ServerConfigError::new(
                "http_client and http_client_builder cannot both be configured",
            ));
        }
        if matches!(
            self.auth_failure_policy,
            AuthFailurePolicy::Grace {
                min_consecutive_failures: 0,
                ..
            }
        ) {
            return Err(ServerConfigError::new(
                "auth_failure_policy min_consecutive_failures must be at least 1",
            ));
        }
        let timeout_disabled = matches!(self.timeout_policy, TimeoutPolicy::Disabled);
        if !timeout_disabled && self.request_timeout.is_zero() {
            return Err(ServerConfigError::new(
                "request_timeout must be greater than zero",
            ));
        }
        if self.connect_timeout.is_zero() {
            return Err(ServerConfigError::new(
                "connect_timeout must be greater than zero",
            ));
        }
        let total_timeout = self
            .total_timeout
            .unwrap_or_else(|| default_total_timeout(self.request_timeout, &self.retry_policy));
        if !timeout_disabled && total_timeout.is_zero() {
            return Err(ServerConfigError::new(
                "total_timeout must be greater than zero",
            ));
        }
        let body_ceiling = match self.mode {
            ServerEvaluationMode::Remote => MAX_RESPONSE_BODY_BYTES,
            ServerEvaluationMode::Local => MAX_DEFINITIONS_BODY_BYTES,
        };
        let max_body_bytes = self.max_body_bytes.unwrap_or(body_ceiling);
        if max_body_bytes == 0 || max_body_bytes > body_ceiling {
            return Err(ServerConfigError::new(format!(
                "max_body_bytes must be between 1 and {body_ceiling} bytes"
            )));
        }
        if !self.cache_ttl.is_zero() && self.cache_capacity == 0 {
            return Err(ServerConfigError::new(
                "cache_capacity must be greater than zero when cache_ttl is non-zero",
            ));
        }
        for (name, value) in &self.static_headers {
            validate_header_pair(name, value).map_err(|e| ServerConfigError::new(e.to_string()))?;
        }
        if let Some(ua) = &self.user_agent {
            validate_header_pair("user-agent", ua)
                .map_err(|e| ServerConfigError::new(e.to_string()))?;
        }
        Ok((total_timeout, max_body_bytes))
    }

    /// Validates all parameters and builds a [`FlagshipServerConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`ServerConfigError`] if identifiers, base URL, endpoint, scheme,
    /// timeouts, cache settings, custom HTTP client builder, or static headers
    /// are invalid.
    pub fn build(self) -> Result<FlagshipServerConfig, ServerConfigError> {
        let (total_timeout, max_body_bytes) = self.validate_options()?;
        let ValidatedServerEndpoint {
            account_id,
            app_id,
            base_url,
            endpoint,
        } = Self::validate_endpoint_and_ids(
            self.account_id,
            self.app_id,
            self.base_url.as_deref(),
            self.endpoint.as_deref(),
            self.path_style,
            self.mode,
            self.allow_insecure_http,
        )?;
        let http_client = if let Some(builder) = self.http_client_builder {
            Some(
                build_reqwest_client_from_builder(
                    builder,
                    self.connect_timeout,
                    self.user_agent.as_deref(),
                )
                .map_err(|e| ServerConfigError::new(e.to_string()))?,
            )
        } else {
            self.http_client
        };

        Ok(FlagshipServerConfig {
            account_id,
            app_id,
            api_token: self.api_token,
            base_url,
            endpoint,
            path_style: self.path_style.unwrap_or(ApiPathStyle::CloudflareClientV4),
            mode: self.mode,
            poll_interval: self.poll_interval,
            stale_after_failures: self.stale_after_failures,
            auth_failure_policy: self.auth_failure_policy,
            request_timeout: self.request_timeout,
            connect_timeout: self.connect_timeout,
            total_timeout,
            timeout_policy: self.timeout_policy,
            retry_policy: self.retry_policy,
            max_body_bytes,
            cache_capacity: self.cache_capacity,
            cache_ttl: self.cache_ttl,
            allow_insecure_http: self.allow_insecure_http,
            allow_env_proxy: self.allow_env_proxy,
            http_client,
            clock: self.clock,
            header_factory: self.header_factory,
            static_headers: self.static_headers,
            user_agent: self.user_agent,
            hooks: self.hooks,
            #[cfg(test)]
            mock_transport: self.mock_transport,
            #[cfg(test)]
            jitter_seed: self.jitter_seed,
        })
    }
}

#[derive(Clone)]
enum InitOutcome {
    Pending,
    Complete(Result<(), EvaluationError>),
}

#[derive(Default)]
struct LocalLifecycle {
    owner_running: bool,
    shut_down: bool,
    init_watch: Option<watch::Receiver<InitOutcome>>,
    last_error: Option<String>,
}

struct RemoteCacheState {
    cache: EvaluationCache<EvaluationCacheKey, RemoteEvaluationResponse>,
    shut_down: bool,
}

#[derive(Debug)]
struct PublishedServerState {
    status: ProviderStatus,
    snapshot: Option<Arc<ValidatedSnapshot>>,
}

struct ServerProviderInner {
    metadata: ProviderMetadata,
    mode: ServerEvaluationMode,
    endpoint: EndpointBase,
    local_account_id: String,
    request_options: RequestOptions,
    transport: HttpTransport,
    clock: Arc<dyn Clock>,
    clock_origin: Instant,
    poll_interval: Duration,
    stale_after_failures: u32,
    auth_failure_policy: AuthFailurePolicy,
    retry_policy: RetryPolicy,
    remote_cache: Option<Mutex<RemoteCacheState>>,
    published: ArcSwap<PublishedServerState>,
    emitter: ProviderEventEmitter,
    hooks: Arc<[Arc<dyn Hook>]>,
    tracker: TaskTracker,
    lifecycle: Mutex<LocalLifecycle>,
    bound_registry_id: AtomicU64,
}

impl ServerProviderInner {
    fn status(&self) -> ProviderStatus {
        self.published.load().status
    }

    fn store_published_locked(
        &self,
        _state: &mut LocalLifecycle,
        status: ProviderStatus,
        snapshot: Option<Arc<ValidatedSnapshot>>,
    ) {
        self.published
            .store(Arc::new(PublishedServerState { status, snapshot }));
    }

    fn set_status_locked(&self, state: &mut LocalLifecycle, status: ProviderStatus) {
        if status == ProviderStatus::Fatal {
            self.store_published_locked(state, ProviderStatus::Fatal, None);
            return;
        }
        let current = self.published.load();
        if current.status == ProviderStatus::Fatal || current.status == status {
            return;
        }
        self.store_published_locked(state, status, current.snapshot.clone());
    }

    fn publish_snapshot(&self, snapshot: ValidatedSnapshot) -> Option<Vec<String>> {
        let mut guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let current = self.published.load();
        if guard.shut_down || current.status == ProviderStatus::Fatal {
            return None;
        }
        let diff = snapshot.diff_flag_keys(current.snapshot.as_deref());
        self.store_published_locked(&mut guard, current.status, Some(Arc::new(snapshot)));
        guard.last_error = None;
        Some(diff)
    }

    fn set_last_error(&self, err: Option<String>) {
        let mut guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.last_error = err;
    }

    fn clear_init_watch(&self) {
        let mut guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.init_watch = None;
    }

    fn monotonic_elapsed(&self) -> Duration {
        self.clock
            .now()
            .saturating_duration_since(self.clock_origin)
    }

    fn try_insert_remote_cache(
        &self,
        key: EvaluationCacheKey,
        response: RemoteEvaluationResponse,
    ) -> bool {
        let Some(cache) = &self.remote_cache else {
            return false;
        };
        // Short synchronous lock; atomically checks shutdown state so an
        // in-flight response can never repopulate the cache after shutdown.
        let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.shut_down {
            return false;
        }
        guard.cache.insert(key, response, self.monotonic_elapsed());
        true
    }

    fn emit_polling_status(
        &self,
        event: ProviderEvent,
        fatal: bool,
        version: Option<&str>,
        error_message: Option<String>,
        flags_changed: Vec<String>,
    ) {
        let mut details = EventDetails::new(Arc::clone(self.metadata.name_arc()));
        let new_status = {
            let mut guard = self
                .lifecycle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !fatal && self.published.load().status == ProviderStatus::Fatal {
                return;
            }
            match event {
                ProviderEvent::Ready => {
                    guard.last_error = None;
                    self.set_status_locked(&mut guard, ProviderStatus::Ready);
                    Some(ProviderStatus::Ready)
                }
                ProviderEvent::Stale => {
                    details.message = error_message;
                    self.set_status_locked(&mut guard, ProviderStatus::Stale);
                    Some(ProviderStatus::Stale)
                }
                ProviderEvent::Error => {
                    details.message = error_message;
                    if fatal {
                        details.error_code = Some(EvaluationErrorCode::ProviderFatal);
                        // Atomically mark Fatal and clear the snapshot in one swap so
                        // wait-free readers immediately observe ProviderFatal and never
                        // see a split window with stale data.
                        self.store_published_locked(&mut guard, ProviderStatus::Fatal, None);
                        Some(ProviderStatus::Fatal)
                    } else {
                        details.error_code = Some(EvaluationErrorCode::General);
                        self.set_status_locked(&mut guard, ProviderStatus::Error);
                        Some(ProviderStatus::Error)
                    }
                }
                ProviderEvent::ConfigurationChanged => {
                    if let Some(ver) = version {
                        details = details.with_metadata("version", ver);
                    }
                    if !flags_changed.is_empty() {
                        details = details.with_flags_changed(flags_changed);
                    }
                    None
                }
                ProviderEvent::Reconciling | ProviderEvent::ContextChanged => None,
            }
        };

        self.emitter.emit(new_status, Some(event), &details);
    }
}

/// RAII subscription handle returned by [`FlagshipServerProvider::on_event`].
///
/// Automatically unregisters the event listener when dropped.
#[must_use = "dropping a ServerEventSubscription immediately unregisters the listener"]
pub struct ServerEventSubscription {
    inner: Arc<ServerProviderInner>,
    sink_id: SinkId,
    active: bool,
}

impl fmt::Debug for ServerEventSubscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerEventSubscription")
            .field("active", &self.active)
            .finish_non_exhaustive()
    }
}

impl ServerEventSubscription {
    /// Explicitly unregisters this event listener and consumes the subscription.
    pub fn unsubscribe(mut self) {
        if self.active {
            self.active = false;
            self.inner.emitter.detach(self.sink_id);
        }
    }
}

impl Drop for ServerEventSubscription {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            self.inner.emitter.detach(self.sink_id);
        }
    }
}

/// Production Cloudflare Flagship server-side OpenFeature provider.
///
/// - In [`ServerEvaluationMode::Remote`]: evaluates flags over Flagship's
///   `/evaluate` HTTP API (automatically choosing `GET` for safe primitive
///   contexts and `POST` for structured/coercion-sensitive contexts), backed
///   by an optional LRU+TTL evaluation cache.
/// - In [`ServerEvaluationMode::Local`]: downloads `/definitions` with active
///   background polling (default 30s, [`DEFAULT_POLL_INTERVAL`]) using
///   `If-None-Match` / `304 Not Modified` conditional GETs in a single-writer
///   owner task, publishes pre-compiled
///   [`ValidatedSnapshot`]s atomically for wait-free reads, and resolves
///   flags synchronously with zero locks and zero network I/O.
///
/// # Local Polling Lifecycle, Self-Healing & Auth Grace
///
/// - **Startup self-healing**: if the initial `/definitions` fetch fails
///   transiently (e.g. `5xx`, `429`, network/timeout), `initialize()` returns
///   an error while the background owner stays alive, retries with exponential
///   backoff, and transitions to [`ProviderStatus::Ready`] once definitions load.
/// - **`Stale` recovery**: transient background poll failures transition a ready
///   provider to [`ProviderStatus::Stale`] while continuing to serve the cached
///   snapshot, returning to [`ProviderStatus::Ready`] on the next `200` or `304`.
/// - **`ConfigurationChanged` semantics**: emitted **only** when at least one
///   compiled flag entry was added, removed, or modified (`!flags_changed.is_empty()`),
///   carrying sorted changed flag keys in [`EventDetails::flags_changed`]. Pure
///   version/`ETag`-only refreshes with identical flag definitions never emit
///   `ConfigurationChanged`. (This intentionally goes beyond the TypeScript
///   server-local provider, which does not emit `ConfigurationChanged`.)
/// - **Authentication failures ([`AuthFailurePolicy`])**: initial startup before
///   the first snapshot fails immediately to [`ProviderStatus::Fatal`] on
///   `401`/`403` (after one jittered transport retry if a dynamic
///   [`HeaderFactory`] is configured). Once a snapshot is loaded, background
///   `401`/`403` responses follow [`FlagshipServerConfig::auth_failure_policy`]
///   (default: [`AuthFailurePolicy::Grace`] requiring both 3 consecutive auth
///   failures and 120 seconds of active elapsed time before escalating to
///   [`ProviderStatus::Fatal`], clearing the snapshot, and exiting the poller).
///
/// Dropping a [`FlagshipServerProvider`] without calling [`Self::shutdown`]
/// cancels its background tasks automatically so polling tasks never
/// leak. Share across tasks by wrapping in `Arc<FlagshipServerProvider>`.
pub struct FlagshipServerProvider {
    inner: Arc<ServerProviderInner>,
}

impl fmt::Debug for FlagshipServerProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let published = self.inner.published.load();
        f.debug_struct("FlagshipServerProvider")
            .field("metadata", &self.inner.metadata)
            .field("mode", &self.inner.mode)
            .field("status", &published.status)
            .field("snapshot_loaded", &published.snapshot.is_some())
            .field("active_tasks", &self.active_task_count())
            .field("hook_count", &self.inner.hooks.len())
            .finish_non_exhaustive()
    }
}

impl Drop for FlagshipServerProvider {
    fn drop(&mut self) {
        // Always close and cancel background polling tasks when dropped so
        // callers who omit `shutdown().await` never leak tasks.
        self.inner.tracker.close();
        self.inner.tracker.cancel();
    }
}

fn resolve_server_endpoint(
    explicit: Option<Url>,
    base_url: Url,
    account_id: Option<AccountId>,
    app_id: Option<AppId>,
    path_style: ApiPathStyle,
) -> Result<EndpointBase, ServerConfigError> {
    if let Some(explicit_url) = explicit {
        return Ok(EndpointBase::explicit(explicit_url, account_id));
    }
    let account_id = account_id.ok_or_else(|| {
        ServerConfigError::new("account_id is required without explicit endpoint")
    })?;
    let app_id = app_id
        .ok_or_else(|| ServerConfigError::new("app_id is required without explicit endpoint"))?;
    Ok(EndpointBase::new(base_url, account_id, app_id).with_path_style(path_style))
}

fn build_server_transport(
    config: &mut FlagshipServerConfig,
) -> Result<HttpTransport, ServerConfigError> {
    let transport_config = HttpTransportConfig {
        request_timeout: config.request_timeout,
        connect_timeout: config.connect_timeout,
        retry_policy: config.retry_policy,
        max_body_bytes: config.max_body_bytes,
        allow_insecure_http: config.allow_insecure_http,
        user_agent: config.user_agent.clone(),
    };
    let timeout_disabled = matches!(config.timeout_policy, TimeoutPolicy::Disabled);

    #[cfg(test)]
    let mut transport = if let Some(backend) = config.mock_transport.take() {
        HttpTransport::with_mock_backend(
            transport_config,
            Arc::clone(&config.clock),
            config.header_factory.take(),
            backend,
        )
        .and_then(|t| {
            if timeout_disabled {
                t.with_timeout_policy(TimeoutPolicy::Disabled)
            } else {
                t.with_total_timeout(config.total_timeout)
            }
        })
        .map_err(|err| ServerConfigError::new(err.to_string()))?
    } else {
        HttpTransport::new_with_client_and_options(
            transport_config,
            config.total_timeout,
            timeout_disabled,
            config.allow_env_proxy,
            config.http_client.take(),
            Arc::clone(&config.clock),
            config.header_factory.take(),
        )
        .map_err(|err| ServerConfigError::new(err.to_string()))?
    };
    #[cfg(not(test))]
    let transport = HttpTransport::new_with_client_and_options(
        transport_config,
        config.total_timeout,
        timeout_disabled,
        config.allow_env_proxy,
        config.http_client.take(),
        Arc::clone(&config.clock),
        config.header_factory.take(),
    )
    .map_err(|err| ServerConfigError::new(err.to_string()))?;

    #[cfg(test)]
    if let Some(seed) = config.jitter_seed {
        transport = transport.with_jitter_seed(seed);
    }

    Ok(transport)
}

impl FlagshipServerProvider {
    /// Constructs a new [`FlagshipServerProvider`] from a validated [`FlagshipServerConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`ServerConfigError`] if initializing the underlying HTTP transport fails.
    pub fn new(mut config: FlagshipServerConfig) -> Result<Self, ServerConfigError> {
        let transport = build_server_transport(&mut config)?;

        let endpoint = resolve_server_endpoint(
            config.endpoint,
            config.base_url,
            config.account_id,
            config.app_id,
            config.path_style,
        )?;
        let local_account_id = if config.mode == ServerEvaluationMode::Local {
            endpoint
                .account_id()
                .ok_or_else(|| {
                    ServerConfigError::new("account_id is required in local evaluation mode")
                })?
                .as_str()
                .to_owned()
        } else {
            String::new()
        };

        let request_options = RequestOptions {
            auth_token: config.api_token,
            static_headers: config.static_headers,
            dynamic_headers: Vec::new(),
            user_agent: config.user_agent,
        };

        let remote_cache = if config.mode == ServerEvaluationMode::Remote
            && config.cache_capacity > 0
            && !config.cache_ttl.is_zero()
        {
            Some(Mutex::new(RemoteCacheState {
                cache: EvaluationCache::new(config.cache_capacity, config.cache_ttl),
                shut_down: false,
            }))
        } else {
            None
        };

        let initial_status = match config.mode {
            ServerEvaluationMode::Remote => ProviderStatus::Ready,
            ServerEvaluationMode::Local => ProviderStatus::NotReady,
        };

        let clock_origin = config.clock.now();

        Ok(Self {
            inner: Arc::new(ServerProviderInner {
                metadata: ProviderMetadata::new(SERVER_PROVIDER_NAME),
                mode: config.mode,
                endpoint,
                local_account_id,
                request_options,
                transport,
                clock: config.clock,
                clock_origin,
                poll_interval: config.poll_interval,
                stale_after_failures: config.stale_after_failures,
                auth_failure_policy: config.auth_failure_policy,
                retry_policy: config.retry_policy,
                remote_cache,
                published: ArcSwap::from_pointee(PublishedServerState {
                    status: initial_status,
                    snapshot: None,
                }),
                emitter: ProviderEventEmitter::new(),
                hooks: Arc::from(config.hooks),
                tracker: TaskTracker::new(),
                lifecycle: Mutex::new(LocalLifecycle::default()),
                bound_registry_id: AtomicU64::new(0),
            }),
        })
    }

    /// Returns this provider's immutable [`ProviderMetadata`] (`"cloudflare-flagship-server"`).
    #[must_use]
    pub fn metadata(&self) -> &ProviderMetadata {
        &self.inner.metadata
    }

    /// Returns any provider-scoped OpenFeature [`Hook`]s attached to this provider.
    #[must_use]
    pub fn hooks(&self) -> &[Arc<dyn Hook>] {
        &self.inner.hooks
    }

    /// Returns the provider's configured [`ServerEvaluationMode`].
    #[must_use]
    pub fn mode(&self) -> ServerEvaluationMode {
        self.inner.mode
    }

    /// Returns the provider's current lifecycle [`ProviderStatus`].
    #[must_use]
    pub fn status(&self) -> ProviderStatus {
        self.inner.status()
    }

    /// Returns the currently loaded [`ValidatedSnapshot`] in local mode, if available.
    #[must_use]
    #[allow(dead_code)]
    pub(crate) fn snapshot(&self) -> Option<Arc<ValidatedSnapshot>> {
        let published = self.inner.published.load();
        if published.status == ProviderStatus::Fatal {
            return None;
        }
        published.snapshot.clone()
    }

    /// Returns the loaded snapshot's `metadata.version` string in local mode, if available.
    #[must_use]
    pub fn snapshot_version(&self) -> Option<String> {
        let published = self.inner.published.load();
        if published.status == ProviderStatus::Fatal {
            return None;
        }
        published
            .snapshot
            .as_ref()
            .and_then(|snap| snap.version().map(str::to_owned))
    }

    /// Returns the most recent sanitized refresh error message in local mode, if any.
    #[must_use]
    pub fn last_error(&self) -> Option<String> {
        self.inner
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last_error
            .clone()
    }

    /// Returns the number of currently active tracked background tasks.
    #[must_use]
    pub fn active_task_count(&self) -> usize {
        self.inner.tracker.active_count()
    }

    /// Returns a cloned handle to this provider's task tracker for observing
    /// graceful task shutdown.
    #[cfg(test)]
    #[doc(hidden)]
    #[must_use]
    pub fn task_tracker(&self) -> TaskTracker {
        self.inner.tracker.clone()
    }

    /// Subscribes a listener to provider lifecycle status and configuration-change
    /// events, returning an RAII [`ServerEventSubscription`].
    ///
    /// In [`ServerEvaluationMode::Local`]:
    /// - [`ProviderEvent::Ready`] fires once the initial snapshot is stored and
    ///   again whenever a [`ProviderStatus::Stale`] provider recovers (`200` or `304`).
    /// - [`ProviderEvent::ConfigurationChanged`] fires **only** when
    ///   `!details.flags_changed.is_empty()` with sorted changed flag keys — never
    ///   on version/`ETag`-only bumps where compiled flag definitions did not change
    ///   (unlike the TypeScript server-local provider, which does not emit
    ///   `ConfigurationChanged`).
    /// - [`ProviderEvent::Stale`] fires on background poll failures (including
    ///   post-init `401`/`403` during [`AuthFailurePolicy::Grace`]).
    /// - [`ProviderEvent::Error`] with `error_code: Some(EvaluationErrorCode::ProviderFatal)`
    ///   fires only on initial `401`/`403` or once [`AuthFailurePolicy`] escalates
    ///   to [`ProviderStatus::Fatal`].
    pub fn on_event(
        &self,
        callback: impl Fn(Option<ProviderStatus>, Option<ProviderEvent>, EventDetails)
        + Send
        + Sync
        + 'static,
    ) -> ServerEventSubscription {
        let sink_id = self.inner.emitter.attach(Arc::new(callback));
        ServerEventSubscription {
            inner: Arc::clone(&self.inner),
            sink_id,
            active: true,
        }
    }

    /// Attaches an internal OpenFeature registry event sink (used by `ProviderKind`).
    #[allow(dead_code)]
    pub(crate) fn attach_sink(&self, callback: EventSinkFn) -> SinkId {
        self.inner.emitter.attach(callback)
    }

    /// Detaches an internal OpenFeature registry event sink (used by `ProviderKind`).
    #[allow(dead_code)]
    pub(crate) fn detach_sink(&self, id: SinkId) {
        self.inner.emitter.detach(id);
    }

    pub(crate) fn try_claim_binding(&self, registry_id: u64) -> Result<(), EvaluationError> {
        if registry_id == 0 {
            return Err(EvaluationError::invalid_context(
                "internal error: zero registry binding token",
            ));
        }
        let state = self
            .inner
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.shut_down {
            return Err(EvaluationError::general("provider has been shut down"));
        }
        let current = self.inner.bound_registry_id.load(Ordering::SeqCst);
        if current == registry_id {
            return Ok(());
        }
        match self.inner.bound_registry_id.compare_exchange(
            0,
            registry_id,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => Ok(()),
            Err(existing) if existing == registry_id => Ok(()),
            Err(_) => Err(EvaluationError::invalid_context(
                "FlagshipServerProvider is already bound to another OpenFeature registry; \
                 construct one provider per registry",
            )),
        }
    }

    pub(crate) fn release_binding(&self, registry_id: u64) {
        let _ = self.inner.bound_registry_id.compare_exchange(
            registry_id,
            0,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }

    /// Initializes the provider.
    ///
    /// - In [`ServerEvaluationMode::Remote`]: returns `Ok(())` immediately unless
    ///   the provider has been shut down.
    /// - In [`ServerEvaluationMode::Local`]: spawns a single-writer background
    ///   owner task, performs the initial `/definitions`
    ///   fetch, publishes the compiled [`ValidatedSnapshot`]
    ///   atomically for wait-free reads, emits [`ProviderEvent::Ready`], and begins
    ///   periodic conditional polling.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if the provider has been shut down, no Tokio
    /// runtime is active, or the initial `/definitions` fetch fails.
    pub async fn initialize(&self) -> Result<(), EvaluationError> {
        if self.inner.mode == ServerEvaluationMode::Remote {
            let shut_down = self
                .inner
                .lifecycle
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .shut_down;
            if shut_down {
                return Err(EvaluationError::general("provider has been shut down"));
            }
            return Ok(());
        }

        let existing_or_spawn: Result<Option<watch::Receiver<InitOutcome>>, EvaluationError> = {
            let mut state = self
                .inner
                .lifecycle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.shut_down {
                Err(EvaluationError::general("provider has been shut down"))
            } else if self.inner.status() == ProviderStatus::Fatal {
                let msg = state
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "local provider encountered a fatal error".to_owned());
                Err(EvaluationError::provider_fatal(msg))
            } else if matches!(
                self.inner.status(),
                ProviderStatus::Ready | ProviderStatus::Stale
            ) {
                Ok(None)
            } else if let Some(rx) = &state.init_watch {
                Ok(Some(rx.clone()))
            } else if state.owner_running {
                // Background owner is already running (e.g., retrying after an initial failure).
                let msg = state
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "provider initialization is retrying".to_owned());
                Err(EvaluationError::provider_not_ready(msg))
            } else {
                let (tx, rx) = watch::channel(InitOutcome::Pending);
                state.owner_running = true;
                state.init_watch = Some(rx.clone());
                drop(state);

                let spawn_res = self
                    .inner
                    .tracker
                    .spawn(run_local_polling_owner(Arc::clone(&self.inner), tx));

                match spawn_res {
                    Ok(_handle) => Ok(Some(rx)),
                    Err(err) => {
                        let mut guard = self
                            .inner
                            .lifecycle
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        guard.owner_running = false;
                        guard.init_watch = None;
                        drop(guard);
                        Err(map_runtime_error(err))
                    }
                }
            }
        };

        let Some(mut rx) = existing_or_spawn? else {
            return Ok(());
        };

        loop {
            let current = rx.borrow().clone();
            match current {
                InitOutcome::Pending => {
                    if rx.changed().await.is_err() {
                        return Err(EvaluationError::provider_not_ready(
                            "provider initialization ended before completing",
                        ));
                    }
                }
                InitOutcome::Complete(result) => {
                    if result.is_err() {
                        let mut state = self
                            .inner
                            .lifecycle
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        if state
                            .init_watch
                            .as_ref()
                            .is_some_and(|existing| existing.same_channel(&rx))
                        {
                            state.init_watch = None;
                        }
                    }
                    return result;
                }
            }
        }
    }

    /// Gracefully stops background polling, awaits task completion,
    /// clears cached snapshots and remote cache
    /// entries, and resets status to [`ProviderStatus::NotReady`].
    pub async fn shutdown(&self) {
        {
            let mut state = self
                .inner
                .lifecycle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.shut_down = true;
        }

        if let Some(cache) = &self.inner.remote_cache {
            let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
            guard.shut_down = true;
            guard.cache.clear();
        }

        self.inner.tracker.close_and_wait().await;

        {
            let mut state = self
                .inner
                .lifecycle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.inner
                .store_published_locked(&mut state, ProviderStatus::NotReady, None);
        }
    }

    // ------------------------------------------------------------------------
    // Wait-free synchronous local evaluation API
    // ------------------------------------------------------------------------

    /// Zero-allocation fast path for local boolean value-only lookups.
    ///
    /// Returns `None` in [`ServerEvaluationMode::Remote`] so callers fall back
    /// to the async/remote path unchanged. In [`ServerEvaluationMode::Local`],
    /// runs the exact same snapshot load, context validation, disabled-flag
    /// interception, and local rule evaluation as
    /// [`Self::resolve_bool_with_default_sync`] without allocating
    /// [`ResolutionDetails`] or [`FlagMetadata`].
    #[inline]
    pub(crate) fn resolve_bool_fast(
        &self,
        flag_key: &str,
        default: bool,
        ctx: &ContextView<'_>,
    ) -> Option<Result<bool, EvaluationError>> {
        if self.inner.mode != ServerEvaluationMode::Local {
            return None;
        }
        Some(self.eval_local_bool_value(flag_key, default, ctx))
    }

    /// Zero-allocation fast path for local integer value-only lookups.
    #[inline]
    pub(crate) fn resolve_int_fast(
        &self,
        flag_key: &str,
        default: i64,
        ctx: &ContextView<'_>,
    ) -> Option<Result<i64, EvaluationError>> {
        if self.inner.mode != ServerEvaluationMode::Local {
            return None;
        }
        Some(self.eval_local_int_value(flag_key, default, ctx))
    }

    /// Zero-allocation fast path for local floating-point value-only lookups.
    #[inline]
    pub(crate) fn resolve_float_fast(
        &self,
        flag_key: &str,
        default: f64,
        ctx: &ContextView<'_>,
    ) -> Option<Result<f64, EvaluationError>> {
        if self.inner.mode != ServerEvaluationMode::Local {
            return None;
        }
        Some(self.eval_local_float_value(flag_key, default, ctx))
    }

    fn eval_local_bool_value(
        &self,
        flag_key: &str,
        default: bool,
        ctx: &ContextView<'_>,
    ) -> Result<bool, EvaluationError> {
        self.with_local_snapshot(|snapshot| {
            validate_local_context(ctx)?;
            let flag = snapshot.get_flag(flag_key).map_err(map_eval_error)?;
            if flag.disabled_metadata().map_err(map_eval_error)?.is_some() {
                return Ok(default);
            }
            let adapter = ContextViewLookup::new(*ctx);
            flag.evaluate_bool(&adapter, &self.inner.local_account_id)
                .map(|outcome| outcome.value)
                .map_err(map_eval_error)
        })
    }

    fn eval_local_int_value(
        &self,
        flag_key: &str,
        default: i64,
        ctx: &ContextView<'_>,
    ) -> Result<i64, EvaluationError> {
        self.with_local_snapshot(|snapshot| {
            validate_local_context(ctx)?;
            let flag = snapshot.get_flag(flag_key).map_err(map_eval_error)?;
            if flag.disabled_metadata().map_err(map_eval_error)?.is_some() {
                return Ok(default);
            }
            let adapter = ContextViewLookup::new(*ctx);
            flag.evaluate_int(&adapter, &self.inner.local_account_id)
                .map(|outcome| outcome.value)
                .map_err(map_eval_error)
        })
    }

    fn eval_local_float_value(
        &self,
        flag_key: &str,
        default: f64,
        ctx: &ContextView<'_>,
    ) -> Result<f64, EvaluationError> {
        self.with_local_snapshot(|snapshot| {
            validate_local_context(ctx)?;
            let flag = snapshot.get_flag(flag_key).map_err(map_eval_error)?;
            if flag.disabled_metadata().map_err(map_eval_error)?.is_some() {
                return Ok(default);
            }
            let adapter = ContextViewLookup::new(*ctx);
            flag.evaluate_float(&adapter, &self.inner.local_account_id)
                .map(|outcome| outcome.value)
                .map_err(map_eval_error)
        })
    }

    /// Synchronously resolves a boolean flag from the wait-free local snapshot,
    /// returning `default` with [`EvaluationReason::Disabled`] and `variant: None`
    /// whenever the flag is disabled (before type-checking).
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] on mode mismatch, missing snapshot, invalid context,
    /// missing flag, type mismatch on enabled flags, or parse failure.
    pub fn resolve_bool_with_default_sync(
        &self,
        flag_key: &str,
        default: bool,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<bool>, EvaluationError> {
        self.with_local_snapshot(|snapshot| {
            validate_local_context(ctx)?;
            let flag = snapshot.get_flag(flag_key).map_err(map_eval_error)?;
            if let Some(meta) = flag.disabled_metadata().map_err(map_eval_error)? {
                return Ok(ResolutionDetails::new(default)
                    .with_reason(EvaluationReason::Disabled)
                    .with_flag_metadata(value_map_to_flag_metadata(meta)));
            }
            let adapter = ContextViewLookup::new(*ctx);
            flag.evaluate_bool(&adapter, &self.inner.local_account_id)
                .map(eval_outcome_to_resolution)
                .map_err(map_eval_error)
        })
    }

    /// Synchronously resolves a 64-bit integer flag from the wait-free local snapshot,
    /// returning `default` with [`EvaluationReason::Disabled`] and `variant: None`
    /// whenever the flag is disabled (before type-checking).
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] on mode mismatch, missing snapshot, invalid context,
    /// missing flag, type mismatch on enabled flags, or parse failure.
    pub fn resolve_int_with_default_sync(
        &self,
        flag_key: &str,
        default: i64,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<i64>, EvaluationError> {
        self.with_local_snapshot(|snapshot| {
            validate_local_context(ctx)?;
            let flag = snapshot.get_flag(flag_key).map_err(map_eval_error)?;
            if let Some(meta) = flag.disabled_metadata().map_err(map_eval_error)? {
                return Ok(ResolutionDetails::new(default)
                    .with_reason(EvaluationReason::Disabled)
                    .with_flag_metadata(value_map_to_flag_metadata(meta)));
            }
            let adapter = ContextViewLookup::new(*ctx);
            flag.evaluate_int(&adapter, &self.inner.local_account_id)
                .map(eval_outcome_to_resolution)
                .map_err(map_eval_error)
        })
    }

    /// Synchronously resolves a 64-bit floating-point flag from the wait-free local snapshot,
    /// returning `default` with [`EvaluationReason::Disabled`] and `variant: None`
    /// whenever the flag is disabled (before type-checking).
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] on mode mismatch, missing snapshot, invalid context,
    /// missing flag, type mismatch on enabled flags, or parse failure.
    pub fn resolve_float_with_default_sync(
        &self,
        flag_key: &str,
        default: f64,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<f64>, EvaluationError> {
        self.with_local_snapshot(|snapshot| {
            validate_local_context(ctx)?;
            let flag = snapshot.get_flag(flag_key).map_err(map_eval_error)?;
            if let Some(meta) = flag.disabled_metadata().map_err(map_eval_error)? {
                return Ok(ResolutionDetails::new(default)
                    .with_reason(EvaluationReason::Disabled)
                    .with_flag_metadata(value_map_to_flag_metadata(meta)));
            }
            let adapter = ContextViewLookup::new(*ctx);
            flag.evaluate_float(&adapter, &self.inner.local_account_id)
                .map(eval_outcome_to_resolution)
                .map_err(map_eval_error)
        })
    }

    /// Synchronously resolves a string flag from the wait-free local snapshot,
    /// returning `default` with [`EvaluationReason::Disabled`] and `variant: None`
    /// whenever the flag is disabled (before type-checking).
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] on mode mismatch, missing snapshot, invalid context,
    /// missing flag, type mismatch on enabled flags, or parse failure.
    pub fn resolve_string_with_default_sync(
        &self,
        flag_key: &str,
        default: String,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<String>, EvaluationError> {
        self.with_local_snapshot(|snapshot| {
            validate_local_context(ctx)?;
            let flag = snapshot.get_flag(flag_key).map_err(map_eval_error)?;
            if let Some(meta) = flag.disabled_metadata().map_err(map_eval_error)? {
                return Ok(ResolutionDetails::new(default)
                    .with_reason(EvaluationReason::Disabled)
                    .with_flag_metadata(value_map_to_flag_metadata(meta)));
            }
            let adapter = ContextViewLookup::new(*ctx);
            flag.evaluate_string(&adapter, &self.inner.local_account_id)
                .map(eval_outcome_to_resolution)
                .map_err(map_eval_error)
        })
    }

    /// Synchronously resolves a structured object ([`Value::Null`], [`Value::Array`], or
    /// [`Value::Object`]) flag from the wait-free local snapshot, returning `default` with
    /// [`EvaluationReason::Disabled`] and `variant: None` whenever the flag is disabled
    /// (before type-checking).
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] on mode mismatch, missing snapshot, invalid context,
    /// missing flag, type mismatch on enabled flags, or parse failure.
    pub fn resolve_object_with_default_sync(
        &self,
        flag_key: &str,
        default: Value,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<Value>, EvaluationError> {
        self.with_local_snapshot(|snapshot| {
            validate_local_context(ctx)?;
            let flag = snapshot.get_flag(flag_key).map_err(map_eval_error)?;
            if let Some(meta) = flag.disabled_metadata().map_err(map_eval_error)? {
                return Ok(ResolutionDetails::new(default)
                    .with_reason(EvaluationReason::Disabled)
                    .with_flag_metadata(value_map_to_flag_metadata(meta)));
            }
            let adapter = ContextViewLookup::new(*ctx);
            let details = flag
                .evaluate(&adapter, &self.inner.local_account_id)
                .map(eval_outcome_to_resolution)
                .map_err(map_eval_error)?;
            match details.value {
                Value::Null | Value::Array(_) | Value::Object(_) => Ok(details),
                _ => Err(EvaluationError::type_mismatch(format!(
                    "flag '{flag_key}' value does not match expected type object"
                ))),
            }
        })
    }

    /// Synchronously resolves a boolean flag from the wait-free local snapshot.
    ///
    /// Performs zero async work, zero locks, and zero network I/O.
    ///
    /// # Disabled Flags
    ///
    /// Because this low-level method takes no caller default, disabled flags return
    /// the flag's configured `default_variation` value (subject to boolean type-checking)
    /// with [`EvaluationReason::Disabled`]. For OpenFeature default-substitution semantics
    /// (returning a caller default before type-checking with `variant: None`), use
    /// [`Self::resolve_bool_with_default_sync`] or an OpenFeature client.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationErrorCode::General`] if called in remote mode,
    /// [`EvaluationErrorCode::ProviderNotReady`] / [`EvaluationErrorCode::ProviderFatal`]
    /// if no local snapshot is loaded, or evaluation errors (`FlagNotFound`,
    /// `TypeMismatch`, `ParseError`).
    pub fn resolve_bool_sync(
        &self,
        flag_key: &str,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<bool>, EvaluationError> {
        self.with_local_snapshot(|snapshot| {
            validate_local_context(ctx)?;
            let adapter = ContextViewLookup::new(*ctx);
            snapshot
                .evaluate_bool(flag_key, &adapter, &self.inner.local_account_id)
                .map(eval_outcome_to_resolution)
                .map_err(map_eval_error)
        })
    }

    /// Synchronously resolves a 64-bit integer flag from the wait-free local snapshot.
    ///
    /// Because this low-level method takes no caller default, disabled flags return
    /// the flag's configured `default_variation` value (subject to integer type-checking)
    /// with [`EvaluationReason::Disabled`]. Use [`Self::resolve_int_with_default_sync`]
    /// or an OpenFeature client for caller default substitution on disabled flags.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] on mode mismatch, missing snapshot, invalid context,
    /// missing flag, type mismatch, or parse failure.
    pub fn resolve_int_sync(
        &self,
        flag_key: &str,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<i64>, EvaluationError> {
        self.with_local_snapshot(|snapshot| {
            validate_local_context(ctx)?;
            let adapter = ContextViewLookup::new(*ctx);
            snapshot
                .evaluate_int(flag_key, &adapter, &self.inner.local_account_id)
                .map(eval_outcome_to_resolution)
                .map_err(map_eval_error)
        })
    }

    /// Synchronously resolves a 64-bit floating-point flag from the wait-free local snapshot.
    ///
    /// Because this low-level method takes no caller default, disabled flags return
    /// the flag's configured `default_variation` value (subject to numeric type-checking)
    /// with [`EvaluationReason::Disabled`]. Use [`Self::resolve_float_with_default_sync`]
    /// or an OpenFeature client for caller default substitution on disabled flags.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] on mode mismatch, missing snapshot, invalid context,
    /// missing flag, type mismatch, or parse failure.
    pub fn resolve_float_sync(
        &self,
        flag_key: &str,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<f64>, EvaluationError> {
        self.with_local_snapshot(|snapshot| {
            validate_local_context(ctx)?;
            let adapter = ContextViewLookup::new(*ctx);
            snapshot
                .evaluate_float(flag_key, &adapter, &self.inner.local_account_id)
                .map(eval_outcome_to_resolution)
                .map_err(map_eval_error)
        })
    }

    /// Synchronously resolves a string flag from the wait-free local snapshot.
    ///
    /// Because this low-level method takes no caller default, disabled flags return
    /// the flag's configured `default_variation` value (subject to string type-checking)
    /// with [`EvaluationReason::Disabled`]. Use [`Self::resolve_string_with_default_sync`]
    /// or an OpenFeature client for caller default substitution on disabled flags.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] on mode mismatch, missing snapshot, invalid context,
    /// missing flag, type mismatch, or parse failure.
    pub fn resolve_string_sync(
        &self,
        flag_key: &str,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<String>, EvaluationError> {
        self.with_local_snapshot(|snapshot| {
            validate_local_context(ctx)?;
            let adapter = ContextViewLookup::new(*ctx);
            snapshot
                .evaluate_string(flag_key, &adapter, &self.inner.local_account_id)
                .map(eval_outcome_to_resolution)
                .map_err(map_eval_error)
        })
    }

    /// Synchronously resolves a dynamic [`Value`] flag from the wait-free local snapshot.
    ///
    /// Because this low-level method takes no caller default, disabled flags return
    /// the flag's configured `default_variation` value with [`EvaluationReason::Disabled`].
    /// Use [`Self::resolve_object_with_default_sync`] or an OpenFeature client for caller
    /// default substitution on disabled flags.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] on mode mismatch, missing snapshot, invalid context,
    /// missing flag, or parse failure.
    pub fn resolve_value_sync(
        &self,
        flag_key: &str,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<Value>, EvaluationError> {
        self.with_local_snapshot(|snapshot| {
            validate_local_context(ctx)?;
            let adapter = ContextViewLookup::new(*ctx);
            snapshot
                .evaluate(flag_key, &adapter, &self.inner.local_account_id)
                .map(eval_outcome_to_resolution)
                .map_err(map_eval_error)
        })
    }

    // ------------------------------------------------------------------------
    // Async evaluation API (Local delegates wait-free; Remote uses cache + HTTP)
    // ------------------------------------------------------------------------

    /// Resolves a boolean flag.
    ///
    /// In local mode, delegates directly to [`Self::resolve_bool_sync`].
    /// In remote mode, checks the LRU+TTL cache and calls Flagship's `/evaluate` API.
    ///
    /// # Disabled Flags
    ///
    /// Because this low-level method takes no caller default, disabled flags return the
    /// server-supplied / `default_variation` value with [`EvaluationReason::Disabled`] when
    /// present (or an error if a remote `DISABLED` response omits `value`). For OpenFeature
    /// default-substitution semantics, use [`Self::resolve_bool_with_default`] or an
    /// OpenFeature client.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if context normalization, transport, parsing,
    /// or type validation fails.
    pub async fn resolve_bool(
        &self,
        flag_key: &str,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<bool>, EvaluationError> {
        if self.inner.mode == ServerEvaluationMode::Local {
            return self.resolve_bool_sync(flag_key, ctx);
        }
        self.resolve_remote(
            flag_key,
            ctx,
            None,
            ExpectedFlagType::Bool,
            "boolean",
            Value::as_bool,
        )
        .await
    }

    /// Resolves a boolean flag with caller default substitution for disabled flags.
    ///
    /// Whenever the flag evaluates with [`EvaluationReason::Disabled`], returns `default`
    /// with `variant: None` and preserved `flag_metadata` before type-checking.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if context normalization, transport, parsing,
    /// or type validation on enabled flags fails.
    pub async fn resolve_bool_with_default(
        &self,
        flag_key: &str,
        default: bool,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<bool>, EvaluationError> {
        if self.inner.mode == ServerEvaluationMode::Local {
            return self.resolve_bool_with_default_sync(flag_key, default, ctx);
        }
        self.resolve_remote(
            flag_key,
            ctx,
            Some(default),
            ExpectedFlagType::Bool,
            "boolean",
            Value::as_bool,
        )
        .await
    }

    /// Resolves a 64-bit integer flag.
    ///
    /// Because this low-level method takes no caller default, disabled flags return the
    /// server-supplied / `default_variation` value with [`EvaluationReason::Disabled`] when
    /// present (or an error if a remote `DISABLED` response omits `value`). Use
    /// [`Self::resolve_int_with_default`] or an OpenFeature client for caller default
    /// substitution on disabled flags.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if context normalization, transport, parsing,
    /// or type validation fails.
    pub async fn resolve_int(
        &self,
        flag_key: &str,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<i64>, EvaluationError> {
        if self.inner.mode == ServerEvaluationMode::Local {
            return self.resolve_int_sync(flag_key, ctx);
        }
        self.resolve_remote(
            flag_key,
            ctx,
            None,
            ExpectedFlagType::Int,
            "integer",
            Value::as_i64,
        )
        .await
    }

    /// Resolves a 64-bit integer flag with caller default substitution for disabled flags.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if context normalization, transport, parsing,
    /// or type validation on enabled flags fails.
    pub async fn resolve_int_with_default(
        &self,
        flag_key: &str,
        default: i64,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<i64>, EvaluationError> {
        if self.inner.mode == ServerEvaluationMode::Local {
            return self.resolve_int_with_default_sync(flag_key, default, ctx);
        }
        self.resolve_remote(
            flag_key,
            ctx,
            Some(default),
            ExpectedFlagType::Int,
            "integer",
            Value::as_i64,
        )
        .await
    }

    /// Resolves a 64-bit floating-point flag.
    ///
    /// Because this low-level method takes no caller default, disabled flags return the
    /// server-supplied / `default_variation` value with [`EvaluationReason::Disabled`] when
    /// present (or an error if a remote `DISABLED` response omits `value`). Use
    /// [`Self::resolve_float_with_default`] or an OpenFeature client for caller default
    /// substitution on disabled flags.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if context normalization, transport, parsing,
    /// or type validation fails.
    pub async fn resolve_float(
        &self,
        flag_key: &str,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<f64>, EvaluationError> {
        if self.inner.mode == ServerEvaluationMode::Local {
            return self.resolve_float_sync(flag_key, ctx);
        }
        self.resolve_remote(flag_key, ctx, None, ExpectedFlagType::Float, "float", |v| {
            v.as_f64().filter(|f| f.is_finite())
        })
        .await
    }

    /// Resolves a 64-bit floating-point flag with caller default substitution for disabled flags.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if context normalization, transport, parsing,
    /// or type validation on enabled flags fails.
    pub async fn resolve_float_with_default(
        &self,
        flag_key: &str,
        default: f64,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<f64>, EvaluationError> {
        if self.inner.mode == ServerEvaluationMode::Local {
            return self.resolve_float_with_default_sync(flag_key, default, ctx);
        }
        self.resolve_remote(
            flag_key,
            ctx,
            Some(default),
            ExpectedFlagType::Float,
            "float",
            |v| v.as_f64().filter(|f| f.is_finite()),
        )
        .await
    }

    /// Resolves a string flag.
    ///
    /// Because this low-level method takes no caller default, disabled flags return the
    /// server-supplied / `default_variation` value with [`EvaluationReason::Disabled`] when
    /// present (or an error if a remote `DISABLED` response omits `value`). Use
    /// [`Self::resolve_string_with_default`] or an OpenFeature client for caller default
    /// substitution on disabled flags.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if context normalization, transport, parsing,
    /// or type validation fails.
    pub async fn resolve_string(
        &self,
        flag_key: &str,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<String>, EvaluationError> {
        if self.inner.mode == ServerEvaluationMode::Local {
            return self.resolve_string_sync(flag_key, ctx);
        }
        self.resolve_remote(
            flag_key,
            ctx,
            None,
            ExpectedFlagType::String,
            "string",
            |v| v.as_str().map(str::to_owned),
        )
        .await
    }

    /// Resolves a string flag with caller default substitution for disabled flags.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if context normalization, transport, parsing,
    /// or type validation on enabled flags fails.
    pub async fn resolve_string_with_default(
        &self,
        flag_key: &str,
        default: String,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<String>, EvaluationError> {
        if self.inner.mode == ServerEvaluationMode::Local {
            return self.resolve_string_with_default_sync(flag_key, default, ctx);
        }
        self.resolve_remote(
            flag_key,
            ctx,
            Some(default),
            ExpectedFlagType::String,
            "string",
            |v| v.as_str().map(str::to_owned),
        )
        .await
    }

    /// Resolves a dynamic [`Value`] flag.
    ///
    /// Because this low-level method takes no caller default, disabled flags return the
    /// server-supplied / `default_variation` value with [`EvaluationReason::Disabled`] when
    /// present (or an error if a remote `DISABLED` response omits `value`). Use
    /// [`Self::resolve_object_with_default`] or an OpenFeature client for caller default
    /// substitution on disabled flags.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if context normalization, transport, or parsing fails.
    pub async fn resolve_value(
        &self,
        flag_key: &str,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<Value>, EvaluationError> {
        if self.inner.mode == ServerEvaluationMode::Local {
            return self.resolve_value_sync(flag_key, ctx);
        }
        self.resolve_remote(flag_key, ctx, None, ExpectedFlagType::Any, "value", |v| {
            Some(v.clone())
        })
        .await
    }

    /// Resolves a structured object ([`Value::Null`], [`Value::Array`], or [`Value::Object`])
    /// flag with caller default substitution for disabled flags.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if context normalization, transport, parsing,
    /// or type validation on enabled flags fails.
    pub async fn resolve_object_with_default(
        &self,
        flag_key: &str,
        default: Value,
        ctx: &ContextView<'_>,
    ) -> Result<ResolutionDetails<Value>, EvaluationError> {
        if self.inner.mode == ServerEvaluationMode::Local {
            return self.resolve_object_with_default_sync(flag_key, default, ctx);
        }
        self.resolve_remote(
            flag_key,
            ctx,
            Some(default),
            ExpectedFlagType::Object,
            "object",
            |v| match v {
                Value::Null | Value::Array(_) | Value::Object(_) => Some(v.clone()),
                _ => None,
            },
        )
        .await
    }

    #[inline]
    fn with_local_snapshot<T>(
        &self,
        f: impl FnOnce(&ValidatedSnapshot) -> Result<T, EvaluationError>,
    ) -> Result<T, EvaluationError> {
        if self.inner.mode != ServerEvaluationMode::Local {
            return Err(EvaluationError::general(
                "synchronous evaluation is only supported in local evaluation mode",
            ));
        }

        let published = self.inner.published.load();
        if published.status == ProviderStatus::Fatal {
            return Err(EvaluationError::provider_fatal(
                "local provider encountered a fatal error",
            ));
        }
        let Some(snapshot) = published.snapshot.as_deref() else {
            return Err(EvaluationError::provider_not_ready(
                "local definitions snapshot has not been loaded yet",
            ));
        };
        f(snapshot)
    }

    async fn resolve_remote<T>(
        &self,
        flag_key: &str,
        ctx: &ContextView<'_>,
        fallback_for_disabled: Option<T>,
        expected_type: ExpectedFlagType,
        expected_name: &'static str,
        extract: impl Fn(&Value) -> Option<T>,
    ) -> Result<ResolutionDetails<T>, EvaluationError> {
        let shut_down = self
            .inner
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .shut_down;
        if shut_down {
            return Err(EvaluationError::provider_not_ready(
                "provider has been shut down",
            ));
        }

        let normalized = normalize_context_view(*ctx)
            .map_err(|err| EvaluationError::invalid_context(err.to_string()))?;

        let cache_key = if let Some(cache) = &self.inner.remote_cache {
            let key = normalized
                .cache_key(flag_key, expected_type)
                .map_err(|err| EvaluationError::invalid_context(err.to_string()))?;

            // Short synchronous lock; dropped strictly before any `.await`.
            let cached_hit = {
                let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
                if guard.shut_down {
                    return Err(EvaluationError::provider_not_ready(
                        "provider has been shut down",
                    ));
                }
                guard
                    .cache
                    .get(&key, self.inner.monotonic_elapsed())
                    .cloned()
            };

            if let Some(cached) = cached_hit {
                return remote_response_to_resolution(
                    &cached,
                    EvaluationReason::Cached,
                    fallback_for_disabled,
                    expected_name,
                    &extract,
                );
            }

            Some(key)
        } else {
            None
        };

        let endpoint = &self.inner.endpoint;
        let request_options = &self.inner.request_options;
        let use_post = if normalized.requires_post() {
            true
        } else if let Ok(pairs) = normalized.query_pairs(flag_key) {
            let mut candidate_url = endpoint.endpoint_url("evaluate");
            candidate_url.query_pairs_mut().extend_pairs(pairs);
            candidate_url.as_str().len() > MAX_EVALUATE_GET_URL_BYTES
        } else {
            true
        };

        let build_req = || {
            let built = if use_post {
                build_evaluate_request(endpoint, flag_key, &normalized, request_options)
            } else {
                build_evaluate_get_request(endpoint, flag_key, &normalized, request_options)
            };
            built.map_err(|err| TransportError::InvalidRequest(err.to_string()))
        };

        let cancel = self.inner.tracker.token();
        let http_response = self
            .inner
            .transport
            .execute_with_retry(build_req, Some(&cancel))
            .await
            .map_err(|err| match err {
                TransportError::Cancelled => {
                    EvaluationError::provider_not_ready("provider has been shut down")
                }
                other => map_transport_error(other),
            })?;

        let response = parse_evaluate_response(&http_response, self.inner.clock.unix_epoch_secs())
            .map_err(|err| map_codec_error(err, flag_key, false))?;

        if response.flag_key != flag_key {
            return Err(EvaluationError::parse_error(
                "evaluation response flagKey did not match requested flag key",
            ));
        }

        let reason = parse_reason_str(&response.reason);
        let is_disabled = reason == EvaluationReason::Disabled;
        let details = remote_response_to_resolution(
            &response,
            reason,
            fallback_for_disabled,
            expected_name,
            &extract,
        )?;

        if !is_disabled && let Some(key) = cache_key {
            self.inner.try_insert_remote_cache(key, response);
        }

        Ok(details)
    }
}

/// Maximum `.`-separated path segments walked directly on [`ContextViewLookup`]
/// (matching `crate::eval::context::MAX_PATH_SEGMENTS`).
const MAX_EVAL_PATH_SEGMENTS: usize = 5;

/// Validates a [`ContextView`] against Flagship's full context bounds
/// (including the 32 KiB JavaScript `JSON.stringify` UTF-8 byte budget)
/// by delegating directly to [`crate::proto::context::validate_context_view`].
///
/// Empty contexts return `Ok(())` immediately with zero heap allocations.
fn validate_local_context(ctx: &ContextView<'_>) -> Result<(), EvaluationError> {
    validate_context_view(*ctx).map_err(|err| EvaluationError::invalid_context(err.to_string()))
}

/// Parses a canonical non-negative JS array index (`"0"`, `"1"`, `"10"`, ...),
/// matching `crate::eval::context::parse_canonical_array_index`.
fn parse_canonical_array_index(segment: &str) -> Option<usize> {
    let bytes = segment.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    if bytes.len() > 1 && bytes.first() == Some(&b'0') {
        return None;
    }
    if !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    segment.parse::<usize>().ok()
}

/// Converts a [`ContextValue`] into an evaluation [`Value`], formatting
/// [`ContextValue::DateTime`] identically to JavaScript `Date.prototype.toISOString()`.
fn context_value_to_eval_value(value: &ContextValue) -> Value {
    match value {
        ContextValue::Null => Value::Null,
        ContextValue::Bool(v) => Value::Bool(*v),
        ContextValue::Int(v) => Value::Int(*v),
        ContextValue::Float(v) => Value::Float(*v),
        ContextValue::String(s) => Value::String(s.clone()),
        ContextValue::DateTime(ts) => Value::String(ts.to_js_iso_string()),
        ContextValue::Array(items) => {
            Value::Array(items.iter().map(context_value_to_eval_value).collect())
        }
        ContextValue::Object(entries) => Value::Object(
            entries
                .iter()
                .map(|(k, v)| (k.clone(), context_value_to_eval_value(v)))
                .collect(),
        ),
    }
}

/// Converts a borrowed [`ContextValue`] into a [`ValueRef`] without allocating
/// for primitives (`Null`, `Bool`, `Int`, `Float`), strings, or [`ContextValue::DateTime`]
/// (stack-formatted as JavaScript `Date.prototype.toISOString()`), falling back to an
/// owned [`Value`] only for `Array` and `Object`.
fn context_value_to_ref(value: &ContextValue) -> ValueRef<'_> {
    match value {
        ContextValue::Null => ValueRef::Null,
        ContextValue::Bool(v) => ValueRef::Bool(*v),
        ContextValue::Int(v) => ValueRef::Int(*v),
        ContextValue::Float(v) => ValueRef::Float(*v),
        ContextValue::String(s) => ValueRef::Str(s.as_str()),
        ContextValue::DateTime(ts) => {
            let buf = ts.format_js_iso_stack();
            ValueRef::from_inline_str(buf.as_str())
        }
        ContextValue::Array(_) | ContextValue::Object(_) => {
            ValueRef::Value(Cow::Owned(context_value_to_eval_value(value)))
        }
    }
}

/// Borrowed adapter exposing [`ContextView`] to `crate::eval::ValidatedSnapshot`.
///
/// # Conversion & Allocation Behavior
///
/// - Untouched context attributes are never materialized or converted.
/// - [`ContextLookup::get_ref`] returns primitives (`Null`, `Bool`, `Int`, `Float`),
///   borrowed strings (`Str`), and stack-formatted `DateTime` strings (`InlineStr`) with
///   **zero heap allocations**, converting via `context_value_to_eval_value` only for
///   `Array` and `Object`.
/// - For dotted attribute paths (up to 5 segments), [`Self::get_ref`] and [`Self::get`]
///   check exact top-level keys first and otherwise walk nested [`ContextValue::Object`]
///   and [`ContextValue::Array`] (including canonical indices and `.length`) directly on
///   the borrowed view, returning primitive/string/datetime leaves and `.length` with zero
///   heap allocations rather than cloning untouched sibling fields of the root object.
/// - [`ContextLookup::handles_dotted_paths`] returns `true` so dotted-path misses never
///   trigger a fallback `get_ref(first_segment)` that would materialize the root object.
struct ContextViewLookup<'a> {
    view: ContextView<'a>,
}

impl<'a> ContextViewLookup<'a> {
    const fn new(view: ContextView<'a>) -> Self {
        Self { view }
    }

    fn resolve_dotted_ref(&self, key: &str) -> Option<ValueRef<'_>> {
        let mut segments = key.split('.');
        let first = segments.next()?;
        let mut rest: [&str; MAX_EVAL_PATH_SEGMENTS] = [""; MAX_EVAL_PATH_SEGMENTS];
        let mut rest_len = 0usize;
        for seg in segments {
            // Total segments = 1 (first) + rest_len + 1; reject if > MAX_EVAL_PATH_SEGMENTS.
            if rest_len + 1 >= MAX_EVAL_PATH_SEGMENTS {
                return None;
            }
            if let Some(slot) = rest.get_mut(rest_len) {
                *slot = seg;
            }
            rest_len += 1;
        }
        if rest_len == 0 {
            return None;
        }

        // `ContextView::get("targetingKey")` enforces cross-layer precedence: returns `None`
        // when a dedicated `targeting_key` wins (shadowing lower custom object attributes),
        // and `Some(val)` when a custom `"targetingKey"` wins.
        let mut current = self.view.get(first)?;
        for (idx, segment) in rest.get(..rest_len)?.iter().enumerate() {
            match current {
                ContextValue::Object(map) => {
                    current = map.get(*segment)?;
                }
                ContextValue::Array(items) => {
                    if *segment == "length" {
                        if idx + 1 != rest_len {
                            return None;
                        }
                        let len = i64::try_from(items.len()).unwrap_or(i64::MAX);
                        return Some(ValueRef::Int(len));
                    }
                    let elem_idx = parse_canonical_array_index(segment)?;
                    current = items.get(elem_idx)?;
                }
                _ => return None,
            }
        }

        Some(context_value_to_ref(current))
    }

    fn resolve_dotted(&self, key: &str) -> Option<Cow<'_, Value>> {
        match self.resolve_dotted_ref(key)? {
            ValueRef::Null => Some(Cow::Owned(Value::Null)),
            ValueRef::Bool(v) => Some(Cow::Owned(Value::Bool(v))),
            ValueRef::Int(v) => Some(Cow::Owned(Value::Int(v))),
            ValueRef::Float(v) => Some(Cow::Owned(Value::Float(v))),
            ValueRef::Str(s) => Some(Cow::Owned(Value::String(s.to_owned()))),
            ValueRef::InlineStr(inline) => {
                Some(Cow::Owned(Value::String(inline.as_str().to_owned())))
            }
            ValueRef::Value(v) => Some(v),
        }
    }
}

impl ContextLookup for ContextViewLookup<'_> {
    fn targeting_key(&self) -> Option<&str> {
        self.view.targeting_key()
    }

    fn get(&self, key: &str) -> Option<Cow<'_, Value>> {
        if key == "targetingKey" {
            return self.view.effective_targeting_key().map(|tk| match tk {
                EffectiveTargetingKey::Dedicated(s) => Cow::Owned(Value::String(s.to_owned())),
                EffectiveTargetingKey::Custom(v) => Cow::Owned(context_value_to_eval_value(v)),
            });
        }
        if let Some(exact) = self.view.get(key) {
            return Some(Cow::Owned(context_value_to_eval_value(exact)));
        }
        if key.contains('.') {
            return self.resolve_dotted(key);
        }
        None
    }

    fn get_ref(&self, key: &str) -> Option<ValueRef<'_>> {
        if key == "targetingKey" {
            return self.view.effective_targeting_key().map(|tk| match tk {
                EffectiveTargetingKey::Dedicated(s) => ValueRef::Str(s),
                EffectiveTargetingKey::Custom(v) => context_value_to_ref(v),
            });
        }
        if let Some(exact) = self.view.get(key) {
            return Some(context_value_to_ref(exact));
        }
        if key.contains('.') {
            return self.resolve_dotted_ref(key);
        }
        None
    }

    fn handles_dotted_paths(&self) -> bool {
        true
    }
}

/// RAII guard ensuring `owner_running` and `init_watch` are cleared if the
/// background local-polling owner task exits cleanly or via cancellation.
struct OwnerExitGuard {
    inner: Arc<ServerProviderInner>,
}

impl Drop for OwnerExitGuard {
    fn drop(&mut self) {
        let mut state = self
            .inner
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.owner_running = false;
        state.init_watch = None;
    }
}

async fn run_local_polling_owner(
    inner: Arc<ServerProviderInner>,
    init_tx: watch::Sender<InitOutcome>,
) {
    let _exit_guard = OwnerExitGuard {
        inner: Arc::clone(&inner),
    };
    let cancel = inner.tracker.token();
    let mut init_tx = Some(init_tx);

    let mut state = PollingState::new(inner.poll_interval, inner.retry_policy)
        .with_stale_after_failures(inner.stale_after_failures)
        .with_auth_failure_policy(inner.auth_failure_policy);
    let mut next_timer: Option<Duration> = None;

    let (next_state, initial_effects) = state.transition(PollingEvent::Start);
    state = next_state;

    if !process_polling_effects(
        &inner,
        &cancel,
        &mut state,
        initial_effects,
        &mut next_timer,
        &mut init_tx,
    )
    .await
    {
        return;
    }

    loop {
        if matches!(state.phase(), PollingPhase::ShutDown | PollingPhase::Fatal) {
            break;
        }

        let Some(delay) = next_timer.take() else {
            break;
        };

        let should_poll = if cancel
            .run_until_cancelled(clock::sleep(delay))
            .await
            .is_some()
        {
            true
        } else {
            let (next_state, _effects) = state.transition(PollingEvent::Shutdown);
            state = next_state;
            false
        };

        if !should_poll {
            break;
        }

        let (next_state, effects) = state.transition(PollingEvent::TimerFired);
        state = next_state;

        if !process_polling_effects(
            &inner,
            &cancel,
            &mut state,
            effects,
            &mut next_timer,
            &mut init_tx,
        )
        .await
        {
            break;
        }
    }
}

struct PollContext<'a> {
    inner: &'a Arc<ServerProviderInner>,
    cancel: &'a tokio_util::sync::CancellationToken,
    state: &'a mut PollingState,
    next_timer: &'a mut Option<Duration>,
    init_tx: &'a mut Option<watch::Sender<InitOutcome>>,
    last_error_msg: Option<String>,
    pending_flags_changed: Vec<String>,
}

struct FetchFailure {
    generation: crate::proto::types::ProviderGeneration,
    status: Option<StatusCode>,
    retry_after: Option<Duration>,
    retryable: bool,
    message: String,
    eval_err: EvaluationError,
}

impl PollContext<'_> {
    fn transition(&mut self, event: PollingEvent) -> Vec<PollingEffect> {
        let placeholder = PollingState::new(self.inner.poll_interval, self.inner.retry_policy);
        let (next_state, effects) = std::mem::replace(self.state, placeholder).transition(event);
        *self.state = next_state;
        effects
    }

    fn flush_non_fetch_effects(&mut self, queue: &mut Vec<PollingEffect>) {
        let mut remaining = Vec::new();
        for effect in std::mem::take(queue) {
            match effect {
                PollingEffect::ScheduleTimer { delay } => {
                    *self.next_timer = Some(delay);
                }
                PollingEffect::CancelTimers => {
                    *self.next_timer = None;
                }
                PollingEffect::EmitStatus { event, fatal } => {
                    let version = self
                        .state
                        .version()
                        .map(crate::proto::types::ConfigVersion::as_str);
                    let flags_changed = if event == ProviderEvent::ConfigurationChanged {
                        std::mem::take(&mut self.pending_flags_changed)
                    } else {
                        Vec::new()
                    };
                    self.inner.emit_polling_status(
                        event,
                        fatal,
                        version,
                        self.last_error_msg.clone(),
                        flags_changed,
                    );
                }
                fetch @ PollingEffect::FetchDefinitions { .. } => {
                    remaining.push(fetch);
                }
            }
        }
        *queue = remaining;
    }

    fn record_failure(&mut self, failure: FetchFailure, queue: &mut Vec<PollingEffect>) {
        self.last_error_msg = Some(failure.message.clone());
        self.inner.set_last_error(Some(failure.message.clone()));
        let effects = self.transition(PollingEvent::FetchFailed {
            generation: failure.generation,
            status: failure.status,
            retry_after: failure.retry_after,
            retryable: failure.retryable,
            jitter_unit: self.inner.transport.next_jitter_unit(),
            now: self.inner.clock.now().into_std(),
        });
        queue.extend(effects);

        if let Some(tx) = self.init_tx.take() {
            self.flush_non_fetch_effects(queue);
            // OpenFeature §1.7.5 guard: never return ProviderFatal unless the
            // lifecycle state machine actually escalated to Fatal.
            let init_err = if self.state.phase() != PollingPhase::Fatal
                && failure.eval_err.code == EvaluationErrorCode::ProviderFatal
            {
                EvaluationError::general(failure.message)
            } else {
                failure.eval_err
            };
            tx.send_replace(InitOutcome::Complete(Err(init_err)));
            self.inner.clear_init_watch();
        }
    }

    async fn execute_fetch(
        &mut self,
        generation: crate::proto::types::ProviderGeneration,
        if_none_match: Option<crate::proto::types::Etag>,
        queue: &mut Vec<PollingEffect>,
    ) -> bool {
        let params = DefinitionsRequestParams {
            if_none_match,
            flag_config_etag: None,
            enable_event_stream: false,
        };

        let request = match build_definitions_request(
            &self.inner.endpoint,
            &params,
            &self.inner.request_options,
        ) {
            Ok(built) => built,
            Err(codec_err) => {
                let message = codec_err.to_string();
                let eval_err = map_codec_error(codec_err, "", true);
                self.record_failure(
                    FetchFailure {
                        generation,
                        status: None,
                        retry_after: None,
                        retryable: false,
                        message,
                        eval_err,
                    },
                    queue,
                );
                return true;
            }
        };

        let Some(fetch_result) = self
            .cancel
            .run_until_cancelled(self.inner.transport.execute_buffered(request))
            .await
        else {
            let _ = self.transition(PollingEvent::Shutdown);
            return false;
        };

        match fetch_result {
            Ok(http_resp) => self.handle_http_response(generation, &http_resp, queue),
            Err(TransportError::Cancelled) => {
                let _ = self.transition(PollingEvent::Shutdown);
                false
            }
            Err(transport_err) => {
                // Treat HeaderFactory errors as retryable at the lifecycle layer
                // so a temporary credential-provider hiccup retries with backoff
                // instead of falling all the way back to the slow poll interval.
                let retryable = transport_err.is_retryable()
                    || matches!(transport_err, TransportError::HeaderFactory(_));
                let message = transport_err.to_string();
                let eval_err = map_transport_error(transport_err);
                self.record_failure(
                    FetchFailure {
                        generation,
                        status: None,
                        retry_after: None,
                        retryable,
                        message,
                        eval_err,
                    },
                    queue,
                );
                true
            }
        }
    }

    fn handle_http_response(
        &mut self,
        generation: crate::proto::types::ProviderGeneration,
        http_resp: &http::Response<Vec<u8>>,
        queue: &mut Vec<PollingEffect>,
    ) -> bool {
        match parse_definitions_response(http_resp, self.inner.clock.unix_epoch_secs()) {
            Ok(DefinitionsResponse::Updated {
                snapshot,
                etag,
                version,
                ..
            }) => {
                // Diff against the previous snapshot and publish atomically under
                // `lifecycle` BEFORE emitting Ready/ConfigurationChanged so listeners
                // observe the new snapshot immediately and receive accurate `flags_changed`.
                let Some(diff) = self.inner.publish_snapshot(snapshot) else {
                    if let Some(tx) = self.init_tx.take() {
                        let err = if self.inner.status() == ProviderStatus::Fatal {
                            EvaluationError::provider_fatal(
                                "server provider is in fatal error state",
                            )
                        } else {
                            EvaluationError::provider_not_ready(
                                "server provider was shut down during initialization",
                            )
                        };
                        tx.send_replace(InitOutcome::Complete(Err(err)));
                        self.inner.clear_init_watch();
                    }
                    let _ = self.transition(PollingEvent::Shutdown);
                    return false;
                };
                let flags_changed = !diff.is_empty();
                self.pending_flags_changed = diff;
                self.last_error_msg = None;

                let effects = self.transition(PollingEvent::FetchSucceeded {
                    generation,
                    response: PollingFetchOutcome::Updated {
                        etag,
                        version,
                        flags_changed,
                    },
                });
                queue.extend(effects);

                if let Some(tx) = self.init_tx.take() {
                    self.flush_non_fetch_effects(queue);
                    tx.send_replace(InitOutcome::Complete(Ok(())));
                    self.inner.clear_init_watch();
                }
            }
            Ok(DefinitionsResponse::NotModified { etag }) => {
                if self.state.has_snapshot() {
                    self.last_error_msg = None;
                    self.inner.set_last_error(None);
                    let effects = self.transition(PollingEvent::FetchSucceeded {
                        generation,
                        response: PollingFetchOutcome::NotModified { etag },
                    });
                    queue.extend(effects);
                } else {
                    let message =
                        "initial definitions fetch returned 304 Not Modified without a snapshot"
                            .to_owned();
                    let eval_err = EvaluationError::parse_error(message.clone());
                    self.record_failure(
                        FetchFailure {
                            generation,
                            status: Some(StatusCode::NOT_MODIFIED),
                            retry_after: None,
                            retryable: true,
                            message,
                            eval_err,
                        },
                        queue,
                    );
                }
            }
            Err(codec_err) => {
                let status = codec_err.status();
                let retry_after = codec_err.retry_after();
                let retryable = codec_err.is_retryable();
                let message = codec_err.to_string();
                let eval_err = map_codec_error(codec_err, "", true);
                self.record_failure(
                    FetchFailure {
                        generation,
                        status,
                        retry_after,
                        retryable,
                        message,
                        eval_err,
                    },
                    queue,
                );
            }
        }
        true
    }
}

async fn process_polling_effects(
    inner: &Arc<ServerProviderInner>,
    cancel: &tokio_util::sync::CancellationToken,
    state: &mut PollingState,
    initial_effects: Vec<PollingEffect>,
    next_timer: &mut Option<Duration>,
    init_tx: &mut Option<watch::Sender<InitOutcome>>,
) -> bool {
    let mut ctx = PollContext {
        inner,
        cancel,
        state,
        next_timer,
        init_tx,
        last_error_msg: None,
        pending_flags_changed: Vec::new(),
    };
    let mut queue = initial_effects;

    while !queue.is_empty() {
        let batch = std::mem::take(&mut queue);
        for effect in batch {
            match effect {
                PollingEffect::ScheduleTimer { delay } => {
                    *ctx.next_timer = Some(delay);
                }
                PollingEffect::CancelTimers => {
                    *ctx.next_timer = None;
                }
                PollingEffect::EmitStatus { event, fatal } => {
                    let version = ctx
                        .state
                        .version()
                        .map(crate::proto::types::ConfigVersion::as_str);
                    let flags_changed = if event == ProviderEvent::ConfigurationChanged {
                        std::mem::take(&mut ctx.pending_flags_changed)
                    } else {
                        Vec::new()
                    };
                    ctx.inner.emit_polling_status(
                        event,
                        fatal,
                        version,
                        ctx.last_error_msg.clone(),
                        flags_changed,
                    );
                }
                PollingEffect::FetchDefinitions {
                    generation,
                    if_none_match,
                } => {
                    if !ctx
                        .execute_fetch(generation, if_none_match, &mut queue)
                        .await
                    {
                        return false;
                    }
                }
            }
        }
    }

    true
}

fn eval_outcome_to_resolution<T>(outcome: EvalOutcome<T>) -> ResolutionDetails<T> {
    let mut details = ResolutionDetails::new(outcome.value)
        .with_reason(map_eval_reason(outcome.reason))
        .with_flag_metadata(value_map_to_flag_metadata(&outcome.flag_metadata));
    if let Some(variant) = outcome.variant {
        details = details.with_variant(variant);
    }
    details
}

fn remote_response_to_resolution<T>(
    response: &RemoteEvaluationResponse,
    reason: EvaluationReason,
    fallback_for_disabled: Option<T>,
    expected_name: &'static str,
    extract: &impl Fn(&Value) -> Option<T>,
) -> Result<ResolutionDetails<T>, EvaluationError> {
    if reason == EvaluationReason::Disabled
        && let Some(default_val) = fallback_for_disabled
    {
        return Ok(ResolutionDetails::new(default_val)
            .with_reason(EvaluationReason::Disabled)
            .with_flag_metadata(json_map_to_flag_metadata(&response.metadata)));
    }

    let Some(raw_value) = &response.value else {
        return Err(if reason == EvaluationReason::Disabled {
            EvaluationError::general(format!(
                "flag '{}' is disabled and has no evaluated value; call *_with_default or use an OpenFeature client to substitute a default",
                response.flag_key
            ))
        } else {
            EvaluationError::parse_error(format!(
                "remote evaluation response for flag '{}' is unexpectedly missing a value",
                response.flag_key
            ))
        });
    };

    let value = extract(raw_value).ok_or_else(|| {
        EvaluationError::type_mismatch(format!(
            "flag '{}' value does not match expected type {expected_name}",
            response.flag_key
        ))
    })?;

    let mut details = ResolutionDetails::new(value)
        .with_reason(reason)
        .with_flag_metadata(json_map_to_flag_metadata(&response.metadata));
    if let Some(variant) = &response.variant {
        details = details.with_variant(variant.as_str());
    }
    Ok(details)
}

fn value_map_to_flag_metadata(map: &BTreeMap<String, Value>) -> FlagMetadata {
    if map.is_empty() {
        return FlagMetadata::empty();
    }
    let mut entries = BTreeMap::new();
    for (k, v) in map {
        match v {
            Value::Bool(b) => {
                entries.insert(k.clone(), FlagMetadataValue::Bool(*b));
            }
            Value::Int(i) => {
                entries.insert(k.clone(), FlagMetadataValue::Int(*i));
            }
            Value::Float(f) if f.is_finite() => {
                entries.insert(k.clone(), FlagMetadataValue::Float(*f));
            }
            Value::String(s) => {
                entries.insert(k.clone(), FlagMetadataValue::String(s.clone()));
            }
            _ => {}
        }
    }
    FlagMetadata::from_map(entries)
}

fn json_map_to_flag_metadata(map: &JsonMap<String, JsonValue>) -> FlagMetadata {
    if map.is_empty() {
        return FlagMetadata::empty();
    }
    let mut entries = BTreeMap::new();
    for (k, v) in map {
        match v {
            JsonValue::Bool(b) => {
                entries.insert(k.clone(), FlagMetadataValue::Bool(*b));
            }
            JsonValue::String(s) => {
                entries.insert(k.clone(), FlagMetadataValue::String(s.clone()));
            }
            JsonValue::Number(n) => {
                if let Some(i) = n.as_i64() {
                    entries.insert(k.clone(), FlagMetadataValue::Int(i));
                } else if let Some(f) = n.as_f64().filter(|f| f.is_finite()) {
                    entries.insert(k.clone(), FlagMetadataValue::Float(f));
                }
            }
            _ => {}
        }
    }
    FlagMetadata::from_map(entries)
}

fn map_eval_reason(reason: EvalReason) -> EvaluationReason {
    match reason {
        EvalReason::Static => EvaluationReason::Static,
        EvalReason::TargetingMatch => EvaluationReason::TargetingMatch,
        EvalReason::Split => EvaluationReason::Split,
        EvalReason::Default => EvaluationReason::Default,
        EvalReason::Disabled => EvaluationReason::Disabled,
        EvalReason::Cached => EvaluationReason::Cached,
        EvalReason::Error => EvaluationReason::Error,
        EvalReason::Stale => EvaluationReason::Stale,
        EvalReason::Unknown => EvaluationReason::Unknown,
        EvalReason::Other(custom) => EvaluationReason::Other(Arc::from(custom)),
    }
}

fn parse_reason_str(reason: &str) -> EvaluationReason {
    match reason {
        "STATIC" => EvaluationReason::Static,
        "TARGETING_MATCH" => EvaluationReason::TargetingMatch,
        "SPLIT" => EvaluationReason::Split,
        "DEFAULT" => EvaluationReason::Default,
        "DISABLED" => EvaluationReason::Disabled,
        s if s.eq_ignore_ascii_case("DISABLED") => EvaluationReason::Disabled,
        "CACHED" => EvaluationReason::Cached,
        "ERROR" => EvaluationReason::Error,
        "STALE" => EvaluationReason::Stale,
        "UNKNOWN" => EvaluationReason::Unknown,
        other => EvaluationReason::Other(Arc::from(other)),
    }
}

fn map_eval_error(err: EvalError) -> EvaluationError {
    match err {
        EvalError::FlagNotFound { flag_key } => EvaluationError::flag_not_found(&flag_key),
        EvalError::TypeMismatch { .. } => EvaluationError::type_mismatch(err.to_string()),
        EvalError::ParseError { message } => EvaluationError::parse_error(message),
        EvalError::InvalidContext { message } => EvaluationError::invalid_context(message),
        EvalError::General { message } => EvaluationError::general(message),
    }
}

fn map_transport_error(err: TransportError) -> EvaluationError {
    match err {
        TransportError::ResponseTooLarge { .. } => EvaluationError::parse_error(err.to_string()),
        other => EvaluationError::general(other.to_string()),
    }
}

fn map_codec_error(err: CodecError, flag_key: &str, auth_is_fatal: bool) -> EvaluationError {
    match err {
        CodecError::Auth { message, .. } => {
            if auth_is_fatal {
                EvaluationError::provider_fatal(message)
            } else {
                EvaluationError::general(message)
            }
        }
        CodecError::RateLimited { message, .. } => EvaluationError::general(message),
        CodecError::ParseError { message, .. } => EvaluationError::parse_error(message),
        CodecError::ResponseTooLarge { .. } | CodecError::TooManyFlags { .. } => {
            EvaluationError::parse_error(err.to_string())
        }
        CodecError::HttpStatus {
            status,
            error_code,
            message,
            ..
        } => match error_code.as_deref() {
            Some("FLAG_NOT_FOUND") => {
                if !flag_key.is_empty() && message.is_empty() {
                    EvaluationError::flag_not_found(flag_key)
                } else {
                    EvaluationError::with_message(EvaluationErrorCode::FlagNotFound, message)
                }
            }
            Some("PARSE_ERROR") => EvaluationError::parse_error(message),
            Some("INVALID_CONTEXT") => EvaluationError::invalid_context(message),
            Some("TYPE_MISMATCH") => EvaluationError::type_mismatch(message),
            Some("TARGETING_KEY_MISSING") => EvaluationError::targeting_key_missing(message),
            Some("PROVIDER_NOT_READY") => EvaluationError::provider_not_ready(message),
            Some("PROVIDER_FATAL") => EvaluationError::provider_fatal(message),
            None if !flag_key.is_empty() && status == StatusCode::NOT_FOUND => {
                if message.is_empty() {
                    EvaluationError::flag_not_found(flag_key)
                } else {
                    EvaluationError::with_message(EvaluationErrorCode::FlagNotFound, message)
                }
            }
            _ => EvaluationError::general(message),
        },
        CodecError::InvalidUrl(msg)
        | CodecError::InvalidHeader(msg)
        | CodecError::InvalidInput(msg) => EvaluationError::general(msg),
    }
}

fn map_runtime_error(err: RuntimeError) -> EvaluationError {
    EvaluationError::general(err.to_string())
}

#[cfg(all(
    test,
    not(all(
        feature = "rustls-no-provider",
        not(any(feature = "rustls", feature = "native-tls"))
    ))
))]
mod tests {
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::oneshot;

    use super::*;
    use crate::openfeature::EvaluationContext;
    use crate::runtime::tasks;

    async fn read_request_chunk(stream: &TcpStream) {
        let mut buf = [0_u8; 2048];
        loop {
            if stream.readable().await.is_err() {
                return;
            }
            match stream.try_read(&mut buf) {
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Ok(_) | Err(_) => return,
            }
        }
    }

    async fn write_all_bytes(stream: &TcpStream, mut data: &[u8]) {
        while !data.is_empty() {
            if stream.writable().await.is_err() {
                return;
            }
            match stream.try_write(data) {
                Ok(0) => return,
                Ok(n) => {
                    data = data.get(n..).unwrap_or_default();
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return,
            }
        }
    }

    #[tokio::test]
    async fn shutdown_atomically_blocks_late_remote_cache_insertions() {
        let provider = FlagshipServerProvider::new(
            FlagshipServerConfig::builder("acct-1", "app-1")
                .cache_capacity(16)
                .cache_ttl(Duration::from_secs(60))
                .build()
                .expect("config"),
        )
        .expect("provider");

        let ctx = EvaluationContext::new();
        let normalized = normalize_context_view(ctx.as_view()).expect("normalize");
        let key = normalized
            .cache_key("f", ExpectedFlagType::Bool)
            .expect("cache key");
        let response = RemoteEvaluationResponse {
            flag_key: "f".to_owned(),
            value: Some(Value::Bool(true)),
            variant: Some("on".to_owned()),
            reason: "STATIC".to_owned(),
            metadata: JsonMap::new(),
        };

        assert!(
            provider
                .inner
                .try_insert_remote_cache(key.clone(), response.clone()),
            "cache accepts inserts before shutdown"
        );
        {
            let cache_mutex = provider
                .inner
                .remote_cache
                .as_ref()
                .expect("remote cache enabled");
            let guard = cache_mutex.lock().unwrap_or_else(PoisonError::into_inner);
            assert_eq!(guard.cache.len(), 1);
        }

        provider.shutdown().await;

        assert!(
            !provider.inner.try_insert_remote_cache(key, response),
            "late in-flight remote response must be rejected after shutdown"
        );
        let cache_mutex = provider
            .inner
            .remote_cache
            .as_ref()
            .expect("remote cache enabled");
        let guard = cache_mutex.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(guard.shut_down);
        assert!(
            guard.cache.is_empty(),
            "cache must remain empty after shutdown"
        );
    }

    #[tokio::test]
    async fn concurrent_shutdown_with_inflight_remote_http_leaves_cache_empty() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("addr");

        let (req_seen_tx, req_seen_rx) = oneshot::channel();
        let (send_resp_tx, send_resp_rx) = oneshot::channel();

        let server_task = tasks::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            read_request_chunk(&stream).await;
            let _ = req_seen_tx.send(());
            let _ = send_resp_rx.await;
            let body = br#"{"flagKey":"f","value":true,"variant":"on","reason":"STATIC"}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            write_all_bytes(&stream, head.as_bytes()).await;
            write_all_bytes(&stream, body).await;
            drop(stream);
        })
        .expect("spawn server task");

        let provider = Arc::new(
            FlagshipServerProvider::new(
                FlagshipServerConfig::builder("acct-1", "app-1")
                    .base_url(format!("http://{addr}"))
                    .allow_insecure_http(true)
                    .cache_capacity(16)
                    .cache_ttl(Duration::from_secs(60))
                    .retry_policy(RetryPolicy::new(0, Duration::ZERO, Duration::ZERO, 0.0))
                    .build()
                    .expect("config"),
            )
            .expect("provider"),
        );

        let eval_provider = Arc::clone(&provider);
        let eval_task = tasks::spawn(async move {
            eval_provider
                .resolve_bool("f", &EvaluationContext::new().as_view())
                .await
        })
        .expect("spawn eval task");

        clock::timeout(Duration::from_secs(2), req_seen_rx)
            .await
            .expect("timed out waiting for server to accept request")
            .expect("server accepted request");

        // Race response release with provider.shutdown().
        let _ = send_resp_tx.send(());
        provider.shutdown().await;
        let _ = clock::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("server task finished");
        let _ = clock::timeout(Duration::from_secs(2), eval_task)
            .await
            .expect("eval task finished");

        let cache_mutex = provider
            .inner
            .remote_cache
            .as_ref()
            .expect("remote cache enabled");
        let guard = cache_mutex.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(guard.shut_down);
        assert!(
            guard.cache.is_empty(),
            "in-flight remote response must NEVER leave a populated cache after shutdown"
        );
    }

    fn build_local_test_snapshot() -> Result<ValidatedSnapshot, Box<dyn std::error::Error>> {
        let wire = crate::eval::WireDefinitions::from_json_str(
            r#"{
                "metadata": { "version": "1111111111111111111111111111111111111111111111111111111111111111" },
                "flags": {
                    "b": {
                        "key": "b",
                        "enabled": true,
                        "default_variation": "on",
                        "variations": { "on": true },
                        "rules": []
                    },
                    "i": {
                        "key": "i",
                        "enabled": true,
                        "default_variation": "n",
                        "variations": { "n": 99 },
                        "rules": []
                    },
                    "f": {
                        "key": "f",
                        "enabled": true,
                        "default_variation": "r",
                        "variations": { "r": 2.5 },
                        "rules": []
                    }
                }
            }"#,
        )?;
        Ok(ValidatedSnapshot::from_wire(wire))
    }

    #[tokio::test]
    async fn published_server_state_fatal_and_shutdown_atomically_block_readers()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = FlagshipServerProvider::new(
            FlagshipServerConfig::builder("acct-1", "app-1")
                .with_local_evaluation(Duration::from_secs(60))
                .build()?,
        )?;
        let snapshot = build_local_test_snapshot()?;
        let ctx = EvaluationContext::new();
        let view = ctx.as_view();

        assert!(provider.inner.publish_snapshot(snapshot).is_some());
        provider
            .inner
            .emit_polling_status(ProviderEvent::Ready, false, None, None, Vec::new());

        assert_eq!(provider.status(), ProviderStatus::Ready);
        assert!(provider.snapshot().is_some());
        assert_eq!(
            provider.snapshot_version().as_deref(),
            Some("1111111111111111111111111111111111111111111111111111111111111111")
        );
        assert_eq!(
            provider.resolve_bool_fast("b", false, &view),
            Some(Ok(true))
        );
        assert_eq!(provider.resolve_int_fast("i", 0, &view), Some(Ok(99)));
        assert_eq!(provider.resolve_float_fast("f", 0.0, &view), Some(Ok(2.5)));
        assert!(
            provider
                .resolve_bool_with_default_sync("b", false, &view)?
                .value
        );

        // Fatal atomically updates status AND clears snapshot in one swap.
        provider.inner.emit_polling_status(
            ProviderEvent::Error,
            true,
            None,
            Some("revoked".to_owned()),
            Vec::new(),
        );
        assert_eq!(provider.status(), ProviderStatus::Fatal);
        assert!(provider.snapshot().is_none());
        assert!(provider.snapshot_version().is_none());
        let published = provider.inner.published.load();
        assert_eq!(published.status, ProviderStatus::Fatal);
        assert!(published.snapshot.is_none());
        assert_eq!(
            provider
                .resolve_bool_fast("b", false, &view)
                .and_then(Result::err)
                .map(|e| e.code),
            Some(EvaluationErrorCode::ProviderFatal)
        );
        assert_eq!(
            provider
                .resolve_int_fast("i", 0, &view)
                .and_then(Result::err)
                .map(|e| e.code),
            Some(EvaluationErrorCode::ProviderFatal)
        );
        assert_eq!(
            provider
                .resolve_float_fast("f", 0.0, &view)
                .and_then(Result::err)
                .map(|e| e.code),
            Some(EvaluationErrorCode::ProviderFatal)
        );
        assert_eq!(
            provider
                .resolve_bool_with_default_sync("b", false, &view)
                .err()
                .map(|e| e.code),
            Some(EvaluationErrorCode::ProviderFatal)
        );

        // Fatal monotonicity: non-fatal status transitions and snapshot publications are refused.
        provider
            .inner
            .emit_polling_status(ProviderEvent::Ready, false, None, None, Vec::new());
        assert_eq!(provider.status(), ProviderStatus::Fatal);
        assert!(
            provider
                .inner
                .publish_snapshot(build_local_test_snapshot()?)
                .is_none()
        );
        assert_eq!(provider.status(), ProviderStatus::Fatal);
        assert!(provider.snapshot().is_none());

        // Shutdown atomically resets to NotReady with no snapshot.
        provider.shutdown().await;
        assert_eq!(provider.status(), ProviderStatus::NotReady);
        assert!(provider.snapshot().is_none());
        assert_eq!(
            provider
                .resolve_bool_with_default_sync("b", false, &view)
                .err()
                .map(|e| e.code),
            Some(EvaluationErrorCode::ProviderNotReady)
        );
        Ok(())
    }
}
