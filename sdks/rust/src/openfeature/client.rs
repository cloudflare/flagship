//! OpenFeature v0.9.0 [`DynamicClient`] and [`StaticClient`] sharing a single
//! `prepare -> resolve -> finish` evaluation pipeline with a zero-allocation
//! zero-hook fast path.

use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, PoisonError};

use crate::eval::Value;
use arc_swap::ArcSwap;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::context::{
    ContextView, EvaluationContext, current_transaction_context, with_transaction_context_ref,
};
use super::details::{EvaluationDetails, EvaluationReason, ResolutionDetails};
use super::error::EvaluationError;
use super::events::{
    EventDetails, EventStream, HandlerScope, ProviderEvent, ProviderStatus, Subscription,
};
use super::hooks::{EvaluationOptions, FlagType, Hook, HookContext, HookData, HookHints};
use super::metadata::{ClientMetadata, ProviderMetadata};
use super::provider::{ProviderKind, Resolution};
use super::registry::ProviderRegistry;

struct ClientState {
    registry: Arc<ProviderRegistry>,
    metadata: ClientMetadata,
    context: ArcSwap<EvaluationContext>,
    hooks: ArcSwap<Arc<[Arc<dyn Hook>]>>,
    write_lock: Mutex<()>,
}

impl ClientState {
    fn new(registry: Arc<ProviderRegistry>, domain: Option<Arc<str>>) -> Arc<Self> {
        Arc::new(Self {
            registry,
            metadata: ClientMetadata::new(domain),
            context: ArcSwap::from_pointee(EvaluationContext::new()),
            hooks: ArcSwap::from_pointee(Arc::from([])),
            write_lock: Mutex::new(()),
        })
    }

    fn add_hooks(&self, hooks: impl IntoIterator<Item = Arc<dyn Hook>>) {
        let incoming: Vec<Arc<dyn Hook>> = hooks.into_iter().collect();
        if incoming.is_empty() {
            return;
        }
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let current = self.hooks.load();
        let mut combined: Vec<Arc<dyn Hook>> = current.iter().cloned().collect();
        combined.extend(incoming);
        self.hooks.store(Arc::new(Arc::from(combined)));
    }

    fn set_context(&self, context: EvaluationContext) {
        self.context.store(Arc::new(context));
    }

    fn context(&self) -> EvaluationContext {
        (**self.context.load()).clone()
    }

    fn provider_metadata(&self) -> ProviderMetadata {
        self.registry.provider_metadata(self.metadata.domain_arc())
    }

    fn provider_status(&self) -> ProviderStatus {
        self.registry.provider_status(self.metadata.domain_arc())
    }

    fn on(
        &self,
        event: ProviderEvent,
        handler: impl Fn(&EventDetails) + Send + Sync + 'static,
    ) -> Subscription {
        self.registry.subscribe(
            HandlerScope::Client(self.metadata.domain_arc().cloned()),
            event,
            Arc::new(handler),
        )
    }

    fn event_stream(&self, event: ProviderEvent) -> EventStream {
        self.registry.subscribe_stream(
            HandlerScope::Client(self.metadata.domain_arc().cloned()),
            event,
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ContextParadigm {
    Dynamic,
    Static,
}

struct PreparedEvaluation {
    hooks: Vec<(Arc<dyn Hook>, HookData)>,
    hook_override: Option<EvaluationContext>,
    early_error: Option<EvaluationError>,
    default_as_value: Value,
    provider_metadata: ProviderMetadata,
}

#[allow(clippy::too_many_arguments)]
fn prepare_evaluation(
    flag_key: &str,
    flag_type: FlagType,
    default_to_value: impl FnOnce() -> Value,
    client_metadata: &ClientMetadata,
    provider_metadata: &ProviderMetadata,
    provider_status: ProviderStatus,
    base_view: ContextView<'_>,
    paradigm: ContextParadigm,
    api_hooks: &[Arc<dyn Hook>],
    client_hooks: &[Arc<dyn Hook>],
    invocation_hooks: &[Arc<dyn Hook>],
    provider_hooks: &[Arc<dyn Hook>],
    hints: &HookHints,
) -> PreparedEvaluation {
    let total_hooks =
        api_hooks.len() + client_hooks.len() + invocation_hooks.len() + provider_hooks.len();
    let mut hooks = Vec::with_capacity(total_hooks);
    if total_hooks > 0 {
        for slice in [api_hooks, client_hooks, invocation_hooks, provider_hooks] {
            for hook in slice {
                hooks.push((Arc::clone(hook), HookData::new()));
            }
        }
    }

    let default_as_value = if total_hooks > 0 {
        default_to_value()
    } else {
        Value::Null
    };

    // Short-circuit on NotReady or Fatal BEFORE running `before` hooks (Spec 1.5.1 / 1.7.4).
    let short_circuit_error = match provider_status {
        ProviderStatus::NotReady => {
            Some(EvaluationError::provider_not_ready("provider is not ready"))
        }
        ProviderStatus::Fatal => Some(EvaluationError::provider_fatal(
            "provider is in fatal error state",
        )),
        _ => None,
    };

    if short_circuit_error.is_some() {
        return PreparedEvaluation {
            hooks,
            hook_override: None,
            early_error: short_circuit_error,
            default_as_value,
            provider_metadata: provider_metadata.clone(),
        };
    }

    let mut hook_override: Option<EvaluationContext> = None;
    let mut early_error = None;

    for (hook, data) in &hooks {
        let view = base_view.with_hook_override(hook_override.as_ref());
        let hook_ctx = HookContext::new(
            flag_key,
            flag_type,
            &default_as_value,
            client_metadata,
            provider_metadata,
            view,
            data,
        );
        match catch_unwind(AssertUnwindSafe(|| hook.before(&hook_ctx, hints))) {
            Ok(Ok(Some(ctx))) => {
                // Static-context paradigm ignores before-hook context overrides per §3 / §4.3.2.
                if paradigm == ContextParadigm::Dynamic {
                    match &mut hook_override {
                        Some(existing) => existing.merge_from(ctx),
                        None => hook_override = Some(ctx),
                    }
                }
            }
            Ok(Ok(None)) => {}
            Ok(Err(err)) => {
                early_error = Some(err);
                break;
            }
            Err(_) => {
                tracing::error!(flag_key, "openfeature before hook panicked");
                early_error = Some(EvaluationError::general("before hook panicked"));
                break;
            }
        }
    }

    PreparedEvaluation {
        hooks,
        hook_override,
        early_error,
        default_as_value,
        provider_metadata: provider_metadata.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_evaluation<T>(
    flag_key: &str,
    flag_type: FlagType,
    default_value: T,
    client_metadata: &ClientMetadata,
    base_view: ContextView<'_>,
    prepared: &PreparedEvaluation,
    resolution: Result<(T, Option<Value>, ResolutionDetails<()>), EvaluationError>,
    to_value_if_needed: impl FnOnce(&T) -> Value,
    hints: &HookHints,
) -> EvaluationDetails<T> {
    if prepared.hooks.is_empty() {
        return match resolution {
            Ok((val, _, meta)) => EvaluationDetails {
                flag_key: flag_key.to_owned(),
                value: val,
                variant: meta.variant,
                reason: meta.reason.unwrap_or(EvaluationReason::Unknown),
                error_code: None,
                error_message: None,
                flag_metadata: meta.flag_metadata,
            },
            Err(err) => EvaluationDetails::from_error(flag_key, default_value, err),
        };
    }

    let effective_view = base_view.with_hook_override(prepared.hook_override.as_ref());

    let (mut details_t, mut details_val) = match resolution {
        Ok((val, raw_val, meta)) => {
            build_success_pair(flag_key, val, raw_val, meta, to_value_if_needed)
        }
        Err(err) => {
            let details_t = EvaluationDetails::from_error(flag_key, default_value, err.clone());
            let details_val = EvaluationDetails::from_error(
                flag_key,
                prepared.default_as_value.clone(),
                err.clone(),
            );
            return run_error_and_finally_hooks(
                flag_key,
                flag_type,
                client_metadata,
                effective_view,
                prepared,
                details_t,
                &details_val,
                Some(&err),
                hints,
            );
        }
    };

    let active_error = run_after_hooks(
        flag_key,
        flag_type,
        client_metadata,
        effective_view,
        prepared,
        &details_val,
        hints,
    );

    if let Some(err) = &active_error {
        details_t = EvaluationDetails::from_error(flag_key, default_value, err.clone());
        details_val =
            EvaluationDetails::from_error(flag_key, prepared.default_as_value.clone(), err.clone());
    }

    run_error_and_finally_hooks(
        flag_key,
        flag_type,
        client_metadata,
        effective_view,
        prepared,
        details_t,
        &details_val,
        active_error.as_ref(),
        hints,
    )
}

fn build_success_pair<T>(
    flag_key: &str,
    val: T,
    raw_val: Option<Value>,
    meta: ResolutionDetails<()>,
    to_value_if_needed: impl FnOnce(&T) -> Value,
) -> (EvaluationDetails<T>, EvaluationDetails<Value>) {
    let val_for_hooks = raw_val.unwrap_or_else(|| to_value_if_needed(&val));
    let reason = meta.reason.unwrap_or(EvaluationReason::Unknown);
    let details_val = EvaluationDetails {
        flag_key: flag_key.to_owned(),
        value: val_for_hooks,
        variant: meta.variant.clone(),
        reason: reason.clone(),
        error_code: None,
        error_message: None,
        flag_metadata: meta.flag_metadata.clone(),
    };
    let details_t = EvaluationDetails {
        flag_key: flag_key.to_owned(),
        value: val,
        variant: meta.variant,
        reason,
        error_code: None,
        error_message: None,
        flag_metadata: meta.flag_metadata,
    };
    (details_t, details_val)
}

fn run_after_hooks(
    flag_key: &str,
    flag_type: FlagType,
    client_metadata: &ClientMetadata,
    effective_view: ContextView<'_>,
    prepared: &PreparedEvaluation,
    details_val: &EvaluationDetails<Value>,
    hints: &HookHints,
) -> Option<EvaluationError> {
    for (hook, data) in prepared.hooks.iter().rev() {
        let hook_ctx = HookContext::new(
            flag_key,
            flag_type,
            &prepared.default_as_value,
            client_metadata,
            &prepared.provider_metadata,
            effective_view,
            data,
        );
        match catch_unwind(AssertUnwindSafe(|| {
            hook.after(&hook_ctx, details_val, hints)
        })) {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Some(err),
            Err(_) => {
                tracing::error!(flag_key, "openfeature after hook panicked");
                return Some(EvaluationError::general("after hook panicked"));
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn run_error_and_finally_hooks<T>(
    flag_key: &str,
    flag_type: FlagType,
    client_metadata: &ClientMetadata,
    effective_view: ContextView<'_>,
    prepared: &PreparedEvaluation,
    details_t: EvaluationDetails<T>,
    details_val: &EvaluationDetails<Value>,
    active_error: Option<&EvaluationError>,
    hints: &HookHints,
) -> EvaluationDetails<T> {
    if let Some(err) = active_error {
        for (hook, data) in prepared.hooks.iter().rev() {
            let hook_ctx = HookContext::new(
                flag_key,
                flag_type,
                &prepared.default_as_value,
                client_metadata,
                &prepared.provider_metadata,
                effective_view,
                data,
            );
            if catch_unwind(AssertUnwindSafe(|| hook.error(&hook_ctx, err, hints))).is_err() {
                tracing::error!(
                    flag_key,
                    "openfeature error hook panicked; continuing remaining hooks"
                );
            }
        }
    }

    for (hook, data) in prepared.hooks.iter().rev() {
        let hook_ctx = HookContext::new(
            flag_key,
            flag_type,
            &prepared.default_as_value,
            client_metadata,
            &prepared.provider_metadata,
            effective_view,
            data,
        );
        if catch_unwind(AssertUnwindSafe(|| {
            hook.finally(&hook_ctx, details_val, hints);
        }))
        .is_err()
        {
            tracing::error!(
                flag_key,
                "openfeature finally hook panicked; continuing remaining hooks"
            );
        }
    }

    details_t
}

fn split_meta<T>(res: ResolutionDetails<T>) -> (T, ResolutionDetails<()>) {
    let meta = ResolutionDetails {
        value: (),
        variant: res.variant,
        reason: res.reason,
        flag_metadata: res.flag_metadata,
    };
    (res.value, meta)
}

enum ObjectResolution<T> {
    Resolved {
        value: T,
        raw_value: Value,
        meta: ResolutionDetails<()>,
    },
    UseDefault {
        meta: ResolutionDetails<()>,
    },
}

fn classify_object_deserialize_error(
    value: &Value,
    err: &crate::eval::ValueDeserializeError,
) -> EvaluationError {
    if matches!(
        value,
        Value::Bool(_) | Value::Int(_) | Value::Float(_) | Value::String(_)
    ) {
        EvaluationError::type_mismatch(err.message())
    } else {
        EvaluationError::parse_error(err.message())
    }
}

/// Converts a provider's raw `ResolutionDetails<Value>` into a typed
/// [`ObjectResolution<T>`] without JSON round-trips.
///
/// # Caller-Default Convention
///
/// Typed object evaluations (`object_value` / `object_details` and their async
/// variants) pass `Value::Null` as the sentinel default to `provider.resolve_object`.
/// When a provider falls back to that sentinel default — indicated by
/// `value == Value::Null`, `variant.is_none()`, and
/// `reason` in `{EvaluationReason::Default, EvaluationReason::Disabled}` (such as
/// `NoOpProvider` or a disabled flag) — this function returns
/// [`ObjectResolution::UseDefault`] so the caller receives their typed `default: T`
/// directly without attempting to deserialize `Value::Null` into `T`.
///
/// By contrast, a flag that explicitly evaluates to a `Value::Null` variant carries
/// `variant: Some(...)` or a non-fallback reason (e.g. `Static` / `TargetingMatch`)
/// and IS deserialized into `T` (allowing `Option<MyStruct>` to receive `None`).
fn resolve_object_into_typed<T: DeserializeOwned>(
    raw_res: Result<ResolutionDetails<Value>, EvaluationError>,
) -> Result<ObjectResolution<T>, EvaluationError> {
    let res = raw_res?;
    let is_fallback_default = res.variant.is_none()
        && res.value.is_null()
        && matches!(
            res.reason,
            Some(EvaluationReason::Default | EvaluationReason::Disabled)
        );
    if is_fallback_default {
        let (_, meta) = split_meta(res);
        return Ok(ObjectResolution::UseDefault { meta });
    }

    let typed = res
        .value
        .deserialize_into::<T>()
        .map_err(|err| classify_object_deserialize_error(&res.value, &err))?;
    let (raw_value, meta) = split_meta(res);
    Ok(ObjectResolution::Resolved {
        value: typed,
        raw_value,
        meta,
    })
}

fn serialize_object_default_for_hooks<T: Serialize>(default: &T) -> Value {
    match serde_json::to_value(default) {
        Ok(value) => Value::from(value),
        Err(err) => {
            tracing::warn!(
                error = %err,
                "failed to serialize object default value for hooks; falling back to null"
            );
            Value::Null
        }
    }
}

fn finish_object_evaluation<T>(
    flag_key: &str,
    default: T,
    client_metadata: &ClientMetadata,
    base_view: ContextView<'_>,
    prepared: &PreparedEvaluation,
    resolution: Result<ObjectResolution<T>, EvaluationError>,
    hints: &HookHints,
) -> EvaluationDetails<T> {
    match resolution {
        Ok(ObjectResolution::Resolved {
            value,
            raw_value,
            meta,
        }) => finish_evaluation(
            flag_key,
            FlagType::Object,
            default,
            client_metadata,
            base_view,
            prepared,
            Ok((value, Some(raw_value), meta)),
            |_| Value::Null,
            hints,
        ),
        Err(err) => finish_evaluation(
            flag_key,
            FlagType::Object,
            default,
            client_metadata,
            base_view,
            prepared,
            Err(err),
            |_| Value::Null,
            hints,
        ),
        Ok(ObjectResolution::UseDefault { meta }) => {
            let reason = meta.reason.unwrap_or(EvaluationReason::Default);
            let mut details_t = EvaluationDetails {
                flag_key: flag_key.to_owned(),
                value: default,
                variant: meta.variant.clone(),
                reason: reason.clone(),
                error_code: None,
                error_message: None,
                flag_metadata: meta.flag_metadata.clone(),
            };

            if prepared.hooks.is_empty() {
                return details_t;
            }

            let effective_view = base_view.with_hook_override(prepared.hook_override.as_ref());
            let mut details_val = EvaluationDetails {
                flag_key: flag_key.to_owned(),
                value: prepared.default_as_value.clone(),
                variant: meta.variant,
                reason,
                error_code: None,
                error_message: None,
                flag_metadata: meta.flag_metadata,
            };
            let active_error = run_after_hooks(
                flag_key,
                FlagType::Object,
                client_metadata,
                effective_view,
                prepared,
                &details_val,
                hints,
            );

            if let Some(err) = &active_error {
                details_t = EvaluationDetails::from_error(flag_key, details_t.value, err.clone());
                details_val = EvaluationDetails::from_error(
                    flag_key,
                    prepared.default_as_value.clone(),
                    err.clone(),
                );
            }

            run_error_and_finally_hooks(
                flag_key,
                FlagType::Object,
                client_metadata,
                effective_view,
                prepared,
                details_t,
                &details_val,
                active_error.as_ref(),
                hints,
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_sync_pipeline<T>(
    state: &ClientState,
    flag_key: &str,
    flag_type: FlagType,
    default: T,
    default_to_value: impl FnOnce(&T) -> Value,
    to_value_if_needed: impl FnOnce(&T) -> Value,
    invocation_ctx: Option<&EvaluationContext>,
    paradigm: ContextParadigm,
    options: Option<&EvaluationOptions>,
    resolve_fn: impl FnOnce(
        &ProviderKind,
        &ContextView<'_>,
    ) -> Result<(T, Option<Value>, ResolutionDetails<()>), EvaluationError>,
) -> EvaluationDetails<T> {
    let snap = state.registry.snapshot();
    let binding = snap.binding_for(state.metadata.domain_arc());
    let client_hooks = state.hooks.load();
    let inv_hooks: &[Arc<dyn Hook>] = options.map_or(&[], |o| o.hooks.as_slice());
    let hints = options.map_or_else(HookHints::empty, |o| o.hints.clone());

    let run_with_view = |base_view: ContextView<'_>| {
        let prepared = prepare_evaluation(
            flag_key,
            flag_type,
            || default_to_value(&default),
            &state.metadata,
            binding.provider.metadata(),
            binding.status,
            base_view,
            paradigm,
            &snap.global_hooks,
            &client_hooks,
            inv_hooks,
            binding.provider.hooks(),
            &hints,
        );

        let resolution = if let Some(err) = &prepared.early_error {
            Err(err.clone())
        } else {
            let effective_view = base_view.with_hook_override(prepared.hook_override.as_ref());
            resolve_fn(&binding.provider, &effective_view)
        };

        finish_evaluation(
            flag_key,
            flag_type,
            default,
            &state.metadata,
            base_view,
            &prepared,
            resolution,
            to_value_if_needed,
            &hints,
        )
    };

    match paradigm {
        ContextParadigm::Dynamic => {
            let client_ctx = state.context.load();
            with_transaction_context_ref(|tx_ctx| {
                let base_view = ContextView::from_layers(
                    Some(&snap.global_context),
                    tx_ctx,
                    Some(client_ctx.as_ref()),
                    invocation_ctx,
                    None,
                );
                run_with_view(base_view)
            })
        }
        ContextParadigm::Static => {
            let static_ctx = snap.static_context_for(state.metadata.domain_arc());
            let base_view = ContextView::from_layers(Some(static_ctx), None, None, None, None);
            run_with_view(base_view)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_async_pipeline<T, R, Fut>(
    state: &ClientState,
    flag_key: &str,
    flag_type: FlagType,
    default: T,
    default_to_value: impl FnOnce(&T) -> Value,
    to_value_if_needed: impl FnOnce(&T) -> Value,
    invocation_ctx: Option<&EvaluationContext>,
    paradigm: ContextParadigm,
    options: Option<&EvaluationOptions>,
    start_resolve: impl FnOnce(&ProviderKind, &ContextView<'_>) -> R,
    await_resolve: impl FnOnce(ProviderKind, R) -> Fut,
) -> EvaluationDetails<T>
where
    Fut: std::future::Future<
            Output = Result<(T, Option<Value>, ResolutionDetails<()>), EvaluationError>,
        >,
{
    let snap = state.registry.snapshot();
    let binding = snap.binding_for(state.metadata.domain_arc());
    let provider = binding.provider.clone();
    let status = binding.status;
    let base_ctx = match paradigm {
        ContextParadigm::Dynamic => snap.global_context.clone(),
        ContextParadigm::Static => snap.static_context_for(state.metadata.domain_arc()).clone(),
    };
    let api_hooks = Arc::clone(&snap.global_hooks);
    drop(snap);

    let client_hooks = Arc::clone(&state.hooks.load());
    let (client_ctx, tx_ctx, eff_invocation) = match paradigm {
        ContextParadigm::Dynamic => (
            Some(Arc::clone(&state.context.load())),
            current_transaction_context(),
            invocation_ctx,
        ),
        ContextParadigm::Static => (None, None, None),
    };

    let inv_hooks: &[Arc<dyn Hook>] = options.map_or(&[], |o| o.hooks.as_slice());
    let hints = options.map_or_else(HookHints::empty, |o| o.hints.clone());

    let base_view = ContextView::from_layers(
        Some(&base_ctx),
        tx_ctx.as_ref(),
        client_ctx.as_deref(),
        eff_invocation,
        None,
    );

    let prepared = prepare_evaluation(
        flag_key,
        flag_type,
        || default_to_value(&default),
        &state.metadata,
        provider.metadata(),
        status,
        base_view,
        paradigm,
        &api_hooks,
        &client_hooks,
        inv_hooks,
        provider.hooks(),
        &hints,
    );

    let resolution = if let Some(err) = &prepared.early_error {
        Err(err.clone())
    } else {
        let effective_view = base_view.with_hook_override(prepared.hook_override.as_ref());
        let pending = start_resolve(&provider, &effective_view);
        await_resolve(provider, pending).await
    };

    finish_evaluation(
        flag_key,
        flag_type,
        default,
        &state.metadata,
        base_view,
        &prepared,
        resolution,
        to_value_if_needed,
        &hints,
    )
}

/// Dynamic-context OpenFeature v0.9.0 client.
///
/// Cheap to clone (`Arc` handle). Dynamically reads the active provider, status,
/// global context, and hooks via wait-free [`ArcSwap`] loads.
#[derive(Clone)]
pub struct DynamicClient {
    state: Arc<ClientState>,
}

impl fmt::Debug for DynamicClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DynamicClient")
            .field("metadata", &self.state.metadata)
            .field("provider", &self.provider_metadata())
            .field("status", &self.provider_status())
            .finish()
    }
}

impl DynamicClient {
    pub(crate) fn new(registry: Arc<ProviderRegistry>, domain: Option<Arc<str>>) -> Self {
        Self {
            state: ClientState::new(registry, domain),
        }
    }

    /// Returns this client's immutable [`ClientMetadata`].
    #[must_use]
    pub fn metadata(&self) -> &ClientMetadata {
        &self.state.metadata
    }

    /// Returns the [`ProviderMetadata`] of the provider currently bound to this client's domain.
    #[must_use]
    pub fn provider_metadata(&self) -> ProviderMetadata {
        self.state.provider_metadata()
    }

    /// Returns the current [`ProviderStatus`] of the provider bound to this client's domain.
    #[must_use]
    pub fn provider_status(&self) -> ProviderStatus {
        self.state.provider_status()
    }

    /// Returns a cloned copy of this client's [`EvaluationContext`].
    #[must_use]
    pub fn context(&self) -> EvaluationContext {
        self.state.context()
    }

    /// Replaces this client's [`EvaluationContext`].
    pub fn set_context(&self, context: EvaluationContext) {
        self.state.set_context(context);
    }

    /// Appends a single client-scoped [`Hook`].
    pub fn add_hook(&self, hook: Arc<dyn Hook>) {
        self.state.add_hooks([hook]);
    }

    /// Appends multiple client-scoped [`Hook`]s.
    pub fn add_hooks(&self, hooks: impl IntoIterator<Item = Arc<dyn Hook>>) {
        self.state.add_hooks(hooks);
    }

    /// Subscribes a synchronous handler to `event` for this client's bound provider.
    pub fn on(
        &self,
        event: ProviderEvent,
        handler: impl Fn(&EventDetails) + Send + Sync + 'static,
    ) -> Subscription {
        self.state.on(event, handler)
    }

    /// Subscribes an async [`EventStream`] to `event` for this client's bound provider.
    #[must_use]
    pub fn event_stream(&self, event: ProviderEvent) -> EventStream {
        self.state.event_stream(event)
    }

    // ---- Synchronous evaluation methods ----

    /// Evaluates a boolean flag synchronously.
    ///
    /// When no hooks are active and the provider is ready or stale, this executes
    /// on the zero-allocation fast path.
    #[must_use]
    pub fn bool_value(&self, key: &str, default: bool, ctx: &EvaluationContext) -> bool {
        let snap = self.state.registry.snapshot();
        let binding = snap.binding_for(self.state.metadata.domain_arc());
        let client_hooks = self.state.hooks.load();
        if snap.global_hooks.is_empty()
            && client_hooks.is_empty()
            && binding.provider.hooks().is_empty()
            && binding.provider.supports_sync_fast_path()
        {
            if matches!(
                binding.status,
                ProviderStatus::NotReady | ProviderStatus::Fatal
            ) {
                return default;
            }
            let client_ctx = self.state.context.load();
            return with_transaction_context_ref(|tx_ctx| {
                let view = ContextView::from_layers(
                    Some(&snap.global_context),
                    tx_ctx,
                    Some(client_ctx.as_ref()),
                    Some(ctx),
                    None,
                );
                binding.provider.resolve_bool_fast(key, default, &view)
            });
        }
        self.bool_details(key, default, ctx).value
    }

    /// Evaluates a boolean flag synchronously with [`EvaluationOptions`].
    #[must_use]
    pub fn bool_value_with_options(
        &self,
        key: &str,
        default: bool,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> bool {
        if options.hooks.is_empty() && options.hints.is_empty() {
            return self.bool_value(key, default, ctx);
        }
        self.bool_details_with_options(key, default, ctx, options)
            .value
    }

    /// Evaluates a boolean flag synchronously, returning full [`EvaluationDetails`].
    #[must_use]
    pub fn bool_details(
        &self,
        key: &str,
        default: bool,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<bool> {
        self.eval_bool_sync(key, default, ctx, None)
    }

    /// Evaluates a boolean flag synchronously with [`EvaluationOptions`], returning [`EvaluationDetails`].
    #[must_use]
    pub fn bool_details_with_options(
        &self,
        key: &str,
        default: bool,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<bool> {
        self.eval_bool_sync(key, default, ctx, Some(options))
    }

    /// Evaluates a string flag synchronously.
    #[must_use]
    pub fn string_value(
        &self,
        key: &str,
        default: impl Into<String>,
        ctx: &EvaluationContext,
    ) -> String {
        self.string_details(key, default, ctx).value
    }

    /// Evaluates a string flag synchronously with [`EvaluationOptions`].
    #[must_use]
    pub fn string_value_with_options(
        &self,
        key: &str,
        default: impl Into<String>,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> String {
        self.string_details_with_options(key, default, ctx, options)
            .value
    }

    /// Evaluates a string flag synchronously, returning full [`EvaluationDetails`].
    #[must_use]
    pub fn string_details(
        &self,
        key: &str,
        default: impl Into<String>,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<String> {
        self.eval_string_sync(key, default.into(), ctx, None)
    }

    /// Evaluates a string flag synchronously with [`EvaluationOptions`], returning [`EvaluationDetails`].
    #[must_use]
    pub fn string_details_with_options(
        &self,
        key: &str,
        default: impl Into<String>,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<String> {
        self.eval_string_sync(key, default.into(), ctx, Some(options))
    }

    /// Evaluates an integer (`i64`) flag synchronously.
    ///
    /// Executes on the zero-allocation fast path when no hooks are active.
    #[must_use]
    pub fn int_value(&self, key: &str, default: i64, ctx: &EvaluationContext) -> i64 {
        let snap = self.state.registry.snapshot();
        let binding = snap.binding_for(self.state.metadata.domain_arc());
        let client_hooks = self.state.hooks.load();
        if snap.global_hooks.is_empty()
            && client_hooks.is_empty()
            && binding.provider.hooks().is_empty()
            && binding.provider.supports_sync_fast_path()
        {
            if matches!(
                binding.status,
                ProviderStatus::NotReady | ProviderStatus::Fatal
            ) {
                return default;
            }
            let client_ctx = self.state.context.load();
            return with_transaction_context_ref(|tx_ctx| {
                let view = ContextView::from_layers(
                    Some(&snap.global_context),
                    tx_ctx,
                    Some(client_ctx.as_ref()),
                    Some(ctx),
                    None,
                );
                binding.provider.resolve_int_fast(key, default, &view)
            });
        }
        self.int_details(key, default, ctx).value
    }

    /// Evaluates an integer flag synchronously with [`EvaluationOptions`].
    #[must_use]
    pub fn int_value_with_options(
        &self,
        key: &str,
        default: i64,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> i64 {
        if options.hooks.is_empty() && options.hints.is_empty() {
            return self.int_value(key, default, ctx);
        }
        self.int_details_with_options(key, default, ctx, options)
            .value
    }

    /// Evaluates an integer flag synchronously, returning full [`EvaluationDetails`].
    #[must_use]
    pub fn int_details(
        &self,
        key: &str,
        default: i64,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<i64> {
        self.eval_int_sync(key, default, ctx, None)
    }

    /// Evaluates an integer flag synchronously with [`EvaluationOptions`], returning [`EvaluationDetails`].
    #[must_use]
    pub fn int_details_with_options(
        &self,
        key: &str,
        default: i64,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<i64> {
        self.eval_int_sync(key, default, ctx, Some(options))
    }

    /// Evaluates a floating-point (`f64`) flag synchronously.
    ///
    /// Executes on the zero-allocation fast path when no hooks are active.
    #[must_use]
    pub fn float_value(&self, key: &str, default: f64, ctx: &EvaluationContext) -> f64 {
        let snap = self.state.registry.snapshot();
        let binding = snap.binding_for(self.state.metadata.domain_arc());
        let client_hooks = self.state.hooks.load();
        if snap.global_hooks.is_empty()
            && client_hooks.is_empty()
            && binding.provider.hooks().is_empty()
            && binding.provider.supports_sync_fast_path()
        {
            if matches!(
                binding.status,
                ProviderStatus::NotReady | ProviderStatus::Fatal
            ) {
                return default;
            }
            let client_ctx = self.state.context.load();
            return with_transaction_context_ref(|tx_ctx| {
                let view = ContextView::from_layers(
                    Some(&snap.global_context),
                    tx_ctx,
                    Some(client_ctx.as_ref()),
                    Some(ctx),
                    None,
                );
                binding.provider.resolve_float_fast(key, default, &view)
            });
        }
        self.float_details(key, default, ctx).value
    }

    /// Evaluates a floating-point flag synchronously with [`EvaluationOptions`].
    #[must_use]
    pub fn float_value_with_options(
        &self,
        key: &str,
        default: f64,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> f64 {
        if options.hooks.is_empty() && options.hints.is_empty() {
            return self.float_value(key, default, ctx);
        }
        self.float_details_with_options(key, default, ctx, options)
            .value
    }

    /// Evaluates a floating-point flag synchronously, returning full [`EvaluationDetails`].
    #[must_use]
    pub fn float_details(
        &self,
        key: &str,
        default: f64,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<f64> {
        self.eval_float_sync(key, default, ctx, None)
    }

    /// Evaluates a floating-point flag synchronously with [`EvaluationOptions`], returning [`EvaluationDetails`].
    #[must_use]
    pub fn float_details_with_options(
        &self,
        key: &str,
        default: f64,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<f64> {
        self.eval_float_sync(key, default, ctx, Some(options))
    }

    /// Evaluates a raw structured [`Value`] flag synchronously.
    #[must_use]
    pub fn value(&self, key: &str, default: Value, ctx: &EvaluationContext) -> Value {
        self.value_details(key, default, ctx).value
    }

    /// Evaluates a raw structured [`Value`] flag synchronously with [`EvaluationOptions`].
    #[must_use]
    pub fn value_with_options(
        &self,
        key: &str,
        default: Value,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> Value {
        self.value_details_with_options(key, default, ctx, options)
            .value
    }

    /// Evaluates a raw structured [`Value`] flag synchronously, returning [`EvaluationDetails`].
    #[must_use]
    pub fn value_details(
        &self,
        key: &str,
        default: Value,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<Value> {
        self.eval_value_sync(key, default, ctx, None)
    }

    /// Evaluates a raw structured [`Value`] flag synchronously with [`EvaluationOptions`].
    #[must_use]
    pub fn value_details_with_options(
        &self,
        key: &str,
        default: Value,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<Value> {
        self.eval_value_sync(key, default, ctx, Some(options))
    }

    /// Evaluates a structured flag directly into `T` via [`Value::deserialize_into`]
    /// without JSON serialization round-trips on the zero-hook fast path.
    ///
    /// When hooks are active, `default` is serialized lazily into a structured [`Value`]
    /// so [`HookContext::default_value`] and fallback [`EvaluationDetails`] reflect the
    /// caller's actual default.
    #[must_use]
    pub fn object_value<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        ctx: &EvaluationContext,
    ) -> T {
        self.object_details(key, default, ctx).value
    }

    /// Evaluates a structured flag directly into `T` with [`EvaluationOptions`].
    ///
    /// When hooks are active, `default` is serialized lazily into a structured [`Value`]
    /// for [`HookContext::default_value`] and fallback [`EvaluationDetails`].
    #[must_use]
    pub fn object_value_with_options<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> T {
        self.object_details_with_options(key, default, ctx, options)
            .value
    }

    /// Evaluates a structured flag directly into `T`, returning full [`EvaluationDetails`].
    ///
    /// When hooks are active, `default` is serialized lazily into a structured [`Value`]
    /// for [`HookContext::default_value`] and fallback [`EvaluationDetails`].
    #[must_use]
    pub fn object_details<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<T> {
        self.eval_object_sync(key, default, ctx, None)
    }

    /// Evaluates a structured flag directly into `T` with [`EvaluationOptions`], returning [`EvaluationDetails`].
    ///
    /// When hooks are active, `default` is serialized lazily into a structured [`Value`]
    /// for [`HookContext::default_value`] and fallback [`EvaluationDetails`].
    #[must_use]
    pub fn object_details_with_options<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<T> {
        self.eval_object_sync(key, default, ctx, Some(options))
    }

    // ---- Asynchronous evaluation methods ----

    /// Evaluates a boolean flag asynchronously using the unified pipeline.
    pub async fn bool_value_async(
        &self,
        key: &str,
        default: bool,
        ctx: &EvaluationContext,
    ) -> bool {
        self.bool_details_async(key, default, ctx).await.value
    }

    /// Evaluates a boolean flag asynchronously with [`EvaluationOptions`].
    pub async fn bool_value_with_options_async(
        &self,
        key: &str,
        default: bool,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> bool {
        self.bool_details_with_options_async(key, default, ctx, options)
            .await
            .value
    }

    /// Evaluates a boolean flag asynchronously, returning [`EvaluationDetails`].
    pub async fn bool_details_async(
        &self,
        key: &str,
        default: bool,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<bool> {
        self.eval_bool_async(key, default, ctx, None).await
    }

    /// Evaluates a boolean flag asynchronously with [`EvaluationOptions`].
    pub async fn bool_details_with_options_async(
        &self,
        key: &str,
        default: bool,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<bool> {
        self.eval_bool_async(key, default, ctx, Some(options)).await
    }

    /// Evaluates a string flag asynchronously.
    pub async fn string_value_async(
        &self,
        key: &str,
        default: impl Into<String>,
        ctx: &EvaluationContext,
    ) -> String {
        self.string_details_async(key, default, ctx).await.value
    }

    /// Evaluates a string flag asynchronously with [`EvaluationOptions`].
    pub async fn string_value_with_options_async(
        &self,
        key: &str,
        default: impl Into<String>,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> String {
        self.string_details_with_options_async(key, default, ctx, options)
            .await
            .value
    }

    /// Evaluates a string flag asynchronously, returning [`EvaluationDetails`].
    pub async fn string_details_async(
        &self,
        key: &str,
        default: impl Into<String>,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<String> {
        self.eval_string_async(key, default.into(), ctx, None).await
    }

    /// Evaluates a string flag asynchronously with [`EvaluationOptions`].
    pub async fn string_details_with_options_async(
        &self,
        key: &str,
        default: impl Into<String>,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<String> {
        self.eval_string_async(key, default.into(), ctx, Some(options))
            .await
    }

    /// Evaluates an integer flag asynchronously.
    pub async fn int_value_async(&self, key: &str, default: i64, ctx: &EvaluationContext) -> i64 {
        self.int_details_async(key, default, ctx).await.value
    }

    /// Evaluates an integer flag asynchronously with [`EvaluationOptions`].
    pub async fn int_value_with_options_async(
        &self,
        key: &str,
        default: i64,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> i64 {
        self.int_details_with_options_async(key, default, ctx, options)
            .await
            .value
    }

    /// Evaluates an integer flag asynchronously, returning [`EvaluationDetails`].
    pub async fn int_details_async(
        &self,
        key: &str,
        default: i64,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<i64> {
        self.eval_int_async(key, default, ctx, None).await
    }

    /// Evaluates an integer flag asynchronously with [`EvaluationOptions`].
    pub async fn int_details_with_options_async(
        &self,
        key: &str,
        default: i64,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<i64> {
        self.eval_int_async(key, default, ctx, Some(options)).await
    }

    /// Evaluates a floating-point flag asynchronously.
    pub async fn float_value_async(&self, key: &str, default: f64, ctx: &EvaluationContext) -> f64 {
        self.float_details_async(key, default, ctx).await.value
    }

    /// Evaluates a floating-point flag asynchronously with [`EvaluationOptions`].
    pub async fn float_value_with_options_async(
        &self,
        key: &str,
        default: f64,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> f64 {
        self.float_details_with_options_async(key, default, ctx, options)
            .await
            .value
    }

    /// Evaluates a floating-point flag asynchronously, returning [`EvaluationDetails`].
    pub async fn float_details_async(
        &self,
        key: &str,
        default: f64,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<f64> {
        self.eval_float_async(key, default, ctx, None).await
    }

    /// Evaluates a floating-point flag asynchronously with [`EvaluationOptions`].
    pub async fn float_details_with_options_async(
        &self,
        key: &str,
        default: f64,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<f64> {
        self.eval_float_async(key, default, ctx, Some(options))
            .await
    }

    /// Evaluates a raw structured [`Value`] flag asynchronously.
    pub async fn value_async(&self, key: &str, default: Value, ctx: &EvaluationContext) -> Value {
        self.value_details_async(key, default, ctx).await.value
    }

    /// Evaluates a raw structured [`Value`] flag asynchronously with [`EvaluationOptions`].
    pub async fn value_with_options_async(
        &self,
        key: &str,
        default: Value,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> Value {
        self.value_details_with_options_async(key, default, ctx, options)
            .await
            .value
    }

    /// Evaluates a raw structured [`Value`] flag asynchronously, returning [`EvaluationDetails`].
    pub async fn value_details_async(
        &self,
        key: &str,
        default: Value,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<Value> {
        self.eval_value_async(key, default, ctx, None).await
    }

    /// Evaluates a raw structured [`Value`] flag asynchronously with [`EvaluationOptions`],
    /// returning [`EvaluationDetails`].
    pub async fn value_details_with_options_async(
        &self,
        key: &str,
        default: Value,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<Value> {
        self.eval_value_async(key, default, ctx, Some(options))
            .await
    }

    /// Evaluates a structured flag asynchronously directly into `T`.
    ///
    /// When hooks are active, `default` is serialized lazily into a structured [`Value`]
    /// for [`HookContext::default_value`] and fallback [`EvaluationDetails`].
    pub async fn object_value_async<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        ctx: &EvaluationContext,
    ) -> T {
        self.object_details_async(key, default, ctx).await.value
    }

    /// Evaluates a structured flag asynchronously directly into `T` with [`EvaluationOptions`].
    ///
    /// When hooks are active, `default` is serialized lazily into a structured [`Value`]
    /// for [`HookContext::default_value`] and fallback [`EvaluationDetails`].
    pub async fn object_value_with_options_async<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> T {
        self.object_details_with_options_async(key, default, ctx, options)
            .await
            .value
    }

    /// Evaluates a structured flag asynchronously directly into `T`, returning [`EvaluationDetails`].
    ///
    /// When hooks are active, `default` is serialized lazily into a structured [`Value`]
    /// for [`HookContext::default_value`] and fallback [`EvaluationDetails`].
    pub async fn object_details_async<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        ctx: &EvaluationContext,
    ) -> EvaluationDetails<T> {
        self.eval_object_async(key, default, ctx, None).await
    }

    /// Evaluates a structured flag asynchronously directly into `T` with [`EvaluationOptions`].
    ///
    /// When hooks are active, `default` is serialized lazily into a structured [`Value`]
    /// for [`HookContext::default_value`] and fallback [`EvaluationDetails`].
    pub async fn object_details_with_options_async<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        ctx: &EvaluationContext,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<T> {
        self.eval_object_async(key, default, ctx, Some(options))
            .await
    }

    // ---- Internal typed wrappers sharing the unified pipeline ----

    fn eval_bool_sync(
        &self,
        key: &str,
        default: bool,
        ctx: &EvaluationContext,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<bool> {
        run_sync_pipeline(
            &self.state,
            key,
            FlagType::Boolean,
            default,
            |v| Value::Bool(*v),
            |v| Value::Bool(*v),
            Some(ctx),
            ContextParadigm::Dynamic,
            options,
            |provider, view| {
                let res = provider.resolve_bool(key, default, view).into_ready()?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
    }

    fn eval_string_sync(
        &self,
        key: &str,
        default: String,
        ctx: &EvaluationContext,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<String> {
        let default_for_provider = default.clone();
        run_sync_pipeline(
            &self.state,
            key,
            FlagType::String,
            default,
            |v| Value::String(v.clone()),
            |v| Value::String(v.clone()),
            Some(ctx),
            ContextParadigm::Dynamic,
            options,
            |provider, view| {
                let res = provider
                    .resolve_string(key, default_for_provider, view)
                    .into_ready()?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
    }

    fn eval_int_sync(
        &self,
        key: &str,
        default: i64,
        ctx: &EvaluationContext,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<i64> {
        run_sync_pipeline(
            &self.state,
            key,
            FlagType::Integer,
            default,
            |v| Value::Int(*v),
            |v| Value::Int(*v),
            Some(ctx),
            ContextParadigm::Dynamic,
            options,
            |provider, view| {
                let res = provider.resolve_int(key, default, view).into_ready()?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
    }

    fn eval_float_sync(
        &self,
        key: &str,
        default: f64,
        ctx: &EvaluationContext,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<f64> {
        run_sync_pipeline(
            &self.state,
            key,
            FlagType::Float,
            default,
            |v| Value::Float(*v),
            |v| Value::Float(*v),
            Some(ctx),
            ContextParadigm::Dynamic,
            options,
            |provider, view| {
                let res = provider.resolve_float(key, default, view).into_ready()?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
    }

    fn eval_value_sync(
        &self,
        key: &str,
        default: Value,
        ctx: &EvaluationContext,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<Value> {
        let default_for_provider = default.clone();
        run_sync_pipeline(
            &self.state,
            key,
            FlagType::Object,
            default,
            Clone::clone,
            Clone::clone,
            Some(ctx),
            ContextParadigm::Dynamic,
            options,
            |provider, view| {
                let res = provider
                    .resolve_object(key, default_for_provider, view)
                    .into_ready()?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
    }

    fn eval_object_sync<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        ctx: &EvaluationContext,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<T> {
        let snap = self.state.registry.snapshot();
        let binding = snap.binding_for(self.state.metadata.domain_arc());
        let client_hooks = self.state.hooks.load();
        let client_ctx = self.state.context.load();
        let inv_hooks: &[Arc<dyn Hook>] = options.map_or(&[], |o| o.hooks.as_slice());
        let hints = options.map_or_else(HookHints::empty, |o| o.hints.clone());

        with_transaction_context_ref(|tx_ctx| {
            let base_view = ContextView::from_layers(
                Some(&snap.global_context),
                tx_ctx,
                Some(client_ctx.as_ref()),
                Some(ctx),
                None,
            );
            let prepared = prepare_evaluation(
                key,
                FlagType::Object,
                || serialize_object_default_for_hooks(&default),
                &self.state.metadata,
                binding.provider.metadata(),
                binding.status,
                base_view,
                ContextParadigm::Dynamic,
                &snap.global_hooks,
                &client_hooks,
                inv_hooks,
                binding.provider.hooks(),
                &hints,
            );

            let resolution = if let Some(err) = &prepared.early_error {
                Err(err.clone())
            } else {
                let effective_view = base_view.with_hook_override(prepared.hook_override.as_ref());
                resolve_object_into_typed(
                    binding
                        .provider
                        .resolve_object(key, Value::Null, &effective_view)
                        .into_ready(),
                )
            };

            finish_object_evaluation(
                key,
                default,
                &self.state.metadata,
                base_view,
                &prepared,
                resolution,
                &hints,
            )
        })
    }

    async fn eval_bool_async(
        &self,
        key: &str,
        default: bool,
        ctx: &EvaluationContext,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<bool> {
        run_async_pipeline(
            &self.state,
            key,
            FlagType::Boolean,
            default,
            |v| Value::Bool(*v),
            |v| Value::Bool(*v),
            Some(ctx),
            ContextParadigm::Dynamic,
            options,
            |provider, view| provider.resolve_bool(key, default, view),
            |_, pending: Resolution<bool>| async move {
                let res = pending.resolve().await?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
        .await
    }

    async fn eval_string_async(
        &self,
        key: &str,
        default: String,
        ctx: &EvaluationContext,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<String> {
        let default_for_provider = default.clone();
        run_async_pipeline(
            &self.state,
            key,
            FlagType::String,
            default,
            |v| Value::String(v.clone()),
            |v| Value::String(v.clone()),
            Some(ctx),
            ContextParadigm::Dynamic,
            options,
            |provider, view| provider.resolve_string(key, default_for_provider, view),
            |_, pending: Resolution<String>| async move {
                let res = pending.resolve().await?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
        .await
    }

    async fn eval_int_async(
        &self,
        key: &str,
        default: i64,
        ctx: &EvaluationContext,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<i64> {
        run_async_pipeline(
            &self.state,
            key,
            FlagType::Integer,
            default,
            |v| Value::Int(*v),
            |v| Value::Int(*v),
            Some(ctx),
            ContextParadigm::Dynamic,
            options,
            |provider, view| provider.resolve_int(key, default, view),
            |_, pending: Resolution<i64>| async move {
                let res = pending.resolve().await?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
        .await
    }

    async fn eval_float_async(
        &self,
        key: &str,
        default: f64,
        ctx: &EvaluationContext,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<f64> {
        run_async_pipeline(
            &self.state,
            key,
            FlagType::Float,
            default,
            |v| Value::Float(*v),
            |v| Value::Float(*v),
            Some(ctx),
            ContextParadigm::Dynamic,
            options,
            |provider, view| provider.resolve_float(key, default, view),
            |_, pending: Resolution<f64>| async move {
                let res = pending.resolve().await?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
        .await
    }

    async fn eval_value_async(
        &self,
        key: &str,
        default: Value,
        ctx: &EvaluationContext,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<Value> {
        let default_for_provider = default.clone();
        run_async_pipeline(
            &self.state,
            key,
            FlagType::Object,
            default,
            Clone::clone,
            Clone::clone,
            Some(ctx),
            ContextParadigm::Dynamic,
            options,
            |provider, view| provider.resolve_object(key, default_for_provider, view),
            |_, pending: Resolution<Value>| async move {
                let res = pending.resolve().await?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
        .await
    }

    async fn eval_object_async<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        ctx: &EvaluationContext,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<T> {
        let snap = self.state.registry.snapshot();
        let binding = snap.binding_for(self.state.metadata.domain_arc());
        let provider = binding.provider.clone();
        let status = binding.status;
        let global_ctx = snap.global_context.clone();
        let api_hooks = Arc::clone(&snap.global_hooks);
        drop(snap);

        let client_hooks = Arc::clone(&self.state.hooks.load());
        let client_ctx = Arc::clone(&self.state.context.load());
        let tx_ctx = current_transaction_context();
        let inv_hooks: &[Arc<dyn Hook>] = options.map_or(&[], |o| o.hooks.as_slice());
        let hints = options.map_or_else(HookHints::empty, |o| o.hints.clone());

        let base_view = ContextView::from_layers(
            Some(&global_ctx),
            tx_ctx.as_ref(),
            Some(client_ctx.as_ref()),
            Some(ctx),
            None,
        );

        let prepared = prepare_evaluation(
            key,
            FlagType::Object,
            || serialize_object_default_for_hooks(&default),
            &self.state.metadata,
            provider.metadata(),
            status,
            base_view,
            ContextParadigm::Dynamic,
            &api_hooks,
            &client_hooks,
            inv_hooks,
            provider.hooks(),
            &hints,
        );

        let resolution = if let Some(err) = &prepared.early_error {
            Err(err.clone())
        } else {
            let effective_view = base_view.with_hook_override(prepared.hook_override.as_ref());
            let raw_res = provider
                .resolve_object(key, Value::Null, &effective_view)
                .resolve()
                .await;
            resolve_object_into_typed(raw_res)
        };

        finish_object_evaluation(
            key,
            default,
            &self.state.metadata,
            base_view,
            &prepared,
            resolution,
            &hints,
        )
    }
}

/// Static-context OpenFeature v0.9.0 client.
///
/// Uses strictly the static domain or global context reconciled on
/// [`super::api::StaticOpenFeature`]; per OpenFeature v0.9.0 §3, evaluation
/// methods do not accept per-invocation [`EvaluationContext`], ignore
/// transaction context, and ignore context overrides returned by `before` hooks.
#[derive(Clone)]
pub struct StaticClient {
    state: Arc<ClientState>,
}

impl fmt::Debug for StaticClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StaticClient")
            .field("metadata", &self.state.metadata)
            .field("provider", &self.provider_metadata())
            .field("status", &self.provider_status())
            .finish()
    }
}

impl StaticClient {
    pub(crate) fn new(registry: Arc<ProviderRegistry>, domain: Option<Arc<str>>) -> Self {
        Self {
            state: ClientState::new(registry, domain),
        }
    }

    /// Returns this client's immutable [`ClientMetadata`].
    #[must_use]
    pub fn metadata(&self) -> &ClientMetadata {
        &self.state.metadata
    }

    /// Returns the [`ProviderMetadata`] of the provider currently bound to this client's domain.
    #[must_use]
    pub fn provider_metadata(&self) -> ProviderMetadata {
        self.state.provider_metadata()
    }

    /// Returns the current [`ProviderStatus`] of the provider bound to this client's domain.
    #[must_use]
    pub fn provider_status(&self) -> ProviderStatus {
        self.state.provider_status()
    }

    /// Appends a single client-scoped [`Hook`].
    pub fn add_hook(&self, hook: Arc<dyn Hook>) {
        self.state.add_hooks([hook]);
    }

    /// Appends multiple client-scoped [`Hook`]s.
    pub fn add_hooks(&self, hooks: impl IntoIterator<Item = Arc<dyn Hook>>) {
        self.state.add_hooks(hooks);
    }

    /// Subscribes a synchronous handler to `event` for this client's bound provider.
    pub fn on(
        &self,
        event: ProviderEvent,
        handler: impl Fn(&EventDetails) + Send + Sync + 'static,
    ) -> Subscription {
        self.state.on(event, handler)
    }

    /// Subscribes an async [`EventStream`] to `event` for this client's bound provider.
    #[must_use]
    pub fn event_stream(&self, event: ProviderEvent) -> EventStream {
        self.state.event_stream(event)
    }

    // ---- Synchronous evaluation methods ----

    /// Evaluates a boolean flag synchronously using the reconciled static context.
    #[must_use]
    pub fn bool_value(&self, key: &str, default: bool) -> bool {
        let snap = self.state.registry.snapshot();
        let domain = self.state.metadata.domain_arc();
        let binding = snap.binding_for(domain);
        let client_hooks = self.state.hooks.load();
        if snap.global_hooks.is_empty()
            && client_hooks.is_empty()
            && binding.provider.hooks().is_empty()
            && binding.provider.supports_sync_fast_path()
        {
            if matches!(
                binding.status,
                ProviderStatus::NotReady | ProviderStatus::Fatal
            ) {
                return default;
            }
            let static_ctx = snap.static_context_for(domain);
            let view = ContextView::from_layers(Some(static_ctx), None, None, None, None);
            return binding.provider.resolve_bool_fast(key, default, &view);
        }
        self.bool_details(key, default).value
    }

    /// Evaluates a boolean flag synchronously with [`EvaluationOptions`].
    #[must_use]
    pub fn bool_value_with_options(
        &self,
        key: &str,
        default: bool,
        options: &EvaluationOptions,
    ) -> bool {
        if options.hooks.is_empty() && options.hints.is_empty() {
            return self.bool_value(key, default);
        }
        self.bool_details_with_options(key, default, options).value
    }

    /// Evaluates a boolean flag synchronously, returning [`EvaluationDetails`].
    #[must_use]
    pub fn bool_details(&self, key: &str, default: bool) -> EvaluationDetails<bool> {
        self.eval_bool_sync(key, default, None)
    }

    /// Evaluates a boolean flag synchronously with [`EvaluationOptions`], returning [`EvaluationDetails`].
    #[must_use]
    pub fn bool_details_with_options(
        &self,
        key: &str,
        default: bool,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<bool> {
        self.eval_bool_sync(key, default, Some(options))
    }

    /// Evaluates a string flag synchronously.
    #[must_use]
    pub fn string_value(&self, key: &str, default: impl Into<String>) -> String {
        self.string_details(key, default).value
    }

    /// Evaluates a string flag synchronously with [`EvaluationOptions`].
    #[must_use]
    pub fn string_value_with_options(
        &self,
        key: &str,
        default: impl Into<String>,
        options: &EvaluationOptions,
    ) -> String {
        self.string_details_with_options(key, default, options)
            .value
    }

    /// Evaluates a string flag synchronously, returning [`EvaluationDetails`].
    #[must_use]
    pub fn string_details(
        &self,
        key: &str,
        default: impl Into<String>,
    ) -> EvaluationDetails<String> {
        self.eval_string_sync(key, default.into(), None)
    }

    /// Evaluates a string flag synchronously with [`EvaluationOptions`], returning [`EvaluationDetails`].
    #[must_use]
    pub fn string_details_with_options(
        &self,
        key: &str,
        default: impl Into<String>,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<String> {
        self.eval_string_sync(key, default.into(), Some(options))
    }

    /// Evaluates an integer flag synchronously.
    #[must_use]
    pub fn int_value(&self, key: &str, default: i64) -> i64 {
        let snap = self.state.registry.snapshot();
        let domain = self.state.metadata.domain_arc();
        let binding = snap.binding_for(domain);
        let client_hooks = self.state.hooks.load();
        if snap.global_hooks.is_empty()
            && client_hooks.is_empty()
            && binding.provider.hooks().is_empty()
            && binding.provider.supports_sync_fast_path()
        {
            if matches!(
                binding.status,
                ProviderStatus::NotReady | ProviderStatus::Fatal
            ) {
                return default;
            }
            let static_ctx = snap.static_context_for(domain);
            let view = ContextView::from_layers(Some(static_ctx), None, None, None, None);
            return binding.provider.resolve_int_fast(key, default, &view);
        }
        self.int_details(key, default).value
    }

    /// Evaluates an integer flag synchronously with [`EvaluationOptions`].
    #[must_use]
    pub fn int_value_with_options(
        &self,
        key: &str,
        default: i64,
        options: &EvaluationOptions,
    ) -> i64 {
        if options.hooks.is_empty() && options.hints.is_empty() {
            return self.int_value(key, default);
        }
        self.int_details_with_options(key, default, options).value
    }

    /// Evaluates an integer flag synchronously, returning [`EvaluationDetails`].
    #[must_use]
    pub fn int_details(&self, key: &str, default: i64) -> EvaluationDetails<i64> {
        self.eval_int_sync(key, default, None)
    }

    /// Evaluates an integer flag synchronously with [`EvaluationOptions`], returning [`EvaluationDetails`].
    #[must_use]
    pub fn int_details_with_options(
        &self,
        key: &str,
        default: i64,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<i64> {
        self.eval_int_sync(key, default, Some(options))
    }

    /// Evaluates a floating-point flag synchronously.
    #[must_use]
    pub fn float_value(&self, key: &str, default: f64) -> f64 {
        let snap = self.state.registry.snapshot();
        let domain = self.state.metadata.domain_arc();
        let binding = snap.binding_for(domain);
        let client_hooks = self.state.hooks.load();
        if snap.global_hooks.is_empty()
            && client_hooks.is_empty()
            && binding.provider.hooks().is_empty()
            && binding.provider.supports_sync_fast_path()
        {
            if matches!(
                binding.status,
                ProviderStatus::NotReady | ProviderStatus::Fatal
            ) {
                return default;
            }
            let static_ctx = snap.static_context_for(domain);
            let view = ContextView::from_layers(Some(static_ctx), None, None, None, None);
            return binding.provider.resolve_float_fast(key, default, &view);
        }
        self.float_details(key, default).value
    }

    /// Evaluates a floating-point flag synchronously with [`EvaluationOptions`].
    #[must_use]
    pub fn float_value_with_options(
        &self,
        key: &str,
        default: f64,
        options: &EvaluationOptions,
    ) -> f64 {
        if options.hooks.is_empty() && options.hints.is_empty() {
            return self.float_value(key, default);
        }
        self.float_details_with_options(key, default, options).value
    }

    /// Evaluates a floating-point flag synchronously, returning [`EvaluationDetails`].
    #[must_use]
    pub fn float_details(&self, key: &str, default: f64) -> EvaluationDetails<f64> {
        self.eval_float_sync(key, default, None)
    }

    /// Evaluates a floating-point flag synchronously with [`EvaluationOptions`], returning [`EvaluationDetails`].
    #[must_use]
    pub fn float_details_with_options(
        &self,
        key: &str,
        default: f64,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<f64> {
        self.eval_float_sync(key, default, Some(options))
    }

    /// Evaluates a raw structured [`Value`] flag synchronously.
    #[must_use]
    pub fn value(&self, key: &str, default: Value) -> Value {
        self.value_details(key, default).value
    }

    /// Evaluates a raw structured [`Value`] flag synchronously with [`EvaluationOptions`].
    #[must_use]
    pub fn value_with_options(
        &self,
        key: &str,
        default: Value,
        options: &EvaluationOptions,
    ) -> Value {
        self.value_details_with_options(key, default, options).value
    }

    /// Evaluates a raw structured [`Value`] flag synchronously, returning [`EvaluationDetails`].
    #[must_use]
    pub fn value_details(&self, key: &str, default: Value) -> EvaluationDetails<Value> {
        self.eval_value_sync(key, default, None)
    }

    /// Evaluates a raw structured [`Value`] flag synchronously with [`EvaluationOptions`], returning [`EvaluationDetails`].
    #[must_use]
    pub fn value_details_with_options(
        &self,
        key: &str,
        default: Value,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<Value> {
        self.eval_value_sync(key, default, Some(options))
    }

    /// Evaluates a structured flag synchronously directly into `T`.
    ///
    /// When hooks are active, `default` is serialized lazily into a structured [`Value`]
    /// for [`HookContext::default_value`] and fallback [`EvaluationDetails`].
    #[must_use]
    pub fn object_value<T: DeserializeOwned + Serialize>(&self, key: &str, default: T) -> T {
        self.object_details(key, default).value
    }

    /// Evaluates a structured flag synchronously directly into `T` with [`EvaluationOptions`].
    ///
    /// When hooks are active, `default` is serialized lazily into a structured [`Value`]
    /// for [`HookContext::default_value`] and fallback [`EvaluationDetails`].
    #[must_use]
    pub fn object_value_with_options<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        options: &EvaluationOptions,
    ) -> T {
        self.object_details_with_options(key, default, options)
            .value
    }

    /// Evaluates a structured flag synchronously directly into `T`, returning [`EvaluationDetails`].
    ///
    /// When hooks are active, `default` is serialized lazily into a structured [`Value`]
    /// for [`HookContext::default_value`] and fallback [`EvaluationDetails`].
    #[must_use]
    pub fn object_details<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
    ) -> EvaluationDetails<T> {
        self.eval_object_sync(key, default, None)
    }

    /// Evaluates a structured flag synchronously directly into `T` with [`EvaluationOptions`],
    /// returning [`EvaluationDetails`].
    ///
    /// When hooks are active, `default` is serialized lazily into a structured [`Value`]
    /// for [`HookContext::default_value`] and fallback [`EvaluationDetails`].
    #[must_use]
    pub fn object_details_with_options<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<T> {
        self.eval_object_sync(key, default, Some(options))
    }

    // ---- Asynchronous evaluation methods ----

    /// Evaluates a boolean flag asynchronously using the reconciled static context.
    pub async fn bool_value_async(&self, key: &str, default: bool) -> bool {
        self.bool_details_async(key, default).await.value
    }

    /// Evaluates a boolean flag asynchronously with [`EvaluationOptions`].
    pub async fn bool_value_with_options_async(
        &self,
        key: &str,
        default: bool,
        options: &EvaluationOptions,
    ) -> bool {
        self.bool_details_with_options_async(key, default, options)
            .await
            .value
    }

    /// Evaluates a boolean flag asynchronously, returning [`EvaluationDetails`].
    pub async fn bool_details_async(&self, key: &str, default: bool) -> EvaluationDetails<bool> {
        self.eval_bool_async(key, default, None).await
    }

    /// Evaluates a boolean flag asynchronously with [`EvaluationOptions`], returning [`EvaluationDetails`].
    pub async fn bool_details_with_options_async(
        &self,
        key: &str,
        default: bool,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<bool> {
        self.eval_bool_async(key, default, Some(options)).await
    }

    /// Evaluates a string flag asynchronously.
    pub async fn string_value_async(&self, key: &str, default: impl Into<String>) -> String {
        self.string_details_async(key, default).await.value
    }

    /// Evaluates a string flag asynchronously with [`EvaluationOptions`].
    pub async fn string_value_with_options_async(
        &self,
        key: &str,
        default: impl Into<String>,
        options: &EvaluationOptions,
    ) -> String {
        self.string_details_with_options_async(key, default, options)
            .await
            .value
    }

    /// Evaluates a string flag asynchronously, returning [`EvaluationDetails`].
    pub async fn string_details_async(
        &self,
        key: &str,
        default: impl Into<String>,
    ) -> EvaluationDetails<String> {
        self.eval_string_async(key, default.into(), None).await
    }

    /// Evaluates a string flag asynchronously with [`EvaluationOptions`], returning [`EvaluationDetails`].
    pub async fn string_details_with_options_async(
        &self,
        key: &str,
        default: impl Into<String>,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<String> {
        self.eval_string_async(key, default.into(), Some(options))
            .await
    }

    /// Evaluates an integer flag asynchronously.
    pub async fn int_value_async(&self, key: &str, default: i64) -> i64 {
        self.int_details_async(key, default).await.value
    }

    /// Evaluates an integer flag asynchronously with [`EvaluationOptions`].
    pub async fn int_value_with_options_async(
        &self,
        key: &str,
        default: i64,
        options: &EvaluationOptions,
    ) -> i64 {
        self.int_details_with_options_async(key, default, options)
            .await
            .value
    }

    /// Evaluates an integer flag asynchronously, returning [`EvaluationDetails`].
    pub async fn int_details_async(&self, key: &str, default: i64) -> EvaluationDetails<i64> {
        self.eval_int_async(key, default, None).await
    }

    /// Evaluates an integer flag asynchronously with [`EvaluationOptions`], returning [`EvaluationDetails`].
    pub async fn int_details_with_options_async(
        &self,
        key: &str,
        default: i64,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<i64> {
        self.eval_int_async(key, default, Some(options)).await
    }

    /// Evaluates a floating-point flag asynchronously.
    pub async fn float_value_async(&self, key: &str, default: f64) -> f64 {
        self.float_details_async(key, default).await.value
    }

    /// Evaluates a floating-point flag asynchronously with [`EvaluationOptions`].
    pub async fn float_value_with_options_async(
        &self,
        key: &str,
        default: f64,
        options: &EvaluationOptions,
    ) -> f64 {
        self.float_details_with_options_async(key, default, options)
            .await
            .value
    }

    /// Evaluates a floating-point flag asynchronously, returning [`EvaluationDetails`].
    pub async fn float_details_async(&self, key: &str, default: f64) -> EvaluationDetails<f64> {
        self.eval_float_async(key, default, None).await
    }

    /// Evaluates a floating-point flag asynchronously with [`EvaluationOptions`], returning [`EvaluationDetails`].
    pub async fn float_details_with_options_async(
        &self,
        key: &str,
        default: f64,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<f64> {
        self.eval_float_async(key, default, Some(options)).await
    }

    /// Evaluates a raw structured [`Value`] flag asynchronously.
    pub async fn value_async(&self, key: &str, default: Value) -> Value {
        self.value_details_async(key, default).await.value
    }

    /// Evaluates a raw structured [`Value`] flag asynchronously with [`EvaluationOptions`].
    pub async fn value_with_options_async(
        &self,
        key: &str,
        default: Value,
        options: &EvaluationOptions,
    ) -> Value {
        self.value_details_with_options_async(key, default, options)
            .await
            .value
    }

    /// Evaluates a raw structured [`Value`] flag asynchronously, returning [`EvaluationDetails`].
    pub async fn value_details_async(&self, key: &str, default: Value) -> EvaluationDetails<Value> {
        self.eval_value_async(key, default, None).await
    }

    /// Evaluates a raw structured [`Value`] flag asynchronously with [`EvaluationOptions`],
    /// returning [`EvaluationDetails`].
    pub async fn value_details_with_options_async(
        &self,
        key: &str,
        default: Value,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<Value> {
        self.eval_value_async(key, default, Some(options)).await
    }

    /// Evaluates a structured flag asynchronously directly into `T`.
    ///
    /// When hooks are active, `default` is serialized lazily into a structured [`Value`]
    /// for [`HookContext::default_value`] and fallback [`EvaluationDetails`].
    pub async fn object_value_async<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
    ) -> T {
        self.object_details_async(key, default).await.value
    }

    /// Evaluates a structured flag asynchronously directly into `T` with [`EvaluationOptions`].
    ///
    /// When hooks are active, `default` is serialized lazily into a structured [`Value`]
    /// for [`HookContext::default_value`] and fallback [`EvaluationDetails`].
    pub async fn object_value_with_options_async<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        options: &EvaluationOptions,
    ) -> T {
        self.object_details_with_options_async(key, default, options)
            .await
            .value
    }

    /// Evaluates a structured flag asynchronously directly into `T`, returning [`EvaluationDetails`].
    ///
    /// When hooks are active, `default` is serialized lazily into a structured [`Value`]
    /// for [`HookContext::default_value`] and fallback [`EvaluationDetails`].
    pub async fn object_details_async<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
    ) -> EvaluationDetails<T> {
        self.eval_object_async(key, default, None).await
    }

    /// Evaluates a structured flag asynchronously directly into `T` with [`EvaluationOptions`],
    /// returning [`EvaluationDetails`].
    ///
    /// When hooks are active, `default` is serialized lazily into a structured [`Value`]
    /// for [`HookContext::default_value`] and fallback [`EvaluationDetails`].
    pub async fn object_details_with_options_async<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        options: &EvaluationOptions,
    ) -> EvaluationDetails<T> {
        self.eval_object_async(key, default, Some(options)).await
    }

    // ---- Internal static-paradigm typed wrappers ----

    fn eval_bool_sync(
        &self,
        key: &str,
        default: bool,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<bool> {
        run_sync_pipeline(
            &self.state,
            key,
            FlagType::Boolean,
            default,
            |v| Value::Bool(*v),
            |v| Value::Bool(*v),
            None,
            ContextParadigm::Static,
            options,
            |provider, view| {
                let res = provider.resolve_bool(key, default, view).into_ready()?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
    }

    fn eval_string_sync(
        &self,
        key: &str,
        default: String,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<String> {
        let default_for_provider = default.clone();
        run_sync_pipeline(
            &self.state,
            key,
            FlagType::String,
            default,
            |v| Value::String(v.clone()),
            |v| Value::String(v.clone()),
            None,
            ContextParadigm::Static,
            options,
            |provider, view| {
                let res = provider
                    .resolve_string(key, default_for_provider, view)
                    .into_ready()?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
    }

    fn eval_int_sync(
        &self,
        key: &str,
        default: i64,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<i64> {
        run_sync_pipeline(
            &self.state,
            key,
            FlagType::Integer,
            default,
            |v| Value::Int(*v),
            |v| Value::Int(*v),
            None,
            ContextParadigm::Static,
            options,
            |provider, view| {
                let res = provider.resolve_int(key, default, view).into_ready()?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
    }

    fn eval_float_sync(
        &self,
        key: &str,
        default: f64,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<f64> {
        run_sync_pipeline(
            &self.state,
            key,
            FlagType::Float,
            default,
            |v| Value::Float(*v),
            |v| Value::Float(*v),
            None,
            ContextParadigm::Static,
            options,
            |provider, view| {
                let res = provider.resolve_float(key, default, view).into_ready()?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
    }

    fn eval_value_sync(
        &self,
        key: &str,
        default: Value,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<Value> {
        let default_for_provider = default.clone();
        run_sync_pipeline(
            &self.state,
            key,
            FlagType::Object,
            default,
            Clone::clone,
            Clone::clone,
            None,
            ContextParadigm::Static,
            options,
            |provider, view| {
                let res = provider
                    .resolve_object(key, default_for_provider, view)
                    .into_ready()?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
    }

    fn eval_object_sync<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<T> {
        let snap = self.state.registry.snapshot();
        let domain = self.state.metadata.domain_arc();
        let binding = snap.binding_for(domain);
        let static_ctx = snap.static_context_for(domain);
        let client_hooks = self.state.hooks.load();
        let inv_hooks: &[Arc<dyn Hook>] = options.map_or(&[], |o| o.hooks.as_slice());
        let hints = options.map_or_else(HookHints::empty, |o| o.hints.clone());

        let base_view = ContextView::from_layers(Some(static_ctx), None, None, None, None);
        let prepared = prepare_evaluation(
            key,
            FlagType::Object,
            || serialize_object_default_for_hooks(&default),
            &self.state.metadata,
            binding.provider.metadata(),
            binding.status,
            base_view,
            ContextParadigm::Static,
            &snap.global_hooks,
            &client_hooks,
            inv_hooks,
            binding.provider.hooks(),
            &hints,
        );

        let resolution = if let Some(err) = &prepared.early_error {
            Err(err.clone())
        } else {
            let effective_view = base_view.with_hook_override(prepared.hook_override.as_ref());
            resolve_object_into_typed(
                binding
                    .provider
                    .resolve_object(key, Value::Null, &effective_view)
                    .into_ready(),
            )
        };

        finish_object_evaluation(
            key,
            default,
            &self.state.metadata,
            base_view,
            &prepared,
            resolution,
            &hints,
        )
    }

    async fn eval_bool_async(
        &self,
        key: &str,
        default: bool,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<bool> {
        run_async_pipeline(
            &self.state,
            key,
            FlagType::Boolean,
            default,
            |v| Value::Bool(*v),
            |v| Value::Bool(*v),
            None,
            ContextParadigm::Static,
            options,
            |provider, view| provider.resolve_bool(key, default, view),
            |_, pending: Resolution<bool>| async move {
                let res = pending.resolve().await?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
        .await
    }

    async fn eval_string_async(
        &self,
        key: &str,
        default: String,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<String> {
        let default_for_provider = default.clone();
        run_async_pipeline(
            &self.state,
            key,
            FlagType::String,
            default,
            |v| Value::String(v.clone()),
            |v| Value::String(v.clone()),
            None,
            ContextParadigm::Static,
            options,
            |provider, view| provider.resolve_string(key, default_for_provider, view),
            |_, pending: Resolution<String>| async move {
                let res = pending.resolve().await?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
        .await
    }

    async fn eval_int_async(
        &self,
        key: &str,
        default: i64,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<i64> {
        run_async_pipeline(
            &self.state,
            key,
            FlagType::Integer,
            default,
            |v| Value::Int(*v),
            |v| Value::Int(*v),
            None,
            ContextParadigm::Static,
            options,
            |provider, view| provider.resolve_int(key, default, view),
            |_, pending: Resolution<i64>| async move {
                let res = pending.resolve().await?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
        .await
    }

    async fn eval_float_async(
        &self,
        key: &str,
        default: f64,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<f64> {
        run_async_pipeline(
            &self.state,
            key,
            FlagType::Float,
            default,
            |v| Value::Float(*v),
            |v| Value::Float(*v),
            None,
            ContextParadigm::Static,
            options,
            |provider, view| provider.resolve_float(key, default, view),
            |_, pending: Resolution<f64>| async move {
                let res = pending.resolve().await?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
        .await
    }

    async fn eval_value_async(
        &self,
        key: &str,
        default: Value,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<Value> {
        let default_for_provider = default.clone();
        run_async_pipeline(
            &self.state,
            key,
            FlagType::Object,
            default,
            Clone::clone,
            Clone::clone,
            None,
            ContextParadigm::Static,
            options,
            |provider, view| provider.resolve_object(key, default_for_provider, view),
            |_, pending: Resolution<Value>| async move {
                let res = pending.resolve().await?;
                let (val, meta) = split_meta(res);
                Ok((val, None, meta))
            },
        )
        .await
    }

    async fn eval_object_async<T: DeserializeOwned + Serialize>(
        &self,
        key: &str,
        default: T,
        options: Option<&EvaluationOptions>,
    ) -> EvaluationDetails<T> {
        let snap = self.state.registry.snapshot();
        let domain = self.state.metadata.domain_arc();
        let binding = snap.binding_for(domain);
        let provider = binding.provider.clone();
        let status = binding.status;
        let static_ctx = snap.static_context_for(domain).clone();
        let api_hooks = Arc::clone(&snap.global_hooks);
        drop(snap);

        let client_hooks = Arc::clone(&self.state.hooks.load());
        let inv_hooks: &[Arc<dyn Hook>] = options.map_or(&[], |o| o.hooks.as_slice());
        let hints = options.map_or_else(HookHints::empty, |o| o.hints.clone());

        let base_view = ContextView::from_layers(Some(&static_ctx), None, None, None, None);

        let prepared = prepare_evaluation(
            key,
            FlagType::Object,
            || serialize_object_default_for_hooks(&default),
            &self.state.metadata,
            provider.metadata(),
            status,
            base_view,
            ContextParadigm::Static,
            &api_hooks,
            &client_hooks,
            inv_hooks,
            provider.hooks(),
            &hints,
        );

        let resolution = if let Some(err) = &prepared.early_error {
            Err(err.clone())
        } else {
            let effective_view = base_view.with_hook_override(prepared.hook_override.as_ref());
            let raw_res = provider
                .resolve_object(key, Value::Null, &effective_view)
                .resolve()
                .await;
            resolve_object_into_typed(raw_res)
        };

        finish_object_evaluation(
            key,
            default,
            &self.state.metadata,
            base_view,
            &prepared,
            resolution,
            &hints,
        )
    }
}
