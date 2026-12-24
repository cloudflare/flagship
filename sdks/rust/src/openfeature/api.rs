//! OpenFeature v0.9.0 top-level API facades: [`OpenFeature`] (dynamic-context paradigm)
//! and [`StaticOpenFeature`] (static-context paradigm).

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use super::client::{DynamicClient, StaticClient};
use super::context::EvaluationContext;
use super::error::EvaluationError;
use super::events::{
    EventDetails, EventStream, HandlerScope, ProviderEvent, ProviderStatus, Subscription,
};
use super::hooks::Hook;
use super::metadata::ProviderMetadata;
use super::provider::ProviderKind;
use super::registry::ProviderRegistry;

static GLOBAL_OPENFEATURE: OnceLock<OpenFeature> = OnceLock::new();

/// Dynamic-context OpenFeature v0.9.0 API entrypoint.
///
/// Supports both isolated instances via [`OpenFeature::new`] (recommended for tests
/// and dependency-injected services) and a process-wide singleton via [`OpenFeature::global`].
#[derive(Debug, Clone)]
pub struct OpenFeature {
    registry: Arc<ProviderRegistry>,
}

impl Default for OpenFeature {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenFeature {
    /// Creates a new isolated [`OpenFeature`] API instance initialized with [`super::provider::NoOpProvider`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            registry: ProviderRegistry::new(false),
        }
    }

    /// Configures the per-provider shutdown timeout (builder form; defaults to 10s).
    #[must_use]
    pub fn with_shutdown_timeout(self, timeout: Duration) -> Self {
        self.registry.set_shutdown_timeout(timeout);
        self
    }

    /// Sets the per-provider shutdown timeout (defaults to 10s).
    pub fn set_shutdown_timeout(&self, timeout: Duration) {
        self.registry.set_shutdown_timeout(timeout);
    }

    /// Returns the currently configured per-provider shutdown timeout.
    #[must_use]
    pub fn shutdown_timeout(&self) -> Duration {
        self.registry.shutdown_timeout()
    }

    /// Returns the process-wide global [`OpenFeature`] singleton.
    #[must_use]
    pub fn global() -> &'static Self {
        GLOBAL_OPENFEATURE.get_or_init(Self::new)
    }

    /// Sets the default provider synchronously.
    ///
    /// If the provider requires asynchronous initialization, initialization is spawned
    /// onto the active Tokio runtime.
    pub fn set_provider(&self, provider: impl Into<ProviderKind>) {
        self.registry.set_provider(None, provider.into());
    }

    /// Sets the default provider and awaits its initialization (and shutdown of any
    /// replaced provider that is no longer bound to any domain).
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if provider initialization fails.
    pub async fn set_provider_and_wait(
        &self,
        provider: impl Into<ProviderKind>,
    ) -> Result<(), EvaluationError> {
        self.registry
            .set_provider_and_wait(None, provider.into())
            .await
    }

    /// Binds `provider` to a specific `domain` synchronously.
    pub fn set_domain_provider(
        &self,
        domain: impl Into<Arc<str>>,
        provider: impl Into<ProviderKind>,
    ) {
        self.registry
            .set_provider(Some(domain.into()), provider.into());
    }

    /// Binds `provider` to `domain` and awaits its initialization.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if provider initialization fails.
    pub async fn set_domain_provider_and_wait(
        &self,
        domain: impl Into<Arc<str>>,
        provider: impl Into<ProviderKind>,
    ) -> Result<(), EvaluationError> {
        self.registry
            .set_provider_and_wait(Some(domain.into()), provider.into())
            .await
    }

    /// Sets the global [`EvaluationContext`] (lowest precedence layer).
    pub fn set_context(&self, context: EvaluationContext) {
        self.registry.set_global_context_sync(context);
    }

    /// Returns a cloned copy of the global [`EvaluationContext`].
    #[must_use]
    pub fn context(&self) -> EvaluationContext {
        self.registry.global_context()
    }

    /// Appends a single API-scoped global [`Hook`].
    pub fn add_hook(&self, hook: Arc<dyn Hook>) {
        self.registry.add_hooks([hook]);
    }

    /// Appends multiple API-scoped global [`Hook`]s.
    pub fn add_hooks(&self, hooks: impl IntoIterator<Item = Arc<dyn Hook>>) {
        self.registry.add_hooks(hooks);
    }

    /// Registers a synchronous API-level event handler observing events from all bound providers.
    ///
    /// If the default provider is already in a matching sticky state (`Ready`, `Error`, `Fatal`,
    /// `Stale`, or `Reconciling`), the handler is invoked immediately.
    pub fn on(
        &self,
        event: ProviderEvent,
        handler: impl Fn(&EventDetails) + Send + Sync + 'static,
    ) -> Subscription {
        self.registry
            .subscribe(HandlerScope::Api, event, Arc::new(handler))
    }

    /// Registers an async [`EventStream`] observing `event` across all bound providers.
    #[must_use]
    pub fn event_stream(&self, event: ProviderEvent) -> EventStream {
        self.registry.subscribe_stream(HandlerScope::Api, event)
    }

    /// Returns metadata for the default provider.
    #[must_use]
    pub fn provider_metadata(&self) -> ProviderMetadata {
        self.registry.provider_metadata(None)
    }

    /// Returns metadata for the provider bound to `domain` (falling back to default).
    #[must_use]
    pub fn domain_provider_metadata(&self, domain: &str) -> ProviderMetadata {
        let domain_arc: Arc<str> = Arc::from(domain);
        self.registry.provider_metadata(Some(&domain_arc))
    }

    /// Returns the current [`ProviderStatus`] of the default provider.
    #[must_use]
    pub fn provider_status(&self) -> ProviderStatus {
        self.registry.provider_status(None)
    }

    /// Returns the current [`ProviderStatus`] of the provider bound to `domain`
    /// (falling back to default).
    #[must_use]
    pub fn domain_provider_status(&self, domain: &str) -> ProviderStatus {
        let domain_arc: Arc<str> = Arc::from(domain);
        self.registry.provider_status(Some(&domain_arc))
    }

    /// Returns a [`DynamicClient`] bound to the default domain (`None`).
    #[must_use]
    pub fn client(&self) -> DynamicClient {
        DynamicClient::new(Arc::clone(&self.registry), None)
    }

    /// Returns a [`DynamicClient`] bound to `domain`.
    #[must_use]
    pub fn named_client(&self, domain: impl Into<Arc<str>>) -> DynamicClient {
        DynamicClient::new(Arc::clone(&self.registry), Some(domain.into()))
    }

    /// Shuts down every bound unique provider cleanly and resets all API state
    /// (providers, global context, global hooks, and event handlers) per OpenFeature §1.6.2.
    pub async fn shutdown(&self) {
        self.registry.shutdown().await;
    }
}

/// Static-context OpenFeature v0.9.0 API entrypoint.
///
/// Designed for client-side / static-context applications where context changes are
/// reconciled asynchronously via `on_context_changed` using a 3-state (`Idle` / `Running`
/// / `Running+Dirty`) coalescing coordinator, and evaluation calls do not pass
/// per-invocation context.
#[derive(Debug, Clone)]
pub struct StaticOpenFeature {
    registry: Arc<ProviderRegistry>,
}

impl Default for StaticOpenFeature {
    fn default() -> Self {
        Self::new()
    }
}

impl StaticOpenFeature {
    /// Creates a new isolated [`StaticOpenFeature`] API instance.
    #[must_use]
    pub fn new() -> Self {
        Self {
            registry: ProviderRegistry::new(true),
        }
    }

    /// Configures the per-provider context reconciliation timeout (builder form; defaults to 30s).
    #[must_use]
    pub fn with_reconcile_timeout(self, timeout: Duration) -> Self {
        self.registry.set_reconcile_timeout(timeout);
        self
    }

    /// Sets the per-provider context reconciliation timeout (defaults to 30s).
    pub fn set_reconcile_timeout(&self, timeout: Duration) {
        self.registry.set_reconcile_timeout(timeout);
    }

    /// Returns the currently configured per-provider context reconciliation timeout.
    #[must_use]
    pub fn reconcile_timeout(&self) -> Duration {
        self.registry.reconcile_timeout()
    }

    /// Configures the per-provider shutdown timeout (builder form; defaults to 10s).
    #[must_use]
    pub fn with_shutdown_timeout(self, timeout: Duration) -> Self {
        self.registry.set_shutdown_timeout(timeout);
        self
    }

    /// Sets the per-provider shutdown timeout (defaults to 10s).
    pub fn set_shutdown_timeout(&self, timeout: Duration) {
        self.registry.set_shutdown_timeout(timeout);
    }

    /// Returns the currently configured per-provider shutdown timeout.
    #[must_use]
    pub fn shutdown_timeout(&self) -> Duration {
        self.registry.shutdown_timeout()
    }

    /// Sets the default provider synchronously.
    pub fn set_provider(&self, provider: impl Into<ProviderKind>) {
        self.registry.set_provider(None, provider.into());
    }

    /// Sets the default provider and awaits its initialization.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if provider initialization fails.
    pub async fn set_provider_and_wait(
        &self,
        provider: impl Into<ProviderKind>,
    ) -> Result<(), EvaluationError> {
        self.registry
            .set_provider_and_wait(None, provider.into())
            .await
    }

    /// Binds `provider` to `domain` synchronously.
    pub fn set_domain_provider(
        &self,
        domain: impl Into<Arc<str>>,
        provider: impl Into<ProviderKind>,
    ) {
        self.registry
            .set_provider(Some(domain.into()), provider.into());
    }

    /// Binds `provider` to `domain` and awaits its initialization.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if provider initialization fails.
    pub async fn set_domain_provider_and_wait(
        &self,
        domain: impl Into<Arc<str>>,
        provider: impl Into<ProviderKind>,
    ) -> Result<(), EvaluationError> {
        self.registry
            .set_provider_and_wait(Some(domain.into()), provider.into())
            .await
    }

    /// Updates the static global [`EvaluationContext`] and reconciles bound providers.
    ///
    /// Concurrent `set_context` calls coalesce so `on_context_changed` never executes
    /// concurrently and intermediate contexts are skipped, emitting [`ProviderEvent::Reconciling`]
    /// on start and a single [`ProviderEvent::ContextChanged`] (or [`ProviderEvent::Error`])
    /// once reconciliation settles.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if the final provider reconciliation fails.
    pub async fn set_context(&self, context: EvaluationContext) -> Result<(), EvaluationError> {
        self.registry.reconcile_static_context(context).await
    }

    /// Returns a cloned copy of the committed static global [`EvaluationContext`].
    #[must_use]
    pub fn context(&self) -> EvaluationContext {
        self.registry.global_context()
    }

    /// Sets a domain-specific static [`EvaluationContext`] for `domain` and reconciles
    /// only the provider bound to `domain`.
    ///
    /// Clients created for `domain` resolve against this domain context instead of the
    /// global static context until [`StaticOpenFeature::remove_domain_context`] is called.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if the domain provider's reconciliation fails.
    pub async fn set_domain_context(
        &self,
        domain: impl Into<Arc<str>>,
        context: EvaluationContext,
    ) -> Result<(), EvaluationError> {
        self.registry
            .set_domain_context(domain.into(), context)
            .await
    }

    /// Removes any domain-specific static [`EvaluationContext`] for `domain`,
    /// falling back to the global static context and reconciling only the provider
    /// bound to `domain`.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if the domain provider's reconciliation fails.
    pub async fn remove_domain_context(&self, domain: &str) -> Result<(), EvaluationError> {
        self.registry.remove_domain_context(Arc::from(domain)).await
    }

    /// Returns a cloned copy of the explicit domain-specific static [`EvaluationContext`]
    /// configured for `domain`, or `None` if `domain` inherits the global static context.
    #[must_use]
    pub fn domain_context(&self, domain: &str) -> Option<EvaluationContext> {
        self.registry.domain_context(domain)
    }

    /// Appends a single API-scoped global [`Hook`].
    pub fn add_hook(&self, hook: Arc<dyn Hook>) {
        self.registry.add_hooks([hook]);
    }

    /// Appends multiple API-scoped global [`Hook`]s.
    pub fn add_hooks(&self, hooks: impl IntoIterator<Item = Arc<dyn Hook>>) {
        self.registry.add_hooks(hooks);
    }

    /// Registers a synchronous API-level event handler.
    pub fn on(
        &self,
        event: ProviderEvent,
        handler: impl Fn(&EventDetails) + Send + Sync + 'static,
    ) -> Subscription {
        self.registry
            .subscribe(HandlerScope::Api, event, Arc::new(handler))
    }

    /// Registers an async [`EventStream`] observing `event`.
    #[must_use]
    pub fn event_stream(&self, event: ProviderEvent) -> EventStream {
        self.registry.subscribe_stream(HandlerScope::Api, event)
    }

    /// Returns metadata for the default provider.
    #[must_use]
    pub fn provider_metadata(&self) -> ProviderMetadata {
        self.registry.provider_metadata(None)
    }

    /// Returns metadata for the provider bound to `domain` (falling back to default).
    #[must_use]
    pub fn domain_provider_metadata(&self, domain: &str) -> ProviderMetadata {
        let domain_arc: Arc<str> = Arc::from(domain);
        self.registry.provider_metadata(Some(&domain_arc))
    }

    /// Returns the current [`ProviderStatus`] of the default provider.
    #[must_use]
    pub fn provider_status(&self) -> ProviderStatus {
        self.registry.provider_status(None)
    }

    /// Returns the current [`ProviderStatus`] of the provider bound to `domain`
    /// (falling back to default).
    #[must_use]
    pub fn domain_provider_status(&self, domain: &str) -> ProviderStatus {
        let domain_arc: Arc<str> = Arc::from(domain);
        self.registry.provider_status(Some(&domain_arc))
    }

    /// Returns a [`StaticClient`] bound to the default domain (`None`).
    #[must_use]
    pub fn client(&self) -> StaticClient {
        StaticClient::new(Arc::clone(&self.registry), None)
    }

    /// Returns a [`StaticClient`] bound to `domain`.
    #[must_use]
    pub fn named_client(&self, domain: impl Into<Arc<str>>) -> StaticClient {
        StaticClient::new(Arc::clone(&self.registry), Some(domain.into()))
    }

    /// Shuts down every bound unique provider cleanly and resets all API state
    /// (providers, global and domain contexts, global hooks, and event handlers)
    /// per OpenFeature §1.6.2.
    pub async fn shutdown(&self) {
        self.registry.shutdown().await;
    }
}
