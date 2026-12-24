//! High-level ergonomic Cloudflare Flagship facades built directly over
//! OpenFeature v0.9.0.
//!
//! # Choosing Between [`FlagshipClient`] and [`FlagshipStaticClient`]
//!
//! - [`FlagshipClient`] is the **server-side / dynamic-context** facade backed
//!   by [`OpenFeature`] + [`DynamicClient`] + [`FlagshipServerProvider`]. Every
//!   evaluation accepts a per-request [`EvaluationContext`].
//!   - [`FlagshipServerConfig`] defaults to [`crate::providers::ServerEvaluationMode::Remote`],
//!     where flag reads perform network I/O and **must** use the async getters
//!     (`*_value_async` / `*_details_async`); calling synchronous getters
//!     (`*_value` / `*_details`) in `Remote` mode returns the caller's default
//!     with [`crate::openfeature::EvaluationErrorCode::General`].
//!   - Configure `.mode(ServerEvaluationMode::Local)` to evaluate locally
//!     against polled `/definitions` snapshots; in `Local` mode, synchronous
//!     getters execute wait-free with zero I/O.
//! - [`FlagshipStaticClient`] is the **client-side / static-context** facade
//!   backed by [`StaticOpenFeature`] + [`StaticClient`] + [`FlagshipClientProvider`]
//!   (OFREP bulk evaluation + SSE notifications). Context is set once and
//!   reconciled asynchronously via [`FlagshipStaticClient::set_context`], and
//!   all flag getters read wait-free from the latest reconciled snapshot.

use std::fmt;
use std::sync::Arc;

use crate::eval::Value;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::openfeature::{
    DynamicClient, EvaluationContext, EvaluationDetails, EvaluationError, EventDetails,
    EventStream, Hook, OpenFeature, ProviderEvent, ProviderKind, ProviderMetadata, ProviderStatus,
    StaticClient, StaticOpenFeature, Subscription,
};
use crate::providers::{
    ClientConfigError, FlagshipClientConfig, FlagshipClientProvider, FlagshipServerConfig,
    FlagshipServerProvider, ServerConfigError,
};

/// Error returned when constructing or initializing a [`FlagshipClient`] or
/// [`FlagshipStaticClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FlagshipError {
    /// Server provider configuration validation failed.
    ServerConfig(ServerConfigError),
    /// Client provider configuration validation failed.
    ClientConfig(ClientConfigError),
    /// Provider initialization or evaluation failed.
    Evaluation(EvaluationError),
}

impl From<ServerConfigError> for FlagshipError {
    fn from(err: ServerConfigError) -> Self {
        Self::ServerConfig(err)
    }
}

impl From<ClientConfigError> for FlagshipError {
    fn from(err: ClientConfigError) -> Self {
        Self::ClientConfig(err)
    }
}

impl From<EvaluationError> for FlagshipError {
    fn from(err: EvaluationError) -> Self {
        Self::Evaluation(err)
    }
}

impl fmt::Display for FlagshipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ServerConfig(err) => fmt::Display::fmt(err, f),
            Self::ClientConfig(err) => fmt::Display::fmt(err, f),
            Self::Evaluation(err) => fmt::Display::fmt(err, f),
        }
    }
}

impl std::error::Error for FlagshipError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ServerConfig(err) => Some(err),
            Self::ClientConfig(err) => Some(err),
            Self::Evaluation(err) => Some(err),
        }
    }
}

/// Batteries-included ergonomic Cloudflare Flagship facade for **server-side /
/// dynamic-context** flag evaluation backed by [`OpenFeature`] and
/// [`DynamicClient`].
///
/// For client-side / static-context evaluation (OFREP bulk + SSE), see
/// [`FlagshipStaticClient`] (or [`FlagshipClient::new_client`]).
///
/// # Remote vs. Local Evaluation Mode
///
/// [`FlagshipServerConfig`] defaults to
/// [`crate::providers::ServerEvaluationMode::Remote`], where every evaluation
/// calls `/evaluate` over HTTP (with optional TTL caching):
/// - In `Remote` mode, use the **async** getters (`*_value_async` /
///   `*_details_async`). Calling synchronous getters (`*_value` / `*_details`)
///   in `Remote` mode returns the caller's default with
///   [`crate::openfeature::EvaluationErrorCode::General`].
/// - In [`crate::providers::ServerEvaluationMode::Local`] mode, definitions are
///   polled in the background and both synchronous and asynchronous getters
///   execute wait-free with zero network I/O.
///
/// Cheap to clone (`Arc`-backed). Exposes full OpenFeature interoperability via
/// [`Self::openfeature`] and [`Self::dynamic_client`].
#[derive(Debug, Clone)]
pub struct FlagshipClient {
    api: OpenFeature,
    client: DynamicClient,
    server_provider: Option<Arc<FlagshipServerProvider>>,
}

impl FlagshipClient {
    /// Constructs and initializes a [`FlagshipClient`] from a validated
    /// [`FlagshipServerConfig`].
    ///
    /// - In `Remote` mode (the default), connects immediately with zero startup
    ///   network I/O; use `*_value_async` / `*_details_async` getters.
    /// - In `Local` mode, awaits the initial `/definitions` snapshot before
    ///   returning; synchronous `*_value` / `*_details` getters run wait-free.
    ///
    /// # Errors
    ///
    /// Returns [`FlagshipError`] if transport construction or initial local
    /// snapshot loading fails (shutting down the internally created provider on
    /// error so no background retries linger).
    pub async fn new_server(config: FlagshipServerConfig) -> Result<Self, FlagshipError> {
        let provider = Arc::new(FlagshipServerProvider::new(config)?);
        match Self::from_server_provider(Arc::clone(&provider)).await {
            Ok(client) => Ok(client),
            Err(err) => {
                provider.shutdown().await;
                Err(FlagshipError::from(err))
            }
        }
    }

    /// Initializes a [`FlagshipClient`] backed by an already constructed
    /// [`FlagshipServerProvider`].
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if provider initialization fails. Because
    /// the caller still holds an `Arc<FlagshipServerProvider>`, call
    /// `provider.shutdown().await` on error if you want to stop background
    /// polling/retries immediately.
    pub async fn from_server_provider(
        provider: Arc<FlagshipServerProvider>,
    ) -> Result<Self, EvaluationError> {
        let api = OpenFeature::new();
        api.set_provider_and_wait(Arc::clone(&provider)).await?;
        let client = api.client();
        Ok(Self {
            api,
            client,
            server_provider: Some(provider),
        })
    }

    /// Initializes a [`FlagshipClient`] backed by any dynamic-context-compatible
    /// [`ProviderKind`] (for example [`crate::openfeature::InMemoryProvider`] in
    /// unit tests).
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] with
    /// [`crate::openfeature::EvaluationErrorCode::InvalidContext`] if a
    /// static-context-only [`FlagshipClientProvider`] is passed (use
    /// [`FlagshipStaticClient`] instead), or if provider initialization fails.
    pub async fn from_provider(provider: impl Into<ProviderKind>) -> Result<Self, EvaluationError> {
        let kind = provider.into();
        if kind.requires_static_context() {
            return Err(EvaluationError::invalid_context(
                "FlagshipClientProvider uses static-context evaluation and cannot be used with \
                 dynamic FlagshipClient; use FlagshipStaticClient or StaticOpenFeature instead",
            ));
        }
        let server_provider = match &kind {
            ProviderKind::FlagshipServer(p) => Some(Arc::clone(p)),
            _ => None,
        };
        let api = OpenFeature::new();
        api.set_provider_and_wait(kind).await?;
        let client = api.client();
        Ok(Self {
            api,
            client,
            server_provider,
        })
    }

    /// Convenience constructor building and initializing a static-context
    /// [`FlagshipStaticClient`] (OFREP bulk + SSE) for `initial_context`.
    ///
    /// # Errors
    ///
    /// Returns [`FlagshipError`] if configuration, transport construction, or
    /// initial OFREP bulk evaluation fails.
    pub async fn new_client(
        config: FlagshipClientConfig,
        initial_context: EvaluationContext,
    ) -> Result<FlagshipStaticClient, FlagshipError> {
        FlagshipStaticClient::new(config, initial_context).await
    }

    /// Returns the underlying [`OpenFeature`] API instance.
    #[must_use]
    pub const fn openfeature(&self) -> &OpenFeature {
        &self.api
    }

    /// Returns the underlying OpenFeature [`DynamicClient`].
    #[must_use]
    pub const fn dynamic_client(&self) -> &DynamicClient {
        &self.client
    }

    /// Returns the underlying [`FlagshipServerProvider`], if constructed with one.
    #[must_use]
    pub const fn server_provider(&self) -> Option<&Arc<FlagshipServerProvider>> {
        self.server_provider.as_ref()
    }

    /// Registers an API-scoped OpenFeature [`Hook`] (e.g., [`crate::hooks::TelemetryHook`]
    /// or [`crate::hooks::LoggingHook`]).
    pub fn add_hook(&self, hook: Arc<dyn Hook>) {
        self.api.add_hook(hook);
    }

    /// Sets the global [`EvaluationContext`] applied as the lowest-precedence layer.
    pub fn set_global_context(&self, context: EvaluationContext) {
        self.api.set_context(context);
    }

    /// Subscribes a synchronous handler to `event`.
    pub fn on(
        &self,
        event: ProviderEvent,
        handler: impl Fn(&EventDetails) + Send + Sync + 'static,
    ) -> Subscription {
        self.api.on(event, handler)
    }

    /// Subscribes an async [`EventStream`] for `event`.
    #[must_use]
    pub fn event_stream(&self, event: ProviderEvent) -> EventStream {
        self.api.event_stream(event)
    }

    /// Returns the bound provider's current [`ProviderStatus`].
    #[must_use]
    pub fn provider_status(&self) -> ProviderStatus {
        self.api.provider_status()
    }

    /// Returns the bound provider's [`ProviderMetadata`].
    #[must_use]
    pub fn provider_metadata(&self) -> ProviderMetadata {
        self.api.provider_metadata()
    }

    // ---- Synchronous evaluation methods (wait-free in Local / InMemory mode) ----

    /// Evaluates a boolean flag synchronously.
    #[must_use]
    pub fn bool_value(&self, key: &str, default: bool, ctx: &EvaluationContext) -> bool {
        self.client.bool_value(key, default, ctx)
    }

    /// Evaluates a boolean flag synchronously, returning [`EvaluationDetails`].
    #[must_use]
    pub fn bool_details(
        &self,
        key: &str,
        default: bool,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<bool> {
        self.client.bool_details(key, default, ctx)
    }

    /// Evaluates a string flag synchronously.
    #[must_use]
    pub fn string_value(
        &self,
        key: &str,
        default: impl Into<String>,
        ctx: &EvaluationContext,
    ) -> String {
        self.client.string_value(key, default, ctx)
    }

    /// Evaluates a string flag synchronously, returning [`EvaluationDetails`].
    #[must_use]
    pub fn string_details(
        &self,
        key: &str,
        default: impl Into<String>,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<String> {
        self.client.string_details(key, default, ctx)
    }

    /// Evaluates an integer (`i64`) flag synchronously.
    #[must_use]
    pub fn int_value(&self, key: &str, default: i64, ctx: &EvaluationContext) -> i64 {
        self.client.int_value(key, default, ctx)
    }

    /// Evaluates an integer (`i64`) flag synchronously, returning [`EvaluationDetails`].
    #[must_use]
    pub fn int_details(
        &self,
        key: &str,
        default: i64,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<i64> {
        self.client.int_details(key, default, ctx)
    }

    /// Evaluates a floating-point (`f64`) flag synchronously.
    #[must_use]
    pub fn float_value(&self, key: &str, default: f64, ctx: &EvaluationContext) -> f64 {
        self.client.float_value(key, default, ctx)
    }

    /// Evaluates a floating-point (`f64`) flag synchronously, returning [`EvaluationDetails`].
    #[must_use]
    pub fn float_details(
        &self,
        key: &str,
        default: f64,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<f64> {
        self.client.float_details(key, default, ctx)
    }

    /// Evaluates a raw structured [`Value`] flag synchronously.
    #[must_use]
    pub fn value(&self, key: &str, default: Value, ctx: &EvaluationContext) -> Value {
        self.client.value(key, default, ctx)
    }

    /// Evaluates a raw structured [`Value`] flag synchronously, returning [`EvaluationDetails`].
    #[must_use]
    pub fn value_details(
        &self,
        key: &str,
        default: Value,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<Value> {
        self.client.value_details(key, default, ctx)
    }

    /// Evaluates a structured flag synchronously into typed `T`.
    #[must_use]
    pub fn object_value<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        ctx: &EvaluationContext,
    ) -> T {
        self.client.object_value(key, default, ctx)
    }

    /// Evaluates a structured flag synchronously into typed `T`, returning [`EvaluationDetails`].
    #[must_use]
    pub fn object_details<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<T> {
        self.client.object_details(key, default, ctx)
    }

    // ---- Asynchronous evaluation methods (works in both Remote and Local mode) ----

    /// Evaluates a boolean flag asynchronously.
    pub async fn bool_value_async(
        &self,
        key: &str,
        default: bool,
        ctx: &EvaluationContext,
    ) -> bool {
        self.client.bool_value_async(key, default, ctx).await
    }

    /// Evaluates a boolean flag asynchronously, returning [`EvaluationDetails`].
    pub async fn bool_details_async(
        &self,
        key: &str,
        default: bool,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<bool> {
        self.client.bool_details_async(key, default, ctx).await
    }

    /// Evaluates a string flag asynchronously.
    pub async fn string_value_async(
        &self,
        key: &str,
        default: impl Into<String>,
        ctx: &EvaluationContext,
    ) -> String {
        self.client.string_value_async(key, default, ctx).await
    }

    /// Evaluates a string flag asynchronously, returning [`EvaluationDetails`].
    pub async fn string_details_async(
        &self,
        key: &str,
        default: impl Into<String>,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<String> {
        self.client.string_details_async(key, default, ctx).await
    }

    /// Evaluates an integer (`i64`) flag asynchronously.
    pub async fn int_value_async(&self, key: &str, default: i64, ctx: &EvaluationContext) -> i64 {
        self.client.int_value_async(key, default, ctx).await
    }

    /// Evaluates an integer (`i64`) flag asynchronously, returning [`EvaluationDetails`].
    pub async fn int_details_async(
        &self,
        key: &str,
        default: i64,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<i64> {
        self.client.int_details_async(key, default, ctx).await
    }

    /// Evaluates a floating-point (`f64`) flag asynchronously.
    pub async fn float_value_async(&self, key: &str, default: f64, ctx: &EvaluationContext) -> f64 {
        self.client.float_value_async(key, default, ctx).await
    }

    /// Evaluates a floating-point (`f64`) flag asynchronously, returning [`EvaluationDetails`].
    pub async fn float_details_async(
        &self,
        key: &str,
        default: f64,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<f64> {
        self.client.float_details_async(key, default, ctx).await
    }

    /// Evaluates a raw structured [`Value`] flag asynchronously.
    pub async fn value_async(&self, key: &str, default: Value, ctx: &EvaluationContext) -> Value {
        self.client.value_async(key, default, ctx).await
    }

    /// Evaluates a raw structured [`Value`] flag asynchronously, returning [`EvaluationDetails`].
    pub async fn value_details_async(
        &self,
        key: &str,
        default: Value,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<Value> {
        self.client.value_details_async(key, default, ctx).await
    }

    /// Evaluates a structured flag asynchronously into typed `T`.
    pub async fn object_value_async<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        ctx: &EvaluationContext,
    ) -> T {
        self.client.object_value_async(key, default, ctx).await
    }

    /// Evaluates a structured flag asynchronously into typed `T`, returning [`EvaluationDetails`].
    pub async fn object_details_async<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<T> {
        self.client.object_details_async(key, default, ctx).await
    }

    /// Gracefully shuts down the underlying OpenFeature registry and provider.
    pub async fn shutdown(&self) {
        self.api.shutdown().await;
    }
}

/// Batteries-included ergonomic Cloudflare Flagship facade for **client-side /
/// static-context** (OFREP bulk + SSE) evaluation backed by
/// [`StaticOpenFeature`] and [`StaticClient`].
///
/// For server-side / per-request dynamic-context evaluation, see
/// [`FlagshipClient`].
///
/// Flag reads are wait-free lookups against the latest reconciled snapshot;
/// context changes reconcile asynchronously via [`Self::set_context`].
#[derive(Debug, Clone)]
pub struct FlagshipStaticClient {
    api: StaticOpenFeature,
    client: StaticClient,
    client_provider: Option<Arc<FlagshipClientProvider>>,
}

impl FlagshipStaticClient {
    /// Constructs and initializes a [`FlagshipStaticClient`] from a validated
    /// [`FlagshipClientConfig`] and `initial_context`.
    ///
    /// # Errors
    ///
    /// Returns [`FlagshipError`] if transport construction or initial OFREP
    /// bulk evaluation fails (shutting down the internally created provider on
    /// error so no background retries linger).
    pub async fn new(
        config: FlagshipClientConfig,
        initial_context: EvaluationContext,
    ) -> Result<Self, FlagshipError> {
        let provider = Arc::new(FlagshipClientProvider::new(config)?);
        match Self::from_client_provider(Arc::clone(&provider), initial_context).await {
            Ok(client) => Ok(client),
            Err(err) => {
                provider.shutdown().await;
                Err(FlagshipError::from(err))
            }
        }
    }

    /// Initializes a [`FlagshipStaticClient`] backed by an already constructed
    /// [`FlagshipClientProvider`] and `initial_context`.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if provider initialization fails. Because
    /// the caller still holds an `Arc<FlagshipClientProvider>`, call
    /// `provider.shutdown().await` on error if you want to stop background
    /// retries immediately.
    pub async fn from_client_provider(
        provider: Arc<FlagshipClientProvider>,
        initial_context: EvaluationContext,
    ) -> Result<Self, EvaluationError> {
        let api = StaticOpenFeature::new();
        api.set_context(initial_context).await?;
        api.set_provider_and_wait(Arc::clone(&provider)).await?;
        let client = api.client();
        Ok(Self {
            api,
            client,
            client_provider: Some(provider),
        })
    }

    /// Initializes a [`FlagshipStaticClient`] backed by any [`ProviderKind`].
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if provider initialization fails.
    pub async fn from_provider(
        provider: impl Into<ProviderKind>,
        initial_context: EvaluationContext,
    ) -> Result<Self, EvaluationError> {
        let kind = provider.into();
        let client_provider = match &kind {
            ProviderKind::FlagshipClient(p) => Some(Arc::clone(p)),
            _ => None,
        };
        let api = StaticOpenFeature::new();
        api.set_context(initial_context).await?;
        api.set_provider_and_wait(kind).await?;
        let client = api.client();
        Ok(Self {
            api,
            client,
            client_provider,
        })
    }

    /// Returns the underlying [`StaticOpenFeature`] API instance.
    #[must_use]
    pub const fn openfeature(&self) -> &StaticOpenFeature {
        &self.api
    }

    /// Returns the underlying OpenFeature [`StaticClient`].
    #[must_use]
    pub const fn static_client(&self) -> &StaticClient {
        &self.client
    }

    /// Returns the underlying [`FlagshipClientProvider`], if constructed with one.
    #[must_use]
    pub const fn client_provider(&self) -> Option<&Arc<FlagshipClientProvider>> {
        self.client_provider.as_ref()
    }

    /// Updates the static [`EvaluationContext`] and reconciles the underlying provider.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if reconciliation fails.
    pub async fn set_context(&self, context: EvaluationContext) -> Result<(), EvaluationError> {
        self.api.set_context(context).await
    }

    /// Returns a cloned copy of the committed static [`EvaluationContext`].
    #[must_use]
    pub fn context(&self) -> EvaluationContext {
        self.api.context()
    }

    /// Losslessly pauses background SSE streaming and fallback polling if backed
    /// by [`FlagshipClientProvider`].
    ///
    /// See [`FlagshipClientProvider::pause`] for deferred context-reconciliation
    /// semantics while paused.
    pub fn pause(&self) {
        if let Some(provider) = &self.client_provider {
            provider.pause();
        }
    }

    /// Losslessly resumes background refreshes, deferred context reconciliation,
    /// and SSE streaming if backed by [`FlagshipClientProvider`].
    pub fn resume(&self) {
        if let Some(provider) = &self.client_provider {
            provider.resume();
        }
    }

    /// Registers an API-scoped OpenFeature [`Hook`].
    pub fn add_hook(&self, hook: Arc<dyn Hook>) {
        self.api.add_hook(hook);
    }

    /// Subscribes a synchronous handler to `event`.
    pub fn on(
        &self,
        event: ProviderEvent,
        handler: impl Fn(&EventDetails) + Send + Sync + 'static,
    ) -> Subscription {
        self.api.on(event, handler)
    }

    /// Subscribes an async [`EventStream`] for `event`.
    #[must_use]
    pub fn event_stream(&self, event: ProviderEvent) -> EventStream {
        self.api.event_stream(event)
    }

    /// Returns the bound provider's current [`ProviderStatus`].
    #[must_use]
    pub fn provider_status(&self) -> ProviderStatus {
        self.api.provider_status()
    }

    /// Returns the bound provider's [`ProviderMetadata`].
    #[must_use]
    pub fn provider_metadata(&self) -> ProviderMetadata {
        self.api.provider_metadata()
    }

    // ---- Wait-free synchronous evaluation methods ----

    /// Evaluates a boolean flag synchronously using the reconciled static context.
    #[must_use]
    pub fn bool_value(&self, key: &str, default: bool) -> bool {
        self.client.bool_value(key, default)
    }

    /// Evaluates a boolean flag synchronously, returning [`EvaluationDetails`].
    #[must_use]
    pub fn bool_details(&self, key: &str, default: bool) -> EvaluationDetails<bool> {
        self.client.bool_details(key, default)
    }

    /// Evaluates a string flag synchronously.
    #[must_use]
    pub fn string_value(&self, key: &str, default: impl Into<String>) -> String {
        self.client.string_value(key, default)
    }

    /// Evaluates a string flag synchronously, returning [`EvaluationDetails`].
    #[must_use]
    pub fn string_details(
        &self,
        key: &str,
        default: impl Into<String>,
    ) -> EvaluationDetails<String> {
        self.client.string_details(key, default)
    }

    /// Evaluates an integer (`i64`) flag synchronously.
    #[must_use]
    pub fn int_value(&self, key: &str, default: i64) -> i64 {
        self.client.int_value(key, default)
    }

    /// Evaluates an integer (`i64`) flag synchronously, returning [`EvaluationDetails`].
    #[must_use]
    pub fn int_details(&self, key: &str, default: i64) -> EvaluationDetails<i64> {
        self.client.int_details(key, default)
    }

    /// Evaluates a floating-point (`f64`) flag synchronously.
    #[must_use]
    pub fn float_value(&self, key: &str, default: f64) -> f64 {
        self.client.float_value(key, default)
    }

    /// Evaluates a floating-point (`f64`) flag synchronously, returning [`EvaluationDetails`].
    #[must_use]
    pub fn float_details(&self, key: &str, default: f64) -> EvaluationDetails<f64> {
        self.client.float_details(key, default)
    }

    /// Evaluates a raw structured [`Value`] flag synchronously.
    #[must_use]
    pub fn value(&self, key: &str, default: Value) -> Value {
        self.client.value(key, default)
    }

    /// Evaluates a raw structured [`Value`] flag synchronously, returning [`EvaluationDetails`].
    #[must_use]
    pub fn value_details(&self, key: &str, default: Value) -> EvaluationDetails<Value> {
        self.client.value_details(key, default)
    }

    /// Evaluates a structured flag synchronously into typed `T`.
    #[must_use]
    pub fn object_value<T: DeserializeOwned + Serialize>(&self, key: &str, default: T) -> T {
        self.client.object_value(key, default)
    }

    /// Evaluates a structured flag synchronously into typed `T`, returning [`EvaluationDetails`].
    #[must_use]
    pub fn object_details<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
    ) -> EvaluationDetails<T> {
        self.client.object_details(key, default)
    }

    // ---- Asynchronous evaluation methods ----

    /// Evaluates a boolean flag asynchronously.
    pub async fn bool_value_async(&self, key: &str, default: bool) -> bool {
        self.client.bool_value_async(key, default).await
    }

    /// Evaluates a boolean flag asynchronously, returning [`EvaluationDetails`].
    pub async fn bool_details_async(&self, key: &str, default: bool) -> EvaluationDetails<bool> {
        self.client.bool_details_async(key, default).await
    }

    /// Evaluates a string flag asynchronously.
    pub async fn string_value_async(&self, key: &str, default: impl Into<String>) -> String {
        self.client.string_value_async(key, default).await
    }

    /// Evaluates a string flag asynchronously, returning [`EvaluationDetails`].
    pub async fn string_details_async(
        &self,
        key: &str,
        default: impl Into<String>,
    ) -> EvaluationDetails<String> {
        self.client.string_details_async(key, default).await
    }

    /// Evaluates an integer (`i64`) flag asynchronously.
    pub async fn int_value_async(&self, key: &str, default: i64) -> i64 {
        self.client.int_value_async(key, default).await
    }

    /// Evaluates an integer (`i64`) flag asynchronously, returning [`EvaluationDetails`].
    pub async fn int_details_async(&self, key: &str, default: i64) -> EvaluationDetails<i64> {
        self.client.int_details_async(key, default).await
    }

    /// Evaluates a floating-point (`f64`) flag asynchronously.
    pub async fn float_value_async(&self, key: &str, default: f64) -> f64 {
        self.client.float_value_async(key, default).await
    }

    /// Evaluates a floating-point (`f64`) flag asynchronously, returning [`EvaluationDetails`].
    pub async fn float_details_async(&self, key: &str, default: f64) -> EvaluationDetails<f64> {
        self.client.float_details_async(key, default).await
    }

    /// Evaluates a raw structured [`Value`] flag asynchronously.
    pub async fn value_async(&self, key: &str, default: Value) -> Value {
        self.client.value_async(key, default).await
    }

    /// Evaluates a raw structured [`Value`] flag asynchronously, returning [`EvaluationDetails`].
    pub async fn value_details_async(&self, key: &str, default: Value) -> EvaluationDetails<Value> {
        self.client.value_details_async(key, default).await
    }

    /// Evaluates a structured flag asynchronously into typed `T`.
    pub async fn object_value_async<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
    ) -> T {
        self.client.object_value_async(key, default).await
    }

    /// Evaluates a structured flag asynchronously into typed `T`, returning [`EvaluationDetails`].
    pub async fn object_details_async<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
    ) -> EvaluationDetails<T> {
        self.client.object_details_async(key, default).await
    }

    /// Gracefully shuts down the underlying OpenFeature registry, provider, and SSE stream.
    pub async fn shutdown(&self) {
        self.api.shutdown().await;
    }
}
