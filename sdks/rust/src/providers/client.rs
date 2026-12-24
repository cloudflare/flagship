//! Production [`FlagshipClientProvider`] implementing OFREP bulk evaluation
//! (`POST /ofrep/v1/evaluate/flags`), real-time SSE configuration notifications
//! (`refetchEvaluation` / `deleted`), `pause`/`resume`, and 3-state static
//! context reconciliation.
//!
//! # Concurrency & Lock-Free Read Guarantees
//!
//! - **Single-writer owner task**: one background Tokio task owns the client
//!   stream state machine and executes every network and timer effect.
//! - **Wait-free readers**: provider status, monotonic `context_epoch`, and the
//!   evaluated bulk snapshot ([`OfrepBulkSnapshot`]) are published together in
//!   one atomic [`arc_swap::ArcSwap`] cell guarded by a monotonic
//!   `required_context_epoch` strictly BEFORE emitting `Ready`,
//!   `ConfigurationChanged`, or `ContextChanged`. All flag reads perform zero
//!   locks, zero `.await`, and zero network I/O.
//! - **Drop-safe cancellation**: [`FlagshipClientProvider::shutdown`] cancels
//!   the owner task, active SSE stream, and timers and awaits task completion.
//!   Dropping the provider without calling `shutdown()` cancels all background
//!   tasks automatically so zero tasks or sockets leak.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;
use std::time::Duration;

use crate::eval::Value;
use arc_swap::ArcSwap;
use http::StatusCode;
use serde_json::{Map as JsonMap, Value as JsonValue};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::openfeature::events::{EventSinkFn, ProviderEventEmitter, SinkId};
use crate::openfeature::{
    ContextValue, EvaluationContext, EvaluationError, EvaluationErrorCode, EvaluationReason,
    EventDetails, FlagMetadata, FlagMetadataValue, Hook, ProviderEvent, ProviderMetadata,
    ProviderStatus, ResolutionDetails,
};
use crate::proto::codec::{
    ApiPathStyle, CodecError, DEFAULT_BASE_URL, EndpointBase, OfrepBulkRequestParams,
    OfrepBulkResponse, OfrepFlagError, OfrepFlagOutcome, RequestOptions, SseConnectOutcome,
    build_ofrep_bulk_request, build_sse_connect_request, classify_sse_connect_response,
    parse_base_url, parse_ofrep_bulk_response_with_scheme_policy, validate_header_pair,
};
use crate::proto::context::{NormalizedContext, normalize_context};
use crate::proto::lifecycle::{
    AuthFailurePolicy, ClientStreamEffect, ClientStreamEvent, ClientStreamPhase, ClientStreamState,
    DEFAULT_CLIENT_POLL_INTERVAL, ReconciliationState, SseConnectionId,
};
use crate::proto::retry::RetryPolicy;
use crate::proto::sanitize::sanitize_url;
use crate::proto::sse::{ConfigStreamEvent, SseFrame, SseParser, parse_configuration_event};
use crate::proto::types::{
    AccountId, AppId, ConfigVersion, Etag, EventTicket, MAX_DEFINITIONS_BODY_BYTES,
    ProviderGeneration, Secret,
};
use crate::runtime::clock::{self, Clock, SystemClock};
use crate::runtime::tasks::{RuntimeError, TaskTracker};

#[cfg(test)]
use super::transport::MockHttpBackend;
use super::transport::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_REQUEST_TIMEOUT, HeaderFactory, HttpTransport,
    HttpTransportConfig, TimeoutPolicy, TransportError, build_reqwest_client_from_builder,
};

/// Canonical provider name reported in [`ProviderMetadata`].
pub const CLIENT_PROVIDER_NAME: &str = "cloudflare-flagship-client";

/// Default SSE inactivity timeout fallback (120 seconds) used when the server
/// does not advertise `inactivityDelaySec`.
pub const DEFAULT_SSE_INACTIVITY_TIMEOUT: Duration = Duration::from_secs(120);

const COMMAND_CHANNEL_CAPACITY: usize = 64;
const INTERNAL_CHANNEL_CAPACITY: usize = 256;

const PAUSED_CONTEXT_DEFERRED_MESSAGE: &str = "context change deferred while paused";

/// Configuration error returned when validating [`FlagshipClientConfig`].
///
/// Never echoes API tokens, secret headers, SSE tickets, or raw untrusted inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientConfigError {
    message: String,
}

impl ClientConfigError {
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

impl fmt::Display for ClientConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ClientConfigError {}

/// Policy controlling whether [`FlagshipClientProvider`] clears its cached
/// wait-free [`OfrepBulkSnapshot`] before reconciling a static
/// [`EvaluationContext`] change (`on_context_changed`).
///
/// Clearing the snapshot when the subject identity changes prevents cross-user
/// or cross-tenant flag leaks during the network round-trip (or if the fetch
/// fails): wait-free readers immediately observe
/// [`EvaluationErrorCode::ProviderNotReady`] (and OpenFeature clients fall back
/// to caller defaults) instead of serving the previous user's flags.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ReconcileSnapshotPolicy {
    /// Clear the cached snapshot whenever the evaluation identity changes
    /// relative to the context that produced the currently cached snapshot.
    ///
    /// Identity compares `targetingKey` plus any top-level custom attribute
    /// keys in `identity_keys` (for example `["tenant_id", "org_id"]`).
    /// Same-identity attribute updates retain the cached snapshot during
    /// reconciliation to avoid UI flicker.
    ClearOnIdentityChange {
        /// Additional top-level context attribute keys (beyond `targetingKey`)
        /// included in identity equality checks.
        identity_keys: Vec<String>,
    },
    /// Always keep the previously cached snapshot readable during context
    /// reconciliation until the new snapshot arrives.
    AlwaysKeep,
    /// Always clear the cached snapshot on every `on_context_changed` call,
    /// even when the identity has not changed.
    AlwaysClear,
}

impl Default for ReconcileSnapshotPolicy {
    fn default() -> Self {
        Self::ClearOnIdentityChange {
            identity_keys: Vec::new(),
        }
    }
}

impl ReconcileSnapshotPolicy {
    /// Creates [`Self::ClearOnIdentityChange`] comparing `targetingKey` only.
    #[must_use]
    pub const fn clear_on_identity_change() -> Self {
        Self::ClearOnIdentityChange {
            identity_keys: Vec::new(),
        }
    }

    /// Creates [`Self::ClearOnIdentityChange`] comparing `targetingKey` plus
    /// the given top-level `identity_keys`.
    #[must_use]
    pub fn clear_on_identity_keys(keys: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self::ClearOnIdentityChange {
            identity_keys: keys.into_iter().map(Into::into).collect(),
        }
    }
}

/// Bit-exact structural equality for [`ContextValue`] (treating identical
/// `f64` bit patterns, including `NaN`, as equal so invalid-context checks
/// cannot mistake a `NaN`-bearing target context for a different context).
fn context_values_identical(a: &ContextValue, b: &ContextValue) -> bool {
    match (a, b) {
        (ContextValue::Null, ContextValue::Null) => true,
        (ContextValue::Bool(x), ContextValue::Bool(y)) => x == y,
        (ContextValue::Int(x), ContextValue::Int(y)) => x == y,
        (ContextValue::Float(x), ContextValue::Float(y)) => x.to_bits() == y.to_bits(),
        (ContextValue::String(x), ContextValue::String(y)) => x == y,
        (ContextValue::DateTime(x), ContextValue::DateTime(y)) => x == y,
        (ContextValue::Array(x), ContextValue::Array(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|(xi, yi)| context_values_identical(xi, yi))
        }
        (ContextValue::Object(x), ContextValue::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|((kx, vx), (ky, vy))| kx == ky && context_values_identical(vx, vy))
        }
        _ => false,
    }
}

/// Bit-exact structural equality for [`EvaluationContext`].
fn contexts_identical(a: &EvaluationContext, b: &EvaluationContext) -> bool {
    a.targeting_key() == b.targeting_key()
        && a.fields().len() == b.fields().len()
        && a.fields()
            .iter()
            .zip(b.fields().iter())
            .all(|((ka, va), (kb, vb))| ka == kb && context_values_identical(va, vb))
}

/// Symmetrically compares evaluation identities across `targetingKey` (handling
/// both dedicated `targeting_key()` and custom `"targetingKey"` attributes) and
/// any configured top-level `identity_keys`.
fn identities_equal(
    a: &EvaluationContext,
    b: &EvaluationContext,
    identity_keys: &[String],
) -> bool {
    let targeting_keys_match = match (a.targeting_key(), b.targeting_key()) {
        (Some(ta), Some(tb)) => ta == tb,
        (Some(ta), None) => b.get("targetingKey").and_then(ContextValue::as_str) == Some(ta),
        (None, Some(tb)) => a.get("targetingKey").and_then(ContextValue::as_str) == Some(tb),
        (None, None) => a.get("targetingKey") == b.get("targetingKey"),
    };
    if !targeting_keys_match {
        return false;
    }
    for key in identity_keys {
        if key == "targetingKey" {
            continue;
        }
        if a.get(key) != b.get(key) {
            return false;
        }
    }
    true
}

/// Validated configuration for constructing a [`FlagshipClientProvider`].
///
/// Configures OFREP bulk evaluation (`POST /ofrep/v1/evaluate/flags`),
/// real-time SSE configuration streams with fallback polling
/// (`DEFAULT_CLIENT_POLL_INTERVAL` = 30s), post-initialization authentication
/// grace ([`AuthFailurePolicy`]), and snapshot clearing during static context
/// reconciliation ([`ReconcileSnapshotPolicy`]).
///
/// Its [`fmt::Debug`] implementation redacts API tokens and header values.
#[derive(Clone)]
pub struct FlagshipClientConfig {
    account_id: Option<AccountId>,
    app_id: Option<AppId>,
    api_token: Option<Secret<String>>,
    base_url: Url,
    endpoint: Option<Url>,
    path_style: ApiPathStyle,
    request_timeout: Duration,
    connect_timeout: Duration,
    timeout_policy: TimeoutPolicy,
    retry_policy: RetryPolicy,
    sse_retry_policy: RetryPolicy,
    poll_interval: Option<Duration>,
    enable_sse: bool,
    sse_inactivity_timeout_fallback: Duration,
    auth_failure_policy: AuthFailurePolicy,
    reconcile_snapshot_policy: ReconcileSnapshotPolicy,
    max_body_bytes: usize,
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

impl fmt::Debug for FlagshipClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlagshipClientConfig")
            .field("account_id", &self.account_id)
            .field("app_id", &self.app_id)
            .field("api_token", &self.api_token)
            .field("base_url", &sanitize_url(&self.base_url))
            .field("endpoint", &self.endpoint.as_ref().map(sanitize_url))
            .field("path_style", &self.path_style)
            .field("request_timeout", &self.request_timeout)
            .field("connect_timeout", &self.connect_timeout)
            .field("timeout_policy", &self.timeout_policy)
            .field("retry_policy", &self.retry_policy)
            .field("sse_retry_policy", &self.sse_retry_policy)
            .field("poll_interval", &self.poll_interval)
            .field("enable_sse", &self.enable_sse)
            .field(
                "sse_inactivity_timeout_fallback",
                &self.sse_inactivity_timeout_fallback,
            )
            .field("auth_failure_policy", &self.auth_failure_policy)
            .field("reconcile_snapshot_policy", &self.reconcile_snapshot_policy)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("allow_insecure_http", &self.allow_insecure_http)
            .field("allow_env_proxy", &self.allow_env_proxy)
            .field("has_http_client", &self.http_client.is_some())
            .field("has_header_factory", &self.header_factory.is_some())
            .field("static_header_count", &self.static_headers.len())
            .field("hook_count", &self.hooks.len())
            .finish_non_exhaustive()
    }
}

impl FlagshipClientConfig {
    /// Creates a fluent [`FlagshipClientConfigBuilder`] with required
    /// `account_id` and `app_id` identifiers.
    #[must_use]
    pub fn builder(
        account_id: impl Into<String>,
        app_id: impl Into<String>,
    ) -> FlagshipClientConfigBuilder {
        FlagshipClientConfigBuilder::new(account_id, app_id)
    }

    /// Creates a fluent [`FlagshipClientConfigBuilder`] targeting an explicit
    /// full OFREP bulk evaluation endpoint URL (for example, a custom Cloudflare
    /// Worker or API gateway fronting Flagship).
    #[must_use]
    pub fn builder_for_endpoint(endpoint: impl Into<String>) -> FlagshipClientConfigBuilder {
        FlagshipClientConfigBuilder::for_endpoint(endpoint)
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

    /// Returns the configured per-request HTTP timeout.
    #[must_use]
    pub const fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// Returns the configured TCP/TLS connect timeout.
    #[must_use]
    pub const fn connect_timeout(&self) -> Duration {
        self.connect_timeout
    }

    /// Returns the configured [`TimeoutPolicy`].
    #[must_use]
    pub const fn timeout_policy(&self) -> TimeoutPolicy {
        self.timeout_policy
    }

    /// Returns the configured bulk-fetch [`RetryPolicy`].
    #[must_use]
    pub const fn retry_policy(&self) -> RetryPolicy {
        self.retry_policy
    }

    /// Returns the configured SSE reconnect [`RetryPolicy`].
    #[must_use]
    pub const fn sse_retry_policy(&self) -> RetryPolicy {
        self.sse_retry_policy
    }

    /// Returns the configured fallback poll interval, if enabled.
    #[must_use]
    pub const fn poll_interval(&self) -> Option<Duration> {
        self.poll_interval
    }

    /// Alias for [`Self::poll_interval`], returning the configured fallback refresh interval.
    #[must_use]
    pub const fn refresh_interval(&self) -> Option<Duration> {
        self.poll_interval
    }

    /// Returns whether SSE real-time notifications are enabled.
    #[must_use]
    pub const fn enable_sse(&self) -> bool {
        self.enable_sse
    }

    /// Returns the fallback SSE inactivity timeout used when the server omits `inactivityDelaySec`.
    #[must_use]
    pub const fn sse_inactivity_timeout_fallback(&self) -> Duration {
        self.sse_inactivity_timeout_fallback
    }

    /// Returns the configured [`AuthFailurePolicy`] governing post-initialization
    /// bulk `401`/`403` escalation.
    #[must_use]
    pub const fn auth_failure_policy(&self) -> AuthFailurePolicy {
        self.auth_failure_policy
    }

    /// Returns the configured [`ReconcileSnapshotPolicy`] controlling snapshot
    /// clearing during static context reconciliation.
    #[must_use]
    pub const fn reconcile_snapshot_policy(&self) -> &ReconcileSnapshotPolicy {
        &self.reconcile_snapshot_policy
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

/// Fluent builder for [`FlagshipClientConfig`].
///
/// Defaults to SSE enabled, a 30-second fallback poll interval
/// ([`DEFAULT_CLIENT_POLL_INTERVAL`]), [`AuthFailurePolicy::default`]
/// (`Grace { min_consecutive_failures: 3, active_grace_period: 120s }`), and
/// [`ReconcileSnapshotPolicy::default`] (`ClearOnIdentityChange` on `targetingKey`).
///
/// Its [`fmt::Debug`] implementation redacts API tokens and header values.
pub struct FlagshipClientConfigBuilder {
    account_id: Option<String>,
    app_id: Option<String>,
    api_token: Option<Secret<String>>,
    base_url: Option<String>,
    endpoint: Option<String>,
    path_style: Option<ApiPathStyle>,
    request_timeout: Duration,
    connect_timeout: Duration,
    timeout_policy: TimeoutPolicy,
    retry_policy: RetryPolicy,
    sse_retry_policy: Option<RetryPolicy>,
    poll_interval: Option<Duration>,
    enable_sse: bool,
    sse_inactivity_timeout_fallback: Duration,
    auth_failure_policy: AuthFailurePolicy,
    reconcile_snapshot_policy: ReconcileSnapshotPolicy,
    max_body_bytes: usize,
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

impl fmt::Debug for FlagshipClientConfigBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlagshipClientConfigBuilder")
            .field("account_id", &self.account_id)
            .field("app_id", &self.app_id)
            .field("api_token", &self.api_token)
            .field("has_endpoint", &self.endpoint.is_some())
            .field("request_timeout", &self.request_timeout)
            .field("connect_timeout", &self.connect_timeout)
            .field("timeout_policy", &self.timeout_policy)
            .field("poll_interval", &self.poll_interval)
            .field("enable_sse", &self.enable_sse)
            .field(
                "sse_inactivity_timeout_fallback",
                &self.sse_inactivity_timeout_fallback,
            )
            .field("auth_failure_policy", &self.auth_failure_policy)
            .field("reconcile_snapshot_policy", &self.reconcile_snapshot_policy)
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

struct ValidatedClientEndpoint {
    account_id: Option<AccountId>,
    app_id: Option<AppId>,
    base_url: Url,
    endpoint: Option<Url>,
}

impl FlagshipClientConfigBuilder {
    fn empty() -> Self {
        Self {
            account_id: None,
            app_id: None,
            api_token: None,
            base_url: None,
            endpoint: None,
            path_style: None,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            timeout_policy: TimeoutPolicy::default(),
            retry_policy: RetryPolicy::default(),
            sse_retry_policy: None,
            poll_interval: Some(DEFAULT_CLIENT_POLL_INTERVAL),
            enable_sse: true,
            sse_inactivity_timeout_fallback: DEFAULT_SSE_INACTIVITY_TIMEOUT,
            auth_failure_policy: AuthFailurePolicy::default(),
            reconcile_snapshot_policy: ReconcileSnapshotPolicy::default(),
            max_body_bytes: MAX_DEFINITIONS_BODY_BYTES,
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

    /// Starts a new builder for `account_id` and `app_id` against [`DEFAULT_BASE_URL`]
    /// with SSE enabled and a 30-second fallback polling interval.
    #[must_use]
    pub fn new(account_id: impl Into<String>, app_id: impl Into<String>) -> Self {
        let mut builder = Self::empty();
        builder.account_id = Some(account_id.into());
        builder.app_id = Some(app_id.into());
        builder
    }

    /// Starts a new builder targeting an explicit full OFREP bulk evaluation URL
    /// (for example, a custom Cloudflare Worker or API gateway proxy).
    ///
    /// Note: SSE real-time streams connect to the server-advertised stream URL
    /// returned inside the OFREP bulk response body rather than the explicit bulk
    /// URL. Call [`Self::enable_sse`]`(false)` if all traffic must stay on the
    /// explicit proxy endpoint.
    #[must_use]
    pub fn for_endpoint(endpoint: impl Into<String>) -> Self {
        let mut builder = Self::empty();
        builder.endpoint = Some(endpoint.into());
        builder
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

    /// Overrides the resolved Flagship URL with an explicit full OFREP bulk
    /// evaluation endpoint URL (must use `https://` unless
    /// [`Self::allow_insecure_http`] is enabled, and must not contain query
    /// parameters or fragments).
    ///
    /// Cannot be combined with explicit [`Self::base_url`] or [`Self::path_style`].
    /// SSE real-time streams still connect to the server-advertised stream URL
    /// returned in the OFREP bulk response body; call [`Self::enable_sse`]`(false)`
    /// if all traffic must stay on the explicit proxy endpoint.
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

    /// Sets the per-request HTTP timeout (default 10s) and enables
    /// [`TimeoutPolicy::Duration`].
    #[must_use]
    pub const fn request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self.timeout_policy = TimeoutPolicy::Duration(timeout);
        self
    }

    /// Configures the SDK-level HTTP [`TimeoutPolicy`].
    ///
    /// [`TimeoutPolicy::Disabled`] is rejected by [`Self::build`] on
    /// [`FlagshipClientConfig`] because background polling and SSE-triggered
    /// refreshes have no outer caller `.await` deadline (use
    /// [`TimeoutPolicy::Duration`] to customize the per-request deadline).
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

    /// Sets the exponential backoff [`RetryPolicy`] for bulk fetches (also used
    /// as the default SSE reconnect policy unless [`Self::sse_retry_policy`] is set).
    #[must_use]
    pub const fn retry_policy(mut self, retry_policy: RetryPolicy) -> Self {
        self.retry_policy = retry_policy;
        self
    }

    /// Sets an independent exponential backoff [`RetryPolicy`] for SSE reconnects.
    #[must_use]
    pub const fn sse_retry_policy(mut self, retry_policy: RetryPolicy) -> Self {
        self.sse_retry_policy = Some(retry_policy);
        self
    }

    /// Configures the fallback poll interval used when SSE is disabled or
    /// unavailable (default `Some(30s)`). Pass `None` to disable fallback polling.
    ///
    /// Alias: [`Self::refresh_interval`].
    #[must_use]
    pub const fn poll_interval(mut self, interval: Option<Duration>) -> Self {
        self.poll_interval = interval;
        self
    }

    /// Configures the fallback refresh interval (alias for [`Self::poll_interval`]).
    #[must_use]
    pub const fn refresh_interval(self, interval: Option<Duration>) -> Self {
        self.poll_interval(interval)
    }

    /// Enables or disables SSE real-time notifications (default `true`).
    #[must_use]
    pub const fn enable_sse(mut self, enable: bool) -> Self {
        self.enable_sse = enable;
        self
    }

    /// Sets the fallback SSE inactivity timeout (default 120s), overridden by
    /// the server's `inactivityDelaySec` advertisement when provided.
    #[must_use]
    pub const fn sse_inactivity_timeout_fallback(mut self, timeout: Duration) -> Self {
        self.sse_inactivity_timeout_fallback = timeout;
        self
    }

    /// Configures how post-initialization bulk HTTP `401`/`403` responses
    /// escalate to [`ProviderStatus::Fatal`].
    ///
    /// Defaults to [`AuthFailurePolicy::Grace`] (`min_consecutive_failures: 3`,
    /// `active_grace_period: 120s`). Initial startup before the first snapshot
    /// always escalates immediately to [`ProviderStatus::Fatal`] (after a single
    /// transport retry if a dynamic [`HeaderFactory`] is configured). Calling
    /// [`FlagshipClientProvider::pause`] freezes the active grace timer until
    /// [`FlagshipClientProvider::resume`]; SSE `401`/`403` responses never count
    /// toward this policy.
    ///
    /// Passing [`AuthFailurePolicy::Grace`] with `min_consecutive_failures == 0`
    /// is rejected by [`Self::build`].
    #[must_use]
    pub const fn auth_failure_policy(mut self, policy: AuthFailurePolicy) -> Self {
        self.auth_failure_policy = policy;
        self
    }

    /// Configures whether [`FlagshipClientProvider`] clears its cached
    /// wait-free snapshot before reconciling static context changes.
    ///
    /// Defaults to [`ReconcileSnapshotPolicy::ClearOnIdentityChange`] comparing
    /// `targetingKey`.
    #[must_use]
    pub fn reconcile_snapshot_policy(mut self, policy: ReconcileSnapshotPolicy) -> Self {
        self.reconcile_snapshot_policy = policy;
        self
    }

    /// Convenience method that sets
    /// [`ReconcileSnapshotPolicy::ClearOnIdentityChange`] to compare
    /// `targetingKey` plus the given top-level custom `identity_keys` (for
    /// example `["tenant_id", "org_id"]`), overriding any prior
    /// [`Self::reconcile_snapshot_policy`] call.
    #[must_use]
    pub fn identity_keys(mut self, keys: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.reconcile_snapshot_policy = ReconcileSnapshotPolicy::clear_on_identity_keys(keys);
        self
    }

    /// Sets the hard maximum response body size in bytes (default and ceiling
    /// [`MAX_DEFINITIONS_BODY_BYTES`] = 32 MiB).
    #[must_use]
    pub const fn max_body_bytes(mut self, max_bytes: usize) -> Self {
        self.max_body_bytes = max_bytes;
        self
    }

    /// Permits plaintext `http://` endpoints (default `false`; intended only for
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
    /// configured `User-Agent` to the builder before calling `.build()`.
    ///
    /// # Proxy, SSE Security & Timeout Notes
    ///
    /// - **Proxies**: Proxy settings are owned by the caller-supplied builder
    ///   ([`Self::allow_env_proxy`] is not applied so explicit `.proxy(...)` rules
    ///   are preserved). Because `reqwest::Client::builder()` honors ambient
    ///   `HTTP(S)_PROXY` environment variables by default, call `.no_proxy()` on
    ///   the builder unless you want ambient or explicit proxy routing.
    /// - **Do not put credentials in `ClientBuilder::default_headers`**: `reqwest`
    ///   attaches `default_headers` to *every* request, including public
    ///   ticket-authenticated SSE stream connections, bypassing the SDK's SSE
    ///   credential stripping. Configure API auth via [`Self::api_token`],
    ///   [`Self::header_factory`], or [`Self::static_header`] instead.
    /// - **Do not set a client-level `.timeout(...)` when SSE is enabled**: a
    ///   client-wide `reqwest` timeout caps the entire lifetime of a streaming SSE
    ///   response and will force periodic disconnects/reconnects. Use
    ///   [`Self::request_timeout`] for buffered bulk requests instead.
    /// - Cannot be combined with [`Self::http_client`].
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
    /// # Security, SSE & Precedence Notes
    ///
    /// - **Redirects**: Always configure [`reqwest::redirect::Policy::none()`] on
    ///   the injected client so headers and single-use SSE tickets are never sent
    ///   to a redirect target on the wire. As defense-in-depth, the SDK also
    ///   rejects any response whose final URL differs from the requested URL.
    /// - **Proxies**: Configure `.no_proxy()` or explicit `.proxy(...)` on the
    ///   injected client; [`Self::allow_env_proxy`] applies only to the default
    ///   SDK-constructed client.
    /// - **Never place secrets in `default_headers`**: `reqwest` sends
    ///   `default_headers` on public ticket-authenticated SSE stream connections as
    ///   well as OFREP bulk requests. Pass credentials via [`Self::api_token`],
    ///   [`Self::header_factory`], or [`Self::static_header`] instead.
    /// - **Do not configure a client-level `.timeout(...)` when SSE is enabled**:
    ///   `reqwest`'s client timeout caps streaming SSE responses and forces
    ///   disconnects. Use [`Self::request_timeout`] instead.
    /// - **Precedence**: `.connect_timeout(...)` and `.allow_env_proxy(...)` apply
    ///   only to the default SDK-constructed client; the SDK still enforces HTTPS
    ///   scheme validation, response-body byte caps, URL-stripped error redaction,
    ///   `User-Agent` injection, and [`Self::request_timeout`].
    /// - Cannot be combined with [`Self::http_client_builder`].
    #[must_use]
    pub fn http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = Some(client);
        self
    }

    /// Injects a custom [`Clock`] for deterministic `Retry-After` and timer tests.
    #[cfg(test)]
    #[doc(hidden)]
    #[must_use]
    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Installs a dynamic per-request [`HeaderFactory`] (applied to OFREP bulk
    /// requests only; never invoked for public ticket-authenticated SSE streams).
    #[must_use]
    pub fn header_factory(mut self, factory: HeaderFactory) -> Self {
        self.header_factory = Some(factory);
        self
    }

    /// Appends a static custom HTTP header sent on outbound API requests.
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
        allow_insecure_http: bool,
    ) -> Result<ValidatedClientEndpoint, ClientConfigError> {
        let account_id = raw_account_id
            .map(AccountId::new)
            .transpose()
            .map_err(|err| ClientConfigError::new(err.to_string()))?;
        let app_id = raw_app_id
            .map(AppId::new)
            .transpose()
            .map_err(|err| ClientConfigError::new(err.to_string()))?;

        if let Some(raw_endpoint) = raw_endpoint {
            if raw_base_url.is_some() {
                return Err(ClientConfigError::new(
                    "endpoint cannot be combined with base_url",
                ));
            }
            if path_style.is_some() {
                return Err(ClientConfigError::new(
                    "endpoint cannot be combined with path_style",
                ));
            }
            let url = parse_base_url(raw_endpoint, allow_insecure_http)
                .map_err(|err| ClientConfigError::new(err.to_string()))?;
            return Ok(ValidatedClientEndpoint {
                account_id,
                app_id,
                base_url: url.clone(),
                endpoint: Some(url),
            });
        }

        if account_id.is_none() || app_id.is_none() {
            return Err(ClientConfigError::new(
                "account_id and app_id are required unless an explicit endpoint is configured",
            ));
        }
        let base_url = parse_base_url(
            raw_base_url.unwrap_or(DEFAULT_BASE_URL),
            allow_insecure_http,
        )
        .map_err(|err| ClientConfigError::new(err.to_string()))?;
        Ok(ValidatedClientEndpoint {
            account_id,
            app_id,
            base_url,
            endpoint: None,
        })
    }

    fn validate_options(&self) -> Result<(), ClientConfigError> {
        if matches!(self.timeout_policy, TimeoutPolicy::Disabled) {
            return Err(ClientConfigError::new(
                "TimeoutPolicy::Disabled is not supported on FlagshipClientConfig because background polling and SSE refreshes require bounded request deadlines",
            ));
        }
        if self.http_client.is_some() && self.http_client_builder.is_some() {
            return Err(ClientConfigError::new(
                "http_client and http_client_builder cannot both be configured",
            ));
        }
        if self.request_timeout.is_zero() {
            return Err(ClientConfigError::new(
                "request_timeout must be greater than zero",
            ));
        }
        if self.connect_timeout.is_zero() {
            return Err(ClientConfigError::new(
                "connect_timeout must be greater than zero",
            ));
        }
        if self.sse_inactivity_timeout_fallback.is_zero() {
            return Err(ClientConfigError::new(
                "sse_inactivity_timeout_fallback must be greater than zero",
            ));
        }
        if self.max_body_bytes == 0 || self.max_body_bytes > MAX_DEFINITIONS_BODY_BYTES {
            return Err(ClientConfigError::new(format!(
                "max_body_bytes must be between 1 and {MAX_DEFINITIONS_BODY_BYTES} bytes"
            )));
        }
        if let Some(interval) = self.poll_interval
            && interval.is_zero()
        {
            return Err(ClientConfigError::new(
                "poll_interval must be greater than zero when enabled (use None to disable)",
            ));
        }
        if matches!(
            self.auth_failure_policy,
            AuthFailurePolicy::Grace {
                min_consecutive_failures: 0,
                ..
            }
        ) {
            return Err(ClientConfigError::new(
                "auth_failure_policy min_consecutive_failures must be at least 1",
            ));
        }
        for (name, value) in &self.static_headers {
            validate_header_pair(name, value)
                .map_err(|err| ClientConfigError::new(err.to_string()))?;
        }
        if let Some(ua) = &self.user_agent {
            validate_header_pair("user-agent", ua)
                .map_err(|err| ClientConfigError::new(err.to_string()))?;
        }
        Ok(())
    }

    /// Validates all parameters and builds a [`FlagshipClientConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`ClientConfigError`] if identifiers, base URL, endpoint, scheme,
    /// timeouts, body caps, custom HTTP client builder, or headers are invalid.
    pub fn build(self) -> Result<FlagshipClientConfig, ClientConfigError> {
        self.validate_options()?;
        let ValidatedClientEndpoint {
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
            self.allow_insecure_http,
        )?;
        let sse_retry_policy = self.sse_retry_policy.unwrap_or(self.retry_policy);
        let http_client = if let Some(builder) = self.http_client_builder {
            Some(
                build_reqwest_client_from_builder(
                    builder,
                    self.connect_timeout,
                    self.user_agent.as_deref(),
                )
                .map_err(|e| ClientConfigError::new(e.to_string()))?,
            )
        } else {
            self.http_client
        };

        Ok(FlagshipClientConfig {
            account_id,
            app_id,
            api_token: self.api_token,
            base_url,
            endpoint,
            path_style: self.path_style.unwrap_or(ApiPathStyle::CloudflareClientV4),
            request_timeout: self.request_timeout,
            connect_timeout: self.connect_timeout,
            timeout_policy: self.timeout_policy,
            retry_policy: self.retry_policy,
            sse_retry_policy,
            poll_interval: self.poll_interval,
            enable_sse: self.enable_sse,
            sse_inactivity_timeout_fallback: self.sse_inactivity_timeout_fallback,
            auth_failure_policy: self.auth_failure_policy,
            reconcile_snapshot_policy: self.reconcile_snapshot_policy,
            max_body_bytes: self.max_body_bytes,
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

#[derive(Debug, Clone, PartialEq)]
struct SnapshotFlagSuccess {
    value: Option<Value>,
    variant: Option<Arc<str>>,
    reason: EvaluationReason,
    metadata: FlagMetadata,
}

#[derive(Debug, Clone, PartialEq)]
enum SnapshotFlagEntry {
    Success(SnapshotFlagSuccess),
    Error(EvaluationError),
}

/// Immutable bulk evaluation snapshot published atomically for wait-free reads.
#[derive(Clone)]
pub struct OfrepBulkSnapshot {
    flags: HashMap<String, SnapshotFlagEntry>,
    version: Option<ConfigVersion>,
}

impl fmt::Debug for OfrepBulkSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OfrepBulkSnapshot")
            .field("flag_count", &self.flags.len())
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

impl OfrepBulkSnapshot {
    fn from_payload(flags: Vec<OfrepFlagOutcome>, version: Option<ConfigVersion>) -> Self {
        let mut map = HashMap::with_capacity(flags.len());
        for outcome in flags {
            match outcome {
                OfrepFlagOutcome::Success(ok) => {
                    let entry = SnapshotFlagEntry::Success(SnapshotFlagSuccess {
                        value: ok.value,
                        variant: ok.variant.map(Arc::<str>::from),
                        reason: parse_reason_str(&ok.reason),
                        metadata: json_map_to_flag_metadata(&ok.metadata),
                    });
                    map.insert(ok.key, entry);
                }
                OfrepFlagOutcome::Error(err) => {
                    if let Some(key) = err.key.clone() {
                        let mapped = map_ofrep_flag_error(&key, &err);
                        map.insert(key, SnapshotFlagEntry::Error(mapped));
                    }
                }
            }
        }
        Self {
            flags: map,
            version,
        }
    }

    fn diff_keys(prev: Option<&Self>, next: &Self) -> Vec<String> {
        let Some(prev) = prev else {
            return Vec::new();
        };
        let mut changed = Vec::new();
        for (key, next_entry) in &next.flags {
            match prev.flags.get(key) {
                Some(prev_entry) if prev_entry == next_entry => {}
                _ => changed.push(key.clone()),
            }
        }
        for key in prev.flags.keys() {
            if !next.flags.contains_key(key) {
                changed.push(key.clone());
            }
        }
        changed.sort();
        changed
    }

    /// Returns the configuration version (`metadata.version`) of this snapshot, if present.
    #[must_use]
    pub const fn version(&self) -> Option<&ConfigVersion> {
        self.version.as_ref()
    }

    /// Returns the number of evaluated flag entries in this snapshot.
    #[must_use]
    pub fn len(&self) -> usize {
        self.flags.len()
    }

    /// Returns `true` if this snapshot contains no flag entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.flags.is_empty()
    }
}

#[derive(Clone)]
enum InitOutcome {
    Pending,
    Complete(Result<(), EvaluationError>),
}

enum InitDispatch {
    AlreadyInitialized,
    Reconcile {
        prev_context: EvaluationContext,
    },
    ReconcileWithNormalized {
        normalized: NormalizedContext,
        target_epoch: u64,
    },
    Wait(watch::Receiver<InitOutcome>),
}

#[derive(Default)]
struct ClientLifecycle {
    owner_tx: Option<mpsc::Sender<OwnerCommand>>,
    shut_down: bool,
    init_watch: Option<watch::Receiver<InitOutcome>>,
    last_error: Option<String>,
    current_context: Option<EvaluationContext>,
    committed_snapshot_context: Option<EvaluationContext>,
    latest_target_context: Option<EvaluationContext>,
    target_epoch: u64,
    registry_target_epoch: u64,
}

#[derive(Debug)]
struct PublishedClientState {
    status: ProviderStatus,
    /// Monotonic target epoch that produced `snapshot` (0 when `snapshot` is `None`).
    context_epoch: u64,
    snapshot: Option<Arc<OfrepBulkSnapshot>>,
}

struct ClientProviderInner {
    metadata: ProviderMetadata,
    endpoint: EndpointBase,
    request_options: RequestOptions,
    transport: HttpTransport,
    clock: Arc<dyn Clock>,
    retry_policy: RetryPolicy,
    sse_retry_policy: RetryPolicy,
    poll_interval: Option<Duration>,
    enable_sse: bool,
    allow_insecure_http: bool,
    sse_inactivity_timeout_fallback: Duration,
    auth_failure_policy: AuthFailurePolicy,
    reconcile_snapshot_policy: ReconcileSnapshotPolicy,
    static_headers: Vec<(String, String)>,
    published: ArcSwap<PublishedClientState>,
    required_context_epoch: AtomicU64,
    bound_registry_id: AtomicU64,
    registry_reconcile_depth: AtomicUsize,
    emitter: ProviderEventEmitter,
    hooks: Arc<[Arc<dyn Hook>]>,
    tracker: TaskTracker,
    pause_tx: watch::Sender<bool>,
    lifecycle: Mutex<ClientLifecycle>,
}

struct RegistryReconcileGuard {
    inner: Arc<ClientProviderInner>,
}

impl RegistryReconcileGuard {
    fn enter(inner: Arc<ClientProviderInner>) -> Self {
        inner
            .registry_reconcile_depth
            .fetch_add(1, Ordering::AcqRel);
        Self { inner }
    }
}

impl Drop for RegistryReconcileGuard {
    fn drop(&mut self) {
        self.inner
            .registry_reconcile_depth
            .fetch_sub(1, Ordering::AcqRel);
    }
}

impl ClientProviderInner {
    fn status(&self) -> ProviderStatus {
        self.published.load().status
    }

    fn store_published_locked(
        &self,
        _state: &mut ClientLifecycle,
        status: ProviderStatus,
        context_epoch: u64,
        snapshot: Option<Arc<OfrepBulkSnapshot>>,
    ) {
        self.published.store(Arc::new(PublishedClientState {
            status,
            context_epoch,
            snapshot,
        }));
    }

    fn set_status_locked(&self, state: &mut ClientLifecycle, status: ProviderStatus) {
        if status == ProviderStatus::Fatal {
            self.store_published_locked(state, ProviderStatus::Fatal, 0, None);
            state.current_context = None;
            state.committed_snapshot_context = None;
            return;
        }
        let current = self.published.load();
        if current.status == ProviderStatus::Fatal || current.status == status {
            return;
        }
        self.store_published_locked(
            state,
            status,
            current.context_epoch,
            current.snapshot.clone(),
        );
    }

    fn set_status(&self, status: ProviderStatus) {
        let mut guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.set_status_locked(&mut guard, status);
    }

    fn mark_fatal(&self) {
        let mut guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.store_published_locked(&mut guard, ProviderStatus::Fatal, 0, None);
        guard.current_context = None;
        guard.committed_snapshot_context = None;
    }

    fn set_last_error(&self, err: Option<String>) {
        let mut guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.last_error = err;
    }

    fn set_current_context(&self, ctx: Option<EvaluationContext>) {
        let mut guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.current_context = ctx;
    }

    fn has_live_snapshot(&self) -> bool {
        let published = self.published.load();
        if published.status == ProviderStatus::Fatal {
            return false;
        }
        let req = self.required_context_epoch.load(Ordering::Acquire);
        published.context_epoch >= req && published.snapshot.is_some()
    }

    fn clear_snapshot_for_epoch(&self, required_epoch: u64) {
        let mut guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let current_req = self.required_context_epoch.load(Ordering::Acquire);
        let next_req = current_req.max(required_epoch);
        if next_req > current_req {
            self.required_context_epoch
                .store(next_req, Ordering::Release);
        }
        let current = self.published.load();
        if current.snapshot.is_some() || current.context_epoch != 0 {
            self.store_published_locked(&mut guard, current.status, 0, None);
        }
        guard.current_context = None;
        guard.committed_snapshot_context = None;
    }

    fn record_target_and_clear_if_needed(
        &self,
        state: &mut ClientLifecycle,
        new_ctx: &EvaluationContext,
    ) -> (u64, bool) {
        state.latest_target_context = Some(new_ctx.clone());
        state.target_epoch = state.target_epoch.saturating_add(1);
        let new_epoch = state.target_epoch;
        let should_clear =
            self.should_clear_snapshot_for(state.committed_snapshot_context.as_ref(), new_ctx);
        let current = self.published.load();
        let had_snapshot = current.snapshot.is_some();
        if should_clear {
            self.required_context_epoch
                .store(new_epoch, Ordering::Release);
            if had_snapshot || current.context_epoch != 0 {
                self.store_published_locked(state, current.status, 0, None);
            }
            state.committed_snapshot_context = None;
            state.current_context = None;
            return (new_epoch, had_snapshot);
        }
        (new_epoch, false)
    }

    fn latest_target_epoch(&self) -> u64 {
        let guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.target_epoch
    }

    fn should_clear_snapshot_for(
        &self,
        committed: Option<&EvaluationContext>,
        new_ctx: &EvaluationContext,
    ) -> bool {
        match &self.reconcile_snapshot_policy {
            ReconcileSnapshotPolicy::AlwaysClear => true,
            ReconcileSnapshotPolicy::AlwaysKeep => false,
            ReconcileSnapshotPolicy::ClearOnIdentityChange { identity_keys } => {
                committed.is_none_or(|base| !identities_equal(base, new_ctx, identity_keys))
            }
        }
    }

    fn is_context_superseded(
        &self,
        fetched_context: &EvaluationContext,
        target_epoch: u64,
    ) -> bool {
        let guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let req_epoch = self.required_context_epoch.load(Ordering::Acquire);
        if target_epoch < req_epoch {
            return true;
        }
        guard
            .latest_target_context
            .as_ref()
            .is_some_and(|target| !contexts_identical(target, fetched_context))
    }

    /// Atomically verifies under `lifecycle` lock that `fetched_context` still
    /// matches `latest_target_context` and `target_epoch >= required_context_epoch`,
    /// and if so publishes `(status, target_epoch, Some(snapshot))` in one atomic
    /// `ArcSwap` store and records `committed_snapshot_context`.
    ///
    /// Returns `Some(changed_keys)` if published, or `None` if superseded.
    fn try_publish_snapshot_if_current(
        &self,
        fetched_context: &EvaluationContext,
        target_epoch: u64,
        snapshot: OfrepBulkSnapshot,
    ) -> Option<Vec<String>> {
        let mut guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.shut_down {
            return None;
        }
        let current = self.published.load();
        if current.status == ProviderStatus::Fatal {
            return None;
        }
        let req_epoch = self.required_context_epoch.load(Ordering::Acquire);
        if target_epoch < req_epoch {
            return None;
        }
        if guard
            .latest_target_context
            .as_ref()
            .is_some_and(|target| !contexts_identical(target, fetched_context))
        {
            return None;
        }
        let changed = OfrepBulkSnapshot::diff_keys(current.snapshot.as_deref(), &snapshot);
        self.store_published_locked(
            &mut guard,
            current.status,
            target_epoch,
            Some(Arc::new(snapshot)),
        );
        guard.committed_snapshot_context = Some(fetched_context.clone());
        guard.current_context = Some(fetched_context.clone());
        guard.last_error = None;
        Some(changed)
    }

    fn commit_not_modified_if_current(
        &self,
        fetched_context: &EvaluationContext,
        target_epoch: u64,
    ) -> bool {
        let mut guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.shut_down {
            return false;
        }
        let current = self.published.load();
        if current.status == ProviderStatus::Fatal || current.snapshot.is_none() {
            return false;
        }
        let req_epoch = self.required_context_epoch.load(Ordering::Acquire);
        if target_epoch < req_epoch {
            return false;
        }
        if guard
            .latest_target_context
            .as_ref()
            .is_some_and(|target| !contexts_identical(target, fetched_context))
        {
            return false;
        }
        if current.context_epoch < target_epoch {
            self.store_published_locked(
                &mut guard,
                current.status,
                target_epoch,
                current.snapshot.clone(),
            );
        }
        guard.committed_snapshot_context = Some(fetched_context.clone());
        guard.current_context = Some(fetched_context.clone());
        guard.last_error = None;
        true
    }

    fn emit_client_error(
        &self,
        error_code: EvaluationErrorCode,
        fatal: bool,
        error_message: Option<String>,
    ) {
        let mut details = EventDetails::new(Arc::clone(self.metadata.name_arc()));
        details.message = error_message;
        details.error_code = Some(error_code);
        let new_status = {
            let mut guard = self
                .lifecycle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if fatal {
                self.store_published_locked(&mut guard, ProviderStatus::Fatal, 0, None);
                guard.current_context = None;
                guard.committed_snapshot_context = None;
                ProviderStatus::Fatal
            } else {
                if self.published.load().status == ProviderStatus::Fatal {
                    return;
                }
                self.set_status_locked(&mut guard, ProviderStatus::Error);
                ProviderStatus::Error
            }
        };
        self.emitter
            .emit(Some(new_status), Some(ProviderEvent::Error), &details);
    }

    fn emit_client_status(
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
                ProviderEvent::Ready | ProviderEvent::ContextChanged => {
                    guard.last_error = None;
                    self.set_status_locked(&mut guard, ProviderStatus::Ready);
                    if let Some(ver) = version {
                        details = details.with_metadata("version", ver);
                    }
                    Some(ProviderStatus::Ready)
                }
                ProviderEvent::Stale => {
                    details.message = error_message;
                    self.set_status_locked(&mut guard, ProviderStatus::Stale);
                    Some(ProviderStatus::Stale)
                }
                ProviderEvent::Reconciling => {
                    self.set_status_locked(&mut guard, ProviderStatus::Reconciling);
                    Some(ProviderStatus::Reconciling)
                }
                ProviderEvent::Error => {
                    details.message = error_message;
                    if fatal {
                        details.error_code = Some(EvaluationErrorCode::ProviderFatal);
                        // Atomically mark Fatal and clear the snapshot in one swap so
                        // wait-free readers immediately observe ProviderFatal and never
                        // see a split window with stale data.
                        self.store_published_locked(&mut guard, ProviderStatus::Fatal, 0, None);
                        guard.current_context = None;
                        guard.committed_snapshot_context = None;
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
            }
        };

        self.emitter.emit(new_status, Some(event), &details);
    }
}

/// RAII subscription handle returned by [`FlagshipClientProvider::on_event`].
///
/// Automatically unregisters the event listener when dropped.
#[must_use = "dropping a ClientEventSubscription immediately unregisters the listener"]
pub struct ClientEventSubscription {
    inner: Arc<ClientProviderInner>,
    sink_id: SinkId,
    active: bool,
}

impl fmt::Debug for ClientEventSubscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientEventSubscription")
            .field("active", &self.active)
            .finish_non_exhaustive()
    }
}

impl ClientEventSubscription {
    /// Explicitly unregisters this event listener and consumes the subscription.
    pub fn unsubscribe(mut self) {
        if self.active {
            self.active = false;
            self.inner.emitter.detach(self.sink_id);
        }
    }
}

impl Drop for ClientEventSubscription {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            self.inner.emitter.detach(self.sink_id);
        }
    }
}

/// Production Cloudflare Flagship static-context (client-side) OpenFeature
/// provider backed by OFREP bulk evaluation (`POST /ofrep/v1/evaluate/flags`),
/// real-time SSE configuration streams with periodic fallback polling,
/// `pause`/`resume`, and wait-free atomic snapshot reads.
///
/// # Lifecycle, Events & Policies
///
/// - **`ConfigurationChanged` semantics**: emitted **only** when at least one
///   evaluated flag entry was added, removed, or modified compared to the
///   previously stored snapshot (`!flags_changed.is_empty()`), with sorted
///   changed flag keys in [`EventDetails::flags_changed`].
/// - **SSE & active polling fallback**: opens a single-use ticket-authenticated
///   SSE stream when advertised by Flagship and automatically falls back to
///   periodic polling (default 30s, [`DEFAULT_CLIENT_POLL_INTERVAL`]) when SSE
///   is disabled, unavailable, or rolled back (`403`).
/// - **Authentication failures ([`AuthFailurePolicy`])**: initial startup before
///   any snapshot has loaded fails immediately to [`ProviderStatus::Fatal`] on
///   `401`/`403` (after one jittered transport retry if a dynamic
///   [`HeaderFactory`] is configured). Post-initialization bulk `401`/`403`
///   responses follow [`FlagshipClientConfig::auth_failure_policy`] (default:
///   [`AuthFailurePolicy::Grace`] requiring 3 consecutive failures AND 120s of
///   unpaused elapsed time before escalating to [`ProviderStatus::Fatal`]).
///   During auth grace, SSE is immediately disconnected so an authorized stream
///   cannot outlive revocation, [`Self::pause`] freezes active elapsed grace
///   time until [`Self::resume`], and SSE `401`/`403` responses remain strictly
///   isolated from the bulk auth tracker.
/// - **Static context reconciliation ([`ReconcileSnapshotPolicy`])**: concurrent
///   [`Self::on_context_changed`] calls coalesce without overlapping fetches or
///   publishing superseded intermediate snapshots. By default
///   ([`ReconcileSnapshotPolicy::ClearOnIdentityChange`]), switching
///   `targetingKey` (or any configured custom `identity_keys`) clears the cached
///   snapshot immediately so wait-free readers observe
///   [`EvaluationErrorCode::ProviderNotReady`] (and return defaults) until the
///   new identity's snapshot loads, whereas same-identity attribute updates keep
///   the cached snapshot. Configure [`ReconcileSnapshotPolicy::AlwaysKeep`] or
///   [`ReconcileSnapshotPolicy::AlwaysClear`] to override.
///
/// Dropping a [`FlagshipClientProvider`] without calling [`Self::shutdown`]
/// cancels its background tasks automatically so tasks and SSE
/// sockets never leak. Share across tasks by wrapping in
/// `Arc<FlagshipClientProvider>`.
pub struct FlagshipClientProvider {
    inner: Arc<ClientProviderInner>,
}

impl fmt::Debug for FlagshipClientProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlagshipClientProvider")
            .field("metadata", &self.inner.metadata)
            .field("status", &self.status())
            .field("snapshot_version", &self.snapshot_version())
            .field("active_tasks", &self.active_task_count())
            .field("hook_count", &self.inner.hooks.len())
            .finish_non_exhaustive()
    }
}

impl Drop for FlagshipClientProvider {
    fn drop(&mut self) {
        // Cancel all background tasks (owner loop, active SSE stream, timers,
        // and in-flight bulk fetches) so callers who omit `shutdown().await`
        // never leak tasks or open sockets.
        self.inner.tracker.close();
        self.inner.tracker.cancel();
    }
}

fn resolve_client_endpoint(
    explicit: Option<Url>,
    base_url: Url,
    account_id: Option<AccountId>,
    app_id: Option<AppId>,
    path_style: ApiPathStyle,
) -> Result<EndpointBase, ClientConfigError> {
    if let Some(explicit_url) = explicit {
        return Ok(EndpointBase::explicit(explicit_url, account_id));
    }
    let account_id = account_id.ok_or_else(|| {
        ClientConfigError::new("account_id is required without explicit endpoint")
    })?;
    let app_id = app_id
        .ok_or_else(|| ClientConfigError::new("app_id is required without explicit endpoint"))?;
    Ok(EndpointBase::new(base_url, account_id, app_id).with_path_style(path_style))
}

impl FlagshipClientProvider {
    /// Constructs a new [`FlagshipClientProvider`] from a validated [`FlagshipClientConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`ClientConfigError`] if initializing the underlying HTTP transport fails.
    pub fn new(config: FlagshipClientConfig) -> Result<Self, ClientConfigError> {
        let transport_config = HttpTransportConfig {
            request_timeout: config.request_timeout,
            connect_timeout: config.connect_timeout,
            retry_policy: config.retry_policy,
            max_body_bytes: config.max_body_bytes,
            allow_insecure_http: config.allow_insecure_http,
            user_agent: config.user_agent.clone(),
        };

        #[cfg(test)]
        let mut transport = if let Some(backend) = config.mock_transport {
            HttpTransport::with_mock_backend(
                transport_config,
                Arc::clone(&config.clock),
                config.header_factory,
                backend,
            )
            .map_err(|err| ClientConfigError::new(err.to_string()))?
        } else {
            HttpTransport::new_with_client_and_options(
                transport_config,
                config.request_timeout,
                false,
                config.allow_env_proxy,
                config.http_client,
                Arc::clone(&config.clock),
                config.header_factory,
            )
            .map_err(|err| ClientConfigError::new(err.to_string()))?
        };
        #[cfg(not(test))]
        let transport = HttpTransport::new_with_client_and_options(
            transport_config,
            config.request_timeout,
            false,
            config.allow_env_proxy,
            config.http_client,
            Arc::clone(&config.clock),
            config.header_factory,
        )
        .map_err(|err| ClientConfigError::new(err.to_string()))?;

        #[cfg(test)]
        if let Some(seed) = config.jitter_seed {
            transport = transport.with_jitter_seed(seed);
        }

        let endpoint = resolve_client_endpoint(
            config.endpoint,
            config.base_url,
            config.account_id,
            config.app_id,
            config.path_style,
        )?;

        let request_options = RequestOptions {
            auth_token: config.api_token,
            static_headers: config.static_headers.clone(),
            dynamic_headers: Vec::new(),
            user_agent: config.user_agent,
        };

        let (pause_tx, _) = watch::channel(false);

        Ok(Self {
            inner: Arc::new(ClientProviderInner {
                metadata: ProviderMetadata::new(CLIENT_PROVIDER_NAME),
                endpoint,
                request_options,
                transport,
                clock: config.clock,
                retry_policy: config.retry_policy,
                sse_retry_policy: config.sse_retry_policy,
                poll_interval: config.poll_interval,
                enable_sse: config.enable_sse,
                allow_insecure_http: config.allow_insecure_http,
                sse_inactivity_timeout_fallback: config.sse_inactivity_timeout_fallback,
                auth_failure_policy: config.auth_failure_policy,
                reconcile_snapshot_policy: config.reconcile_snapshot_policy,
                static_headers: config.static_headers,
                published: ArcSwap::from_pointee(PublishedClientState {
                    status: ProviderStatus::NotReady,
                    context_epoch: 0,
                    snapshot: None,
                }),
                required_context_epoch: AtomicU64::new(0),
                bound_registry_id: AtomicU64::new(0),
                registry_reconcile_depth: AtomicUsize::new(0),
                emitter: ProviderEventEmitter::new(),
                hooks: Arc::from(config.hooks),
                tracker: TaskTracker::new(),
                pause_tx,
                lifecycle: Mutex::new(ClientLifecycle::default()),
            }),
        })
    }

    /// Returns this provider's immutable [`ProviderMetadata`] (`"cloudflare-flagship-client"`).
    #[must_use]
    pub fn metadata(&self) -> &ProviderMetadata {
        &self.inner.metadata
    }

    /// Returns any provider-scoped OpenFeature [`Hook`]s attached to this provider.
    #[must_use]
    pub fn hooks(&self) -> &[Arc<dyn Hook>] {
        &self.inner.hooks
    }

    /// Returns the provider's current lifecycle [`ProviderStatus`].
    #[must_use]
    pub fn status(&self) -> ProviderStatus {
        self.inner.status()
    }

    /// Returns the currently loaded [`OfrepBulkSnapshot`], if available and valid
    /// for the current context epoch.
    #[must_use]
    #[allow(dead_code)]
    pub(crate) fn snapshot(&self) -> Option<Arc<OfrepBulkSnapshot>> {
        let published = self.inner.published.load();
        if published.status == ProviderStatus::Fatal {
            return None;
        }
        let req = self.inner.required_context_epoch.load(Ordering::Acquire);
        if published.context_epoch < req {
            return None;
        }
        published.snapshot.clone()
    }

    /// Returns the currently loaded snapshot's [`ConfigVersion`], if available.
    #[must_use]
    pub fn snapshot_version(&self) -> Option<ConfigVersion> {
        let published = self.inner.published.load();
        if published.status == ProviderStatus::Fatal {
            return None;
        }
        let req = self.inner.required_context_epoch.load(Ordering::Acquire);
        if published.context_epoch < req {
            return None;
        }
        published
            .snapshot
            .as_ref()
            .and_then(|snap| snap.version.clone())
    }

    /// Returns the most recent sanitized refresh or stream error message, if any.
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

    /// Returns a cloned handle to this provider's internal [`TaskTracker`] for
    /// crate-internal lifecycle diagnostics and tests.
    #[must_use]
    #[allow(dead_code)]
    pub(crate) fn task_tracker(&self) -> TaskTracker {
        self.inner.tracker.clone()
    }

    /// Subscribes a listener to provider lifecycle status, configuration-change,
    /// and context-change events, returning an RAII [`ClientEventSubscription`].
    ///
    /// - [`ProviderEvent::ConfigurationChanged`] fires **only** when
    ///   `!details.flags_changed.is_empty()` with sorted changed flag keys.
    /// - [`ProviderEvent::Stale`] fires on transient refresh failures (or
    ///   post-init `401`/`403` during [`AuthFailurePolicy::Grace`]) when a
    ///   snapshot is loaded; when the snapshot was cleared under
    ///   [`ReconcileSnapshotPolicy`], failures emit non-fatal
    ///   [`ProviderEvent::Error`] (`EvaluationErrorCode::General`) instead.
    /// - [`ProviderEvent::Error`] with `error_code: Some(EvaluationErrorCode::ProviderFatal)`
    ///   fires only on initial `401`/`403` or once [`AuthFailurePolicy`] escalates
    ///   to [`ProviderStatus::Fatal`].
    pub fn on_event(
        &self,
        callback: impl Fn(Option<ProviderStatus>, Option<ProviderEvent>, EventDetails)
        + Send
        + Sync
        + 'static,
    ) -> ClientEventSubscription {
        let sink_id = self.inner.emitter.attach(Arc::new(callback));
        ClientEventSubscription {
            inner: Arc::clone(&self.inner),
            sink_id,
            active: true,
        }
    }

    pub(crate) fn attach_sink(&self, callback: EventSinkFn) -> SinkId {
        self.inner.emitter.attach(callback)
    }

    pub(crate) fn detach_sink(&self, id: SinkId) {
        self.inner.emitter.detach(id);
    }

    pub(crate) fn try_claim_binding(&self, binding_token: u64) -> Result<(), EvaluationError> {
        if binding_token == 0 {
            return Err(EvaluationError::invalid_context(
                "internal error: zero binding token",
            ));
        }
        let state = self
            .inner
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let published = self.inner.published.load();
        if !state.shut_down
            && (state.owner_tx.is_some()
                || published.snapshot.is_some()
                || published.status != ProviderStatus::NotReady)
        {
            return Err(EvaluationError::invalid_context(
                "FlagshipClientProvider is already initialized for another context and cannot be \
                 bound to a new registry",
            ));
        }
        self.inner
            .bound_registry_id
            .compare_exchange(0, binding_token, Ordering::SeqCst, Ordering::SeqCst)
            .map(|_| ())
            .map_err(|_| {
                EvaluationError::invalid_context(
                    "FlagshipClientProvider is already bound to another OpenFeature registry or \
                     domain; construct one provider per domain/registry",
                )
            })
    }

    pub(crate) fn release_binding(&self, binding_token: u64) {
        let _ = self.inner.bound_registry_id.compare_exchange(
            binding_token,
            0,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }

    /// Synchronously notifies this provider that a newer static context target
    /// (`new_ctx`) has been committed in [`ProviderRegistry`](crate::openfeature::registry::ProviderRegistry)
    /// while an initialization or reconciliation may already be in flight.
    ///
    /// Atomically updates `latest_target_context` / `target_epoch` (preventing
    /// any superseded in-flight response from publishing its obsolete snapshot
    /// or emitting `Ready`) and immediately clears `published.snapshot` (while
    /// advancing `required_context_epoch`) when [`ReconcileSnapshotPolicy`]
    /// requires clearing against the committed snapshot context.
    ///
    /// Returns `true` if this notification cleared a live cached snapshot.
    ///
    /// Ignores out-of-order notifications with an older `registry_epoch` so an
    /// earlier target can never supersede a newer caller.
    pub(crate) fn notify_context_superseded(
        &self,
        new_ctx: &EvaluationContext,
        registry_epoch: u64,
    ) -> bool {
        let mut state = self
            .inner
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.shut_down || self.inner.status() == ProviderStatus::Fatal {
            return false;
        }
        if registry_epoch < state.registry_target_epoch {
            return false;
        }
        state.registry_target_epoch = registry_epoch;
        let (_target_epoch, cleared) = self
            .inner
            .record_target_and_clear_if_needed(&mut state, new_ctx);
        cleared
    }

    pub(crate) fn is_registry_epoch_superseded(&self, pass_epoch: u64) -> bool {
        let state = self
            .inner
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.registry_target_epoch > pass_epoch
    }

    pub(crate) fn has_live_snapshot(&self) -> bool {
        self.inner.has_live_snapshot()
    }

    pub(crate) fn is_registry_reconcile_active(&self) -> bool {
        self.inner.registry_reconcile_depth.load(Ordering::Acquire) > 0
    }

    pub(crate) fn can_reconcile_after_init_error(&self) -> bool {
        let state = self
            .inner
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        !state.shut_down
            && self.inner.status() != ProviderStatus::Fatal
            && state.init_watch.is_none()
            && state.owner_tx.is_some()
    }

    pub(crate) async fn on_context_changed_from_registry(
        &self,
        old: &EvaluationContext,
        new: &EvaluationContext,
        registry_epoch: u64,
    ) -> Result<(), EvaluationError> {
        let _guard = RegistryReconcileGuard::enter(Arc::clone(&self.inner));
        let pre_recorded_epoch = {
            let mut state = self
                .inner
                .lifecycle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if registry_epoch < state.registry_target_epoch {
                return Ok(());
            }
            if state
                .latest_target_context
                .as_ref()
                .is_some_and(|target| !contexts_identical(target, new))
            {
                // A newer context has already superseded `new` before this
                // pass started; return Ok so the registry driver immediately
                // advances to the latest RunningDirty target.
                return Ok(());
            }
            if state.latest_target_context.is_none() {
                state.registry_target_epoch = state.registry_target_epoch.max(registry_epoch);
                self.inner
                    .record_target_and_clear_if_needed(&mut state, new)
                    .0
            } else {
                state.registry_target_epoch = state.registry_target_epoch.max(registry_epoch);
                state.target_epoch
            }
        };
        self.reconcile_context_inner(old, new, Some(pre_recorded_epoch))
            .await
    }

    #[allow(clippy::too_many_lines)]
    fn begin_initialize(
        &self,
        initial_context: &EvaluationContext,
        normalized: NormalizedContext,
    ) -> Result<InitDispatch, EvaluationError> {
        let mut state = self
            .inner
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.shut_down {
            return Err(EvaluationError::general("provider has been shut down"));
        }
        if matches!(
            self.inner.status(),
            ProviderStatus::Ready | ProviderStatus::Stale
        ) {
            if state
                .current_context
                .as_ref()
                .is_some_and(|cur| contexts_identical(cur, initial_context))
                && state
                    .latest_target_context
                    .as_ref()
                    .is_none_or(|target| contexts_identical(target, initial_context))
            {
                return Ok(InitDispatch::AlreadyInitialized);
            }
            let prev_context = state.current_context.clone().unwrap_or_default();
            return Ok(InitDispatch::Reconcile { prev_context });
        }
        if self.inner.status() == ProviderStatus::Fatal {
            let msg = state
                .last_error
                .clone()
                .unwrap_or_else(|| "client provider is in fatal error state".to_owned());
            return Err(EvaluationError::provider_fatal(msg));
        }
        if let Some(rx) = &state.init_watch {
            if state
                .latest_target_context
                .as_ref()
                .is_some_and(|target| contexts_identical(target, initial_context))
            {
                return Ok(InitDispatch::Wait(rx.clone()));
            }
            // Concurrent `initialize(Bob)` while `initialize(Alice)` is still
            // in flight: record Bob as the latest target so Alice's completing
            // fetch cannot publish Alice or emit Ready, then reconcile to Bob.
            let (target_epoch, _) = self
                .inner
                .record_target_and_clear_if_needed(&mut state, initial_context);
            return Ok(InitDispatch::ReconcileWithNormalized {
                normalized,
                target_epoch,
            });
        }
        if state.owner_tx.is_some() {
            if state
                .latest_target_context
                .as_ref()
                .is_some_and(|target| !contexts_identical(target, initial_context))
            {
                let (target_epoch, _) = self
                    .inner
                    .record_target_and_clear_if_needed(&mut state, initial_context);
                return Ok(InitDispatch::ReconcileWithNormalized {
                    normalized,
                    target_epoch,
                });
            }
            let msg = state
                .last_error
                .clone()
                .unwrap_or_else(|| "provider initialization is retrying".to_owned());
            return Err(EvaluationError::provider_not_ready(msg));
        }

        let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let (init_tx, init_rx) = watch::channel(InitOutcome::Pending);
        let pause_rx = self.inner.pause_tx.subscribe();
        state.owner_tx = Some(cmd_tx);
        state.init_watch = Some(init_rx.clone());
        state.current_context = Some(initial_context.clone());
        if state.latest_target_context.is_none() {
            state.latest_target_context = Some(initial_context.clone());
            state.target_epoch = state.target_epoch.saturating_add(1);
        }
        let initial_target_epoch = state.target_epoch;
        drop(state);

        let spawn_res = self.inner.tracker.spawn(run_client_stream_owner(
            Arc::clone(&self.inner),
            initial_context.clone(),
            normalized,
            initial_target_epoch,
            pause_rx,
            cmd_rx,
            init_tx,
        ));

        match spawn_res {
            Ok(_handle) => Ok(InitDispatch::Wait(init_rx)),
            Err(err) => {
                let mut guard = self
                    .inner
                    .lifecycle
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                guard.owner_tx = None;
                guard.init_watch = None;
                guard.current_context = None;
                drop(guard);
                Err(map_runtime_error(err))
            }
        }
    }

    /// Initializes the provider by spawning the single-writer owner task,
    /// performing the initial OFREP bulk evaluation for `initial_context`,
    /// publishing the snapshot atomically for wait-free reads, emitting
    /// [`ProviderEvent::Ready`], and connecting SSE (or scheduling fallback
    /// polling when SSE is disabled/unavailable).
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if `initial_context` fails validation, the
    /// provider has been shut down, no Tokio runtime is active, or the initial
    /// bulk evaluation fails.
    pub async fn initialize(
        &self,
        initial_context: &EvaluationContext,
    ) -> Result<(), EvaluationError> {
        let normalized = normalize_context(initial_context)
            .map_err(|err| EvaluationError::invalid_context(err.to_string()))?;

        let mut rx = match self.begin_initialize(initial_context, normalized)? {
            InitDispatch::AlreadyInitialized => return Ok(()),
            InitDispatch::Reconcile { prev_context } => {
                return self
                    .on_context_changed(&prev_context, initial_context)
                    .await;
            }
            InitDispatch::ReconcileWithNormalized {
                normalized,
                target_epoch,
            } => {
                return self
                    .send_valid_context_changed(initial_context, normalized, Some(target_epoch))
                    .await;
            }
            InitDispatch::Wait(rx) => rx,
        };

        loop {
            let current = rx.borrow().clone();
            match current {
                InitOutcome::Pending => {
                    if rx.changed().await.is_err() {
                        if self.inner.status() == ProviderStatus::Fatal {
                            return Err(EvaluationError::provider_fatal(
                                self.last_error().unwrap_or_else(|| {
                                    "client provider is in fatal error state".to_owned()
                                }),
                            ));
                        }
                        return Err(EvaluationError::provider_not_ready(
                            "provider initialization ended before completing",
                        ));
                    }
                }
                InitOutcome::Complete(result) => return result,
            }
        }
    }

    /// Reconciles a static [`EvaluationContext`] change against Flagship's
    /// OFREP bulk endpoint, awaiting until reconciliation settles and atomically
    /// publishes the updated snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if `new` fails context validation, the
    /// provider is uninitialized, fatal, or shut down, or the bulk fetch fails.
    pub async fn on_context_changed(
        &self,
        old: &EvaluationContext,
        new: &EvaluationContext,
    ) -> Result<(), EvaluationError> {
        self.reconcile_context_inner(old, new, None).await
    }

    async fn reconcile_context_inner(
        &self,
        _old: &EvaluationContext,
        new: &EvaluationContext,
        pre_recorded_epoch: Option<u64>,
    ) -> Result<(), EvaluationError> {
        match normalize_context(new) {
            Ok(normalized) => {
                self.send_valid_context_changed(new, normalized, pre_recorded_epoch)
                    .await
            }
            Err(err) => {
                let invalid_err = EvaluationError::invalid_context(err.to_string());
                let (cmd_tx, target_epoch) = {
                    let mut state = self
                        .inner
                        .lifecycle
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if state.shut_down || self.inner.status() == ProviderStatus::Fatal {
                        return Err(invalid_err);
                    }
                    let target_epoch = if let Some(epoch) = pre_recorded_epoch {
                        if epoch < state.target_epoch {
                            return Err(invalid_err);
                        }
                        epoch
                    } else {
                        self.inner
                            .record_target_and_clear_if_needed(&mut state, new)
                            .0
                    };
                    (state.owner_tx.clone(), target_epoch)
                };

                let Some(tx) = cmd_tx else {
                    return Err(invalid_err);
                };

                let (reply_tx, reply_rx) = oneshot::channel();
                if tx
                    .send(OwnerCommand::ContextInvalidated {
                        target_epoch,
                        raw_context: new.clone(),
                        error: invalid_err.clone(),
                        reply: reply_tx,
                    })
                    .await
                    .is_err()
                {
                    return Err(invalid_err);
                }

                reply_rx.await.unwrap_or(Err(invalid_err))
            }
        }
    }

    async fn send_valid_context_changed(
        &self,
        new: &EvaluationContext,
        normalized: NormalizedContext,
        pre_recorded_epoch: Option<u64>,
    ) -> Result<(), EvaluationError> {
        let (cmd_tx, target_epoch) = {
            let mut state = self
                .inner
                .lifecycle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.shut_down {
                return Err(EvaluationError::general("provider has been shut down"));
            }
            if self.inner.status() == ProviderStatus::Fatal {
                let msg = state
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "client provider is in fatal error state".to_owned());
                return Err(EvaluationError::provider_fatal(msg));
            }
            let target_epoch = if let Some(epoch) = pre_recorded_epoch {
                if epoch < state.target_epoch {
                    return Ok(());
                }
                epoch
            } else {
                self.inner
                    .record_target_and_clear_if_needed(&mut state, new)
                    .0
            };
            (state.owner_tx.clone(), target_epoch)
        };

        let Some(tx) = cmd_tx else {
            return Err(EvaluationError::provider_not_ready(
                "client provider has not been initialized",
            ));
        };

        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(OwnerCommand::ContextChanged {
            target_epoch,
            raw_context: new.clone(),
            context: normalized,
            reply: reply_tx,
        })
        .await
        .map_err(|_| {
            if self.inner.status() == ProviderStatus::Fatal {
                EvaluationError::provider_fatal(
                    self.last_error()
                        .unwrap_or_else(|| "client provider is in fatal error state".to_owned()),
                )
            } else {
                EvaluationError::general("client provider owner task is no longer running")
            }
        })?;

        reply_rx.await.unwrap_or_else(|_| {
            if self.inner.status() == ProviderStatus::Fatal {
                Err(EvaluationError::provider_fatal(
                    self.last_error()
                        .unwrap_or_else(|| "client provider is in fatal error state".to_owned()),
                ))
            } else {
                Err(EvaluationError::general(
                    "context reconciliation interrupted before settling",
                ))
            }
        })
    }

    /// Losslessly pauses background SSE streaming and fallback polling cleanly
    /// without entering an error state.
    ///
    /// Backed by a `tokio::sync::watch<bool>` signal so rapid `pause()` /
    /// `resume()` toggles coalesce cleanly to the latest desired state and can
    /// never be dropped under command-channel load.
    ///
    /// # Behavior While Paused
    ///
    /// - Cached flag values remain readable with zero I/O while paused.
    /// - If [`Self::on_context_changed`] is called while paused — or if an
    ///   in-flight context reconciliation is superseded by a newer context
    ///   change while paused — network reconciliation is deferred until
    ///   [`Self::resume`] and any pending reconcile waiters settle cleanly
    ///   without hanging:
    ///   - When [`ReconcileSnapshotPolicy`] keeps the cached snapshot (for
    ///     example a same-identity attribute change under
    ///     [`ReconcileSnapshotPolicy::ClearOnIdentityChange`], or
    ///     [`ReconcileSnapshotPolicy::AlwaysKeep`]), the provider transitions to
    ///     [`ProviderStatus::Stale`] (emitting [`ProviderEvent::Stale`] with
    ///     `"context change deferred while paused"`) so readers and listeners
    ///     know the cached snapshot reflects the prior context.
    ///   - When [`ReconcileSnapshotPolicy`] clears the cached snapshot (for
    ///     example an identity change under
    ///     [`ReconcileSnapshotPolicy::ClearOnIdentityChange`], or
    ///     [`ReconcileSnapshotPolicy::AlwaysClear`]), the snapshot is cleared
    ///     immediately and the provider settles to [`ProviderStatus::NotReady`]
    ///     (or preserves [`ProviderStatus::Error`] if already in an error state
    ///     without a snapshot) until [`Self::resume`] loads the new context's
    ///     snapshot.
    pub fn pause(&self) {
        self.inner.pause_tx.send_if_modified(|paused| {
            let changed = !*paused;
            *paused = true;
            changed
        });
    }

    /// Losslessly resumes background refreshes, deferred context reconciliation,
    /// and SSE reconnection after [`Self::pause`].
    ///
    /// When a deferred context change completes after resuming, the provider
    /// atomically publishes the new snapshot and emits [`ProviderEvent::Ready`]
    /// (plus [`ProviderEvent::ConfigurationChanged`] with `flags_changed` when
    /// evaluated flag entries changed).
    pub fn resume(&self) {
        self.inner.pause_tx.send_if_modified(|paused| {
            let changed = *paused;
            *paused = false;
            changed
        });
    }

    /// Permanently shuts down the provider: gracefully stops the owner task,
    /// disconnects any active SSE stream, cancels all timers, awaits task
    /// completion, clears the cached snapshot, and resets status to
    /// [`ProviderStatus::NotReady`].
    ///
    /// Shutdown is **permanent** (`shut_down = true`): a shut-down
    /// [`FlagshipClientProvider`] cannot be re-initialized or reused. Construct
    /// a new [`FlagshipClientProvider`] instead.
    pub async fn shutdown(&self) {
        let cmd_tx = {
            let mut state = self
                .inner
                .lifecycle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.shut_down = true;
            state.current_context = None;
            state.committed_snapshot_context = None;
            state.latest_target_context = None;
            state.owner_tx.take()
        };

        if let Some(tx) = cmd_tx {
            let (reply_tx, reply_rx) = oneshot::channel();
            if tx
                .send(OwnerCommand::Shutdown { reply: reply_tx })
                .await
                .is_ok()
            {
                let _ = clock::timeout(Duration::from_secs(2), reply_rx).await;
            }
        }

        self.inner.tracker.close_and_wait().await;
        {
            let mut state = self
                .inner
                .lifecycle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.inner
                .store_published_locked(&mut state, ProviderStatus::NotReady, 0, None);
        }
    }

    // ------------------------------------------------------------------------
    // Wait-free synchronous evaluation API (zero locks, zero .await, zero I/O)
    // ------------------------------------------------------------------------

    /// Synchronously resolves a boolean flag from the wait-free OFREP bulk snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if no snapshot is loaded, the flag is missing
    /// or disabled without a value, the flag failed on the server, or its type
    /// does not match `bool`.
    pub fn resolve_bool_sync(
        &self,
        flag_key: &str,
    ) -> Result<ResolutionDetails<bool>, EvaluationError> {
        self.resolve_typed(flag_key, None, "boolean", Value::as_bool)
    }

    /// Synchronously resolves a 64-bit integer flag from the wait-free OFREP bulk snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] on missing snapshot, missing/disabled flag,
    /// per-flag error, or type mismatch.
    pub fn resolve_int_sync(
        &self,
        flag_key: &str,
    ) -> Result<ResolutionDetails<i64>, EvaluationError> {
        self.resolve_typed(flag_key, None, "integer", Value::as_i64)
    }

    /// Synchronously resolves a 64-bit floating-point flag from the wait-free OFREP bulk snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] on missing snapshot, missing/disabled flag,
    /// per-flag error, or type mismatch.
    pub fn resolve_float_sync(
        &self,
        flag_key: &str,
    ) -> Result<ResolutionDetails<f64>, EvaluationError> {
        self.resolve_typed(flag_key, None, "float", |v| {
            v.as_f64().filter(|f| f.is_finite())
        })
    }

    /// Synchronously resolves a string flag from the wait-free OFREP bulk snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] on missing snapshot, missing/disabled flag,
    /// per-flag error, or type mismatch.
    pub fn resolve_string_sync(
        &self,
        flag_key: &str,
    ) -> Result<ResolutionDetails<String>, EvaluationError> {
        self.resolve_typed(flag_key, None, "string", |v| v.as_str().map(str::to_owned))
    }

    /// Synchronously resolves a dynamic [`Value`] flag from the wait-free OFREP bulk snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] on missing snapshot, missing flag, or per-flag error.
    pub fn resolve_value_sync(
        &self,
        flag_key: &str,
    ) -> Result<ResolutionDetails<Value>, EvaluationError> {
        self.resolve_typed(flag_key, Some(Value::Null), "value", |v| Some(v.clone()))
    }

    // ---- Internal OpenFeature `ProviderKind` fast-path adapters ----

    #[inline]
    pub(crate) fn resolve_bool_fast(&self, flag_key: &str, default: bool) -> bool {
        let published = self.inner.published.load();
        if published.status == ProviderStatus::Fatal {
            return default;
        }
        let req = self.inner.required_context_epoch.load(Ordering::Acquire);
        if published.context_epoch < req {
            return default;
        }
        let Some(snapshot) = published.snapshot.as_deref() else {
            return default;
        };
        match snapshot.flags.get(flag_key) {
            Some(SnapshotFlagEntry::Success(ok)) => {
                if ok.reason == EvaluationReason::Disabled {
                    return default;
                }
                ok.value
                    .as_ref()
                    .and_then(Value::as_bool)
                    .unwrap_or(default)
            }
            _ => default,
        }
    }

    #[inline]
    pub(crate) fn resolve_int_fast(&self, flag_key: &str, default: i64) -> i64 {
        let published = self.inner.published.load();
        if published.status == ProviderStatus::Fatal {
            return default;
        }
        let req = self.inner.required_context_epoch.load(Ordering::Acquire);
        if published.context_epoch < req {
            return default;
        }
        let Some(snapshot) = published.snapshot.as_deref() else {
            return default;
        };
        match snapshot.flags.get(flag_key) {
            Some(SnapshotFlagEntry::Success(ok)) => {
                if ok.reason == EvaluationReason::Disabled {
                    return default;
                }
                ok.value.as_ref().and_then(Value::as_i64).unwrap_or(default)
            }
            _ => default,
        }
    }

    #[inline]
    pub(crate) fn resolve_float_fast(&self, flag_key: &str, default: f64) -> f64 {
        let published = self.inner.published.load();
        if published.status == ProviderStatus::Fatal {
            return default;
        }
        let req = self.inner.required_context_epoch.load(Ordering::Acquire);
        if published.context_epoch < req {
            return default;
        }
        let Some(snapshot) = published.snapshot.as_deref() else {
            return default;
        };
        match snapshot.flags.get(flag_key) {
            Some(SnapshotFlagEntry::Success(ok)) => {
                if ok.reason == EvaluationReason::Disabled {
                    return default;
                }
                ok.value
                    .as_ref()
                    .and_then(Value::as_f64)
                    .filter(|f| f.is_finite())
                    .unwrap_or(default)
            }
            _ => default,
        }
    }

    /// Synchronously resolves a boolean flag from the wait-free OFREP bulk snapshot,
    /// returning `default` with [`EvaluationReason::Disabled`] and `variant: None`
    /// whenever the flag is disabled (even if the server sent a value of any type).
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] on missing snapshot, missing flag, per-flag error,
    /// or type mismatch on enabled flags.
    pub fn resolve_bool_with_default(
        &self,
        flag_key: &str,
        default: bool,
    ) -> Result<ResolutionDetails<bool>, EvaluationError> {
        self.resolve_typed(flag_key, Some(default), "boolean", Value::as_bool)
    }

    /// Synchronously resolves a 64-bit integer flag from the wait-free OFREP bulk snapshot,
    /// returning `default` with [`EvaluationReason::Disabled`] and `variant: None`
    /// whenever the flag is disabled.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] on missing snapshot, missing flag, per-flag error,
    /// or type mismatch on enabled flags.
    pub fn resolve_int_with_default(
        &self,
        flag_key: &str,
        default: i64,
    ) -> Result<ResolutionDetails<i64>, EvaluationError> {
        self.resolve_typed(flag_key, Some(default), "integer", Value::as_i64)
    }

    /// Synchronously resolves a 64-bit floating-point flag from the wait-free OFREP bulk
    /// snapshot, returning `default` with [`EvaluationReason::Disabled`] and `variant: None`
    /// whenever the flag is disabled.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] on missing snapshot, missing flag, per-flag error,
    /// or type mismatch on enabled flags.
    pub fn resolve_float_with_default(
        &self,
        flag_key: &str,
        default: f64,
    ) -> Result<ResolutionDetails<f64>, EvaluationError> {
        self.resolve_typed(flag_key, Some(default), "float", |v| {
            v.as_f64().filter(|f| f.is_finite())
        })
    }

    /// Synchronously resolves a string flag from the wait-free OFREP bulk snapshot,
    /// returning `default` with [`EvaluationReason::Disabled`] and `variant: None`
    /// whenever the flag is disabled.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] on missing snapshot, missing flag, per-flag error,
    /// or type mismatch on enabled flags.
    pub fn resolve_string_with_default(
        &self,
        flag_key: &str,
        default: String,
    ) -> Result<ResolutionDetails<String>, EvaluationError> {
        self.resolve_typed(flag_key, Some(default), "string", |v| {
            v.as_str().map(str::to_owned)
        })
    }

    /// Synchronously resolves a structured object ([`Value::Null`], [`Value::Array`], or
    /// [`Value::Object`]) flag from the wait-free OFREP bulk snapshot, returning `default`
    /// with [`EvaluationReason::Disabled`] and `variant: None` whenever the flag is disabled.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] on missing snapshot, missing flag, per-flag error,
    /// or type mismatch on enabled flags.
    pub fn resolve_object_with_default(
        &self,
        flag_key: &str,
        default: Value,
    ) -> Result<ResolutionDetails<Value>, EvaluationError> {
        self.resolve_typed(flag_key, Some(default), "object", |v| match v {
            Value::Null | Value::Array(_) | Value::Object(_) => Some(v.clone()),
            _ => None,
        })
    }

    fn load_snapshot_for_read(&self) -> Result<Arc<OfrepBulkSnapshot>, EvaluationError> {
        let published = self.inner.published.load();
        if published.status == ProviderStatus::Fatal {
            return Err(EvaluationError::provider_fatal(
                "client provider encountered a fatal error",
            ));
        }
        let req = self.inner.required_context_epoch.load(Ordering::Acquire);
        if published.context_epoch < req {
            return Err(EvaluationError::provider_not_ready(
                "OFREP bulk snapshot has not been loaded for the current context yet",
            ));
        }
        published.snapshot.clone().ok_or_else(|| {
            EvaluationError::provider_not_ready("OFREP bulk snapshot has not been loaded yet")
        })
    }

    fn resolve_typed<T>(
        &self,
        flag_key: &str,
        fallback_for_disabled: Option<T>,
        expected_name: &'static str,
        extract: impl FnOnce(&Value) -> Option<T>,
    ) -> Result<ResolutionDetails<T>, EvaluationError> {
        let snapshot = self.load_snapshot_for_read()?;
        let outcome = snapshot
            .flags
            .get(flag_key)
            .ok_or_else(|| EvaluationError::flag_not_found(flag_key))?;

        match outcome {
            SnapshotFlagEntry::Success(ok) => ofrep_success_to_resolution(
                flag_key,
                ok,
                fallback_for_disabled,
                expected_name,
                extract,
            ),
            SnapshotFlagEntry::Error(err) => Err(err.clone()),
        }
    }
}

// ============================================================================
// Single-Writer Owner Task & Child Task Drivers
// ============================================================================

enum OwnerCommand {
    ContextChanged {
        target_epoch: u64,
        raw_context: EvaluationContext,
        context: NormalizedContext,
        reply: oneshot::Sender<Result<(), EvaluationError>>,
    },
    ContextInvalidated {
        target_epoch: u64,
        raw_context: EvaluationContext,
        error: EvaluationError,
        reply: oneshot::Sender<Result<(), EvaluationError>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimerKind {
    Retry,
    Reconnect,
    Poll,
}

struct BulkFetchSuccessData {
    generation: ProviderGeneration,
    context_rev: u64,
    snapshot: OfrepBulkSnapshot,
    version: Option<ConfigVersion>,
    etag: Option<Etag>,
    ticket: Option<EventTicket>,
    stream_url: Option<Url>,
    inactivity_delay: Option<Duration>,
}

struct BulkFetchFailureData {
    generation: ProviderGeneration,
    context_rev: u64,
    status: Option<StatusCode>,
    retry_after: Option<Duration>,
    retryable: bool,
    message: String,
    eval_err: EvaluationError,
}

enum BulkFetchOutcome {
    Succeeded(Box<BulkFetchSuccessData>),
    NotModified {
        generation: ProviderGeneration,
        context_rev: u64,
        etag: Option<Etag>,
    },
    Failed(Box<BulkFetchFailureData>),
    Cancelled,
}

struct InFlightBulkFetch {
    generation: ProviderGeneration,
    context_rev: u64,
    target_epoch: u64,
    raw_context: EvaluationContext,
    cancel: CancellationToken,
    rx: oneshot::Receiver<BulkFetchOutcome>,
}

enum InternalEvent {
    SseConnected {
        connection_id: SseConnectionId,
    },
    SseHintReceived {
        connection_id: SseConnectionId,
        version: Option<ConfigVersion>,
    },
    SseDeleted {
        connection_id: SseConnectionId,
    },
    SseDisconnected {
        connection_id: SseConnectionId,
        retryable: bool,
        status: Option<StatusCode>,
        retry_after: Option<Duration>,
        message: Option<String>,
    },
    TimerFired {
        kind: TimerKind,
        token_id: u64,
    },
}

enum OwnerInput {
    Cancelled,
    PauseChanged,
    BulkCompleted(Result<BulkFetchOutcome, oneshot::error::RecvError>),
    Command(Option<OwnerCommand>),
    Internal(InternalEvent),
}

async fn recv_next_owner_input(
    cancel: &CancellationToken,
    pause_rx: &mut watch::Receiver<bool>,
    mut in_flight_bulk_rx: Option<&mut oneshot::Receiver<BulkFetchOutcome>>,
    cmd_rx: &mut mpsc::Receiver<OwnerCommand>,
    internal_rx: &mut mpsc::Receiver<InternalEvent>,
    prefer_internal: &mut bool,
) -> OwnerInput {
    let cancelled = cancel.cancelled();
    let pause_changed = pause_rx.changed();
    tokio::pin!(cancelled);
    tokio::pin!(pause_changed);
    let poll_internal_first = *prefer_internal;
    *prefer_internal = !poll_internal_first;
    std::future::poll_fn(|cx| {
        if cancelled.as_mut().poll(cx).is_ready() {
            return Poll::Ready(OwnerInput::Cancelled);
        }
        // Poll lossless pause/resume watch updates before commands so
        // `pause(); on_context_changed(...)` and `resume(); on_context_changed(...)`
        // observe the latest pause state deterministically.
        if let Poll::Ready(Ok(())) = pause_changed.as_mut().poll(cx) {
            return Poll::Ready(OwnerInput::PauseChanged);
        }
        if poll_internal_first {
            // Dedicated lossless oneshot for the single in-flight bulk fetch is
            // polled before `internal_rx` so an SSE burst can never starve or
            // drop bulk completion or panic-unwind notifications.
            if let Some(bulk_rx) = in_flight_bulk_rx.as_deref_mut()
                && let Poll::Ready(res) = Pin::new(bulk_rx).poll(cx)
            {
                return Poll::Ready(OwnerInput::BulkCompleted(res));
            }
            if let Poll::Ready(Some(ev)) = internal_rx.poll_recv(cx) {
                return Poll::Ready(OwnerInput::Internal(ev));
            }
            if let Poll::Ready(cmd) = cmd_rx.poll_recv(cx) {
                return Poll::Ready(OwnerInput::Command(cmd));
            }
        } else {
            if let Poll::Ready(cmd) = cmd_rx.poll_recv(cx) {
                return Poll::Ready(OwnerInput::Command(cmd));
            }
            if let Some(bulk_rx) = in_flight_bulk_rx.as_deref_mut()
                && let Poll::Ready(res) = Pin::new(bulk_rx).poll(cx)
            {
                return Poll::Ready(OwnerInput::BulkCompleted(res));
            }
            if let Poll::Ready(Some(ev)) = internal_rx.poll_recv(cx) {
                return Poll::Ready(OwnerInput::Internal(ev));
            }
        }
        Poll::Pending
    })
    .await
}

#[derive(Default)]
struct TimerSlot {
    active_id: u64,
    cancel: Option<CancellationToken>,
}

impl TimerSlot {
    fn cancel(&mut self) {
        self.active_id = self.active_id.wrapping_add(1);
        if let Some(tok) = self.cancel.take() {
            tok.cancel();
        }
    }

    fn arm(
        &mut self,
        kind: TimerKind,
        delay: Duration,
        tracker: &TaskTracker,
        internal_tx: &mpsc::Sender<InternalEvent>,
    ) {
        self.cancel();
        let token_id = self.active_id;
        let child = tracker.child_token();
        let task_token = child.clone();
        let tx = internal_tx.clone();
        self.cancel = Some(child);

        let _ = tracker.spawn(async move {
            let completed = if delay.is_zero() {
                !task_token.is_cancelled()
            } else {
                task_token
                    .run_until_cancelled(clock::sleep(delay))
                    .await
                    .is_some()
            };
            if completed {
                let _ = tx.send(InternalEvent::TimerFired { kind, token_id }).await;
            }
        });
    }

    fn matches(&mut self, token_id: u64) -> bool {
        if self.active_id == token_id && self.cancel.is_some() {
            self.cancel = None;
            true
        } else {
            false
        }
    }
}

struct OwnerExitGuard {
    inner: Arc<ClientProviderInner>,
}

impl Drop for OwnerExitGuard {
    fn drop(&mut self) {
        {
            let mut state = self
                .inner
                .lifecycle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.owner_tx = None;
            state.init_watch = None;
        }
        // Cancel the provider's tracker token on owner exit so no child task
        // (SSE reader, bulk fetch, or timer) can ever be orphaned even if the
        // owner exits unexpectedly.
        self.inner.tracker.cancel();
    }
}

struct OwnerRuntime {
    inner: Arc<ClientProviderInner>,
    state: ClientStreamState,
    current_context: Option<NormalizedContext>,
    current_raw_context: EvaluationContext,
    committed_snapshot_context: Option<EvaluationContext>,
    current_context_rev: u64,
    applied_target_epoch: u64,
    internal_tx: mpsc::Sender<InternalEvent>,
    retry_timer: TimerSlot,
    reconnect_timer: TimerSlot,
    poll_timer: TimerSlot,
    sse_cancel: Option<CancellationToken>,
    in_flight_bulk: Option<InFlightBulkFetch>,
    pending_inactivity_delay: Option<Duration>,
    init_tx: Option<watch::Sender<InitOutcome>>,
    reconcile_waiters: Vec<(u64, oneshot::Sender<Result<(), EvaluationError>>)>,
    last_error_msg: Option<String>,
    pending_flags_changed: Vec<String>,
}

impl OwnerRuntime {
    fn transition_and_apply(&mut self, event: ClientStreamEvent) {
        let placeholder =
            ClientStreamState::new(self.inner.retry_policy, self.inner.sse_retry_policy);
        let (next_state, effects) =
            std::mem::replace(&mut self.state, placeholder).transition(event);
        self.state = next_state;
        self.apply_effects(effects);
    }

    fn apply_effects(&mut self, effects: Vec<ClientStreamEffect>) {
        let mut emitted_ready = false;
        let mut emitted_config_changed = false;

        for effect in effects {
            match effect {
                ClientStreamEffect::FetchBulk {
                    generation,
                    context_rev,
                    if_none_match,
                    flag_config_etag,
                    request_event_stream,
                } => {
                    self.spawn_bulk_fetch(
                        generation,
                        context_rev,
                        if_none_match,
                        flag_config_etag,
                        request_event_stream,
                    );
                }
                ClientStreamEffect::ConnectSse {
                    connection_id,
                    stream_url,
                    ticket,
                } => {
                    self.spawn_sse_reader(connection_id, stream_url, ticket);
                }
                ClientStreamEffect::DisconnectSse => {
                    if let Some(tok) = self.sse_cancel.take() {
                        tok.cancel();
                    }
                }
                ClientStreamEffect::ScheduleRetryTimer { delay } => {
                    // Cancel any armed fallback poll timer so Retry-After / retry
                    // backoff owns the next bulk fetch without an earlier poll firing.
                    self.poll_timer.cancel();
                    self.retry_timer.arm(
                        TimerKind::Retry,
                        delay,
                        &self.inner.tracker,
                        &self.internal_tx,
                    );
                }
                ClientStreamEffect::ScheduleReconnectTimer { delay } => {
                    self.reconnect_timer.arm(
                        TimerKind::Reconnect,
                        delay,
                        &self.inner.tracker,
                        &self.internal_tx,
                    );
                }
                ClientStreamEffect::SchedulePollTimer { delay } => {
                    self.poll_timer.arm(
                        TimerKind::Poll,
                        delay,
                        &self.inner.tracker,
                        &self.internal_tx,
                    );
                }
                ClientStreamEffect::CancelRetryTimer => {
                    self.retry_timer.cancel();
                }
                ClientStreamEffect::CancelReconnectTimer => {
                    self.reconnect_timer.cancel();
                }
                ClientStreamEffect::CancelPollTimer => {
                    self.poll_timer.cancel();
                }
                ClientStreamEffect::CancelTimers => {
                    self.retry_timer.cancel();
                    self.reconnect_timer.cancel();
                    self.poll_timer.cancel();
                }
                ClientStreamEffect::EmitStatus { event, fatal } => {
                    self.emit_stream_status(
                        event,
                        fatal,
                        &mut emitted_ready,
                        &mut emitted_config_changed,
                    );
                }
            }
        }

        self.pending_flags_changed.clear();
    }

    fn emit_stream_status(
        &self,
        event: ProviderEvent,
        fatal: bool,
        emitted_ready: &mut bool,
        emitted_config_changed: &mut bool,
    ) {
        let version = self.state.version().map(ConfigVersion::as_str);
        match event {
            ProviderEvent::Ready => {
                *emitted_ready = true;
                self.inner.emit_client_status(
                    ProviderEvent::Ready,
                    false,
                    version,
                    None,
                    Vec::new(),
                );
            }
            ProviderEvent::ConfigurationChanged => {
                *emitted_config_changed = true;
                self.inner.emit_client_status(
                    ProviderEvent::ConfigurationChanged,
                    false,
                    version,
                    None,
                    self.pending_flags_changed.clone(),
                );
            }
            ProviderEvent::ContextChanged => {
                let has_active_waiter =
                    self.reconcile_waiters.iter().any(|(_, tx)| !tx.is_closed());
                if !has_active_waiter {
                    // Asynchronous reconciliation recovery (background retry after
                    // 503/429, post-timeout completion, or resume after paused
                    // deferral): emit `Ready` (and `ConfigurationChanged` if flags
                    // changed) so `ProviderKind::attach_sink` restores
                    // `StaticOpenFeature`'s status from `Error`/`Stale` back to
                    // `Ready` without duplicating §3 events during active calls.
                    if !*emitted_ready {
                        *emitted_ready = true;
                        self.inner.emit_client_status(
                            ProviderEvent::Ready,
                            false,
                            version,
                            None,
                            Vec::new(),
                        );
                    }
                    if !*emitted_config_changed && !self.pending_flags_changed.is_empty() {
                        *emitted_config_changed = true;
                        self.inner.emit_client_status(
                            ProviderEvent::ConfigurationChanged,
                            false,
                            version,
                            None,
                            self.pending_flags_changed.clone(),
                        );
                    }
                }
                self.inner.emit_client_status(
                    ProviderEvent::ContextChanged,
                    false,
                    version,
                    None,
                    Vec::new(),
                );
            }
            other => {
                self.inner.emit_client_status(
                    other,
                    fatal,
                    version,
                    self.last_error_msg.clone(),
                    Vec::new(),
                );
            }
        }
    }

    fn spawn_bulk_fetch(
        &mut self,
        generation: ProviderGeneration,
        context_rev: u64,
        if_none_match: Option<Etag>,
        flag_config_etag: Option<ConfigVersion>,
        request_event_stream: bool,
    ) {
        let Some(context) = self.current_context.clone() else {
            return;
        };
        if let Some(prev) = self.in_flight_bulk.take() {
            prev.cancel.cancel();
        }
        let child = self.inner.tracker.child_token();
        let (outcome_tx, outcome_rx) = oneshot::channel();
        self.in_flight_bulk = Some(InFlightBulkFetch {
            generation,
            context_rev,
            target_epoch: self.applied_target_epoch,
            raw_context: self.current_raw_context.clone(),
            cancel: child.clone(),
            rx: outcome_rx,
        });
        let inner = Arc::clone(&self.inner);
        let params = OfrepBulkRequestParams {
            if_none_match,
            flag_config_etag,
            enable_event_stream: request_event_stream && inner.enable_sse,
        };

        let _ = self.inner.tracker.spawn(execute_bulk_fetch_task(
            inner,
            child,
            generation,
            context_rev,
            context,
            params,
            outcome_tx,
        ));
    }

    fn spawn_sse_reader(
        &mut self,
        connection_id: SseConnectionId,
        stream_url: Url,
        ticket: EventTicket,
    ) {
        if let Some(prev) = self.sse_cancel.take() {
            prev.cancel();
        }

        let child = self.inner.tracker.child_token();
        self.sse_cancel = Some(child.clone());
        let inactivity_timeout = self
            .pending_inactivity_delay
            .take()
            .unwrap_or(self.inner.sse_inactivity_timeout_fallback);
        let inner = Arc::clone(&self.inner);
        let tx = self.internal_tx.clone();

        let _ = self.inner.tracker.spawn(async move {
            run_sse_connection(
                inner,
                child,
                connection_id,
                stream_url,
                ticket,
                inactivity_timeout,
                tx,
            )
            .await;
        });
    }

    fn resolve_init_if_pending(&mut self, result: Result<(), EvaluationError>) {
        if let Some(tx) = self.init_tx.take() {
            tx.send_replace(result_to_init_outcome(result));
            // Clear `init_watch` after publishing the initial outcome so
            // subsequent `initialize()` calls reflect live retry/recovery/fatal
            // state instead of returning a stale initial failure.
            let mut state = self
                .inner
                .lifecycle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.init_watch = None;
        }
    }

    fn settle_reconcile_waiters_ok(&mut self) {
        if self.state.reconciliation() == ReconciliationState::Idle {
            for (_, waiter) in self.reconcile_waiters.drain(..) {
                let _ = waiter.send(Ok(()));
            }
        }
    }

    /// Ensures paused deferred reconciliation (`is_paused()` with `Pending` or
    /// `RunningDirty`) never leaves callers hanging and clearly signals
    /// staleness (or `NotReady` when the snapshot was cleared on identity
    /// change) until `resume()`.
    fn settle_deferred_paused_reconciliation(&mut self) {
        if self.state.is_paused()
            && matches!(
                self.state.reconciliation(),
                ReconciliationState::Pending | ReconciliationState::RunningDirty { .. }
            )
        {
            self.inner.set_current_context(None);
            if self.state.has_snapshot() {
                // Store and emit `Stale` strictly BEFORE waking reconciliation waiters so
                // multi-threaded callers observing `on_context_changed().await` immediately
                // see `ProviderStatus::Stale` and `ProviderRegistry` preserves `Stale`.
                if self.inner.status() != ProviderStatus::Stale {
                    self.inner.emit_client_status(
                        ProviderEvent::Stale,
                        false,
                        self.state.version().map(ConfigVersion::as_str),
                        Some(PAUSED_CONTEXT_DEFERRED_MESSAGE.to_owned()),
                        Vec::new(),
                    );
                }
            } else if !matches!(
                self.inner.status(),
                ProviderStatus::Fatal | ProviderStatus::Error
            ) {
                // Snapshot was cleared (e.g. identity change while paused): mark
                // NotReady without emitting a bogus Stale or Error event.
                self.inner.set_status(ProviderStatus::NotReady);
            }
            for (_, waiter) in self.reconcile_waiters.drain(..) {
                let _ = waiter.send(Ok(()));
            }
        }
    }

    fn apply_pause_state(&mut self, desired_paused: bool) {
        if desired_paused == self.state.is_paused() {
            return;
        }
        let now = self.inner.clock.now().into_std();
        if desired_paused {
            self.transition_and_apply(ClientStreamEvent::Pause { now });
            self.settle_deferred_paused_reconciliation();
        } else {
            self.transition_and_apply(ClientStreamEvent::Resume { now });
        }
    }

    fn settle_reconcile_waiters_err(&mut self, failed_rev: u64, err: &EvaluationError) {
        match self.state.reconciliation() {
            ReconciliationState::Running { target_context_rev }
                if target_context_rev != failed_rev =>
            {
                // A newer context revision immediately started after a non-retryable
                // failure on `failed_rev`; notify only waiters for `failed_rev`.
                let mut remaining = Vec::with_capacity(self.reconcile_waiters.len());
                for (rev, waiter) in self.reconcile_waiters.drain(..) {
                    if rev == failed_rev {
                        let _ = waiter.send(Err(err.clone()));
                    } else {
                        remaining.push((rev, waiter));
                    }
                }
                self.reconcile_waiters = remaining;
            }
            _ => {
                for (_, waiter) in self.reconcile_waiters.drain(..) {
                    let _ = waiter.send(Err(err.clone()));
                }
            }
        }
    }

    fn fail_all_waiters_on_exit(&mut self) {
        self.resolve_init_if_pending(Err(EvaluationError::provider_not_ready(
            "client provider shut down during initialization",
        )));
        for (_, waiter) in self.reconcile_waiters.drain(..) {
            let _ = waiter.send(Err(EvaluationError::general(
                "client provider shut down during context reconciliation",
            )));
        }
    }

    fn cancel_all_children(&mut self) {
        self.retry_timer.cancel();
        self.reconnect_timer.cancel();
        self.poll_timer.cancel();
        if let Some(tok) = self.sse_cancel.take() {
            tok.cancel();
        }
        if let Some(in_flight) = self.in_flight_bulk.take() {
            in_flight.cancel.cancel();
        }
    }

    fn handle_command(&mut self, cmd: OwnerCommand) -> bool {
        match cmd {
            OwnerCommand::ContextChanged {
                target_epoch,
                raw_context,
                context,
                reply,
            } => {
                if self.state.phase() == ClientStreamPhase::Fatal {
                    let _ = reply.send(Err(EvaluationError::provider_fatal(
                        "client provider is in fatal error state",
                    )));
                    return true;
                }
                if target_epoch < self.applied_target_epoch
                    || target_epoch < self.inner.latest_target_epoch()
                {
                    let _ = reply.send(Ok(()));
                    return true;
                }
                self.applied_target_epoch = target_epoch;
                let should_clear = if self.state.has_snapshot() {
                    !self.inner.has_live_snapshot()
                        || self.inner.should_clear_snapshot_for(
                            self.committed_snapshot_context.as_ref(),
                            &raw_context,
                        )
                } else {
                    false
                };

                if should_clear {
                    // Clear published snapshot and committed_snapshot_context strictly BEFORE
                    // emitting Reconciling or starting the fetch so wait-free readers
                    // immediately observe ProviderNotReady instead of the prior user's flags.
                    self.committed_snapshot_context = None;
                    self.inner.clear_snapshot_for_epoch(target_epoch);
                }

                self.current_context_rev = self.current_context_rev.wrapping_add(1);
                self.current_raw_context = raw_context;
                self.current_context = Some(context);
                let now = self.inner.clock.now().into_std();

                if self.state.is_paused() {
                    self.transition_and_apply(ClientStreamEvent::ContextChanged {
                        context_rev: self.current_context_rev,
                        clear_snapshot: should_clear,
                        now,
                    });
                    // While paused, defer network reconciliation until `resume()`,
                    // mark cached values `Stale` (or `NotReady` if cleared) BEFORE waking
                    // the caller, and settle callers cleanly without hanging once
                    // reconciliation rests in `Pending` or `RunningDirty`.
                    self.settle_deferred_paused_reconciliation();
                    let _ = reply.send(Ok(()));
                } else {
                    self.reconcile_waiters
                        .push((self.current_context_rev, reply));
                    self.transition_and_apply(ClientStreamEvent::ContextChanged {
                        context_rev: self.current_context_rev,
                        clear_snapshot: should_clear,
                        now,
                    });
                }
                true
            }
            OwnerCommand::ContextInvalidated {
                target_epoch,
                raw_context,
                error,
                reply,
            } => {
                self.handle_context_invalidated(target_epoch, raw_context, error, reply);
                true
            }
            OwnerCommand::Shutdown { reply } => {
                self.transition_and_apply(ClientStreamEvent::Shutdown);
                self.cancel_all_children();
                self.fail_all_waiters_on_exit();
                let _ = reply.send(());
                false
            }
        }
    }

    fn handle_context_invalidated(
        &mut self,
        target_epoch: u64,
        raw_context: EvaluationContext,
        error: EvaluationError,
        reply: oneshot::Sender<Result<(), EvaluationError>>,
    ) {
        if self.state.phase() == ClientStreamPhase::Fatal {
            let _ = reply.send(Err(EvaluationError::provider_fatal(
                "client provider is in fatal error state",
            )));
            return;
        }
        if target_epoch < self.applied_target_epoch
            || target_epoch < self.inner.latest_target_epoch()
        {
            let _ = reply.send(Err(error));
            return;
        }
        self.applied_target_epoch = target_epoch;

        let baseline = self
            .committed_snapshot_context
            .as_ref()
            .unwrap_or(&self.current_raw_context);
        let should_clear = !self.inner.has_live_snapshot()
            || self
                .inner
                .should_clear_snapshot_for(Some(baseline), &raw_context);
        let now = self.inner.clock.now().into_std();

        self.current_context_rev = self.current_context_rev.wrapping_add(1);
        self.current_raw_context = raw_context;
        self.current_context = None;
        if let Some(in_flight) = self.in_flight_bulk.take() {
            in_flight.cancel.cancel();
        }

        if should_clear {
            // Clear snapshot, cancel any in-flight refresh and SSE stream, and
            // delegate timer cancellation to `ClientStreamState::ContextInvalidated`
            // so an active authoritative `Retry-After` timer is preserved while
            // poll/reconnect timers are cancelled and no background fetch can
            // repopulate the previous identity's snapshot while invalid.
            self.committed_snapshot_context = None;
            self.inner.clear_snapshot_for_epoch(target_epoch);
            if let Some(tok) = self.sse_cancel.take() {
                tok.cancel();
            }
            self.transition_and_apply(ClientStreamEvent::ContextInvalidated {
                context_rev: self.current_context_rev,
                clear_snapshot: true,
                now,
            });
            self.last_error_msg.clone_from(&error.message);
            self.inner.set_last_error(error.message.clone());
            self.inner.emit_client_error(
                EvaluationErrorCode::InvalidContext,
                false,
                error.message.clone(),
            );
            self.resolve_init_if_pending(Err(error.clone()));
            for (_, waiter) in self.reconcile_waiters.drain(..) {
                let _ = waiter.send(Err(error.clone()));
            }
        } else {
            self.transition_and_apply(ClientStreamEvent::ContextInvalidated {
                context_rev: self.current_context_rev,
                clear_snapshot: false,
                now,
            });
            if self.state.has_snapshot() {
                self.last_error_msg.clone_from(&error.message);
                self.inner.set_last_error(error.message.clone());
                self.inner.emit_client_status(
                    ProviderEvent::Stale,
                    false,
                    self.state.version().map(ConfigVersion::as_str),
                    error.message.clone(),
                    Vec::new(),
                );
            }
            self.resolve_init_if_pending(Err(error.clone()));
            for (_, waiter) in self.reconcile_waiters.drain(..) {
                let _ = waiter.send(Err(error.clone()));
            }
        }

        let _ = reply.send(Err(error));
    }

    fn handle_in_flight_bulk_completed(
        &mut self,
        outcome_res: Result<BulkFetchOutcome, oneshot::error::RecvError>,
    ) {
        let Some(in_flight) = self.in_flight_bulk.take() else {
            return;
        };
        match outcome_res {
            Ok(BulkFetchOutcome::Succeeded(data)) => {
                self.handle_bulk_succeeded(*data, in_flight.raw_context, in_flight.target_epoch);
            }
            Ok(BulkFetchOutcome::NotModified {
                generation,
                context_rev,
                etag,
            }) => {
                self.handle_bulk_not_modified(
                    generation,
                    context_rev,
                    etag,
                    in_flight.raw_context,
                    in_flight.target_epoch,
                );
            }
            Ok(BulkFetchOutcome::Failed(data)) => self.handle_bulk_failed(*data),
            Ok(BulkFetchOutcome::Cancelled) => {}
            Err(_recv_err) => {
                if in_flight.cancel.is_cancelled() {
                    return;
                }
                let message = "bulk fetch task aborted unexpectedly".to_owned();
                self.handle_bulk_failed(BulkFetchFailureData {
                    generation: in_flight.generation,
                    context_rev: in_flight.context_rev,
                    status: None,
                    retry_after: None,
                    retryable: false,
                    message: message.clone(),
                    eval_err: EvaluationError::general(message),
                });
            }
        }
    }

    fn handle_internal(&mut self, ev: InternalEvent) {
        match ev {
            InternalEvent::SseConnected { connection_id } => {
                self.transition_and_apply(ClientStreamEvent::SseConnected { connection_id });
            }
            InternalEvent::SseHintReceived {
                connection_id,
                version,
            } => {
                self.transition_and_apply(ClientStreamEvent::SseHintReceived {
                    connection_id,
                    version,
                });
            }
            InternalEvent::SseDeleted { connection_id } => {
                let msg = "application deleted (SSE deleted event)".to_owned();
                self.last_error_msg = Some(msg.clone());
                self.inner.set_last_error(Some(msg));
                self.transition_and_apply(ClientStreamEvent::SseDeleted { connection_id });
            }
            InternalEvent::SseDisconnected {
                connection_id,
                retryable,
                status,
                retry_after,
                message,
            } => {
                if let Some(msg) = message {
                    self.inner.set_last_error(Some(msg));
                }
                let jitter_unit = self.inner.transport.next_jitter_unit();
                self.transition_and_apply(ClientStreamEvent::SseDisconnected {
                    connection_id,
                    retryable,
                    status,
                    retry_after,
                    jitter_unit,
                });
            }
            InternalEvent::TimerFired { kind, token_id } => {
                self.handle_timer_fired(kind, token_id);
            }
        }
    }

    fn handle_bulk_succeeded(
        &mut self,
        data: BulkFetchSuccessData,
        fetched_context: EvaluationContext,
        target_epoch: u64,
    ) {
        let accepted = self.state.phase() != ClientStreamPhase::Fatal
            && self.state.refresh_in_flight()
            && data.generation == self.state.generation();
        let is_current_context = data.context_rev == self.current_context_rev;

        let mut flags_changed = false;
        if accepted {
            self.pending_inactivity_delay = data.inactivity_delay;
            if is_current_context {
                // Atomically check under `lifecycle` lock that `fetched_context`
                // still matches `latest_target_context` and `target_epoch >= required_context_epoch`
                // BEFORE publishing into `published` or emitting `Ready`/`ContextChanged`.
                if let Some(changed) = self.inner.try_publish_snapshot_if_current(
                    &fetched_context,
                    target_epoch,
                    data.snapshot,
                ) {
                    self.pending_flags_changed = changed;
                    flags_changed = !self.pending_flags_changed.is_empty();
                    self.last_error_msg = None;
                    self.committed_snapshot_context = Some(fetched_context);
                } else {
                    // Superseded externally (e.g. `StaticOpenFeature::set_context(Carol)`
                    // while `Bob` was in flight, or `set_context(Bob)` during `init(Alice)`):
                    // drop this snapshot without publishing or emitting `Ready` and wake
                    // waiters so the registry/caller immediately advances to the latest target.
                    let snapshot_cleared = !self.inner.has_live_snapshot();
                    if snapshot_cleared {
                        self.committed_snapshot_context = None;
                    }
                    let effects = self
                        .state
                        .complete_superseded_bulk_fetch(data.generation, snapshot_cleared);
                    self.apply_effects(effects);
                    self.resolve_init_if_pending(Ok(()));
                    self.settle_reconcile_waiters_ok();
                    return;
                }
            }
        }

        self.transition_and_apply(ClientStreamEvent::BulkFetchSucceeded {
            generation: data.generation,
            context_rev: data.context_rev,
            version: data.version,
            etag: data.etag,
            flags_changed,
            ticket: data.ticket,
            stream_url: data.stream_url,
        });

        if accepted {
            if is_current_context {
                self.resolve_init_if_pending(Ok(()));
            }
            self.settle_reconcile_waiters_ok();
            self.settle_deferred_paused_reconciliation();
        }
    }

    fn handle_bulk_not_modified(
        &mut self,
        generation: ProviderGeneration,
        context_rev: u64,
        etag: Option<Etag>,
        fetched_context: EvaluationContext,
        target_epoch: u64,
    ) {
        let accepted = self.state.phase() != ClientStreamPhase::Fatal
            && self.state.refresh_in_flight()
            && generation == self.state.generation();
        let is_current_context = context_rev == self.current_context_rev;

        if accepted
            && is_current_context
            && self
                .inner
                .is_context_superseded(&fetched_context, target_epoch)
        {
            let snapshot_cleared = !self.inner.has_live_snapshot();
            if snapshot_cleared {
                self.committed_snapshot_context = None;
            }
            let effects = self
                .state
                .complete_superseded_bulk_fetch(generation, snapshot_cleared);
            self.apply_effects(effects);
            self.resolve_init_if_pending(Ok(()));
            self.settle_reconcile_waiters_ok();
            return;
        }

        if accepted && is_current_context && !self.state.has_snapshot() {
            // Unsolicited 304 Not Modified without a cached snapshot (e.g. before
            // initial load or after an identity-clear): treat as a retryable
            // non-auth protocol failure, keep snapshot empty, and fail active waiters.
            let message =
                "OFREP bulk fetch returned 304 Not Modified without a cached snapshot".to_owned();
            let eval_err = EvaluationError::parse_error(message.clone());
            self.handle_bulk_failed(BulkFetchFailureData {
                generation,
                context_rev,
                status: Some(StatusCode::NOT_MODIFIED),
                retry_after: None,
                retryable: true,
                message,
                eval_err,
            });
            return;
        }

        if accepted {
            self.last_error_msg = None;
            if is_current_context && self.state.has_snapshot() {
                if !self
                    .inner
                    .commit_not_modified_if_current(&fetched_context, target_epoch)
                {
                    let snapshot_cleared = !self.inner.has_live_snapshot();
                    if snapshot_cleared {
                        self.committed_snapshot_context = None;
                    }
                    let effects = self
                        .state
                        .complete_superseded_bulk_fetch(generation, snapshot_cleared);
                    self.apply_effects(effects);
                    self.resolve_init_if_pending(Ok(()));
                    self.settle_reconcile_waiters_ok();
                    return;
                }
                self.committed_snapshot_context = Some(fetched_context);
            } else {
                self.inner.set_last_error(None);
            }
        }

        self.transition_and_apply(ClientStreamEvent::BulkFetchNotModified {
            generation,
            context_rev,
            etag,
        });

        if accepted {
            self.settle_reconcile_waiters_ok();
            self.settle_deferred_paused_reconciliation();
        }
    }

    fn handle_bulk_failed(&mut self, data: BulkFetchFailureData) {
        let accepted = self.state.phase() != ClientStreamPhase::Fatal
            && self.state.refresh_in_flight()
            && data.generation == self.state.generation();

        if accepted {
            self.last_error_msg = Some(data.message.clone());
            self.inner.set_last_error(Some(data.message));
        }

        let jitter_unit = self.inner.transport.next_jitter_unit();
        let now = self.inner.clock.now().into_std();
        self.transition_and_apply(ClientStreamEvent::BulkFetchFailed {
            generation: data.generation,
            context_rev: data.context_rev,
            status: data.status,
            retry_after: data.retry_after,
            retryable: data.retryable,
            jitter_unit,
            now,
        });

        if accepted {
            if self.state.phase() == ClientStreamPhase::Fatal {
                let fatal_err =
                    if data.eval_err.code == EvaluationErrorCode::ProviderFatal {
                        data.eval_err
                    } else {
                        EvaluationError::provider_fatal(self.last_error_msg.clone().unwrap_or_else(
                            || "client provider encountered a fatal error".to_owned(),
                        ))
                    };
                self.settle_fatal_exit(&fatal_err);
            } else {
                // OpenFeature §1.7.5 guard: while inside post-init auth grace (non-fatal
                // 401/403), NEVER fail waiters with `EvaluationErrorCode::ProviderFatal`
                // so `ProviderRegistry` does not permanently brick the provider.
                let waiter_err = if data.eval_err.code == EvaluationErrorCode::ProviderFatal {
                    EvaluationError::general(data.eval_err.message.unwrap_or_else(|| {
                        self.last_error_msg.clone().unwrap_or_else(|| {
                            "authentication failed during grace period".to_owned()
                        })
                    }))
                } else {
                    data.eval_err
                };
                self.resolve_init_if_pending(Err(waiter_err.clone()));
                self.settle_reconcile_waiters_err(data.context_rev, &waiter_err);
                self.settle_deferred_paused_reconciliation();
            }
        }
    }

    fn settle_fatal_exit(&mut self, fatal_err: &EvaluationError) {
        self.inner.mark_fatal();
        self.committed_snapshot_context = None;
        self.cancel_all_children();
        self.resolve_init_if_pending(Err(fatal_err.clone()));
        for (_, waiter) in self.reconcile_waiters.drain(..) {
            let _ = waiter.send(Err(fatal_err.clone()));
        }
    }

    fn handle_timer_fired(&mut self, kind: TimerKind, token_id: u64) {
        let matched = match kind {
            TimerKind::Retry => self.retry_timer.matches(token_id),
            TimerKind::Reconnect => self.reconnect_timer.matches(token_id),
            TimerKind::Poll => self.poll_timer.matches(token_id),
        };
        if !matched {
            return;
        }
        let event = match kind {
            TimerKind::Retry => ClientStreamEvent::RetryTimerFired,
            TimerKind::Reconnect => ClientStreamEvent::ReconnectTimerFired,
            TimerKind::Poll => ClientStreamEvent::PollTimerFired,
        };
        self.transition_and_apply(event);
    }
}

async fn execute_bulk_fetch_task(
    inner: Arc<ClientProviderInner>,
    cancel: CancellationToken,
    generation: ProviderGeneration,
    context_rev: u64,
    context: NormalizedContext,
    params: OfrepBulkRequestParams,
    outcome_tx: oneshot::Sender<BulkFetchOutcome>,
) {
    let request = match build_ofrep_bulk_request(
        &inner.endpoint,
        &context,
        &params,
        &inner.request_options,
    ) {
        Ok(built) => built,
        Err(codec_err) => {
            let message = codec_err.to_string();
            let eval_err = map_codec_error(codec_err);
            let _ = outcome_tx.send(BulkFetchOutcome::Failed(Box::new(BulkFetchFailureData {
                generation,
                context_rev,
                status: None,
                retry_after: None,
                retryable: false,
                message,
                eval_err,
            })));
            return;
        }
    };

    let Some(fetch_result) = cancel
        .run_until_cancelled(inner.transport.execute_buffered(request))
        .await
    else {
        let _ = outcome_tx.send(BulkFetchOutcome::Cancelled);
        return;
    };

    let outcome = match fetch_result {
        Ok(http_resp) => classify_bulk_http_response(&inner, generation, context_rev, &http_resp),
        Err(TransportError::Cancelled) => BulkFetchOutcome::Cancelled,
        Err(transport_err) => {
            // Treat HeaderFactory errors as retryable at the lifecycle layer so
            // a temporary token-provider hiccup arms backoff retry even when
            // `poll_interval == None` instead of stranding in Stale forever.
            let retryable = transport_err.is_retryable()
                || matches!(transport_err, TransportError::HeaderFactory(_));
            let message = transport_err.to_string();
            let eval_err = map_transport_error(transport_err);
            BulkFetchOutcome::Failed(Box::new(BulkFetchFailureData {
                generation,
                context_rev,
                status: None,
                retry_after: None,
                retryable,
                message,
                eval_err,
            }))
        }
    };
    let _ = outcome_tx.send(outcome);
}

fn classify_bulk_http_response(
    inner: &ClientProviderInner,
    generation: ProviderGeneration,
    context_rev: u64,
    http_resp: &http::Response<Vec<u8>>,
) -> BulkFetchOutcome {
    match parse_ofrep_bulk_response_with_scheme_policy(
        http_resp,
        inner.clock.unix_epoch_secs(),
        inner.allow_insecure_http,
    ) {
        Ok(OfrepBulkResponse::Evaluated(payload)) => {
            let snapshot = OfrepBulkSnapshot::from_payload(payload.flags, payload.version.clone());
            let (ticket, stream_url, inactivity_delay) = if inner.enable_sse {
                match payload.event_stream {
                    Some(adv) => (Some(adv.ticket), Some(adv.stream_url), adv.inactivity_delay),
                    None => (None, None, None),
                }
            } else {
                (None, None, None)
            };
            BulkFetchOutcome::Succeeded(Box::new(BulkFetchSuccessData {
                generation,
                context_rev,
                snapshot,
                version: payload.version,
                etag: payload.etag,
                ticket,
                stream_url,
                inactivity_delay,
            }))
        }
        Ok(OfrepBulkResponse::NotModified { etag }) => BulkFetchOutcome::NotModified {
            generation,
            context_rev,
            etag,
        },
        Err(codec_err) => {
            let status = codec_err.status();
            let retry_after = codec_err.retry_after();
            let retryable = codec_err.is_retryable();
            let message = codec_err.to_string();
            let eval_err = map_codec_error(codec_err);
            BulkFetchOutcome::Failed(Box::new(BulkFetchFailureData {
                generation,
                context_rev,
                status,
                retry_after,
                retryable,
                message,
                eval_err,
            }))
        }
    }
}

const fn result_to_init_outcome(result: Result<(), EvaluationError>) -> InitOutcome {
    InitOutcome::Complete(result)
}

async fn run_client_stream_owner(
    inner: Arc<ClientProviderInner>,
    initial_raw_context: EvaluationContext,
    initial_context: NormalizedContext,
    initial_target_epoch: u64,
    mut pause_rx: watch::Receiver<bool>,
    mut cmd_rx: mpsc::Receiver<OwnerCommand>,
    init_tx: watch::Sender<InitOutcome>,
) {
    let _exit_guard = OwnerExitGuard {
        inner: Arc::clone(&inner),
    };
    let cancel = inner.tracker.token();
    let (internal_tx, mut internal_rx) = mpsc::channel(INTERNAL_CHANNEL_CAPACITY);

    let state = ClientStreamState::new(inner.retry_policy, inner.sse_retry_policy)
        .with_poll_interval(inner.poll_interval)
        .with_sse_enabled(inner.enable_sse)
        .with_auth_failure_policy(inner.auth_failure_policy);

    let mut runtime = OwnerRuntime {
        inner,
        state,
        current_context: Some(initial_context),
        current_raw_context: initial_raw_context,
        committed_snapshot_context: None,
        current_context_rev: 0,
        applied_target_epoch: initial_target_epoch,
        internal_tx,
        retry_timer: TimerSlot::default(),
        reconnect_timer: TimerSlot::default(),
        poll_timer: TimerSlot::default(),
        sse_cancel: None,
        in_flight_bulk: None,
        pending_inactivity_delay: None,
        init_tx: Some(init_tx),
        reconcile_waiters: Vec::new(),
        last_error_msg: None,
        pending_flags_changed: Vec::new(),
    };

    runtime.transition_and_apply(ClientStreamEvent::Start);
    // S1: Honor any `pause()` invoked before `initialize()` so SSE does not
    // connect and fallback polling does not arm while paused; a later
    // `resume()` will unpause and connect cleanly.
    if *pause_rx.borrow_and_update() {
        runtime.apply_pause_state(true);
    }

    let mut prefer_internal = false;
    loop {
        match runtime.state.phase() {
            ClientStreamPhase::ShutDown => break,
            ClientStreamPhase::Fatal => {
                let fatal_err = EvaluationError::provider_fatal(
                    runtime
                        .last_error_msg
                        .clone()
                        .unwrap_or_else(|| "client provider encountered a fatal error".to_owned()),
                );
                runtime.settle_fatal_exit(&fatal_err);
                break;
            }
            _ => {}
        }

        match recv_next_owner_input(
            &cancel,
            &mut pause_rx,
            runtime.in_flight_bulk.as_mut().map(|b| &mut b.rx),
            &mut cmd_rx,
            &mut internal_rx,
            &mut prefer_internal,
        )
        .await
        {
            OwnerInput::Cancelled | OwnerInput::Command(None) => {
                runtime.transition_and_apply(ClientStreamEvent::Shutdown);
                runtime.cancel_all_children();
                runtime.fail_all_waiters_on_exit();
                break;
            }
            OwnerInput::PauseChanged => {
                let desired_paused = *pause_rx.borrow_and_update();
                runtime.apply_pause_state(desired_paused);
            }
            OwnerInput::BulkCompleted(outcome_res) => {
                if pause_rx.has_changed().unwrap_or(false) {
                    let desired_paused = *pause_rx.borrow_and_update();
                    runtime.apply_pause_state(desired_paused);
                }
                runtime.handle_in_flight_bulk_completed(outcome_res);
            }
            OwnerInput::Command(Some(cmd)) => {
                if pause_rx.has_changed().unwrap_or(false) {
                    let desired_paused = *pause_rx.borrow_and_update();
                    runtime.apply_pause_state(desired_paused);
                }
                if !runtime.handle_command(cmd) {
                    break;
                }
            }
            OwnerInput::Internal(ev) => {
                if pause_rx.has_changed().unwrap_or(false) {
                    let desired_paused = *pause_rx.borrow_and_update();
                    runtime.apply_pause_state(desired_paused);
                }
                runtime.handle_internal(ev);
            }
        }
    }
}

async fn run_sse_connection(
    inner: Arc<ClientProviderInner>,
    cancel: CancellationToken,
    connection_id: SseConnectionId,
    stream_url: Url,
    ticket: EventTicket,
    inactivity_timeout: Duration,
    tx: mpsc::Sender<InternalEvent>,
) {
    let Some(stream) =
        connect_sse_stream(&inner, &cancel, connection_id, &stream_url, ticket, &tx).await
    else {
        return;
    };

    read_sse_stream(
        &inner,
        &cancel,
        connection_id,
        stream,
        inactivity_timeout,
        &tx,
    )
    .await;
}

async fn connect_sse_stream(
    inner: &ClientProviderInner,
    cancel: &CancellationToken,
    connection_id: SseConnectionId,
    stream_url: &Url,
    ticket: EventTicket,
    tx: &mpsc::Sender<InternalEvent>,
) -> Option<super::transport::SseResponseStream> {
    let sse_req = match build_sse_connect_request(
        stream_url,
        ticket,
        inner.allow_insecure_http,
        &inner.static_headers,
    ) {
        Ok(req) => req,
        Err(codec_err) => {
            send_sse_disconnect(tx, connection_id, false, None, None, codec_err.to_string()).await;
            return None;
        }
    };

    let connect_timeout = inner.transport.config().connect_timeout;
    let open_res = cancel
        .run_until_cancelled(inner.transport.open_sse_stream(sse_req, connect_timeout))
        .await?;

    let stream = match open_res {
        Ok(s) => s,
        Err(TransportError::Cancelled) => return None,
        Err(err) => {
            send_sse_disconnect(
                tx,
                connection_id,
                err.is_retryable(),
                None,
                None,
                err.to_string(),
            )
            .await;
            return None;
        }
    };

    match classify_sse_connect_response(
        stream.status(),
        stream.headers(),
        inner.clock.unix_epoch_secs(),
    ) {
        SseConnectOutcome::Connected => {
            if tx
                .send(InternalEvent::SseConnected { connection_id })
                .await
                .is_err()
            {
                return None;
            }
            Some(stream)
        }
        SseConnectOutcome::TicketRejected { message } => {
            send_sse_disconnect(
                tx,
                connection_id,
                true,
                Some(StatusCode::UNAUTHORIZED),
                None,
                message,
            )
            .await;
            None
        }
        SseConnectOutcome::NotificationsDisabled { message } => {
            send_sse_disconnect(
                tx,
                connection_id,
                false,
                Some(StatusCode::FORBIDDEN),
                None,
                message,
            )
            .await;
            None
        }
        SseConnectOutcome::RetryableError {
            status,
            retry_after,
            message,
        } => {
            send_sse_disconnect(tx, connection_id, true, Some(status), retry_after, message).await;
            None
        }
        SseConnectOutcome::NonRetryableError { status, message } => {
            send_sse_disconnect(tx, connection_id, false, Some(status), None, message).await;
            None
        }
    }
}

async fn read_sse_stream(
    inner: &ClientProviderInner,
    cancel: &CancellationToken,
    connection_id: SseConnectionId,
    mut stream: super::transport::SseResponseStream,
    inactivity_timeout: Duration,
    tx: &mpsc::Sender<InternalEvent>,
) {
    let mut parser = SseParser::new();
    let mut deadline = inner.clock.now().checked_add(inactivity_timeout);

    loop {
        let chunk_outcome = if let Some(dl) = deadline {
            let now = inner.clock.now();
            if now >= dl {
                send_sse_disconnect(
                    tx,
                    connection_id,
                    true,
                    None,
                    parser.last_retry_ms().map(Duration::from_millis),
                    "SSE stream inactivity timeout".to_owned(),
                )
                .await;
                return;
            }

            let remaining = dl.saturating_duration_since(now);
            let Some(outcome) = cancel
                .run_until_cancelled(clock::timeout(remaining, stream.next_chunk()))
                .await
            else {
                return;
            };
            outcome
        } else {
            let Some(res) = cancel.run_until_cancelled(stream.next_chunk()).await else {
                return;
            };
            Ok(res)
        };

        let chunk = match chunk_outcome {
            Ok(Ok(Some(bytes))) => bytes,
            Ok(Ok(None)) => {
                parser.finish();
                send_sse_disconnect(
                    tx,
                    connection_id,
                    true,
                    None,
                    parser.last_retry_ms().map(Duration::from_millis),
                    "SSE stream closed by server".to_owned(),
                )
                .await;
                return;
            }
            Ok(Err(err)) => {
                send_sse_disconnect(
                    tx,
                    connection_id,
                    true,
                    None,
                    parser.last_retry_ms().map(Duration::from_millis),
                    err.to_string(),
                )
                .await;
                return;
            }
            Err(_elapsed) => {
                send_sse_disconnect(
                    tx,
                    connection_id,
                    true,
                    None,
                    parser.last_retry_ms().map(Duration::from_millis),
                    "SSE stream inactivity timeout".to_owned(),
                )
                .await;
                return;
            }
        };

        if !process_sse_chunk(
            inner,
            connection_id,
            &mut parser,
            &chunk,
            inactivity_timeout,
            &mut deadline,
            tx,
        )
        .await
        {
            return;
        }
    }
}

async fn process_sse_chunk(
    inner: &ClientProviderInner,
    connection_id: SseConnectionId,
    parser: &mut SseParser,
    chunk: &[u8],
    inactivity_timeout: Duration,
    deadline: &mut Option<tokio::time::Instant>,
    tx: &mpsc::Sender<InternalEvent>,
) -> bool {
    match parser.feed(chunk) {
        Ok(output) => {
            if output.saw_activity {
                *deadline = inner.clock.now().checked_add(inactivity_timeout);
            }
            match dispatch_sse_frames(connection_id, &output.frames, tx).await {
                FrameDispatch::Continue => true,
                FrameDispatch::StopClean => false,
                FrameDispatch::DecodeError(msg) => {
                    send_sse_disconnect(
                        tx,
                        connection_id,
                        true,
                        None,
                        parser.last_retry_ms().map(Duration::from_millis),
                        msg,
                    )
                    .await;
                    false
                }
            }
        }
        Err(feed_err) => {
            if !feed_err.partial.frames.is_empty()
                && matches!(
                    dispatch_sse_frames(connection_id, &feed_err.partial.frames, tx).await,
                    FrameDispatch::StopClean
                )
            {
                return false;
            }
            send_sse_disconnect(
                tx,
                connection_id,
                true,
                None,
                parser.last_retry_ms().map(Duration::from_millis),
                feed_err.to_string(),
            )
            .await;
            false
        }
    }
}

async fn send_sse_disconnect(
    tx: &mpsc::Sender<InternalEvent>,
    connection_id: SseConnectionId,
    retryable: bool,
    status: Option<StatusCode>,
    retry_after: Option<Duration>,
    message: String,
) {
    let _ = tx
        .send(InternalEvent::SseDisconnected {
            connection_id,
            retryable,
            status,
            retry_after,
            message: Some(message),
        })
        .await;
}

enum FrameDispatch {
    Continue,
    StopClean,
    DecodeError(String),
}

async fn dispatch_sse_frames(
    connection_id: SseConnectionId,
    frames: &[SseFrame],
    tx: &mpsc::Sender<InternalEvent>,
) -> FrameDispatch {
    for frame in frames {
        match parse_configuration_event(frame) {
            Ok(ConfigStreamEvent::Changed { version }) => {
                if tx
                    .send(InternalEvent::SseHintReceived {
                        connection_id,
                        version,
                    })
                    .await
                    .is_err()
                {
                    return FrameDispatch::StopClean;
                }
            }
            Ok(ConfigStreamEvent::Deleted) => {
                let _ = tx.send(InternalEvent::SseDeleted { connection_id }).await;
                return FrameDispatch::StopClean;
            }
            Ok(ConfigStreamEvent::Heartbeat | ConfigStreamEvent::Unknown { .. }) => {}
            Err(decode_err) => {
                return FrameDispatch::DecodeError(decode_err.to_string());
            }
        }
    }
    FrameDispatch::Continue
}

// ============================================================================
// Outcome & Error Mapping Helpers
// ============================================================================

fn ofrep_success_to_resolution<T>(
    flag_key: &str,
    ok: &SnapshotFlagSuccess,
    fallback_for_disabled: Option<T>,
    expected_name: &'static str,
    extract: impl FnOnce(&Value) -> Option<T>,
) -> Result<ResolutionDetails<T>, EvaluationError> {
    if ok.reason == EvaluationReason::Disabled {
        if let Some(default_val) = fallback_for_disabled {
            return Ok(ResolutionDetails::new(default_val)
                .with_reason(EvaluationReason::Disabled)
                .with_flag_metadata(ok.metadata.clone()));
        }
        let Some(raw_value) = &ok.value else {
            return Err(EvaluationError::general(format!(
                "flag '{flag_key}' is disabled and has no evaluated value"
            )));
        };
        let typed = extract(raw_value).ok_or_else(|| {
            EvaluationError::type_mismatch(format!(
                "flag '{flag_key}' value does not match expected type {expected_name}"
            ))
        })?;
        return Ok(ResolutionDetails::new(typed)
            .with_reason(EvaluationReason::Disabled)
            .with_flag_metadata(ok.metadata.clone()));
    }

    let Some(raw_value) = &ok.value else {
        return Err(EvaluationError::parse_error(format!(
            "flag '{flag_key}' response is missing evaluated value"
        )));
    };

    let typed = extract(raw_value).ok_or_else(|| {
        EvaluationError::type_mismatch(format!(
            "flag '{flag_key}' value does not match expected type {expected_name}"
        ))
    })?;

    let mut details = ResolutionDetails::new(typed)
        .with_reason(ok.reason.clone())
        .with_flag_metadata(ok.metadata.clone());
    if let Some(variant) = &ok.variant {
        details = details.with_variant(Arc::clone(variant));
    }
    Ok(details)
}

fn map_ofrep_flag_error(flag_key: &str, err: &OfrepFlagError) -> EvaluationError {
    let code = match err.error_code.as_str() {
        "PROVIDER_NOT_READY" => EvaluationErrorCode::ProviderNotReady,
        "PROVIDER_FATAL" => EvaluationErrorCode::ProviderFatal,
        "FLAG_NOT_FOUND" => EvaluationErrorCode::FlagNotFound,
        "PARSE_ERROR" => EvaluationErrorCode::ParseError,
        "TYPE_MISMATCH" => EvaluationErrorCode::TypeMismatch,
        "TARGETING_KEY_MISSING" => EvaluationErrorCode::TargetingKeyMissing,
        "INVALID_CONTEXT" => EvaluationErrorCode::InvalidContext,
        _ => EvaluationErrorCode::General,
    };
    let message = err
        .error_details
        .clone()
        .unwrap_or_else(|| format!("OFREP flag '{flag_key}' failed with {}", err.error_code));
    EvaluationError::with_message(code, message)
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

fn map_transport_error(err: TransportError) -> EvaluationError {
    match err {
        TransportError::ResponseTooLarge { .. } => EvaluationError::parse_error(err.to_string()),
        other => EvaluationError::general(other.to_string()),
    }
}

fn map_codec_error(err: CodecError) -> EvaluationError {
    match err {
        CodecError::Auth { message, .. } => EvaluationError::provider_fatal(message),
        CodecError::RateLimited { message, .. } => EvaluationError::general(message),
        CodecError::ParseError { message, .. } => EvaluationError::parse_error(message),
        CodecError::ResponseTooLarge { .. } | CodecError::TooManyFlags { .. } => {
            EvaluationError::parse_error(err.to_string())
        }
        CodecError::HttpStatus {
            error_code,
            message,
            ..
        } => match error_code.as_deref() {
            Some("FLAG_NOT_FOUND") => {
                EvaluationError::with_message(EvaluationErrorCode::FlagNotFound, message)
            }
            Some("PARSE_ERROR") => EvaluationError::parse_error(message),
            Some("INVALID_CONTEXT") => EvaluationError::invalid_context(message),
            Some("TARGETING_KEY_MISSING") => EvaluationError::targeting_key_missing(message),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::codec::OfrepFlagSuccess;

    #[test]
    fn snapshot_diff_keys_detects_added_removed_and_changed_entries() {
        let mut meta_a = JsonMap::new();
        meta_a.insert("owner".to_owned(), JsonValue::String("core".to_owned()));

        let snap1 = OfrepBulkSnapshot::from_payload(
            vec![
                OfrepFlagOutcome::Success(OfrepFlagSuccess {
                    key: "same".to_owned(),
                    value: Some(Value::Bool(true)),
                    variant: Some("on".to_owned()),
                    reason: "STATIC".to_owned(),
                    metadata: meta_a.clone(),
                }),
                OfrepFlagOutcome::Success(OfrepFlagSuccess {
                    key: "changed-val".to_owned(),
                    value: Some(Value::Int(1)),
                    variant: Some("v1".to_owned()),
                    reason: "STATIC".to_owned(),
                    metadata: JsonMap::new(),
                }),
                OfrepFlagOutcome::Success(OfrepFlagSuccess {
                    key: "removed".to_owned(),
                    value: Some(Value::String("bye".to_owned())),
                    variant: Some("old".to_owned()),
                    reason: "DEFAULT".to_owned(),
                    metadata: JsonMap::new(),
                }),
            ],
            None,
        );

        let snap2 = OfrepBulkSnapshot::from_payload(
            vec![
                OfrepFlagOutcome::Success(OfrepFlagSuccess {
                    key: "same".to_owned(),
                    value: Some(Value::Bool(true)),
                    variant: Some("on".to_owned()),
                    reason: "STATIC".to_owned(),
                    metadata: meta_a,
                }),
                OfrepFlagOutcome::Success(OfrepFlagSuccess {
                    key: "changed-val".to_owned(),
                    value: Some(Value::Int(2)),
                    variant: Some("v2".to_owned()),
                    reason: "STATIC".to_owned(),
                    metadata: JsonMap::new(),
                }),
                OfrepFlagOutcome::Success(OfrepFlagSuccess {
                    key: "added".to_owned(),
                    value: Some(Value::Bool(false)),
                    variant: Some("off".to_owned()),
                    reason: "STATIC".to_owned(),
                    metadata: JsonMap::new(),
                }),
            ],
            None,
        );

        assert_eq!(
            OfrepBulkSnapshot::diff_keys(None, &snap1),
            Vec::<String>::new()
        );
        assert_eq!(
            OfrepBulkSnapshot::diff_keys(Some(&snap1), &snap2),
            vec!["added", "changed-val", "removed"]
        );
    }

    #[cfg(not(all(
        feature = "rustls-no-provider",
        not(any(feature = "rustls", feature = "native-tls"))
    )))]
    mod http_client_tests {
        use super::*;

        #[tokio::test]
        async fn drop_cancels_internal_task_tracker_to_zero_tasks()
        -> Result<(), Box<dyn std::error::Error>> {
            let config = FlagshipClientConfig::builder("acct-1", "app-1")
                .base_url("http://127.0.0.1:9")
                .allow_insecure_http(true)
                .enable_sse(false)
                .poll_interval(Some(Duration::from_secs(60)))
                .request_timeout(Duration::from_secs(30))
                .connect_timeout(Duration::from_secs(30))
                .build()?;
            let provider = FlagshipClientProvider::new(config)?;
            let tracker = provider.task_tracker();

            // Spawn a tracked dummy task to verify Drop closes and cancels the tracker cleanly.
            let tok = tracker.child_token();
            let _handle = tracker.spawn(async move {
                tok.cancelled().await;
            })?;
            assert!(provider.active_task_count() > 0);

            drop(provider);
            clock::timeout(Duration::from_secs(5), tracker.wait())
                .await
                .map_err(|_| "dropping provider failed to cancel tracked tasks")?;
            assert_eq!(tracker.active_count(), 0);
            Ok(())
        }

        fn fill_internal_channel_to_capacity(
            internal_tx: &mpsc::Sender<InternalEvent>,
        ) -> Result<(), Box<dyn std::error::Error>> {
            for i in 0..INTERNAL_CHANNEL_CAPACITY {
                internal_tx
                    .try_send(InternalEvent::SseHintReceived {
                        connection_id: SseConnectionId::new(i as u64 + 1),
                        version: None,
                    })
                    .map_err(|_| "failed to fill internal_tx to capacity")?;
            }
            assert!(matches!(
                internal_tx.try_send(InternalEvent::SseHintReceived {
                    connection_id: SseConnectionId::new(999),
                    version: None,
                }),
                Err(mpsc::error::TrySendError::Full(_))
            ));
            Ok(())
        }

        fn transition_expect_fetch_bulk(
            runtime: &mut OwnerRuntime,
            event: ClientStreamEvent,
        ) -> Result<(ProviderGeneration, u64), Box<dyn std::error::Error>> {
            let placeholder =
                ClientStreamState::new(runtime.inner.retry_policy, runtime.inner.sse_retry_policy);
            let (next_state, effects) =
                std::mem::replace(&mut runtime.state, placeholder).transition(event);
            runtime.state = next_state;
            effects
                .into_iter()
                .find_map(|eff| match eff {
                    ClientStreamEffect::FetchBulk {
                        generation,
                        context_rev,
                        ..
                    } => Some((generation, context_rev)),
                    _ => None,
                })
                .ok_or_else(|| "expected FetchBulk effect".into())
        }

        async fn drive_panicking_bulk_unwind(
            runtime: &mut OwnerRuntime,
            generation: ProviderGeneration,
            context_rev: u64,
            pause_rx: &mut watch::Receiver<bool>,
            cmd_rx: &mut mpsc::Receiver<OwnerCommand>,
            internal_rx: &mut mpsc::Receiver<InternalEvent>,
            prefer_internal: &mut bool,
        ) -> Result<(), Box<dyn std::error::Error>> {
            let (outcome_tx, outcome_rx) = oneshot::channel();
            runtime.in_flight_bulk = Some(InFlightBulkFetch {
                generation,
                context_rev,
                target_epoch: runtime.applied_target_epoch,
                raw_context: runtime.current_raw_context.clone(),
                cancel: runtime.inner.tracker.child_token(),
                rx: outcome_rx,
            });
            let panic_task = runtime.inner.tracker.spawn(async move {
                let _sender = outcome_tx;
                #[allow(clippy::panic)]
                {
                    panic!("simulated raw panic inside bulk fetch task without catch_unwind");
                }
            })?;
            assert!(panic_task.await.is_err());

            let cancel = runtime.inner.tracker.token();
            let input = clock::timeout(
                Duration::from_secs(2),
                recv_next_owner_input(
                    &cancel,
                    pause_rx,
                    runtime.in_flight_bulk.as_mut().map(|b| &mut b.rx),
                    cmd_rx,
                    internal_rx,
                    prefer_internal,
                ),
            )
            .await
            .map_err(|_| "recv_next_owner_input timed out waiting for oneshot unwind")?;

            match input {
                OwnerInput::BulkCompleted(outcome_res) => {
                    assert!(outcome_res.is_err());
                    runtime.handle_in_flight_bulk_completed(outcome_res);
                    Ok(())
                }
                _ => Err("expected OwnerInput::BulkCompleted(Err) despite full internal_tx".into()),
            }
        }

        fn make_test_owner_runtime(
            inner: Arc<ClientProviderInner>,
            internal_tx: mpsc::Sender<InternalEvent>,
            init_tx: watch::Sender<InitOutcome>,
        ) -> Result<OwnerRuntime, Box<dyn std::error::Error>> {
            let initial_raw_ctx = EvaluationContext::new().with_targeting_key("u-1");
            let initial_ctx = normalize_context(&initial_raw_ctx)?;
            Ok(OwnerRuntime {
                state: ClientStreamState::new(inner.retry_policy, inner.sse_retry_policy)
                    .with_poll_interval(None)
                    .with_sse_enabled(false),
                inner,
                current_context: Some(initial_ctx),
                current_raw_context: initial_raw_ctx,
                committed_snapshot_context: None,
                current_context_rev: 0,
                applied_target_epoch: 1,
                internal_tx,
                retry_timer: TimerSlot::default(),
                reconnect_timer: TimerSlot::default(),
                poll_timer: TimerSlot::default(),
                sse_cancel: None,
                in_flight_bulk: None,
                pending_inactivity_delay: None,
                init_tx: Some(init_tx),
                reconcile_waiters: Vec::new(),
                last_error_msg: None,
                pending_flags_changed: Vec::new(),
            })
        }

        #[tokio::test]
        #[allow(clippy::too_many_lines)]
        async fn bulk_oneshot_unwind_settles_init_and_reconcile_even_when_internal_channel_is_full()
        -> Result<(), Box<dyn std::error::Error>> {
            let config = FlagshipClientConfig::builder("acct-1", "app-1")
                .base_url("http://127.0.0.1:9")
                .allow_insecure_http(true)
                .enable_sse(false)
                .poll_interval(None)
                .retry_policy(RetryPolicy {
                    base_delay: Duration::from_secs(60),
                    max_delay: Duration::from_secs(60),
                    max_retries: 4,
                    jitter_factor: 0.0,
                })
                .build()?;
            let provider = FlagshipClientProvider::new(config)?;
            let inner = Arc::clone(&provider.inner);
            let mut pause_rx = inner.pause_tx.subscribe();
            let (_cmd_tx, mut cmd_rx) = mpsc::channel::<OwnerCommand>(COMMAND_CHANNEL_CAPACITY);
            let (internal_tx, mut internal_rx) = mpsc::channel(INTERNAL_CHANNEL_CAPACITY);
            fill_internal_channel_to_capacity(&internal_tx)?;

            let (init_tx, init_rx) = watch::channel(InitOutcome::Pending);
            let mut runtime =
                make_test_owner_runtime(Arc::clone(&inner), internal_tx.clone(), init_tx)?;

            // Phase 1: Initial bulk fetch panics without catch_unwind while `internal_tx` is full.
            let (init_gen, init_rev) =
                transition_expect_fetch_bulk(&mut runtime, ClientStreamEvent::Start)?;
            let mut prefer_internal = true;
            drive_panicking_bulk_unwind(
                &mut runtime,
                init_gen,
                init_rev,
                &mut pause_rx,
                &mut cmd_rx,
                &mut internal_rx,
                &mut prefer_internal,
            )
            .await?;
            assert!(!runtime.state.refresh_in_flight());
            assert_eq!(provider.status(), ProviderStatus::Error);
            match init_rx.borrow().clone() {
                InitOutcome::Complete(Err(err)) => {
                    assert_eq!(err.code, EvaluationErrorCode::General);
                    assert!(err.to_string().contains("aborted unexpectedly"));
                }
                _ => return Err("initialize() watcher did not settle to General error".into()),
            }

            // Phase 2: Ready -> on_context_changed() task panics while `internal_tx` is still full.
            runtime.state = ClientStreamState::new(inner.retry_policy, inner.sse_retry_policy)
                .with_poll_interval(None)
                .with_sse_enabled(false);
            let (ready_gen, _) =
                transition_expect_fetch_bulk(&mut runtime, ClientStreamEvent::Start)?;
            runtime.handle_bulk_succeeded(
                BulkFetchSuccessData {
                    generation: ready_gen,
                    context_rev: 0,
                    snapshot: OfrepBulkSnapshot::from_payload(Vec::new(), None),
                    version: None,
                    etag: None,
                    ticket: None,
                    stream_url: None,
                    inactivity_delay: None,
                },
                runtime.current_raw_context.clone(),
                runtime.applied_target_epoch,
            );
            assert_eq!(provider.status(), ProviderStatus::Ready);
            assert!(matches!(
                internal_tx.try_send(InternalEvent::SseHintReceived {
                    connection_id: SseConnectionId::new(1000),
                    version: None,
                }),
                Err(mpsc::error::TrySendError::Full(_))
            ));

            runtime.current_context_rev = 1;
            let (reply_tx, reply_rx) = oneshot::channel();
            runtime.reconcile_waiters.push((1, reply_tx));
            let now = runtime.inner.clock.now().into_std();
            let (ctx_gen, ctx_rev) = transition_expect_fetch_bulk(
                &mut runtime,
                ClientStreamEvent::ContextChanged {
                    context_rev: 1,
                    clear_snapshot: false,
                    now,
                },
            )?;
            prefer_internal = false;
            drive_panicking_bulk_unwind(
                &mut runtime,
                ctx_gen,
                ctx_rev,
                &mut pause_rx,
                &mut cmd_rx,
                &mut internal_rx,
                &mut prefer_internal,
            )
            .await?;

            let ctx_err = reply_rx
                .await?
                .err()
                .ok_or("expected on_context_changed waiter to settle with error on unwind")?;
            assert_eq!(ctx_err.code, EvaluationErrorCode::General);
            assert!(ctx_err.to_string().contains("aborted unexpectedly"));
            assert!(!runtime.state.refresh_in_flight());
            assert_eq!(runtime.state.reconciliation(), ReconciliationState::Pending);
            assert!(runtime.reconcile_waiters.is_empty());

            runtime.cancel_all_children();
            inner.tracker.close_and_wait().await;
            assert_eq!(inner.tracker.active_count(), 0);
            Ok(())
        }

        fn build_epoch_guard_test_snapshot(version: ConfigVersion) -> Arc<OfrepBulkSnapshot> {
            Arc::new(OfrepBulkSnapshot::from_payload(
                vec![
                    OfrepFlagOutcome::Success(OfrepFlagSuccess {
                        key: "bool-flag".to_owned(),
                        value: Some(Value::Bool(true)),
                        variant: Some("on".to_owned()),
                        reason: "STATIC".to_owned(),
                        metadata: JsonMap::new(),
                    }),
                    OfrepFlagOutcome::Success(OfrepFlagSuccess {
                        key: "int-flag".to_owned(),
                        value: Some(Value::Int(42)),
                        variant: Some("forty-two".to_owned()),
                        reason: "STATIC".to_owned(),
                        metadata: JsonMap::new(),
                    }),
                    OfrepFlagOutcome::Success(OfrepFlagSuccess {
                        key: "float-flag".to_owned(),
                        value: Some(Value::Float(3.25)),
                        variant: Some("pi-ish".to_owned()),
                        reason: "STATIC".to_owned(),
                        metadata: JsonMap::new(),
                    }),
                    OfrepFlagOutcome::Success(OfrepFlagSuccess {
                        key: "str-flag".to_owned(),
                        value: Some(Value::String("alice-secret".to_owned())),
                        variant: Some("alice".to_owned()),
                        reason: "STATIC".to_owned(),
                        metadata: JsonMap::new(),
                    }),
                ],
                Some(version),
            ))
        }

        #[test]
        fn stale_context_epoch_guard_blocks_all_wait_free_readers()
        -> Result<(), Box<dyn std::error::Error>> {
            let config = FlagshipClientConfig::builder("acct-1", "app-1")
                .base_url("http://127.0.0.1:9")
                .allow_insecure_http(true)
                .enable_sse(false)
                .poll_interval(None)
                .build()?;
            let provider = FlagshipClientProvider::new(config)?;

            let version = ConfigVersion::new(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            )?;
            let snapshot = build_epoch_guard_test_snapshot(version.clone());

            // Hypothetically populate `published` with `context_epoch = 1` while
            // `required_context_epoch = 2`: every wait-free reader MUST refuse
            // to return the stale-epoch snapshot.
            provider
                .inner
                .required_context_epoch
                .store(2, Ordering::Release);
            provider
                .inner
                .published
                .store(Arc::new(PublishedClientState {
                    status: ProviderStatus::Ready,
                    context_epoch: 1,
                    snapshot: Some(Arc::clone(&snapshot)),
                }));

            assert_eq!(provider.status(), ProviderStatus::Ready);
            assert!(provider.snapshot().is_none());
            assert!(provider.snapshot_version().is_none());
            assert!(!provider.has_live_snapshot());
            assert!(!provider.resolve_bool_fast("bool-flag", false));
            assert_eq!(provider.resolve_int_fast("int-flag", -1), -1);
            assert!(
                (provider.resolve_float_fast("float-flag", -1.5) - (-1.5)).abs() < f64::EPSILON
            );

            let bool_err = provider
                .resolve_bool_with_default("bool-flag", false)
                .err()
                .ok_or("expected ProviderNotReady from resolve_bool_with_default")?;
            assert_eq!(bool_err.code, EvaluationErrorCode::ProviderNotReady);

            let sync_err = provider
                .resolve_bool_sync("bool-flag")
                .err()
                .ok_or("expected ProviderNotReady from resolve_bool_sync")?;
            assert_eq!(sync_err.code, EvaluationErrorCode::ProviderNotReady);

            let int_err = provider
                .resolve_int_with_default("int-flag", -1)
                .err()
                .ok_or("expected ProviderNotReady from resolve_int_with_default")?;
            assert_eq!(int_err.code, EvaluationErrorCode::ProviderNotReady);

            let float_err = provider
                .resolve_float_with_default("float-flag", -1.5)
                .err()
                .ok_or("expected ProviderNotReady from resolve_float_with_default")?;
            assert_eq!(float_err.code, EvaluationErrorCode::ProviderNotReady);

            let str_err = provider
                .resolve_string_with_default("str-flag", "fallback".to_owned())
                .err()
                .ok_or("expected ProviderNotReady from resolve_string_with_default")?;
            assert_eq!(str_err.code, EvaluationErrorCode::ProviderNotReady);

            // Positive control: once `context_epoch >= required_context_epoch`,
            // every wait-free reader serves the snapshot immediately.
            provider
                .inner
                .published
                .store(Arc::new(PublishedClientState {
                    status: ProviderStatus::Ready,
                    context_epoch: 2,
                    snapshot: Some(Arc::clone(&snapshot)),
                }));
            assert!(provider.snapshot().is_some());
            assert_eq!(provider.snapshot_version(), Some(version));
            assert!(provider.has_live_snapshot());
            assert!(provider.resolve_bool_fast("bool-flag", false));
            assert_eq!(provider.resolve_int_fast("int-flag", -1), 42);
            assert!((provider.resolve_float_fast("float-flag", -1.5) - 3.25).abs() < f64::EPSILON);
            assert!(
                provider
                    .resolve_bool_with_default("bool-flag", false)?
                    .value
            );

            // Fatal control: `Fatal` blocks every wait-free reader atomically.
            provider.inner.mark_fatal();
            assert_eq!(provider.status(), ProviderStatus::Fatal);
            assert!(provider.snapshot().is_none());
            assert!(provider.snapshot_version().is_none());
            assert!(!provider.has_live_snapshot());
            assert!(!provider.resolve_bool_fast("bool-flag", false));
            assert_eq!(provider.resolve_int_fast("int-flag", -1), -1);
            assert!(
                (provider.resolve_float_fast("float-flag", -1.5) - (-1.5)).abs() < f64::EPSILON
            );
            let fatal_err = provider
                .resolve_bool_with_default("bool-flag", false)
                .err()
                .ok_or("expected ProviderFatal after mark_fatal")?;
            assert_eq!(fatal_err.code, EvaluationErrorCode::ProviderFatal);

            Ok(())
        }

        #[test]
        fn fatal_status_is_monotonic_and_snapshot_debug_redacts_values()
        -> Result<(), Box<dyn std::error::Error>> {
            let config = FlagshipClientConfig::builder("acct-1", "app-1")
                .base_url("http://127.0.0.1:9")
                .allow_insecure_http(true)
                .enable_sse(false)
                .poll_interval(None)
                .build()?;
            let provider = FlagshipClientProvider::new(config)?;
            let version = ConfigVersion::new(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            )?;
            let snapshot = build_epoch_guard_test_snapshot(version);

            // Fatal monotonicity: `set_status` refuses to overwrite `Fatal` with any non-fatal status.
            provider.inner.mark_fatal();
            for status in [
                ProviderStatus::Ready,
                ProviderStatus::Stale,
                ProviderStatus::Reconciling,
                ProviderStatus::Error,
                ProviderStatus::NotReady,
            ] {
                provider.inner.set_status(status);
                assert_eq!(provider.status(), ProviderStatus::Fatal);
            }

            // Debug redaction: `OfrepBulkSnapshot`'s `Debug` impl shows only flag count & version.
            let debug_repr = format!("{snapshot:?}");
            assert!(debug_repr.contains("flag_count: 4"));
            assert!(debug_repr.contains("version:"));
            assert!(
                !debug_repr.contains("alice-secret"),
                "OfrepBulkSnapshot Debug output must redact flag values: {debug_repr}"
            );

            Ok(())
        }

        #[test]
        fn clear_snapshot_for_epoch_is_monotonic_and_unconditionally_clears_published()
        -> Result<(), Box<dyn std::error::Error>> {
            let config = FlagshipClientConfig::builder("acct-1", "app-1")
                .base_url("http://127.0.0.1:9")
                .allow_insecure_http(true)
                .enable_sse(false)
                .poll_interval(None)
                .build()?;
            let provider = FlagshipClientProvider::new(config)?;
            let version = ConfigVersion::new(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            )?;
            let snapshot = build_epoch_guard_test_snapshot(version);

            // Seed `required_context_epoch = 5` and a published snapshot at epoch 5 with status Error.
            provider
                .inner
                .required_context_epoch
                .store(5, Ordering::Release);
            provider
                .inner
                .published
                .store(Arc::new(PublishedClientState {
                    status: ProviderStatus::Error,
                    context_epoch: 5,
                    snapshot: Some(Arc::clone(&snapshot)),
                }));

            // Invoking with a LOWER epoch (2) must NEVER lower `required_context_epoch`
            // AND must still unconditionally clear `published` while preserving `Error` status.
            provider.inner.clear_snapshot_for_epoch(2);
            assert_eq!(
                provider
                    .inner
                    .required_context_epoch
                    .load(Ordering::Acquire),
                5,
                "clear_snapshot_for_epoch must never lower required_context_epoch"
            );
            let cleared = provider.inner.published.load();
            assert_eq!(cleared.status, ProviderStatus::Error);
            assert_eq!(cleared.context_epoch, 0);
            assert!(cleared.snapshot.is_none());

            // Invoking with a HIGHER epoch (7) advances `required_context_epoch` and preserves Fatal.
            provider.inner.mark_fatal();
            provider.inner.clear_snapshot_for_epoch(7);
            assert_eq!(
                provider
                    .inner
                    .required_context_epoch
                    .load(Ordering::Acquire),
                7
            );
            assert_eq!(provider.status(), ProviderStatus::Fatal);
            assert!(provider.inner.published.load().snapshot.is_none());

            Ok(())
        }
    }
}
