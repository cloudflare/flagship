//! OpenFeature v0.9.0 closed [`ProviderKind`] enum, [`NoOpProvider`],
//! thread-safe [`InMemoryProvider`], and unified [`Resolution`] helper.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::Arc;

use crate::eval::Value;
use arc_swap::ArcSwap;

use crate::providers::{FlagshipClientProvider, FlagshipServerProvider, ServerEvaluationMode};

use super::context::{ContextView, EvaluationContext};
use super::details::{EvaluationReason, ResolutionDetails};
use super::error::EvaluationError;
use super::events::{
    EventDetails, EventSinkFn, ProviderEvent, ProviderEventEmitter, ProviderStatus, SinkId,
};
use super::hooks::Hook;
use super::metadata::{FlagMetadata, ProviderMetadata};

/// Boxed future returned by provider async lifecycle callbacks.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Dynamic targeting callback for an [`InMemoryFlag`].
///
/// Returning `Ok(Some(variant_name))` selects that variant with [`EvaluationReason::TargetingMatch`].
/// Returning `Ok(None)` falls back to the flag's `default_variant` with [`EvaluationReason::Default`].
/// Returning `Err(err)` propagates the error through the OpenFeature evaluation pipeline.
///
/// Uses [`Cow<'static, str>`] so static variant names (`Cow::Borrowed("on")`) incur
/// zero heap allocations per evaluation.
pub type ContextEvaluator = Arc<
    dyn Fn(&ContextView<'_>) -> Result<Option<Cow<'static, str>>, EvaluationError> + Send + Sync,
>;

/// Async initialization callback hookable onto [`InMemoryProvider`] for lifecycle and spec testing.
pub type InitCallback =
    Arc<dyn Fn(EvaluationContext) -> BoxFuture<'static, Result<(), EvaluationError>> + Send + Sync>;

/// Async context-reconciliation callback hookable onto [`InMemoryProvider`] for static-context testing.
pub type ContextChangedCallback = Arc<
    dyn Fn(EvaluationContext, EvaluationContext) -> BoxFuture<'static, Result<(), EvaluationError>>
        + Send
        + Sync,
>;

/// Async shutdown callback hookable onto [`InMemoryProvider`] for lifecycle testing.
pub type ShutdownCallback = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// Unified result wrapper enabling a single evaluation pipeline across synchronous
/// local providers and asynchronous remote providers.
#[non_exhaustive]
pub enum Resolution<T> {
    /// Synchronously resolved result (fast path for `NoOp` and `InMemory` providers).
    Ready(Result<ResolutionDetails<T>, EvaluationError>),
    /// Asynchronously resolved result (for remote / async providers).
    Pending(BoxFuture<'static, Result<ResolutionDetails<T>, EvaluationError>>),
}

impl<T> Resolution<T> {
    /// Extracts the resolved value synchronously.
    ///
    /// # Errors
    ///
    /// Returns the provider's [`EvaluationError`] if flag resolution failed, or
    /// [`EvaluationError::general`] if this resolution is [`Resolution::Pending`]
    /// and must be awaited via [`Resolution::resolve`].
    pub fn into_ready(self) -> Result<ResolutionDetails<T>, EvaluationError> {
        match self {
            Self::Ready(result) => result,
            Self::Pending(_) => Err(EvaluationError::general(
                "async provider cannot be resolved synchronously",
            )),
        }
    }

    /// Resolves this result asynchronously (zero overhead for [`Resolution::Ready`]).
    ///
    /// # Errors
    ///
    /// Returns the provider's [`EvaluationError`] if flag resolution failed.
    pub async fn resolve(self) -> Result<ResolutionDetails<T>, EvaluationError> {
        match self {
            Self::Ready(result) => result,
            Self::Pending(fut) => fut.await,
        }
    }
}

/// Built-in OpenFeature no-op provider.
///
/// Always reports [`ProviderStatus::Ready`] and resolves every flag to the caller-supplied
/// default value with [`EvaluationReason::Default`], no variant, and no error.
#[derive(Debug, Clone)]
pub struct NoOpProvider {
    metadata: ProviderMetadata,
}

impl Default for NoOpProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl NoOpProvider {
    /// Creates a new [`NoOpProvider`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            metadata: ProviderMetadata::new("No-op Provider"),
        }
    }

    /// Returns this provider's immutable [`ProviderMetadata`].
    #[must_use]
    pub const fn metadata(&self) -> &ProviderMetadata {
        &self.metadata
    }
}

/// Flag definition stored inside an [`InMemoryProvider`].
#[derive(Clone)]
pub struct InMemoryFlag {
    variants: HashMap<Arc<str>, Value>,
    default_variant: Arc<str>,
    disabled: bool,
    flag_metadata: FlagMetadata,
    context_evaluator: Option<ContextEvaluator>,
}

impl fmt::Debug for InMemoryFlag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InMemoryFlag")
            .field("variants", &self.variants)
            .field("default_variant", &self.default_variant)
            .field("disabled", &self.disabled)
            .field("flag_metadata", &self.flag_metadata)
            .field("has_context_evaluator", &self.context_evaluator.is_some())
            .finish()
    }
}

impl InMemoryFlag {
    /// Creates a new [`InMemoryFlag`] from a map of `variant_name -> Value` and a `default_variant`.
    #[must_use]
    pub fn new<K, V, I>(variants: I, default_variant: impl Into<Arc<str>>) -> Self
    where
        K: Into<Arc<str>>,
        V: Into<Value>,
        I: IntoIterator<Item = (K, V)>,
    {
        let variants = variants
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        Self {
            variants,
            default_variant: default_variant.into(),
            disabled: false,
            flag_metadata: FlagMetadata::empty(),
            context_evaluator: None,
        }
    }

    /// Creates a single-variant static flag returning `value` under `variant_name`.
    #[must_use]
    pub fn static_value(variant_name: impl Into<Arc<str>>, value: impl Into<Value>) -> Self {
        let variant: Arc<str> = variant_name.into();
        let mut variants = HashMap::with_capacity(1);
        variants.insert(Arc::clone(&variant), value.into());
        Self {
            variants,
            default_variant: variant,
            disabled: false,
            flag_metadata: FlagMetadata::empty(),
            context_evaluator: None,
        }
    }

    /// Creates a standard boolean flag with `"on" => true` and `"off" => false`.
    #[must_use]
    pub fn bool_flag(default_value: bool) -> Self {
        let default_variant = if default_value { "on" } else { "off" };
        Self::new([("on", true), ("off", false)], default_variant)
    }

    /// Marks whether this flag is disabled (returning default with [`EvaluationReason::Disabled`]).
    #[must_use]
    pub const fn with_disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Attaches immutable [`FlagMetadata`] returned with every resolution of this flag.
    #[must_use]
    pub fn with_flag_metadata(mut self, metadata: FlagMetadata) -> Self {
        self.flag_metadata = metadata;
        self
    }

    /// Attaches a fallible context-driven variant selector.
    #[must_use]
    pub fn with_context_evaluator<F, S>(mut self, evaluator: F) -> Self
    where
        S: Into<Cow<'static, str>>,
        F: Fn(&ContextView<'_>) -> Result<Option<S>, EvaluationError> + Send + Sync + 'static,
    {
        self.context_evaluator = Some(Arc::new(move |ctx| Ok(evaluator(ctx)?.map(Into::into))));
        self
    }

    /// Attaches an infallible context-driven variant selector shorthand.
    #[must_use]
    pub fn with_variant_evaluator<F, S>(mut self, evaluator: F) -> Self
    where
        S: Into<Cow<'static, str>>,
        F: Fn(&ContextView<'_>) -> Option<S> + Send + Sync + 'static,
    {
        self.context_evaluator = Some(Arc::new(move |ctx| Ok(evaluator(ctx).map(Into::into))));
        self
    }

    fn structural_eq(&self, other: &Self) -> bool {
        self.variants == other.variants
            && self.default_variant == other.default_variant
            && self.disabled == other.disabled
            && self.flag_metadata == other.flag_metadata
            && self.context_evaluator.is_none()
            && other.context_evaluator.is_none()
    }

    fn select_variant<'a>(
        &'a self,
        ctx: &ContextView<'_>,
    ) -> Result<(&'a Arc<str>, &'a Value, EvaluationReason), EvaluationError> {
        if let Some(eval) = &self.context_evaluator {
            let selected = if let Ok(res) = catch_unwind(AssertUnwindSafe(|| eval(ctx))) {
                res?
            } else {
                tracing::error!("in-memory provider context evaluator panicked");
                return Err(EvaluationError::general("provider evaluator panicked"));
            };
            if let Some(selected) = selected {
                let (variant_key, value) = self
                    .variants
                    .get_key_value(selected.as_ref())
                    .ok_or_else(|| {
                        EvaluationError::parse_error(format!(
                            "context evaluator selected unknown variant '{selected}'"
                        ))
                    })?;
                return Ok((variant_key, value, EvaluationReason::TargetingMatch));
            }
            let (variant_key, value) = self
                .variants
                .get_key_value(&self.default_variant)
                .ok_or_else(|| {
                    EvaluationError::parse_error(format!(
                        "default variant '{}' missing from flag definition",
                        self.default_variant
                    ))
                })?;
            return Ok((variant_key, value, EvaluationReason::Default));
        }

        let (variant_key, value) = self
            .variants
            .get_key_value(&self.default_variant)
            .ok_or_else(|| {
                EvaluationError::parse_error(format!(
                    "default variant '{}' missing from flag definition",
                    self.default_variant
                ))
            })?;
        Ok((variant_key, value, EvaluationReason::Static))
    }
}

/// Thread-safe in-memory OpenFeature provider backed by [`ArcSwap`].
///
/// Supports wait-free concurrent flag evaluations, dynamic `put_flags()` updates
/// emitting [`ProviderEvent::ConfigurationChanged`], custom provider hooks,
/// status simulation (`NotReady`, `Stale`, `Error`, `Fatal`), and custom async
/// `initialize` / `on_context_changed` / `shutdown` callbacks for spec testing.
pub struct InMemoryProvider {
    metadata: ProviderMetadata,
    flags: ArcSwap<HashMap<String, InMemoryFlag>>,
    hooks: Arc<[Arc<dyn Hook>]>,
    initial_status_override: Option<ProviderStatus>,
    on_initialize: Option<InitCallback>,
    on_context_changed: Option<ContextChangedCallback>,
    on_shutdown: Option<ShutdownCallback>,
    emitter: ProviderEventEmitter,
}

impl fmt::Debug for InMemoryProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let flags = self.flags.load();
        f.debug_struct("InMemoryProvider")
            .field("metadata", &self.metadata)
            .field("flags_len", &flags.len())
            .field("hooks_len", &self.hooks.len())
            .field("initial_status_override", &self.initial_status_override)
            .finish_non_exhaustive()
    }
}

impl Default for InMemoryProvider {
    fn default() -> Self {
        Self::new(std::iter::empty::<(String, InMemoryFlag)>())
    }
}

impl InMemoryProvider {
    /// Creates a new [`InMemoryProvider`] populated with `flags`.
    #[must_use]
    pub fn new(flags: impl IntoIterator<Item = (impl Into<String>, InMemoryFlag)>) -> Self {
        let map: HashMap<String, InMemoryFlag> =
            flags.into_iter().map(|(k, v)| (k.into(), v)).collect();
        Self {
            metadata: ProviderMetadata::new("In-Memory Provider"),
            flags: ArcSwap::from_pointee(map),
            hooks: Arc::from([]),
            initial_status_override: None,
            on_initialize: None,
            on_context_changed: None,
            on_shutdown: None,
            emitter: ProviderEventEmitter::new(),
        }
    }

    /// Sets a custom provider name in [`ProviderMetadata`].
    #[must_use]
    pub fn with_name(mut self, name: impl Into<Arc<str>>) -> Self {
        self.metadata = ProviderMetadata::new(name);
        self
    }

    /// Appends a provider-scoped [`Hook`] executed in the standard OpenFeature lifecycle.
    #[must_use]
    pub fn with_hook(mut self, hook: Arc<dyn Hook>) -> Self {
        let mut next: Vec<Arc<dyn Hook>> = self.hooks.iter().cloned().collect();
        next.push(hook);
        self.hooks = Arc::from(next);
        self
    }

    /// Sets all provider-scoped [`Hook`]s.
    #[must_use]
    pub fn with_hooks(mut self, hooks: impl IntoIterator<Item = Arc<dyn Hook>>) -> Self {
        let next: Vec<Arc<dyn Hook>> = hooks.into_iter().collect();
        self.hooks = Arc::from(next);
        self
    }

    /// Forces the provider to bind with an explicit initial [`ProviderStatus`]
    /// (for example [`ProviderStatus::NotReady`], [`ProviderStatus::Stale`],
    /// [`ProviderStatus::Error`], or [`ProviderStatus::Fatal`]) without auto-transitioning
    /// to [`ProviderStatus::Ready`].
    #[must_use]
    pub const fn with_initial_status(mut self, status: ProviderStatus) -> Self {
        self.initial_status_override = Some(status);
        self
    }

    /// Installs an async `initialize` callback invoked when this provider is registered.
    #[must_use]
    pub fn with_on_initialize<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(EvaluationContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), EvaluationError>> + Send + 'static,
    {
        self.on_initialize = Some(Arc::new(move |ctx| Box::pin(callback(ctx))));
        self
    }

    /// Installs an async `on_context_changed` callback invoked during static-context reconciliation.
    #[must_use]
    pub fn with_on_context_changed<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(EvaluationContext, EvaluationContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), EvaluationError>> + Send + 'static,
    {
        self.on_context_changed = Some(Arc::new(move |old_ctx, new_ctx| {
            Box::pin(callback(old_ctx, new_ctx))
        }));
        self
    }

    /// Installs an async `shutdown` callback invoked when this provider is unbound from all domains.
    #[must_use]
    pub fn with_on_shutdown<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.on_shutdown = Some(Arc::new(move || Box::pin(callback())));
        self
    }

    /// Returns this provider's immutable [`ProviderMetadata`].
    #[must_use]
    pub const fn metadata(&self) -> &ProviderMetadata {
        &self.metadata
    }

    /// Returns provider-scoped hooks.
    #[must_use]
    pub fn hooks(&self) -> &[Arc<dyn Hook>] {
        &self.hooks
    }

    /// Atomically replaces the in-memory flag set and emits [`ProviderEvent::ConfigurationChanged`]
    /// to all bound registries with the sorted list of changed flag keys.
    pub fn put_flags(&self, flags: impl IntoIterator<Item = (impl Into<String>, InMemoryFlag)>) {
        let next = Arc::new(
            flags
                .into_iter()
                .map(|(k, v)| (k.into(), v))
                .collect::<HashMap<String, InMemoryFlag>>(),
        );
        let prev = self.flags.swap(Arc::clone(&next));

        let mut flags_changed = Vec::new();
        for (key, next_flag) in next.iter() {
            match prev.get(key) {
                Some(prev_flag) if prev_flag.structural_eq(next_flag) => {}
                _ => flags_changed.push(key.clone()),
            }
        }
        for key in prev.keys() {
            if !next.contains_key(key) {
                flags_changed.push(key.clone());
            }
        }
        flags_changed.sort();

        let details = EventDetails::new(Arc::clone(self.metadata.name_arc()))
            .with_flags_changed(flags_changed);
        self.emitter
            .emit(None, Some(ProviderEvent::ConfigurationChanged), &details);
    }

    /// Simulates a provider status transition (for example [`ProviderStatus::Stale`],
    /// [`ProviderStatus::Error`], [`ProviderStatus::Fatal`], [`ProviderStatus::Ready`],
    /// or [`ProviderStatus::NotReady`]) and emits the matching OpenFeature event.
    pub fn set_status(
        &self,
        status: ProviderStatus,
        message: Option<String>,
        error_code: Option<super::error::EvaluationErrorCode>,
    ) {
        let event = status_to_event(status);
        let mut details = EventDetails::new(Arc::clone(self.metadata.name_arc()));
        details.message = message;
        details.error_code = error_code;
        self.emitter.emit(Some(status), event, &details);
    }

    pub(crate) fn attach_sink(&self, callback: EventSinkFn) -> SinkId {
        self.emitter.attach(callback)
    }

    pub(crate) fn detach_sink(&self, id: SinkId) {
        self.emitter.detach(id);
    }

    pub(crate) const fn initial_status_override(&self) -> Option<ProviderStatus> {
        self.initial_status_override
    }

    pub(crate) const fn has_async_init(&self) -> bool {
        self.on_initialize.is_some()
    }

    pub(crate) const fn has_async_shutdown(&self) -> bool {
        self.on_shutdown.is_some()
    }

    pub(crate) async fn initialize(&self, ctx: EvaluationContext) -> Result<(), EvaluationError> {
        if let Some(cb) = &self.on_initialize {
            cb(ctx).await
        } else {
            Ok(())
        }
    }

    pub(crate) async fn on_context_changed(
        &self,
        old_ctx: EvaluationContext,
        new_ctx: EvaluationContext,
    ) -> Result<(), EvaluationError> {
        if let Some(cb) = &self.on_context_changed {
            cb(old_ctx, new_ctx).await
        } else {
            Ok(())
        }
    }

    pub(crate) async fn shutdown(&self) {
        if let Some(cb) = &self.on_shutdown {
            cb().await;
        }
    }

    /// Zero-allocation fast path for boolean value-only lookups.
    #[inline]
    pub(crate) fn resolve_bool_fast(
        &self,
        key: &str,
        default: bool,
        ctx: &ContextView<'_>,
    ) -> bool {
        let flags = self.flags.load();
        let Some(flag) = flags.get(key) else {
            return default;
        };
        if flag.disabled {
            return default;
        }
        if flag.context_evaluator.is_none() {
            return flag
                .variants
                .get(&flag.default_variant)
                .and_then(Value::as_bool)
                .unwrap_or(default);
        }
        match flag.select_variant(ctx) {
            Ok((_, Value::Bool(v), _)) => *v,
            _ => default,
        }
    }

    /// Zero-allocation fast path for integer value-only lookups.
    #[inline]
    pub(crate) fn resolve_int_fast(&self, key: &str, default: i64, ctx: &ContextView<'_>) -> i64 {
        let flags = self.flags.load();
        let Some(flag) = flags.get(key) else {
            return default;
        };
        if flag.disabled {
            return default;
        }
        if flag.context_evaluator.is_none() {
            return flag
                .variants
                .get(&flag.default_variant)
                .and_then(Value::as_i64)
                .unwrap_or(default);
        }
        match flag.select_variant(ctx) {
            Ok((_, Value::Int(v), _)) => *v,
            _ => default,
        }
    }

    /// Zero-allocation fast path for floating-point value-only lookups.
    #[inline]
    pub(crate) fn resolve_float_fast(&self, key: &str, default: f64, ctx: &ContextView<'_>) -> f64 {
        let flags = self.flags.load();
        let Some(flag) = flags.get(key) else {
            return default;
        };
        if flag.disabled {
            return default;
        }
        if flag.context_evaluator.is_none() {
            return flag
                .variants
                .get(&flag.default_variant)
                .and_then(Value::as_f64)
                .unwrap_or(default);
        }
        match flag.select_variant(ctx) {
            Ok((_, val, _)) => val.as_f64().unwrap_or(default),
            _ => default,
        }
    }

    fn resolve_typed<T>(
        &self,
        key: &str,
        default: T,
        ctx: &ContextView<'_>,
        expected_type: &'static str,
        extract: impl FnOnce(&Value) -> Option<T>,
    ) -> Result<ResolutionDetails<T>, EvaluationError> {
        let flags = self.flags.load();
        let flag = flags
            .get(key)
            .ok_or_else(|| EvaluationError::flag_not_found(key))?;
        if flag.disabled {
            return Ok(ResolutionDetails::new(default)
                .with_reason(EvaluationReason::Disabled)
                .with_flag_metadata(flag.flag_metadata.clone()));
        }
        let (variant_key, value, reason) = flag.select_variant(ctx)?;
        let typed = extract(value).ok_or_else(|| {
            EvaluationError::type_mismatch(format!(
                "flag '{key}' variant '{variant_key}' does not match expected type {expected_type}"
            ))
        })?;
        Ok(ResolutionDetails::new(typed)
            .with_variant(Arc::clone(variant_key))
            .with_reason(reason)
            .with_flag_metadata(flag.flag_metadata.clone()))
    }
}

/// Closed provider enum avoiding `#[async_trait]` and `dyn FeatureProvider` boxing overhead.
///
/// Covers built-in [`NoOpProvider`] and [`InMemoryProvider`] as well as the
/// production [`FlagshipServerProvider`] (remote `/evaluate` and local
/// `/definitions`) and [`FlagshipClientProvider`] (OFREP bulk + SSE).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ProviderKind {
    /// Built-in no-op provider.
    NoOp(NoOpProvider),
    /// Thread-safe in-memory provider.
    InMemory(Arc<InMemoryProvider>),
    /// Production Cloudflare Flagship server-side provider (remote or local mode).
    FlagshipServer(Arc<FlagshipServerProvider>),
    /// Production Cloudflare Flagship client-side provider (OFREP bulk + SSE).
    FlagshipClient(Arc<FlagshipClientProvider>),
}

impl From<NoOpProvider> for ProviderKind {
    fn from(provider: NoOpProvider) -> Self {
        Self::NoOp(provider)
    }
}

impl From<InMemoryProvider> for ProviderKind {
    fn from(provider: InMemoryProvider) -> Self {
        Self::InMemory(Arc::new(provider))
    }
}

impl From<Arc<InMemoryProvider>> for ProviderKind {
    fn from(provider: Arc<InMemoryProvider>) -> Self {
        Self::InMemory(provider)
    }
}

impl From<FlagshipServerProvider> for ProviderKind {
    fn from(provider: FlagshipServerProvider) -> Self {
        Self::FlagshipServer(Arc::new(provider))
    }
}

impl From<Arc<FlagshipServerProvider>> for ProviderKind {
    fn from(provider: Arc<FlagshipServerProvider>) -> Self {
        Self::FlagshipServer(provider)
    }
}

impl From<FlagshipClientProvider> for ProviderKind {
    fn from(provider: FlagshipClientProvider) -> Self {
        Self::FlagshipClient(Arc::new(provider))
    }
}

impl From<Arc<FlagshipClientProvider>> for ProviderKind {
    fn from(provider: Arc<FlagshipClientProvider>) -> Self {
        Self::FlagshipClient(provider)
    }
}

impl ProviderKind {
    /// Returns the immutable [`ProviderMetadata`] for this provider.
    #[must_use]
    pub fn metadata(&self) -> &ProviderMetadata {
        match self {
            Self::NoOp(p) => p.metadata(),
            Self::InMemory(p) => p.metadata(),
            Self::FlagshipServer(p) => p.metadata(),
            Self::FlagshipClient(p) => p.metadata(),
        }
    }

    /// Returns any provider-scoped hooks registered on this provider.
    #[must_use]
    pub fn hooks(&self) -> &[Arc<dyn Hook>] {
        match self {
            Self::NoOp(_) => &[],
            Self::InMemory(p) => p.hooks(),
            Self::FlagshipServer(p) => p.hooks(),
            Self::FlagshipClient(p) => p.hooks(),
        }
    }

    /// Returns `true` if `self` and `other` point to the exact same provider instance.
    #[must_use]
    pub(crate) fn same_instance(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::NoOp(_), Self::NoOp(_)) => true,
            (Self::InMemory(a), Self::InMemory(b)) => Arc::ptr_eq(a, b),
            (Self::FlagshipServer(a), Self::FlagshipServer(b)) => Arc::ptr_eq(a, b),
            (Self::FlagshipClient(a), Self::FlagshipClient(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    pub(crate) fn initial_status_override(&self) -> Option<ProviderStatus> {
        match self {
            Self::NoOp(_) => Some(ProviderStatus::Ready),
            Self::InMemory(p) => p.initial_status_override(),
            Self::FlagshipServer(p) => match p.mode() {
                ServerEvaluationMode::Remote => Some(ProviderStatus::Ready),
                ServerEvaluationMode::Local => None,
            },
            Self::FlagshipClient(_) => None,
        }
    }

    /// Returns the provider's live atomic status when maintained internally
    /// (currently [`FlagshipClientProvider`]), allowing [`ProviderRegistry`](super::registry::ProviderRegistry)
    /// to preserve provider-driven [`ProviderStatus::Stale`] (same-identity deferred
    /// context change while paused), [`ProviderStatus::NotReady`] (cleared-snapshot
    /// identity change while paused), [`ProviderStatus::Reconciling`] (concurrent
    /// `resume()`), [`ProviderStatus::Error`], or [`ProviderStatus::Fatal`] states
    /// when `on_context_changed` settles while paused.
    pub(crate) fn live_status(&self) -> Option<ProviderStatus> {
        match self {
            Self::FlagshipClient(p) => Some(p.status()),
            Self::NoOp(_) | Self::InMemory(_) | Self::FlagshipServer(_) => None,
        }
    }

    /// Returns the provider's most recent sanitized error message when tracked
    /// internally, allowing [`ProviderRegistry`](super::registry::ProviderRegistry)
    /// to preserve sticky `Error`/`Fatal` details on paused reconciliation
    /// settlement.
    pub(crate) fn last_error(&self) -> Option<String> {
        match self {
            Self::FlagshipClient(p) => p.last_error(),
            Self::FlagshipServer(p) => p.last_error(),
            Self::NoOp(_) | Self::InMemory(_) => None,
        }
    }

    /// Returns `true` if this provider requires asynchronous initialization before becoming ready.
    #[must_use]
    pub fn needs_async_init(&self) -> bool {
        self.has_async_init()
    }

    pub(crate) fn has_async_init(&self) -> bool {
        match self {
            Self::NoOp(_) => false,
            Self::InMemory(p) => p.has_async_init(),
            Self::FlagshipServer(p) => p.mode() == ServerEvaluationMode::Local,
            Self::FlagshipClient(_) => true,
        }
    }

    pub(crate) fn has_async_shutdown(&self) -> bool {
        match self {
            Self::NoOp(_) => false,
            Self::InMemory(p) => p.has_async_shutdown(),
            Self::FlagshipServer(_) | Self::FlagshipClient(_) => true,
        }
    }

    /// Returns `true` if this provider participates in static-context reconciliation.
    pub(crate) const fn supports_context_reconciliation(&self) -> bool {
        match self {
            Self::NoOp(_) | Self::FlagshipServer(_) => false,
            Self::InMemory(_) | Self::FlagshipClient(_) => true,
        }
    }

    /// Returns `true` if this provider still accepts `on_context_changed` while
    /// already initialized in [`ProviderStatus::NotReady`].
    ///
    /// [`FlagshipClientProvider`] enters `NotReady` when clearing a prior
    /// identity's snapshot while paused (`ClearOnIdentityChange` / `AlwaysClear`),
    /// so it must still receive subsequent context changes to ensure `resume()`
    /// fetches only the latest context and never loads an intermediate identity.
    /// Generic OpenFeature providers (such as [`InMemoryProvider`]) in `NotReady`
    /// are skipped until they transition to `Ready`, per OpenFeature §3.
    pub(crate) const fn reconciles_while_not_ready(&self) -> bool {
        matches!(self, Self::FlagshipClient(_))
    }

    /// Returns `true` if this provider holds a single context-evaluated snapshot
    /// and therefore requires [`super::api::StaticOpenFeature`] (cannot serve
    /// dynamic per-invocation contexts or distinct contexts across multiple domains).
    pub(crate) const fn requires_static_context(&self) -> bool {
        matches!(self, Self::FlagshipClient(_))
    }

    /// Returns `true` if this provider owns a single-registry lifecycle binding
    /// (may be shared across multiple domains within the same registry, but must
    /// not be bound across two independent registries simultaneously).
    pub(crate) const fn owns_registry_binding(&self) -> bool {
        matches!(self, Self::FlagshipServer(_))
    }

    pub(crate) fn try_claim_binding(&self, binding_token: u64) -> Result<(), EvaluationError> {
        match self {
            Self::FlagshipClient(p) => p.try_claim_binding(binding_token),
            Self::FlagshipServer(p) => p.try_claim_binding(binding_token),
            Self::NoOp(_) | Self::InMemory(_) => Ok(()),
        }
    }

    pub(crate) fn release_binding(&self, binding_token: u64) {
        match self {
            Self::FlagshipClient(p) => p.release_binding(binding_token),
            Self::FlagshipServer(p) => p.release_binding(binding_token),
            Self::NoOp(_) | Self::InMemory(_) => {}
        }
    }

    /// Synchronously notifies a static-context provider that a newer target
    /// context has superseded any in-flight initialization or reconciliation.
    ///
    /// Returns `true` if the provider cleared its live cached snapshot.
    pub(crate) fn notify_context_superseded(
        &self,
        new_ctx: &EvaluationContext,
        registry_epoch: u64,
    ) -> bool {
        match self {
            Self::FlagshipClient(p) => p.notify_context_superseded(new_ctx, registry_epoch),
            Self::NoOp(_) | Self::InMemory(_) | Self::FlagshipServer(_) => false,
        }
    }

    /// Returns `true` if a newer registry target epoch has superseded `pass_epoch`.
    pub(crate) fn is_registry_epoch_superseded(&self, pass_epoch: u64) -> bool {
        match self {
            Self::FlagshipClient(p) => p.is_registry_epoch_superseded(pass_epoch),
            Self::NoOp(_) | Self::InMemory(_) | Self::FlagshipServer(_) => false,
        }
    }

    /// Returns `true` if this provider currently holds a live evaluation snapshot
    /// (always `true` for providers that do not manage a clearable static snapshot).
    pub(crate) fn has_live_snapshot(&self) -> bool {
        match self {
            Self::FlagshipClient(p) => p.has_live_snapshot(),
            Self::NoOp(_) | Self::InMemory(_) | Self::FlagshipServer(_) => true,
        }
    }

    /// Returns `true` if this provider already has a live background owner loop
    /// capable of reconciling a new static context after a non-fatal init error.
    pub(crate) fn can_reconcile_after_init_error(&self) -> bool {
        match self {
            Self::FlagshipClient(p) => p.can_reconcile_after_init_error(),
            Self::NoOp(_) | Self::InMemory(_) | Self::FlagshipServer(_) => false,
        }
    }

    /// Returns `true` if this provider supports the synchronous zero-allocation fast path.
    pub(crate) fn supports_sync_fast_path(&self) -> bool {
        match self {
            Self::NoOp(_) | Self::InMemory(_) | Self::FlagshipClient(_) => true,
            Self::FlagshipServer(p) => p.mode() == ServerEvaluationMode::Local,
        }
    }

    pub(crate) fn attach_sink(&self, callback: EventSinkFn) -> Option<SinkId> {
        match self {
            Self::NoOp(_) => None,
            Self::InMemory(p) => Some(p.attach_sink(callback)),
            Self::FlagshipServer(p) => Some(p.attach_sink(callback)),
            Self::FlagshipClient(p) => {
                let provider_ref = Arc::clone(p);
                Some(p.attach_sink(Arc::new(move |status, event, details| {
                    // `ProviderRegistry` owns `Reconciling` and `ContextChanged` emission
                    // around active `on_context_changed` calls per OpenFeature §3; suppress
                    // duplicate forwarding while preserving `Ready` (including background
                    // retry / resume recovery emitted when no active `on_context_changed`
                    // waiter exists), `ConfigurationChanged`, and background `Stale`/`Error`/`Fatal`.
                    //
                    // While `ProviderRegistry` actively drives `on_context_changed`, suppress
                    // duplicate sink forwarding of `Error` and `Stale` so
                    // `apply_reconcile_result_to_binding` / `apply_reconcile_ok_to_binding`
                    // emits the single authoritative status transition aligned with `live_status()`.
                    if matches!(
                        event,
                        Some(ProviderEvent::Reconciling | ProviderEvent::ContextChanged)
                    ) {
                        return;
                    }
                    if provider_ref.is_registry_reconcile_active()
                        && matches!(event, Some(ProviderEvent::Error | ProviderEvent::Stale))
                    {
                        return;
                    }
                    callback(status, event, details);
                })))
            }
        }
    }

    pub(crate) fn detach_sink(&self, id: SinkId) {
        match self {
            Self::NoOp(_) => {}
            Self::InMemory(p) => p.detach_sink(id),
            Self::FlagshipServer(p) => p.detach_sink(id),
            Self::FlagshipClient(p) => p.detach_sink(id),
        }
    }

    pub(crate) async fn initialize(&self, ctx: EvaluationContext) -> Result<(), EvaluationError> {
        match self {
            Self::NoOp(_) => Ok(()),
            Self::InMemory(p) => p.initialize(ctx).await,
            Self::FlagshipServer(p) => p.initialize().await,
            Self::FlagshipClient(p) => p.initialize(&ctx).await,
        }
    }

    pub(crate) async fn on_context_changed(
        &self,
        old_ctx: EvaluationContext,
        new_ctx: EvaluationContext,
        registry_epoch: u64,
    ) -> Result<(), EvaluationError> {
        match self {
            Self::NoOp(_) | Self::FlagshipServer(_) => Ok(()),
            Self::InMemory(p) => p.on_context_changed(old_ctx, new_ctx).await,
            Self::FlagshipClient(p) => {
                p.on_context_changed_from_registry(&old_ctx, &new_ctx, registry_epoch)
                    .await
            }
        }
    }

    pub(crate) async fn shutdown(&self) {
        match self {
            Self::NoOp(_) => {}
            Self::InMemory(p) => p.shutdown().await,
            Self::FlagshipServer(p) => p.shutdown().await,
            Self::FlagshipClient(p) => p.shutdown().await,
        }
    }

    #[inline]
    pub(crate) fn resolve_bool_fast(
        &self,
        key: &str,
        default: bool,
        ctx: &ContextView<'_>,
    ) -> bool {
        match self {
            Self::NoOp(_) => default,
            Self::InMemory(p) => p.resolve_bool_fast(key, default, ctx),
            Self::FlagshipServer(p) => p
                .resolve_bool_fast(key, default, ctx)
                .and_then(Result::ok)
                .unwrap_or(default),
            Self::FlagshipClient(p) => p.resolve_bool_fast(key, default),
        }
    }

    #[inline]
    pub(crate) fn resolve_int_fast(&self, key: &str, default: i64, ctx: &ContextView<'_>) -> i64 {
        match self {
            Self::NoOp(_) => default,
            Self::InMemory(p) => p.resolve_int_fast(key, default, ctx),
            Self::FlagshipServer(p) => p
                .resolve_int_fast(key, default, ctx)
                .and_then(Result::ok)
                .unwrap_or(default),
            Self::FlagshipClient(p) => p.resolve_int_fast(key, default),
        }
    }

    #[inline]
    pub(crate) fn resolve_float_fast(&self, key: &str, default: f64, ctx: &ContextView<'_>) -> f64 {
        match self {
            Self::NoOp(_) => default,
            Self::InMemory(p) => p.resolve_float_fast(key, default, ctx),
            Self::FlagshipServer(p) => p
                .resolve_float_fast(key, default, ctx)
                .and_then(Result::ok)
                .unwrap_or(default),
            Self::FlagshipClient(p) => p.resolve_float_fast(key, default),
        }
    }

    /// Resolves a boolean flag value.
    #[must_use]
    pub fn resolve_bool(
        &self,
        key: &str,
        default: bool,
        ctx: &ContextView<'_>,
    ) -> Resolution<bool> {
        match self {
            Self::NoOp(_) => Resolution::Ready(Ok(
                ResolutionDetails::new(default).with_reason(EvaluationReason::Default)
            )),
            Self::InMemory(p) => {
                Resolution::Ready(p.resolve_typed(key, default, ctx, "boolean", Value::as_bool))
            }
            Self::FlagshipServer(p) => {
                if p.mode() == ServerEvaluationMode::Local {
                    Resolution::Ready(p.resolve_bool_with_default_sync(key, default, ctx))
                } else {
                    let provider = Arc::clone(p);
                    let flag_key = key.to_owned();
                    let owned_ctx = ctx.to_owned_context();
                    Resolution::Pending(Box::pin(async move {
                        provider
                            .resolve_bool_with_default(&flag_key, default, &owned_ctx.as_view())
                            .await
                    }))
                }
            }
            Self::FlagshipClient(p) => Resolution::Ready(p.resolve_bool_with_default(key, default)),
        }
    }

    /// Resolves a string flag value.
    #[must_use]
    pub fn resolve_string(
        &self,
        key: &str,
        default: String,
        ctx: &ContextView<'_>,
    ) -> Resolution<String> {
        match self {
            Self::NoOp(_) => Resolution::Ready(Ok(
                ResolutionDetails::new(default).with_reason(EvaluationReason::Default)
            )),
            Self::InMemory(p) => {
                Resolution::Ready(p.resolve_typed(key, default, ctx, "string", |v| {
                    v.as_str().map(str::to_owned)
                }))
            }
            Self::FlagshipServer(p) => {
                if p.mode() == ServerEvaluationMode::Local {
                    Resolution::Ready(p.resolve_string_with_default_sync(key, default, ctx))
                } else {
                    let provider = Arc::clone(p);
                    let flag_key = key.to_owned();
                    let owned_ctx = ctx.to_owned_context();
                    Resolution::Pending(Box::pin(async move {
                        provider
                            .resolve_string_with_default(&flag_key, default, &owned_ctx.as_view())
                            .await
                    }))
                }
            }
            Self::FlagshipClient(p) => {
                Resolution::Ready(p.resolve_string_with_default(key, default))
            }
        }
    }

    /// Resolves an integer (`i64`) flag value.
    #[must_use]
    pub fn resolve_int(&self, key: &str, default: i64, ctx: &ContextView<'_>) -> Resolution<i64> {
        match self {
            Self::NoOp(_) => Resolution::Ready(Ok(
                ResolutionDetails::new(default).with_reason(EvaluationReason::Default)
            )),
            Self::InMemory(p) => {
                Resolution::Ready(p.resolve_typed(key, default, ctx, "integer", Value::as_i64))
            }
            Self::FlagshipServer(p) => {
                if p.mode() == ServerEvaluationMode::Local {
                    Resolution::Ready(p.resolve_int_with_default_sync(key, default, ctx))
                } else {
                    let provider = Arc::clone(p);
                    let flag_key = key.to_owned();
                    let owned_ctx = ctx.to_owned_context();
                    Resolution::Pending(Box::pin(async move {
                        provider
                            .resolve_int_with_default(&flag_key, default, &owned_ctx.as_view())
                            .await
                    }))
                }
            }
            Self::FlagshipClient(p) => Resolution::Ready(p.resolve_int_with_default(key, default)),
        }
    }

    /// Resolves a floating-point (`f64`) flag value.
    #[must_use]
    pub fn resolve_float(&self, key: &str, default: f64, ctx: &ContextView<'_>) -> Resolution<f64> {
        match self {
            Self::NoOp(_) => Resolution::Ready(Ok(
                ResolutionDetails::new(default).with_reason(EvaluationReason::Default)
            )),
            Self::InMemory(p) => {
                Resolution::Ready(p.resolve_typed(key, default, ctx, "float", Value::as_f64))
            }
            Self::FlagshipServer(p) => {
                if p.mode() == ServerEvaluationMode::Local {
                    Resolution::Ready(p.resolve_float_with_default_sync(key, default, ctx))
                } else {
                    let provider = Arc::clone(p);
                    let flag_key = key.to_owned();
                    let owned_ctx = ctx.to_owned_context();
                    Resolution::Pending(Box::pin(async move {
                        provider
                            .resolve_float_with_default(&flag_key, default, &owned_ctx.as_view())
                            .await
                    }))
                }
            }
            Self::FlagshipClient(p) => {
                Resolution::Ready(p.resolve_float_with_default(key, default))
            }
        }
    }

    /// Resolves a structured object ([`Value`]) flag value (`Object`, `Array`, or `Null`).
    #[must_use]
    pub fn resolve_object(
        &self,
        key: &str,
        default: Value,
        ctx: &ContextView<'_>,
    ) -> Resolution<Value> {
        match self {
            Self::NoOp(_) => Resolution::Ready(Ok(
                ResolutionDetails::new(default).with_reason(EvaluationReason::Default)
            )),
            Self::InMemory(p) => {
                Resolution::Ready(p.resolve_typed(key, default, ctx, "object", |v| match v {
                    Value::Null | Value::Array(_) | Value::Object(_) => Some(v.clone()),
                    _ => None,
                }))
            }
            Self::FlagshipServer(p) => {
                if p.mode() == ServerEvaluationMode::Local {
                    Resolution::Ready(p.resolve_object_with_default_sync(key, default, ctx))
                } else {
                    let provider = Arc::clone(p);
                    let flag_key = key.to_owned();
                    let owned_ctx = ctx.to_owned_context();
                    Resolution::Pending(Box::pin(async move {
                        provider
                            .resolve_object_with_default(&flag_key, default, &owned_ctx.as_view())
                            .await
                    }))
                }
            }
            Self::FlagshipClient(p) => {
                Resolution::Ready(p.resolve_object_with_default(key, default))
            }
        }
    }
}

pub(crate) const fn status_to_event(status: ProviderStatus) -> Option<ProviderEvent> {
    match status {
        ProviderStatus::Ready => Some(ProviderEvent::Ready),
        ProviderStatus::Error | ProviderStatus::Fatal => Some(ProviderEvent::Error),
        ProviderStatus::Stale => Some(ProviderEvent::Stale),
        ProviderStatus::Reconciling => Some(ProviderEvent::Reconciling),
        ProviderStatus::NotReady => None,
    }
}
