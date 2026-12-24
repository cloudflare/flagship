//! Lock-free [`ArcSwap`]-backed provider registry, tracked lifecycle management,
//! and background-driven 3-state static-context reconciliation coordinator.

use std::any::Any;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use arc_swap::{ArcSwap, Guard};
use tokio::sync::oneshot;

use crate::runtime::tasks::{RuntimeError, TaskTracker};

/// Default timeout for a single provider's `on_context_changed` reconciliation call.
pub(crate) const DEFAULT_RECONCILE_TIMEOUT: Duration = Duration::from_secs(30);

/// Default timeout for a single provider's `shutdown` call.
pub(crate) const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

use super::context::EvaluationContext;
use super::error::{EvaluationError, EvaluationErrorCode};
use super::events::{
    DispatcherResetCleanup, DrainPermit, EventDetails, EventDispatcher, EventHandler, EventStream,
    HandlerScope, ProviderEvent, ProviderStatus, SinkId, Subscription,
};
use super::hooks::Hook;
use super::metadata::ProviderMetadata;
use super::provider::{NoOpProvider, ProviderKind, status_to_event};

const GUARD_PENDING: u8 = 0;
const GUARD_ARMED: u8 = 1;
const GUARD_COMPLETED: u8 = 2;
const GUARD_DROPPED_EARLY: u8 = 3;

static NEXT_BINDING_TOKEN: AtomicU64 = AtomicU64::new(1);

fn next_binding_token() -> u64 {
    loop {
        let token = NEXT_BINDING_TOKEN.fetch_add(1, Ordering::Relaxed);
        if token != 0 {
            return token;
        }
    }
}

fn claim_or_reuse_binding_token(
    registry_id: u64,
    snapshot: &RegistrySnapshot,
    domain: Option<&Arc<str>>,
    provider: &ProviderKind,
) -> Result<(Option<u64>, bool), EvaluationError> {
    let same_slot_rebind_token = match domain {
        Some(d) => snapshot
            .domain_bindings
            .get(d)
            .filter(|b| b.provider.same_instance(provider))
            .and_then(|b| b.binding_token),
        None => snapshot
            .default_binding
            .provider
            .same_instance(provider)
            .then_some(snapshot.default_binding.binding_token)
            .flatten(),
    };

    if provider.requires_static_context() {
        if let Some(existing) = same_slot_rebind_token {
            Ok((Some(existing), true))
        } else {
            let token = next_binding_token();
            provider.try_claim_binding(token)?;
            Ok((Some(token), false))
        }
    } else if provider.owns_registry_binding() {
        provider.try_claim_binding(registry_id)?;
        Ok((Some(registry_id), same_slot_rebind_token.is_some()))
    } else {
        Ok((None, false))
    }
}

#[derive(Clone)]
pub(crate) struct ProviderBinding {
    pub(crate) provider_id: u64,
    pub(crate) generation: u64,
    pub(crate) sink_id: Option<SinkId>,
    pub(crate) binding_token: Option<u64>,
    pub(crate) provider: ProviderKind,
    pub(crate) status: ProviderStatus,
    pub(crate) initialized: bool,
    pub(crate) applied_context: EvaluationContext,
    pub(crate) applied_target_epoch: u64,
    pub(crate) needs_reconcile: bool,
    pub(crate) snapshot_cleared: bool,
    pub(crate) recovery_revision: u64,
}

#[derive(Clone)]
pub(crate) struct RegistrySnapshot {
    pub(crate) default_binding: ProviderBinding,
    pub(crate) domain_bindings: HashMap<Arc<str>, ProviderBinding>,
    pub(crate) global_context: EvaluationContext,
    pub(crate) domain_contexts: HashMap<Arc<str>, EvaluationContext>,
    pub(crate) context_epoch: u64,
    pub(crate) global_hooks: Arc<[Arc<dyn Hook>]>,
}

impl RegistrySnapshot {
    #[inline]
    pub(crate) fn binding_for(&self, domain: Option<&Arc<str>>) -> &ProviderBinding {
        match domain {
            Some(d) => self.domain_bindings.get(d).unwrap_or(&self.default_binding),
            None => &self.default_binding,
        }
    }

    /// Resolves the effective static [`EvaluationContext`] for `domain`:
    /// domain-scoped context if explicitly configured, otherwise `global_context`.
    #[inline]
    pub(crate) fn static_context_for(&self, domain: Option<&Arc<str>>) -> &EvaluationContext {
        match domain {
            Some(d) => self.domain_contexts.get(d).unwrap_or(&self.global_context),
            None => &self.global_context,
        }
    }

    fn find_binding_by_instance(&self, provider: &ProviderKind) -> Option<&ProviderBinding> {
        if self.default_binding.provider.same_instance(provider) {
            return Some(&self.default_binding);
        }
        self.domain_bindings
            .values()
            .find(|b| b.provider.same_instance(provider))
    }

    fn contains_provider(&self, provider: &ProviderKind) -> bool {
        self.find_binding_by_instance(provider).is_some()
    }

    fn count_slots_for_provider(&self, provider: &ProviderKind) -> usize {
        let mut count = usize::from(self.default_binding.provider.same_instance(provider));
        count += self
            .domain_bindings
            .values()
            .filter(|b| b.provider.same_instance(provider))
            .count();
        count
    }

    fn is_bound_to_other_slot(
        &self,
        target_domain: Option<&Arc<str>>,
        provider: &ProviderKind,
    ) -> bool {
        match target_domain {
            None => self
                .domain_bindings
                .values()
                .any(|b| b.provider.same_instance(provider)),
            Some(d) => {
                self.default_binding.provider.same_instance(provider)
                    || self
                        .domain_bindings
                        .iter()
                        .any(|(k, b)| k != d && b.provider.same_instance(provider))
            }
        }
    }

    fn all_bindings(&self) -> Vec<BoundProviderCleanup> {
        let mut all = Vec::with_capacity(1 + self.domain_bindings.len());
        all.push(BoundProviderCleanup {
            sink_id: self.default_binding.sink_id,
            binding_token: self.default_binding.binding_token,
            provider: self.default_binding.provider.clone(),
        });
        for binding in self.domain_bindings.values() {
            all.push(BoundProviderCleanup {
                sink_id: binding.sink_id,
                binding_token: binding.binding_token,
                provider: binding.provider.clone(),
            });
        }
        all
    }
}

/// Coalesced set of static-context mutations (global and/or domain-scoped).
#[derive(Clone, Default)]
pub(crate) struct ContextUpdateBatch {
    pub(crate) global: Option<EvaluationContext>,
    /// `Some(ctx)` sets domain context; `None` removes domain context (falling back to global).
    pub(crate) domains: HashMap<Arc<str>, Option<EvaluationContext>>,
}

impl ContextUpdateBatch {
    fn for_global(context: EvaluationContext) -> Self {
        Self {
            global: Some(context),
            domains: HashMap::new(),
        }
    }

    fn for_set_domain(domain: Arc<str>, context: EvaluationContext) -> Self {
        let mut domains = HashMap::with_capacity(1);
        domains.insert(domain, Some(context));
        Self {
            global: None,
            domains,
        }
    }

    fn for_remove_domain(domain: Arc<str>) -> Self {
        let mut domains = HashMap::with_capacity(1);
        domains.insert(domain, None);
        Self {
            global: None,
            domains,
        }
    }

    fn is_empty(&self) -> bool {
        self.global.is_none() && self.domains.is_empty()
    }

    fn merge_from(&mut self, other: Self) {
        if let Some(g) = other.global {
            self.global = Some(g);
        }
        for (domain, maybe_ctx) in other.domains {
            self.domains.insert(domain, maybe_ctx);
        }
    }

    fn apply_to_snapshot(&self, snapshot: &mut RegistrySnapshot) {
        if let Some(g) = &self.global {
            snapshot.global_context = g.clone();
        }
        for (domain, maybe_ctx) in &self.domains {
            match maybe_ctx {
                Some(ctx) => {
                    snapshot
                        .domain_contexts
                        .insert(Arc::clone(domain), ctx.clone());
                }
                None => {
                    snapshot.domain_contexts.remove(domain);
                }
            }
        }
    }

    /// Computes the prospective static evaluation context for `domain` assuming
    /// `self` is applied on top of `snapshot`.
    fn prospective_context_for(
        &self,
        domain: Option<&Arc<str>>,
        snapshot: &RegistrySnapshot,
    ) -> EvaluationContext {
        let prospective_global = self.global.as_ref().unwrap_or(&snapshot.global_context);
        match domain {
            None => prospective_global.clone(),
            Some(d) => match self.domains.get(d) {
                Some(Some(dom_ctx)) => dom_ctx.clone(),
                Some(None) => prospective_global.clone(),
                None => snapshot
                    .domain_contexts
                    .get(d)
                    .cloned()
                    .unwrap_or_else(|| prospective_global.clone()),
            },
        }
    }

    /// Computes whether `binding` for `domain` is affected by `active_pass` given `snapshot`
    /// and `accumulated` prior updates, returning its prospective target context.
    fn target_for_domain<'a>(
        domain: Option<&Arc<str>>,
        binding: &ProviderBinding,
        snapshot: &'a RegistrySnapshot,
        active_pass: &'a Self,
        accumulated: &'a Self,
    ) -> Option<&'a EvaluationContext> {
        let include_catchup = binding.needs_reconcile;
        let prospective_global = accumulated
            .global
            .as_ref()
            .unwrap_or(&snapshot.global_context);

        match domain {
            None => {
                if active_pass.global.is_some() || include_catchup {
                    Some(prospective_global)
                } else {
                    None
                }
            }
            Some(d) => match active_pass.domains.get(d) {
                Some(Some(dom_ctx)) => Some(dom_ctx),
                Some(None) => {
                    let had_domain_ctx = snapshot.domain_contexts.contains_key(d)
                        || accumulated.domains.get(d).is_some_and(Option::is_some);
                    if had_domain_ctx
                        || active_pass.global.is_some()
                        || include_catchup
                        || binding.snapshot_cleared
                        || binding.applied_context != *prospective_global
                    {
                        Some(prospective_global)
                    } else {
                        None
                    }
                }
                None => {
                    let effective_domain_override = match accumulated.domains.get(d) {
                        Some(Some(ctx)) => Some(ctx),
                        Some(None) => None,
                        None => snapshot.domain_contexts.get(d),
                    };
                    if let Some(dom_ctx) = effective_domain_override {
                        include_catchup.then_some(dom_ctx)
                    } else if active_pass.global.is_some() || include_catchup {
                        Some(prospective_global)
                    } else {
                        None
                    }
                }
            },
        }
    }
}

struct InFlightInit {
    waiters: Vec<oneshot::Sender<Result<(), EvaluationError>>>,
    ready_emitted: bool,
    error_emitted: bool,
}

struct WriteState {
    next_provider_id: u64,
    next_generation: u64,
    tracker: TaskTracker,
    in_flight_inits: HashMap<u64, InFlightInit>,
    reconcile_timeout: Duration,
    shutdown_timeout: Duration,
}

struct CatchUpPlan {
    session_id: u64,
    pass_epoch: u64,
    tracker: TaskTracker,
}

struct ReconcileBatchItem {
    provider_id: u64,
    domains: Vec<(Option<Arc<str>>, u64)>,
    provider: ProviderKind,
    old_context: EvaluationContext,
    target_context: EvaluationContext,
}

#[allow(clippy::struct_excessive_bools)]
struct ResolvedBindingIdentity {
    provider_id: u64,
    status: ProviderStatus,
    initialized: bool,
    applied_context: EvaluationContext,
    applied_target_epoch: u64,
    needs_reconcile: bool,
    snapshot_cleared: bool,
    recovery_revision: u64,
    should_spawn_init: bool,
    init_rx: Option<LifecycleResultRx>,
}

struct DeferredInitWaiter {
    provider_id: u64,
    tx: oneshot::Sender<Result<(), EvaluationError>>,
}

struct DeferredInitSettlement {
    tx: oneshot::Sender<Result<(), EvaluationError>>,
    result: Result<(), EvaluationError>,
}

struct ReconcileCoordinator {
    next_session_id: u64,
    target_epoch: u64,
    state: ReconcileState,
}

enum ReconcileState {
    Idle,
    Running {
        session_id: u64,
        accumulated: ContextUpdateBatch,
        waiters: Vec<oneshot::Sender<Result<(), EvaluationError>>>,
        deferred_init_waiters: Vec<DeferredInitWaiter>,
    },
    RunningDirty {
        session_id: u64,
        accumulated: ContextUpdateBatch,
        pending: ContextUpdateBatch,
        pending_epoch: u64,
        waiters: Vec<oneshot::Sender<Result<(), EvaluationError>>>,
        deferred_init_waiters: Vec<DeferredInitWaiter>,
    },
}

impl ReconcileState {
    /// Computes the prospective target context for `domain` if a reconciliation
    /// is currently running, or `None` when idle.
    fn prospective_context_for_domain(
        &self,
        domain: Option<&Arc<str>>,
        snapshot: &RegistrySnapshot,
    ) -> Option<EvaluationContext> {
        match self {
            Self::Idle => None,
            Self::Running { accumulated, .. } => {
                Some(accumulated.prospective_context_for(domain, snapshot))
            }
            Self::RunningDirty {
                accumulated,
                pending,
                ..
            } => {
                let mut combined = accumulated.clone();
                combined.merge_from(pending.clone());
                Some(combined.prospective_context_for(domain, snapshot))
            }
        }
    }

    /// Returns `true` if any domain without an explicit binding in `domain_bindings`
    /// has an in-flight or queued `Some(ctx)` override in this reconciliation state.
    fn has_pending_unbound_domain_context(
        &self,
        domain_bindings: &HashMap<Arc<str>, ProviderBinding>,
    ) -> bool {
        match self {
            Self::Idle => false,
            Self::Running { accumulated, .. } => accumulated
                .domains
                .iter()
                .any(|(d, ctx)| ctx.is_some() && !domain_bindings.contains_key(d)),
            Self::RunningDirty {
                accumulated,
                pending,
                ..
            } => {
                let pending_sets = pending
                    .domains
                    .iter()
                    .any(|(d, ctx)| ctx.is_some() && !domain_bindings.contains_key(d));
                let accumulated_sets = accumulated.domains.iter().any(|(d, ctx)| {
                    ctx.is_some()
                        && !domain_bindings.contains_key(d)
                        && !matches!(pending.domains.get(d), Some(None))
                });
                pending_sets || accumulated_sets
            }
        }
    }
}

enum ReconcileAction {
    SpawnDriver {
        session_id: u64,
        pass_epoch: u64,
        active_pass: ContextUpdateBatch,
        rx: oneshot::Receiver<Result<(), EvaluationError>>,
    },
    Wait(oneshot::Receiver<Result<(), EvaluationError>>),
}

enum SettleStep {
    NextTarget {
        next_pass: ContextUpdateBatch,
        next_epoch: u64,
        accumulated: ContextUpdateBatch,
    },
    NeedCatchUp,
    Settled {
        permits: Vec<DrainPermit>,
        waiters: Vec<oneshot::Sender<Result<(), EvaluationError>>>,
        overall_result: Result<(), EvaluationError>,
        deferred_init_settlements: Vec<DeferredInitSettlement>,
    },
    StaleSession,
}

struct ReconcileResultEntry {
    target_context: EvaluationContext,
    target_epoch: u64,
    result: Result<(), EvaluationError>,
    recovery_revision: u64,
}

type ReconcileKey = (Option<Arc<str>>, u64);
type LifecycleResultRx = oneshot::Receiver<Result<(), EvaluationError>>;
type ReconcileResults = BTreeMap<ReconcileKey, ReconcileResultEntry>;

struct ScheduledBind {
    init_rx: Option<LifecycleResultRx>,
    shutdown_rx: Option<oneshot::Receiver<()>>,
}

struct BoundProviderCleanup {
    sink_id: Option<SinkId>,
    binding_token: Option<u64>,
    provider: ProviderKind,
}

struct BindPlan {
    provider_id: u64,
    provider: ProviderKind,
    init_context: EvaluationContext,
    should_spawn_init: bool,
    init_rx: Option<LifecycleResultRx>,
    old_binding: Option<BoundProviderCleanup>,
    shutdown_old: bool,
    shutdown_timeout: Duration,
    tracker: TaskTracker,
    drain_permit: DrainPermit,
}

struct ShutdownPlan {
    old_snapshot: Arc<RegistrySnapshot>,
    old_tracker: TaskTracker,
    all_bindings: Vec<BoundProviderCleanup>,
    unique_to_shutdown: Vec<ProviderKind>,
    cancelled_init_waiters: Vec<oneshot::Sender<Result<(), EvaluationError>>>,
    cancelled_reconcile_waiters: Vec<oneshot::Sender<Result<(), EvaluationError>>>,
    shutdown_timeout: Duration,
    reset_cleanup: DispatcherResetCleanup,
}

/// 100%-safe panic-isolating future wrapper used in the non-Tokio fallback
/// shutdown drain path so a panicking provider `shutdown()` cannot skip
/// subsequent providers.
struct CatchUnwindFuture<F> {
    inner: Option<Pin<Box<F>>>,
}

impl<F> CatchUnwindFuture<F> {
    fn new(future: F) -> Self {
        Self {
            inner: Some(Box::pin(future)),
        }
    }
}

impl<F: Future> Future for CatchUnwindFuture<F> {
    type Output = Result<F::Output, Box<dyn Any + Send>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Some(fut) = self.inner.as_mut() else {
            return Poll::Ready(Err(Box::new("future already completed or panicked")));
        };
        match catch_unwind(AssertUnwindSafe(|| fut.as_mut().poll(cx))) {
            Ok(Poll::Ready(output)) => {
                self.inner = None;
                Poll::Ready(Ok(output))
            }
            Ok(Poll::Pending) => Poll::Pending,
            Err(payload) => {
                let old = self.inner.take();
                let _ = catch_unwind(AssertUnwindSafe(move || drop(old)));
                Poll::Ready(Err(payload))
            }
        }
    }
}

/// Pre-poll drop guard ensuring a panicking or pre-poll-dropped async `initialize`
/// task still runs `finish_init`, transitioning the provider out of `NotReady` to `Error`.
///
/// Uses a 4-state `AtomicU8` protocol (`PENDING -> ARMED / COMPLETED / DROPPED_EARLY`)
/// so constructing the guard BEFORE `TaskTracker::spawn` never races with spawn rejection
/// or immediate panic on another thread.
struct InitGuard {
    registry: Arc<ProviderRegistry>,
    provider_id: u64,
    state: Arc<AtomicU8>,
}

impl InitGuard {
    fn new(registry: Arc<ProviderRegistry>, provider_id: u64) -> (Self, Arc<AtomicU8>) {
        let state = Arc::new(AtomicU8::new(GUARD_PENDING));
        (
            Self {
                registry,
                provider_id,
                state: Arc::clone(&state),
            },
            state,
        )
    }

    fn disarm(&self) {
        self.state.store(GUARD_COMPLETED, Ordering::SeqCst);
    }

    fn finish_aborted(registry: &Arc<ProviderRegistry>, provider_id: u64) {
        tracing::error!(
            provider_id,
            "openfeature provider initialize panicked or was dropped before completion"
        );
        let err = Err(EvaluationError::general("provider initialize panicked"));
        registry.finish_init(provider_id, &err);
    }
}

impl Drop for InitGuard {
    fn drop(&mut self) {
        if self.state.compare_exchange(
            GUARD_PENDING,
            GUARD_DROPPED_EARLY,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) == Err(GUARD_ARMED)
        {
            Self::finish_aborted(&self.registry, self.provider_id);
        }
    }
}

/// Pre-poll drop guard ensuring the background reconciliation driver task can never
/// leave `ReconcileState` wedged or bindings stuck in `ProviderStatus::Reconciling`.
struct ReconcileDriverGuard {
    registry: Arc<ProviderRegistry>,
    session_id: u64,
    state: Arc<AtomicU8>,
}

impl ReconcileDriverGuard {
    fn new(registry: Arc<ProviderRegistry>, session_id: u64) -> (Self, Arc<AtomicU8>) {
        let state = Arc::new(AtomicU8::new(GUARD_PENDING));
        (
            Self {
                registry,
                session_id,
                state: Arc::clone(&state),
            },
            state,
        )
    }

    fn disarm(&self) {
        self.state.store(GUARD_COMPLETED, Ordering::SeqCst);
    }

    fn finish_aborted(registry: &ProviderRegistry, session_id: u64) {
        tracing::error!(
            session_id,
            "openfeature context reconciliation driver exited unexpectedly"
        );
        let err = EvaluationError::general("context reconciliation interrupted");
        registry.abort_reconciliation(session_id, &err);
    }
}

impl Drop for ReconcileDriverGuard {
    fn drop(&mut self) {
        if self.state.compare_exchange(
            GUARD_PENDING,
            GUARD_DROPPED_EARLY,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) == Err(GUARD_ARMED)
        {
            Self::finish_aborted(&self.registry, self.session_id);
        }
    }
}

fn is_eligible_for_reconciliation(binding: &ProviderBinding) -> bool {
    if !binding.provider.supports_context_reconciliation() {
        return false;
    }
    if !binding.initialized {
        return matches!(
            binding.status,
            ProviderStatus::Error | ProviderStatus::Reconciling
        ) && binding.provider.can_reconcile_after_init_error();
    }
    match binding.status {
        ProviderStatus::Ready
        | ProviderStatus::Stale
        | ProviderStatus::Error
        | ProviderStatus::Reconciling => true,
        ProviderStatus::NotReady => binding.provider.reconciles_while_not_ready(),
        ProviderStatus::Fatal => false,
    }
}

fn notify_affected_providers_superseded(
    snapshot: &RegistrySnapshot,
    prev_accumulated: &ContextUpdateBatch,
    incoming: &ContextUpdateBatch,
    combined: &ContextUpdateBatch,
    target_epoch: u64,
) -> Vec<ReconcileKey> {
    let mut cleared = Vec::new();
    let prospective_global = combined.global.as_ref().unwrap_or(&snapshot.global_context);

    if incoming.global.is_some()
        && snapshot
            .default_binding
            .provider
            .notify_context_superseded(prospective_global, target_epoch)
    {
        cleared.push((None, snapshot.default_binding.provider_id));
    }

    for (domain, binding) in &snapshot.domain_bindings {
        match incoming.domains.get(domain) {
            Some(Some(dom_ctx)) => {
                if binding
                    .provider
                    .notify_context_superseded(dom_ctx, target_epoch)
                {
                    cleared.push((Some(Arc::clone(domain)), binding.provider_id));
                }
            }
            Some(None) => {
                let key = (Some(Arc::clone(domain)), binding.provider_id);
                let had_domain_ctx = snapshot.domain_contexts.contains_key(domain)
                    || prev_accumulated
                        .domains
                        .get(domain)
                        .is_some_and(Option::is_some)
                    || binding.snapshot_cleared;
                if (had_domain_ctx
                    || incoming.global.is_some()
                    || binding.needs_reconcile
                    || binding.applied_context != *prospective_global)
                    && binding
                        .provider
                        .notify_context_superseded(prospective_global, target_epoch)
                {
                    cleared.push(key);
                }
            }
            None => {
                let has_domain_override = match combined.domains.get(domain) {
                    Some(Some(_)) => true,
                    Some(None) => false,
                    None => snapshot.domain_contexts.contains_key(domain),
                };
                if incoming.global.is_some()
                    && !has_domain_override
                    && binding
                        .provider
                        .notify_context_superseded(prospective_global, target_epoch)
                {
                    cleared.push((Some(Arc::clone(domain)), binding.provider_id));
                }
            }
        }
    }

    cleared
}

fn mark_bindings_snapshot_cleared(
    snap: &RegistrySnapshot,
    cleared: Vec<ReconcileKey>,
) -> Option<RegistrySnapshot> {
    if cleared.is_empty() {
        return None;
    }
    let mut next = snap.clone();
    let mut mutated = false;
    for (domain, provider_id) in cleared {
        match domain {
            None => {
                if next.default_binding.provider_id == provider_id
                    && !next.default_binding.snapshot_cleared
                {
                    next.default_binding.snapshot_cleared = true;
                    mutated = true;
                }
            }
            Some(d) => {
                if let Some(binding) = next.domain_bindings.get_mut(&d)
                    && binding.provider_id == provider_id
                    && !binding.snapshot_cleared
                {
                    binding.snapshot_cleared = true;
                    mutated = true;
                }
            }
        }
    }
    mutated.then_some(next)
}

fn apply_live_status_to_binding(
    binding: &mut ProviderBinding,
    status: ProviderStatus,
    init_in_flight: bool,
    reconciles_context: bool,
) -> bool {
    binding.status = status;
    if status == ProviderStatus::Fatal {
        binding.snapshot_cleared = false;
    }
    // Only flip `initialized = true` once `initialize()` is no longer in flight
    // so a mid-init `Ready` emission cannot allow concurrent `on_context_changed`.
    if status == ProviderStatus::Ready && !init_in_flight {
        binding.initialized = true;
        if binding.provider.has_live_snapshot() {
            binding.snapshot_cleared = false;
        }
        binding.recovery_revision = binding.recovery_revision.saturating_add(1);
        return reconciles_context
            && binding.needs_reconcile
            && binding.provider.supports_context_reconciliation();
    }
    false
}

fn binding_already_at_pass_epoch(binding: &ProviderBinding, pass_epoch: u64) -> bool {
    binding.provider.requires_static_context()
        && binding.applied_target_epoch >= pass_epoch
        && !binding.needs_reconcile
        && !binding.snapshot_cleared
        && binding.status != ProviderStatus::NotReady
}

fn has_unreconciled_eligible(
    current: &RegistrySnapshot,
    active_pass: &ContextUpdateBatch,
    accumulated: &ContextUpdateBatch,
    pass_epoch: u64,
    reconciled_for_pass: &HashSet<ReconcileKey>,
) -> bool {
    let default_needs = is_eligible_for_reconciliation(&current.default_binding)
        && !binding_already_at_pass_epoch(&current.default_binding, pass_epoch)
        && !reconciled_for_pass.contains(&(None, current.default_binding.provider_id))
        && ContextUpdateBatch::target_for_domain(
            None,
            &current.default_binding,
            current,
            active_pass,
            accumulated,
        )
        .is_some();

    default_needs
        || current.domain_bindings.iter().any(|(domain, b)| {
            is_eligible_for_reconciliation(b)
                && !binding_already_at_pass_epoch(b, pass_epoch)
                && !reconciled_for_pass.contains(&(Some(Arc::clone(domain)), b.provider_id))
                && ContextUpdateBatch::target_for_domain(
                    Some(domain),
                    b,
                    current,
                    active_pass,
                    accumulated,
                )
                .is_some()
        })
}

fn drain_permits(permits: Vec<DrainPermit>) {
    for permit in permits {
        permit.drain();
    }
}

/// Biased 2-branch select without requiring `tokio`'s `macros` feature in library code.
///
/// Polls `cancelled` first; if ready, returns `None`. Otherwise polls `fut` and
/// returns `Some(output)` once ready.
async fn select_cancelled_or<C, F>(cancelled: C, fut: F) -> Option<F::Output>
where
    C: std::future::Future<Output = ()>,
    F: std::future::Future,
{
    tokio::pin!(cancelled);
    tokio::pin!(fut);
    std::future::poll_fn(|cx| {
        if cancelled.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(None);
        }
        match fut.as_mut().poll(cx) {
            std::task::Poll::Ready(out) => std::task::Poll::Ready(Some(out)),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    })
    .await
}

/// Core shared state backing [`super::api::OpenFeature`] and [`super::api::StaticOpenFeature`].
///
/// Strict global lock ordering: `write_lock` -> `reconcile` -> `dispatcher`.
pub(crate) struct ProviderRegistry {
    registry_id: u64,
    snapshot: ArcSwap<RegistrySnapshot>,
    write_lock: Mutex<WriteState>,
    dispatcher: Arc<EventDispatcher>,
    reconcile: Mutex<ReconcileCoordinator>,
    reconciles_context: bool,
}

impl fmt::Debug for ProviderRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let snap = self.snapshot.load();
        f.debug_struct("ProviderRegistry")
            .field("default_provider_id", &snap.default_binding.provider_id)
            .field("default_provider", snap.default_binding.provider.metadata())
            .field("default_status", &snap.default_binding.status)
            .field("domain_count", &snap.domain_bindings.len())
            .field("domain_contexts_count", &snap.domain_contexts.len())
            .field("global_hooks_len", &snap.global_hooks.len())
            .field("context_epoch", &snap.context_epoch)
            .finish_non_exhaustive()
    }
}

impl Drop for ProviderRegistry {
    fn drop(&mut self) {
        let snap = self.snapshot.load();
        for binding in snap.all_bindings() {
            if let Some(id) = binding.sink_id {
                binding.provider.detach_sink(id);
            }
            // Intentionally do NOT release `binding.binding_token` here: dropping a
            // `ProviderRegistry` without calling `shutdown()` does not shut down bound
            // providers, so keeping the binding token claimed prevents another registry
            // from rebinding a still-live `FlagshipClientProvider` and serving stale
            // flags from this registry's context.
        }
    }
}

impl ProviderRegistry {
    pub(crate) fn new(reconciles_context: bool) -> Arc<Self> {
        let noop = NoOpProvider::new();
        let noop_name = Arc::clone(noop.metadata().name_arc());
        let initial = RegistrySnapshot {
            default_binding: ProviderBinding {
                provider_id: 0,
                generation: 0,
                sink_id: None,
                binding_token: None,
                provider: ProviderKind::NoOp(noop),
                status: ProviderStatus::Ready,
                initialized: true,
                applied_context: EvaluationContext::new(),
                applied_target_epoch: 0,
                needs_reconcile: false,
                snapshot_cleared: false,
                recovery_revision: 0,
            },
            domain_bindings: HashMap::new(),
            global_context: EvaluationContext::new(),
            domain_contexts: HashMap::new(),
            context_epoch: 0,
            global_hooks: Arc::from([]),
        };
        Arc::new(Self {
            registry_id: next_binding_token(),
            snapshot: ArcSwap::from_pointee(initial),
            write_lock: Mutex::new(WriteState {
                next_provider_id: 1,
                next_generation: 1,
                tracker: TaskTracker::new(),
                in_flight_inits: HashMap::new(),
                reconcile_timeout: DEFAULT_RECONCILE_TIMEOUT,
                shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
            }),
            dispatcher: Arc::new(EventDispatcher::new(noop_name, ProviderStatus::Ready)),
            reconcile: Mutex::new(ReconcileCoordinator {
                next_session_id: 1,
                target_epoch: 0,
                state: ReconcileState::Idle,
            }),
            reconciles_context,
        })
    }

    pub(crate) fn set_reconcile_timeout(&self, timeout: Duration) {
        self.write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .reconcile_timeout = timeout;
    }

    pub(crate) fn reconcile_timeout(&self) -> Duration {
        self.write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .reconcile_timeout
    }

    pub(crate) fn set_shutdown_timeout(&self, timeout: Duration) {
        self.write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .shutdown_timeout = timeout;
    }

    pub(crate) fn shutdown_timeout(&self) -> Duration {
        self.write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .shutdown_timeout
    }

    #[inline]
    pub(crate) fn snapshot(&self) -> Guard<Arc<RegistrySnapshot>> {
        self.snapshot.load()
    }

    pub(crate) fn provider_metadata(&self, domain: Option<&Arc<str>>) -> ProviderMetadata {
        let snap = self.snapshot.load();
        snap.binding_for(domain).provider.metadata().clone()
    }

    pub(crate) fn provider_status(&self, domain: Option<&Arc<str>>) -> ProviderStatus {
        let snap = self.snapshot.load();
        snap.binding_for(domain).status
    }

    pub(crate) fn global_context(&self) -> EvaluationContext {
        self.snapshot.load().global_context.clone()
    }

    pub(crate) fn domain_context(&self, domain: &str) -> Option<EvaluationContext> {
        self.snapshot.load().domain_contexts.get(domain).cloned()
    }

    pub(crate) fn set_global_context_sync(&self, context: EvaluationContext) {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut next = (**self.snapshot.load()).clone();
        next.global_context = context;
        next.context_epoch = next.context_epoch.saturating_add(1);
        self.snapshot.store(Arc::new(next));
    }

    pub(crate) fn add_hooks(&self, hooks: impl IntoIterator<Item = Arc<dyn Hook>>) {
        let incoming: Vec<Arc<dyn Hook>> = hooks.into_iter().collect();
        if incoming.is_empty() {
            return;
        }
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut next = (**self.snapshot.load()).clone();
        let mut combined: Vec<Arc<dyn Hook>> = next.global_hooks.iter().cloned().collect();
        combined.extend(incoming);
        next.global_hooks = Arc::from(combined);
        self.snapshot.store(Arc::new(next));
    }

    pub(crate) fn subscribe(
        &self,
        scope: HandlerScope,
        event: ProviderEvent,
        callback: EventHandler,
    ) -> Subscription {
        self.dispatcher.subscribe(scope, event, callback)
    }

    pub(crate) fn subscribe_stream(
        &self,
        scope: HandlerScope,
        event: ProviderEvent,
    ) -> EventStream {
        self.dispatcher.subscribe_stream(scope, event)
    }

    /// Registers a provider synchronously, spawning tracked background tasks
    /// for async initialization and old-provider shutdown.
    pub(crate) fn set_provider(self: &Arc<Self>, domain: Option<Arc<str>>, provider: ProviderKind) {
        if let Err(err) = self.install_and_schedule(domain, provider, false) {
            tracing::error!(error = %err, "rejected incompatible openfeature provider binding");
        }
    }

    /// Registers a provider and awaits its tracked background initialization
    /// (plus tracked shutdown of any replaced provider no longer bound anywhere).
    ///
    /// Dropping the returned future only cancels the caller's wait; the tracked
    /// background initialization and old-provider shutdown still complete cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`EvaluationError`] if the provider is incompatible with this
    /// registry paradigm/domain binding or if the provider's `initialize` hook fails.
    pub(crate) async fn set_provider_and_wait(
        self: &Arc<Self>,
        domain: Option<Arc<str>>,
        provider: ProviderKind,
    ) -> Result<(), EvaluationError> {
        let scheduled = self.install_and_schedule(domain, provider, true)?;

        let init_result = match scheduled.init_rx {
            Some(rx) => rx.await.unwrap_or_else(|_| {
                Err(EvaluationError::provider_not_ready(
                    "provider initialization cancelled",
                ))
            }),
            None => Ok(()),
        };

        if let Some(rx) = scheduled.shutdown_rx {
            let _ = rx.await;
        }

        init_result
    }

    fn install_and_schedule(
        self: &Arc<Self>,
        domain: Option<Arc<str>>,
        provider: ProviderKind,
        want_waiter: bool,
    ) -> Result<ScheduledBind, EvaluationError> {
        let plan = self.install_binding(domain, provider, want_waiter)?;
        self.after_install_cleanup(&plan);

        plan.drain_permit.drain();

        let shutdown_rx = if plan.shutdown_old
            && let Some(old) = plan.old_binding
            && old.provider.has_async_shutdown()
        {
            schedule_old_provider_shutdown(
                &plan.tracker,
                old.provider,
                old.binding_token,
                plan.shutdown_timeout,
                want_waiter,
            )
        } else {
            None
        };

        if plan.should_spawn_init {
            let registry = Arc::clone(self);
            let provider_id = plan.provider_id;
            let provider = plan.provider;
            let provider_name = Arc::clone(provider.metadata().name_arc());
            let init_context = plan.init_context;
            let token = plan.tracker.token();
            let (guard, guard_state) = InitGuard::new(Arc::clone(&registry), provider_id);

            let spawn_res = plan.tracker.spawn(async move {
                let guard = guard;
                let result =
                    select_cancelled_or(token.cancelled(), provider.initialize(init_context))
                        .await
                        .unwrap_or_else(|| {
                            Err(EvaluationError::provider_not_ready(
                                "provider initialization cancelled by shutdown",
                            ))
                        });
                guard.disarm();
                registry.finish_init(provider_id, &result);
            });

            match spawn_res {
                Ok(_handle) => {
                    if guard_state.compare_exchange(
                        GUARD_PENDING,
                        GUARD_ARMED,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    ) == Err(GUARD_DROPPED_EARLY)
                    {
                        InitGuard::finish_aborted(self, provider_id);
                    }
                }
                Err(err) => {
                    tracing::error!(
                        provider = provider_name.as_ref(),
                        error = %err,
                        "failed to spawn provider initialization task"
                    );
                    let init_err = Err(EvaluationError::provider_not_ready(format!(
                        "cannot initialize provider: {err}"
                    )));
                    self.finish_init(provider_id, &init_err);
                }
            }
        }

        Ok(ScheduledBind {
            init_rx: plan.init_rx,
            shutdown_rx,
        })
    }

    /// Cancels and drains all tracked background tasks, shuts down every bound
    /// unique provider cleanly with panic isolation and bounded timeouts, and
    /// resets ALL API state (providers, global/domain contexts, global hooks,
    /// event handlers, and statuses) per OpenFeature v0.9.0 §1.6.2.
    ///
    /// Cancellation-safe: dropping the returned future mid-await does not skip
    /// cleanup of remaining providers because shutdown is driven by an
    /// independent supervised coordinator task spawned before awaiting.
    ///
    /// Note: in the non-Tokio fallback path, provider shutdowns drain inline with
    /// panic isolation, and per-provider shutdown timeouts are only enforced when
    /// a Tokio runtime is active.
    pub(crate) async fn shutdown(&self) {
        let plan = self.take_shutdown_plan();

        // Drop cleared snapshot (global hooks, old bindings) and event handlers strictly
        // outside all registry/dispatcher locks so custom Drop impls can never deadlock.
        drop(plan.old_snapshot);
        drop(plan.reset_cleanup);

        let mut async_binding_tokens: Vec<(ProviderKind, u64)> = Vec::new();
        for binding in plan.all_bindings {
            if let Some(id) = binding.sink_id {
                binding.provider.detach_sink(id);
            }
            if let Some(token) = binding.binding_token {
                if binding.provider.has_async_shutdown() {
                    async_binding_tokens.push((binding.provider, token));
                } else {
                    binding.provider.release_binding(token);
                }
            }
        }

        for waiter in plan.cancelled_init_waiters {
            let _ = waiter.send(Err(EvaluationError::provider_not_ready(
                "provider registry shut down",
            )));
        }
        for waiter in plan.cancelled_reconcile_waiters {
            let _ = waiter.send(Err(EvaluationError::general("provider registry shut down")));
        }

        // Immediately close & cancel the previous tracker before spawning/awaiting
        // so no new tasks can enter it and active tasks observe cancellation right away.
        plan.old_tracker.close();
        plan.old_tracker.cancel();

        let old_tracker = plan.old_tracker;
        let unique_to_shutdown = plan.unique_to_shutdown;
        let shutdown_timeout = plan.shutdown_timeout;

        // Spawn an independent supervised shutdown coordinator BEFORE awaiting so
        // dropping this future mid-await still completes every provider's shutdown.
        if let Ok(rt_handle) = tokio::runtime::Handle::try_current() {
            let coordinator = crate::runtime::tasks::spawn_on(&rt_handle, async move {
                old_tracker.wait().await;
                run_all_provider_shutdowns(
                    unique_to_shutdown,
                    &async_binding_tokens,
                    shutdown_timeout,
                )
                .await;
            });
            let _ = coordinator.await;
        } else {
            // No active Tokio runtime (e.g., polled on a minimal non-Tokio executor):
            // drain inline without spawning, isolating panics per provider (timeouts
            // are only enforced when a Tokio runtime is active).
            old_tracker.wait().await;
            for provider in unique_to_shutdown {
                if provider.has_async_shutdown() {
                    let provider_name = Arc::clone(provider.metadata().name_arc());
                    if CatchUnwindFuture::new(provider.shutdown()).await.is_ok() {
                        for (bound, token) in &async_binding_tokens {
                            if bound.same_instance(&provider) {
                                bound.release_binding(*token);
                            }
                        }
                    } else {
                        tracing::error!(
                            provider = provider_name.as_ref(),
                            "openfeature provider shutdown panicked during fallback inline drain"
                        );
                    }
                }
            }
        }
    }

    fn take_shutdown_plan(&self) -> ShutdownPlan {
        let mut state = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut reconcile_coord = self
            .reconcile
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        let current = self.snapshot.load();
        let all_bindings = current.all_bindings();

        let mut unique_to_shutdown: Vec<ProviderKind> = Vec::new();
        for binding in &all_bindings {
            if !unique_to_shutdown
                .iter()
                .any(|p| p.same_instance(&binding.provider))
            {
                unique_to_shutdown.push(binding.provider.clone());
            }
        }

        let old_tracker = std::mem::take(&mut state.tracker);
        let mut cancelled_init_waiters = Vec::new();
        for (_, entry) in state.in_flight_inits.drain() {
            cancelled_init_waiters.extend(entry.waiters);
        }

        let (cancelled_reconcile_waiters, cancelled_deferred_init_waiters) =
            match std::mem::replace(&mut reconcile_coord.state, ReconcileState::Idle) {
                ReconcileState::Idle => (Vec::new(), Vec::new()),
                ReconcileState::Running {
                    waiters,
                    deferred_init_waiters,
                    ..
                }
                | ReconcileState::RunningDirty {
                    waiters,
                    deferred_init_waiters,
                    ..
                } => (waiters, deferred_init_waiters),
            };
        for waiter in cancelled_deferred_init_waiters {
            cancelled_init_waiters.push(waiter.tx);
        }

        let generation = state.next_generation;
        state.next_generation = state.next_generation.wrapping_add(1);
        let provider_id = state.next_provider_id;
        state.next_provider_id = state.next_provider_id.wrapping_add(1);
        let shutdown_timeout = state.shutdown_timeout;

        let noop = NoOpProvider::new();
        let noop_name = Arc::clone(noop.metadata().name_arc());
        let next_epoch = current.context_epoch.saturating_add(1);
        let next = RegistrySnapshot {
            default_binding: ProviderBinding {
                provider_id,
                generation,
                sink_id: None,
                binding_token: None,
                provider: ProviderKind::NoOp(noop),
                status: ProviderStatus::Ready,
                initialized: true,
                applied_context: EvaluationContext::new(),
                applied_target_epoch: 0,
                needs_reconcile: false,
                snapshot_cleared: false,
                recovery_revision: 0,
            },
            domain_bindings: HashMap::new(),
            global_context: EvaluationContext::new(),
            domain_contexts: HashMap::new(),
            context_epoch: next_epoch,
            global_hooks: Arc::from([]),
        };
        let old_snapshot = self.snapshot.swap(Arc::new(next));
        drop(current);
        let reset_cleanup = self.dispatcher.reset_all(noop_name, ProviderStatus::Ready);

        ShutdownPlan {
            old_snapshot,
            old_tracker,
            all_bindings,
            unique_to_shutdown,
            cancelled_init_waiters,
            cancelled_reconcile_waiters,
            shutdown_timeout,
            reset_cleanup,
        }
    }

    /// Static-context paradigm `set_context`: reconciles eligible bound providers
    /// affected by the global context update inside a tracked background driver task
    /// using a 3-state (`Idle` -> `Running` -> `RunningDirty`) coalescing state machine.
    pub(crate) async fn reconcile_static_context(
        self: &Arc<Self>,
        new_context: EvaluationContext,
    ) -> Result<(), EvaluationError> {
        self.reconcile_context_update(ContextUpdateBatch::for_global(new_context))
            .await
    }

    /// Static-context paradigm `set_domain_context`: sets `domain`'s static context
    /// and reconciles only the provider bound to `domain`.
    pub(crate) async fn set_domain_context(
        self: &Arc<Self>,
        domain: Arc<str>,
        context: EvaluationContext,
    ) -> Result<(), EvaluationError> {
        let (rx, spawn_info) = {
            let state = self
                .write_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let snap = self.snapshot.load();
            match snap.domain_bindings.get(&domain) {
                None if snap.default_binding.provider.requires_static_context() => {
                    return Err(EvaluationError::invalid_context(
                        "cannot set a distinct domain context when the domain inherits a default \
                         FlagshipClientProvider; bind a dedicated FlagshipClientProvider to this \
                         domain first",
                    ));
                }
                Some(binding)
                    if binding.provider.requires_static_context()
                        && snap.count_slots_for_provider(&binding.provider) > 1 =>
                {
                    return Err(EvaluationError::invalid_context(
                        "a single FlagshipClientProvider instance cannot serve distinct static \
                         contexts across multiple domains; construct one provider per domain",
                    ));
                }
                _ => {}
            }
            // Hold `write_lock` while recording the pending update under `reconcile`
            // (strict lock order `write_lock -> reconcile`) so a concurrent
            // `set_provider(default)` cannot slip between validation and queueing.
            match self
                .begin_reconciliation(&state, ContextUpdateBatch::for_set_domain(domain, context))
            {
                ReconcileAction::Wait(rx) => (rx, None),
                ReconcileAction::SpawnDriver {
                    session_id,
                    pass_epoch,
                    active_pass,
                    rx,
                } => (
                    rx,
                    Some((session_id, pass_epoch, active_pass, state.tracker.clone())),
                ),
            }
        };

        if let Some((session_id, pass_epoch, active_pass, tracker)) = spawn_info {
            self.spawn_reconcile_driver(session_id, pass_epoch, active_pass, &tracker, true);
        }

        rx.await.unwrap_or_else(|_| {
            Err(EvaluationError::general(
                "context reconciliation driver cancelled",
            ))
        })
    }

    /// Static-context paradigm `remove_domain_context`: removes `domain`'s explicit
    /// static context so it falls back to the global static context and reconciles
    /// only the provider bound to `domain`.
    pub(crate) async fn remove_domain_context(
        self: &Arc<Self>,
        domain: Arc<str>,
    ) -> Result<(), EvaluationError> {
        self.reconcile_context_update(ContextUpdateBatch::for_remove_domain(domain))
            .await
    }

    async fn reconcile_context_update(
        self: &Arc<Self>,
        update: ContextUpdateBatch,
    ) -> Result<(), EvaluationError> {
        let (rx, spawn_info) = {
            let state = self
                .write_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match self.begin_reconciliation(&state, update) {
                ReconcileAction::Wait(rx) => (rx, None),
                ReconcileAction::SpawnDriver {
                    session_id,
                    pass_epoch,
                    active_pass,
                    rx,
                } => (
                    rx,
                    Some((session_id, pass_epoch, active_pass, state.tracker.clone())),
                ),
            }
        };

        if let Some((session_id, pass_epoch, active_pass, tracker)) = spawn_info {
            self.spawn_reconcile_driver(session_id, pass_epoch, active_pass, &tracker, true);
        }

        rx.await.unwrap_or_else(|_| {
            Err(EvaluationError::general(
                "context reconciliation driver cancelled",
            ))
        })
    }

    fn spawn_reconcile_driver(
        self: &Arc<Self>,
        session_id: u64,
        pass_epoch: u64,
        active_pass: ContextUpdateBatch,
        tracker: &TaskTracker,
        bump_epoch_on_settle: bool,
    ) {
        let registry = Arc::clone(self);
        let driver_tracker = tracker.clone();
        let (guard, guard_state) = ReconcileDriverGuard::new(Arc::clone(&registry), session_id);

        let spawn_res = tracker.spawn(async move {
            registry
                .drive_reconciliation(
                    session_id,
                    pass_epoch,
                    active_pass,
                    driver_tracker,
                    bump_epoch_on_settle,
                    guard,
                )
                .await;
        });

        match spawn_res {
            Ok(_handle) => {
                if guard_state.compare_exchange(
                    GUARD_PENDING,
                    GUARD_ARMED,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) == Err(GUARD_DROPPED_EARLY)
                {
                    ReconcileDriverGuard::finish_aborted(self, session_id);
                }
            }
            Err(err) => {
                tracing::error!(
                    session_id,
                    error = %err,
                    "failed to spawn context reconciliation driver task"
                );
                let abort_err =
                    EvaluationError::general(format!("cannot run context reconciliation: {err}"));
                self.abort_reconciliation(session_id, &abort_err);
            }
        }
    }

    fn begin_reconciliation(
        &self,
        _write_guard: &WriteState,
        update: ContextUpdateBatch,
    ) -> ReconcileAction {
        let mut coord = self
            .reconcile
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let snap = self.snapshot.load();
        let (tx, rx) = oneshot::channel();
        coord.target_epoch = coord.target_epoch.saturating_add(1);
        let epoch = coord.target_epoch;
        let (cleared, action) = match std::mem::replace(&mut coord.state, ReconcileState::Idle) {
            ReconcileState::Idle => {
                let empty = ContextUpdateBatch::default();
                let cleared =
                    notify_affected_providers_superseded(&snap, &empty, &update, &update, epoch);
                let session_id = coord.next_session_id;
                coord.next_session_id = coord.next_session_id.wrapping_add(1);
                coord.state = ReconcileState::Running {
                    session_id,
                    accumulated: update.clone(),
                    waiters: vec![tx],
                    deferred_init_waiters: Vec::new(),
                };
                (
                    cleared,
                    ReconcileAction::SpawnDriver {
                        session_id,
                        pass_epoch: epoch,
                        active_pass: update,
                        rx,
                    },
                )
            }
            ReconcileState::Running {
                session_id,
                accumulated,
                mut waiters,
                deferred_init_waiters,
            } => {
                let mut combined = accumulated.clone();
                combined.merge_from(update.clone());
                let cleared = notify_affected_providers_superseded(
                    &snap,
                    &accumulated,
                    &update,
                    &combined,
                    epoch,
                );
                waiters.push(tx);
                coord.state = ReconcileState::RunningDirty {
                    session_id,
                    accumulated,
                    pending: update,
                    pending_epoch: epoch,
                    waiters,
                    deferred_init_waiters,
                };
                (cleared, ReconcileAction::Wait(rx))
            }
            ReconcileState::RunningDirty {
                session_id,
                accumulated,
                mut pending,
                mut waiters,
                deferred_init_waiters,
                ..
            } => {
                let mut prev_combined = accumulated.clone();
                prev_combined.merge_from(pending.clone());
                pending.merge_from(update.clone());
                let mut combined = accumulated.clone();
                combined.merge_from(pending.clone());
                let cleared = notify_affected_providers_superseded(
                    &snap,
                    &prev_combined,
                    &update,
                    &combined,
                    epoch,
                );
                waiters.push(tx);
                coord.state = ReconcileState::RunningDirty {
                    session_id,
                    accumulated,
                    pending,
                    pending_epoch: epoch,
                    waiters,
                    deferred_init_waiters,
                };
                (cleared, ReconcileAction::Wait(rx))
            }
        };

        if let Some(next) = mark_bindings_snapshot_cleared(&snap, cleared) {
            self.snapshot.store(Arc::new(next));
        }

        action
    }

    async fn drive_reconciliation(
        self: Arc<Self>,
        session_id: u64,
        mut pass_epoch: u64,
        mut active_pass: ContextUpdateBatch,
        tracker: TaskTracker,
        mut bump_epoch_on_settle: bool,
        guard: ReconcileDriverGuard,
    ) {
        let token = tracker.token();
        let mut accumulated = active_pass.clone();
        let mut reconciled_for_pass: HashSet<ReconcileKey> = HashSet::new();
        let mut results_by_provider: ReconcileResults = BTreeMap::new();

        loop {
            if token.is_cancelled() {
                return;
            }

            let reconcile_timeout = self.reconcile_timeout();
            let batch = self.prepare_reconcile_batch(
                session_id,
                &active_pass,
                &accumulated,
                pass_epoch,
                &reconciled_for_pass,
            );
            for item in batch {
                let res = run_single_provider_reconcile(
                    &tracker,
                    &token,
                    &item.provider,
                    &item.old_context,
                    &item.target_context,
                    pass_epoch,
                    reconcile_timeout,
                )
                .await;
                let Some(provider_result) = res else {
                    // Tracker cancelled during shutdown; drop guard cleans up if session still active.
                    return;
                };
                for (domain, recorded_recovery_revision) in item.domains {
                    let key = (domain, item.provider_id);
                    reconciled_for_pass.insert(key.clone());
                    results_by_provider.insert(
                        key,
                        ReconcileResultEntry {
                            target_context: item.target_context.clone(),
                            target_epoch: pass_epoch,
                            result: provider_result.clone(),
                            recovery_revision: recorded_recovery_revision,
                        },
                    );
                }
            }

            match self.try_settle_reconciliation(
                session_id,
                &active_pass,
                &accumulated,
                pass_epoch,
                &reconciled_for_pass,
                &results_by_provider,
                bump_epoch_on_settle,
            ) {
                SettleStep::NextTarget {
                    next_pass,
                    next_epoch,
                    accumulated: next_accumulated,
                } => {
                    active_pass = next_pass;
                    pass_epoch = next_epoch;
                    accumulated = next_accumulated;
                    bump_epoch_on_settle = true;
                    reconciled_for_pass.clear();
                }
                SettleStep::NeedCatchUp => {
                    // A newly eligible provider was bound or finished init mid-pass;
                    // loop and reconcile it before settling.
                }
                SettleStep::Settled {
                    permits,
                    waiters,
                    overall_result,
                    deferred_init_settlements,
                } => {
                    guard.disarm();
                    drain_permits(permits);
                    for waiter in waiters {
                        let _ = waiter.send(overall_result.clone());
                    }
                    for settlement in deferred_init_settlements {
                        let _ = settlement.tx.send(settlement.result);
                    }
                    return;
                }
                SettleStep::StaleSession => {
                    guard.disarm();
                    return;
                }
            }
        }
    }

    /// Transitions eligible affected bindings to `ProviderStatus::Reconciling`
    /// (emitting `ProviderEvent::Reconciling` once per binding on entry), and
    /// returns unique [`ReconcileBatchItem`] entries to reconcile in this pass,
    /// each carrying its own `binding.applied_context` as `old_context`.
    fn prepare_reconcile_batch(
        &self,
        session_id: u64,
        active_pass: &ContextUpdateBatch,
        accumulated: &ContextUpdateBatch,
        pass_epoch: u64,
        already_reconciled: &HashSet<ReconcileKey>,
    ) -> Vec<ReconcileBatchItem> {
        let (permits, batch) = {
            let _guard = self
                .write_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !self.is_active_reconcile_session(session_id) {
                return Vec::new();
            }

            let current = self.snapshot.load();
            let mut next = (**current).clone();
            let mut permits = Vec::new();
            let mut mutated = false;
            let mut batch: Vec<ReconcileBatchItem> = Vec::new();

            let mut push_batch_target =
                |domain: Option<Arc<str>>,
                 binding: &ProviderBinding,
                 target_ctx: &EvaluationContext| {
                    if let Some(existing) = batch.iter_mut().find(|item| {
                        item.provider_id == binding.provider_id
                            && item.old_context == binding.applied_context
                            && item.target_context == *target_ctx
                    }) {
                        existing.domains.push((domain, binding.recovery_revision));
                    } else {
                        batch.push(ReconcileBatchItem {
                            provider_id: binding.provider_id,
                            domains: vec![(domain, binding.recovery_revision)],
                            provider: binding.provider.clone(),
                            old_context: binding.applied_context.clone(),
                            target_context: target_ctx.clone(),
                        });
                    }
                };

            let mut prepare_binding = |domain: Option<&Arc<str>>, binding: &mut ProviderBinding| {
                let key = (domain.cloned(), binding.provider_id);
                if is_eligible_for_reconciliation(binding)
                    && !binding_already_at_pass_epoch(binding, pass_epoch)
                    && !already_reconciled.contains(&key)
                    && let Some(target_ctx) = ContextUpdateBatch::target_for_domain(
                        domain,
                        binding,
                        &current,
                        active_pass,
                        accumulated,
                    )
                {
                    if binding.status != ProviderStatus::Reconciling {
                        binding.status = ProviderStatus::Reconciling;
                        mutated = true;
                        let details =
                            EventDetails::new(Arc::clone(binding.provider.metadata().name_arc()))
                                .with_domain(domain.cloned());
                        permits.push(self.dispatcher.enqueue_transition(
                            domain,
                            Some(ProviderStatus::Reconciling),
                            ProviderEvent::Reconciling,
                            details,
                        ));
                    }
                    push_batch_target(domain.cloned(), binding, target_ctx);
                }
            };

            prepare_binding(None, &mut next.default_binding);
            for (domain, binding) in &mut next.domain_bindings {
                prepare_binding(Some(domain), binding);
            }

            if mutated {
                self.snapshot.store(Arc::new(next));
            }

            (permits, batch)
        };

        drain_permits(permits);

        batch
    }

    fn is_active_reconcile_session(&self, session_id: u64) -> bool {
        let coord = self
            .reconcile
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match coord.state {
            ReconcileState::Running {
                session_id: active, ..
            }
            | ReconcileState::RunningDirty {
                session_id: active, ..
            } => active == session_id,
            ReconcileState::Idle => false,
        }
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn try_settle_reconciliation(
        &self,
        session_id: u64,
        active_pass: &ContextUpdateBatch,
        accumulated: &ContextUpdateBatch,
        pass_epoch: u64,
        reconciled_for_pass: &HashSet<ReconcileKey>,
        results_by_provider: &ReconcileResults,
        bump_epoch_on_settle: bool,
    ) -> SettleStep {
        let _write_guard = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let current = self.snapshot.load();

        // Check `RunningDirty` first under strict lock order (`write_lock` -> `reconcile`).
        let mut coord = self
            .reconcile
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        let session_matches = match coord.state {
            ReconcileState::Running {
                session_id: active, ..
            }
            | ReconcileState::RunningDirty {
                session_id: active, ..
            } => active == session_id,
            ReconcileState::Idle => false,
        };
        if !session_matches {
            return SettleStep::StaleSession;
        }

        if matches!(&coord.state, ReconcileState::RunningDirty { .. })
            && let ReconcileState::RunningDirty {
                session_id: active_id,
                accumulated: mut prev_accumulated,
                pending,
                pending_epoch,
                waiters,
                deferred_init_waiters,
            } = std::mem::replace(&mut coord.state, ReconcileState::Idle)
        {
            self.record_intermediate_pass_progress(
                &current,
                active_pass,
                accumulated,
                pass_epoch,
                reconciled_for_pass,
                results_by_provider,
            );
            prev_accumulated.merge_from(pending.clone());
            coord.state = ReconcileState::Running {
                session_id: active_id,
                accumulated: prev_accumulated.clone(),
                waiters,
                deferred_init_waiters,
            };
            return SettleStep::NextTarget {
                next_pass: pending,
                next_epoch: pending_epoch,
                accumulated: prev_accumulated,
            };
        }

        if has_unreconciled_eligible(
            &current,
            active_pass,
            accumulated,
            pass_epoch,
            reconciled_for_pass,
        ) {
            return SettleStep::NeedCatchUp;
        }

        let (mut final_updates, waiters, deferred_init_waiters) =
            match std::mem::replace(&mut coord.state, ReconcileState::Idle) {
                ReconcileState::Running {
                    accumulated: final_acc,
                    waiters,
                    deferred_init_waiters,
                    ..
                } => (final_acc, waiters, deferred_init_waiters),
                ReconcileState::RunningDirty {
                    mut accumulated,
                    pending,
                    waiters,
                    deferred_init_waiters,
                    ..
                } => {
                    accumulated.merge_from(pending);
                    (accumulated, waiters, deferred_init_waiters)
                }
                ReconcileState::Idle => (ContextUpdateBatch::default(), Vec::new(), Vec::new()),
            };

        let mut incompatible_domain_err = None;
        if current.default_binding.provider.requires_static_context() {
            final_updates.domains.retain(|domain, maybe_ctx| {
                if maybe_ctx.is_some() && !current.domain_bindings.contains_key(domain) {
                    incompatible_domain_err = Some(EvaluationError::invalid_context(
                        "cannot set a distinct domain context when the domain inherits a default \
                         FlagshipClientProvider; bind a dedicated FlagshipClientProvider to this \
                         domain first",
                    ));
                    false
                } else {
                    true
                }
            });
        }

        let permits = self.commit_settled_reconciliation(
            &current,
            &final_updates,
            pass_epoch,
            results_by_provider,
            bump_epoch_on_settle,
        );

        let overall_result = results_by_provider
            .values()
            .find_map(|entry| entry.result.as_ref().err().cloned())
            .or(incompatible_domain_err)
            .map_or(Ok(()), Err);

        let deferred_init_settlements = deferred_init_waiters
            .into_iter()
            .map(|waiter| DeferredInitSettlement {
                result: deferred_init_result_for_provider(
                    waiter.provider_id,
                    &current,
                    results_by_provider,
                ),
                tx: waiter.tx,
            })
            .collect();

        SettleStep::Settled {
            permits,
            waiters,
            overall_result,
            deferred_init_settlements,
        }
    }

    fn commit_settled_reconciliation(
        &self,
        current: &RegistrySnapshot,
        final_updates: &ContextUpdateBatch,
        settled_epoch: u64,
        results_by_provider: &ReconcileResults,
        bump_epoch_on_settle: bool,
    ) -> Vec<DrainPermit> {
        let mut next = current.clone();
        final_updates.apply_to_snapshot(&mut next);
        if bump_epoch_on_settle && !final_updates.is_empty() {
            next.context_epoch = next.context_epoch.saturating_add(1);
        }
        let mut permits = Vec::new();

        let default_affected = ContextUpdateBatch::target_for_domain(
            None,
            &current.default_binding,
            current,
            final_updates,
            final_updates,
        )
        .is_some();
        apply_reconcile_result_to_binding(
            None,
            &mut next.default_binding,
            default_affected,
            settled_epoch,
            results_by_provider,
            &self.dispatcher,
            &mut permits,
        );

        for (domain, binding) in &mut next.domain_bindings {
            let affected = ContextUpdateBatch::target_for_domain(
                Some(domain),
                binding,
                current,
                final_updates,
                final_updates,
            )
            .is_some();
            apply_reconcile_result_to_binding(
                Some(domain),
                binding,
                affected,
                settled_epoch,
                results_by_provider,
                &self.dispatcher,
                &mut permits,
            );
        }

        self.snapshot.store(Arc::new(next));
        permits
    }

    /// Persists per-binding `applied_context` updates for providers that succeeded in
    /// the completed pass (leaving failed or superseded providers on their prior
    /// `applied_context`) and marks any affected unreconciled bindings with
    /// `needs_reconcile = true` before transitioning `RunningDirty -> Running`.
    fn record_intermediate_pass_progress(
        &self,
        current: &RegistrySnapshot,
        active_pass: &ContextUpdateBatch,
        accumulated: &ContextUpdateBatch,
        pass_epoch: u64,
        reconciled_for_pass: &HashSet<ReconcileKey>,
        results_by_provider: &ReconcileResults,
    ) {
        let mut next = current.clone();
        let mut mutated = false;

        let default_affected = ContextUpdateBatch::target_for_domain(
            None,
            &current.default_binding,
            current,
            active_pass,
            accumulated,
        )
        .is_some();
        if update_binding_after_intermediate_pass(
            None,
            &mut next.default_binding,
            default_affected,
            pass_epoch,
            reconciled_for_pass,
            results_by_provider,
        ) {
            mutated = true;
        }

        for (domain, binding) in &mut next.domain_bindings {
            let affected = ContextUpdateBatch::target_for_domain(
                Some(domain),
                binding,
                current,
                active_pass,
                accumulated,
            )
            .is_some();
            if update_binding_after_intermediate_pass(
                Some(domain),
                binding,
                affected,
                pass_epoch,
                reconciled_for_pass,
                results_by_provider,
            ) {
                mutated = true;
            }
        }

        if mutated {
            self.snapshot.store(Arc::new(next));
        }
    }

    fn abort_reconciliation(&self, session_id: u64, err: &EvaluationError) {
        let (permits, waiters, deferred_init_waiters) = {
            let _write_guard = self
                .write_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut coord = self
                .reconcile
                .lock()
                .unwrap_or_else(PoisonError::into_inner);

            let session_matches = match coord.state {
                ReconcileState::Running {
                    session_id: active, ..
                }
                | ReconcileState::RunningDirty {
                    session_id: active, ..
                } => active == session_id,
                ReconcileState::Idle => false,
            };
            if !session_matches {
                return;
            }

            let (waiters, deferred_init_waiters) =
                match std::mem::replace(&mut coord.state, ReconcileState::Idle) {
                    ReconcileState::Idle => (Vec::new(), Vec::new()),
                    ReconcileState::Running {
                        waiters,
                        deferred_init_waiters,
                        ..
                    }
                    | ReconcileState::RunningDirty {
                        waiters,
                        deferred_init_waiters,
                        ..
                    } => (waiters, deferred_init_waiters),
                };

            let current = self.snapshot.load();
            let mut next = (**current).clone();
            let mut permits = Vec::new();
            let mut mutated = false;

            if next.default_binding.status == ProviderStatus::Reconciling {
                next.default_binding.status = ProviderStatus::Error;
                next.default_binding.needs_reconcile = false;
                mutated = true;
                let mut details = EventDetails::new(Arc::clone(
                    next.default_binding.provider.metadata().name_arc(),
                ))
                .with_error_code(err.code);
                details.message.clone_from(&err.message);
                permits.push(self.dispatcher.enqueue_transition(
                    None,
                    Some(ProviderStatus::Error),
                    ProviderEvent::Error,
                    details,
                ));
            }

            for (domain, binding) in &mut next.domain_bindings {
                if binding.status == ProviderStatus::Reconciling {
                    binding.status = ProviderStatus::Error;
                    binding.needs_reconcile = false;
                    mutated = true;
                    let mut details =
                        EventDetails::new(Arc::clone(binding.provider.metadata().name_arc()))
                            .with_domain(Some(Arc::clone(domain)))
                            .with_error_code(err.code);
                    details.message.clone_from(&err.message);
                    permits.push(self.dispatcher.enqueue_transition(
                        Some(domain),
                        Some(ProviderStatus::Error),
                        ProviderEvent::Error,
                        details,
                    ));
                }
            }

            if mutated {
                self.snapshot.store(Arc::new(next));
            }

            (permits, waiters, deferred_init_waiters)
        };

        drain_permits(permits);
        for waiter in waiters {
            let _ = waiter.send(Err(err.clone()));
        }
        for waiter in deferred_init_waiters {
            let _ = waiter.tx.send(Err(err.clone()));
        }
    }

    fn validate_binding_compatibility(
        &self,
        snapshot: &RegistrySnapshot,
        domain: Option<&Arc<str>>,
        provider: &ProviderKind,
        reconcile_state: &ReconcileState,
    ) -> Result<(), EvaluationError> {
        if !provider.requires_static_context() {
            return Ok(());
        }
        if !self.reconciles_context {
            return Err(EvaluationError::invalid_context(
                "FlagshipClientProvider requires StaticOpenFeature; dynamic invocation contexts \
                 are not supported",
            ));
        }
        if snapshot.is_bound_to_other_slot(domain, provider) {
            return Err(EvaluationError::invalid_context(
                "a single FlagshipClientProvider instance cannot serve distinct static contexts \
                 across multiple domains; construct one provider per domain",
            ));
        }
        if domain.is_none()
            && (snapshot
                .domain_contexts
                .keys()
                .any(|d| !snapshot.domain_bindings.contains_key(d))
                || reconcile_state.has_pending_unbound_domain_context(&snapshot.domain_bindings))
        {
            return Err(EvaluationError::invalid_context(
                "cannot bind FlagshipClientProvider as the default provider while an unbound \
                 domain has an explicit or pending domain context; bind a dedicated provider per \
                 domain",
            ));
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn install_binding(
        self: &Arc<Self>,
        domain: Option<Arc<str>>,
        provider: ProviderKind,
        want_waiter: bool,
    ) -> Result<BindPlan, EvaluationError> {
        let mut state = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        let mut next = (**self.snapshot.load()).clone();
        let (init_context, identity, old_binding, shutdown_old, tracker, shutdown_timeout) = {
            // Hold `reconcile` (under strict lock order `write_lock -> reconcile`)
            // across compatibility check, prospective static-context computation,
            // `notify_context_superseded`, and `self.snapshot.store(...)` so a
            // concurrent `begin_reconciliation` cannot race between choosing
            // `init_context` and inserting the new binding into `self.snapshot`.
            let reconcile_coord = self
                .reconcile
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.validate_binding_compatibility(
                &next,
                domain.as_ref(),
                &provider,
                &reconcile_coord.state,
            )?;

            let (binding_token, reused_existing_token) =
                claim_or_reuse_binding_token(self.registry_id, &next, domain.as_ref(), &provider)?;

            let generation = state.next_generation;
            state.next_generation = state.next_generation.wrapping_add(1);

            let (init_context, init_target_epoch) = if provider.requires_static_context() {
                let prospective = reconcile_coord
                    .state
                    .prospective_context_for_domain(domain.as_ref(), &next)
                    .unwrap_or_else(|| next.static_context_for(domain.as_ref()).clone());
                (prospective, reconcile_coord.target_epoch)
            } else {
                (next.static_context_for(domain.as_ref()).clone(), 0)
            };

            let identity = resolve_binding_identity(
                &mut state,
                &next,
                &provider,
                &init_context,
                init_target_epoch,
                want_waiter,
            );
            let provider_id = identity.provider_id;
            let initial_status = identity.status;

            if provider.requires_static_context() && identity.should_spawn_init {
                let _ = provider.notify_context_superseded(&init_context, init_target_epoch);
            }

            // Attach live provider event sink with globally unique `SinkId` + generation check
            // so replacing a shared provider in one API instance never detaches another's sink.
            let weak_self: Weak<Self> = Arc::downgrade(self);
            let sink_domain = domain.clone();
            let sink_id = provider.attach_sink(Arc::new(move |new_status, event, details| {
                if let Some(reg) = weak_self.upgrade() {
                    reg.handle_provider_event(
                        sink_domain.clone(),
                        provider_id,
                        generation,
                        new_status,
                        event,
                        details,
                    );
                }
            }));

            let new_binding = ProviderBinding {
                provider_id,
                generation,
                sink_id,
                binding_token,
                provider: provider.clone(),
                status: initial_status,
                initialized: identity.initialized,
                applied_context: identity.applied_context.clone(),
                applied_target_epoch: identity.applied_target_epoch,
                needs_reconcile: identity.needs_reconcile,
                snapshot_cleared: identity.snapshot_cleared,
                recovery_revision: identity.recovery_revision,
            };

            let old_binding = if let Some(d) = &domain {
                next.domain_bindings
                    .insert(Arc::clone(d), new_binding)
                    .map(|b| BoundProviderCleanup {
                        sink_id: b.sink_id,
                        binding_token: (!reused_existing_token)
                            .then_some(b.binding_token)
                            .flatten(),
                        provider: b.provider,
                    })
            } else {
                let prev = std::mem::replace(&mut next.default_binding, new_binding);
                Some(BoundProviderCleanup {
                    sink_id: prev.sink_id,
                    binding_token: (!reused_existing_token)
                        .then_some(prev.binding_token)
                        .flatten(),
                    provider: prev.provider,
                })
            };

            let shutdown_old = old_binding
                .as_ref()
                .is_some_and(|old| !next.contains_provider(&old.provider));
            let tracker = state.tracker.clone();
            let shutdown_timeout = state.shutdown_timeout;
            self.snapshot.store(Arc::new(next));

            (
                init_context,
                identity,
                old_binding,
                shutdown_old,
                tracker,
                shutdown_timeout,
            )
        };

        let provider_id = identity.provider_id;
        let initial_status = identity.status;
        let provider_name = Arc::clone(provider.metadata().name_arc());
        let drain_permit =
            self.enqueue_initial_status_transition(domain, provider_name, initial_status);

        Ok(BindPlan {
            provider_id,
            provider,
            init_context,
            should_spawn_init: identity.should_spawn_init,
            init_rx: identity.init_rx,
            old_binding,
            shutdown_old,
            shutdown_timeout,
            tracker,
            drain_permit,
        })
    }

    fn enqueue_initial_status_transition(
        &self,
        domain: Option<Arc<str>>,
        provider_name: Arc<str>,
        initial_status: ProviderStatus,
    ) -> DrainPermit {
        if let Some(event) = status_to_event(initial_status) {
            let mut details = EventDetails::new(provider_name).with_domain(domain.clone());
            if initial_status == ProviderStatus::Fatal {
                details.error_code = Some(EvaluationErrorCode::ProviderFatal);
            }
            self.dispatcher.enqueue_transition(
                domain.as_ref(),
                Some(initial_status),
                event,
                details,
            )
        } else {
            self.dispatcher
                .set_status_silent(domain, provider_name, initial_status);
            self.dispatcher.enqueue_transition_noop()
        }
    }

    fn after_install_cleanup(&self, plan: &BindPlan) {
        let _ = self;
        if let Some(old) = &plan.old_binding {
            if let Some(old_sink_id) = old.sink_id {
                old.provider.detach_sink(old_sink_id);
            }
            if plan.shutdown_old
                && !old.provider.has_async_shutdown()
                && let Some(old_token) = old.binding_token
            {
                old.provider.release_binding(old_token);
            }
        }
    }

    fn handle_provider_event(
        self: &Arc<Self>,
        domain: Option<Arc<str>>,
        provider_id: u64,
        generation: u64,
        new_status: Option<ProviderStatus>,
        event: Option<ProviderEvent>,
        mut details: EventDetails,
    ) {
        let (permit, catchup) = {
            let mut state = self
                .write_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let current = self.snapshot.load();
            let matches_gen = match &domain {
                Some(d) => current
                    .domain_bindings
                    .get(d)
                    .is_some_and(|b| b.generation == generation),
                None => current.default_binding.generation == generation,
            };
            if !matches_gen {
                // Provider was replaced; discard stale event.
                return;
            }

            let init_in_flight = if let Some(in_flight) =
                state.in_flight_inits.get_mut(&provider_id)
            {
                if new_status == Some(ProviderStatus::Ready) && event == Some(ProviderEvent::Ready)
                {
                    in_flight.ready_emitted = true;
                }
                if matches!(
                    new_status,
                    Some(ProviderStatus::Error | ProviderStatus::Fatal)
                ) && event == Some(ProviderEvent::Error)
                {
                    in_flight.error_emitted = true;
                }
                true
            } else {
                false
            };

            let mut needs_catchup = false;
            if let Some(status) = new_status {
                let mut next = (**current).clone();
                let reconciles_context = self.reconciles_context;
                match &domain {
                    Some(d) => {
                        if let Some(binding) = next.domain_bindings.get_mut(d) {
                            needs_catchup = apply_live_status_to_binding(
                                binding,
                                status,
                                init_in_flight,
                                reconciles_context,
                            );
                        }
                    }
                    None => {
                        needs_catchup = apply_live_status_to_binding(
                            &mut next.default_binding,
                            status,
                            init_in_flight,
                            reconciles_context,
                        );
                    }
                }
                self.snapshot.store(Arc::new(next));
            }

            let current_snap = self.snapshot.load();
            let (catchup, _) = self.plan_post_init_catchup(
                needs_catchup,
                false,
                provider_id,
                Vec::new(),
                &current_snap,
                &state.tracker,
            );

            details.domain.clone_from(&domain);
            let permit = if let Some(ev) = event {
                self.dispatcher
                    .enqueue_transition(domain.as_ref(), new_status, ev, details)
            } else {
                if let Some(status) = new_status {
                    self.dispatcher
                        .set_status_silent(domain, details.provider_name, status);
                }
                self.dispatcher.enqueue_transition_noop()
            };

            (permit, catchup)
        };

        permit.drain();

        if let Some(plan) = catchup {
            self.spawn_reconcile_driver(
                plan.session_id,
                plan.pass_epoch,
                ContextUpdateBatch::default(),
                &plan.tracker,
                false,
            );
        }
    }

    #[allow(clippy::too_many_lines)]
    fn finish_init(self: &Arc<Self>, provider_id: u64, result: &Result<(), EvaluationError>) {
        let (permits, waiters, catchup) = {
            let mut state = self
                .write_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let in_flight = state.in_flight_inits.remove(&provider_id);
            let ready_emitted_during_init =
                in_flight.as_ref().is_some_and(|entry| entry.ready_emitted);
            let error_emitted_during_init =
                in_flight.as_ref().is_some_and(|entry| entry.error_emitted);
            let waiters = in_flight.map_or_else(Vec::new, |entry| entry.waiters);

            let current = self.snapshot.load();
            let has_matching_binding = current.default_binding.provider_id == provider_id
                || current
                    .domain_bindings
                    .values()
                    .any(|b| b.provider_id == provider_id);

            if has_matching_binding {
                let mut next = (**current).clone();
                let mut permits = Vec::new();
                let mut needs_catchup = false;
                let mut superseded_not_ready = false;

                if next.default_binding.provider_id == provider_id {
                    apply_init_result_to_binding(
                        None,
                        &mut next.default_binding,
                        result,
                        ready_emitted_during_init,
                        error_emitted_during_init,
                        &self.dispatcher,
                        &mut permits,
                    );
                    if result.is_ok()
                        && next.default_binding.provider.requires_static_context()
                        && next.default_binding.status == ProviderStatus::NotReady
                    {
                        superseded_not_ready = true;
                    }
                    let catchup_ready = result.is_ok()
                        || (result
                            .as_ref()
                            .err()
                            .is_some_and(|e| e.code != EvaluationErrorCode::ProviderFatal)
                            && next
                                .default_binding
                                .provider
                                .can_reconcile_after_init_error());
                    if self.reconciles_context
                        && catchup_ready
                        && next.default_binding.needs_reconcile
                        && next
                            .default_binding
                            .provider
                            .supports_context_reconciliation()
                    {
                        needs_catchup = true;
                    }
                }

                for (domain, binding) in &mut next.domain_bindings {
                    if binding.provider_id == provider_id {
                        apply_init_result_to_binding(
                            Some(domain),
                            binding,
                            result,
                            ready_emitted_during_init,
                            error_emitted_during_init,
                            &self.dispatcher,
                            &mut permits,
                        );
                        if result.is_ok()
                            && binding.provider.requires_static_context()
                            && binding.status == ProviderStatus::NotReady
                        {
                            superseded_not_ready = true;
                        }
                        let catchup_ready = result.is_ok()
                            || (result
                                .as_ref()
                                .err()
                                .is_some_and(|e| e.code != EvaluationErrorCode::ProviderFatal)
                                && binding.provider.can_reconcile_after_init_error());
                        if self.reconciles_context
                            && catchup_ready
                            && binding.needs_reconcile
                            && binding.provider.supports_context_reconciliation()
                        {
                            needs_catchup = true;
                        }
                    }
                }

                let next_arc = Arc::new(next);
                self.snapshot.store(Arc::clone(&next_arc));

                let (catchup, immediate_waiters) = self.plan_post_init_catchup(
                    needs_catchup,
                    superseded_not_ready,
                    provider_id,
                    waiters,
                    &next_arc,
                    &state.tracker,
                );

                (permits, immediate_waiters, catchup)
            } else {
                // Provider was replaced before initialization finished; discard stale result.
                (Vec::new(), waiters, None)
            }
        };

        drain_permits(permits);
        for waiter in waiters {
            let _ = waiter.send(result.clone());
        }

        if let Some(plan) = catchup {
            self.spawn_reconcile_driver(
                plan.session_id,
                plan.pass_epoch,
                ContextUpdateBatch::default(),
                &plan.tracker,
                false,
            );
        }
    }

    fn plan_post_init_catchup(
        &self,
        needs_catchup: bool,
        superseded_not_ready: bool,
        provider_id: u64,
        waiters: Vec<oneshot::Sender<Result<(), EvaluationError>>>,
        snapshot: &RegistrySnapshot,
        tracker: &TaskTracker,
    ) -> (
        Option<CatchUpPlan>,
        Vec<oneshot::Sender<Result<(), EvaluationError>>>,
    ) {
        let defer_waiters = superseded_not_ready && self.reconciles_context && !waiters.is_empty();
        if !needs_catchup && !defer_waiters {
            return (None, waiters);
        }
        let mut coord = self
            .reconcile
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match &mut coord.state {
            ReconcileState::Idle => {
                if !needs_catchup {
                    return (None, waiters);
                }
                let session_id = coord.next_session_id;
                coord.next_session_id = coord.next_session_id.wrapping_add(1);
                let pass_epoch = coord.target_epoch;
                let (deferred_init_waiters, immediate) = if defer_waiters {
                    (
                        waiters
                            .into_iter()
                            .map(|tx| DeferredInitWaiter { provider_id, tx })
                            .collect(),
                        Vec::new(),
                    )
                } else {
                    (Vec::new(), waiters)
                };
                coord.state = ReconcileState::Running {
                    session_id,
                    accumulated: ContextUpdateBatch::default(),
                    waiters: Vec::new(),
                    deferred_init_waiters,
                };
                (
                    Some(CatchUpPlan {
                        session_id,
                        pass_epoch,
                        tracker: tracker.clone(),
                    }),
                    immediate,
                )
            }
            ReconcileState::Running {
                accumulated,
                deferred_init_waiters,
                ..
            } => {
                if defer_waiters
                    && (needs_catchup
                        || provider_affected_by_batch(provider_id, snapshot, accumulated))
                {
                    deferred_init_waiters.extend(
                        waiters
                            .into_iter()
                            .map(|tx| DeferredInitWaiter { provider_id, tx }),
                    );
                    (None, Vec::new())
                } else {
                    (None, waiters)
                }
            }
            ReconcileState::RunningDirty {
                accumulated,
                pending,
                deferred_init_waiters,
                ..
            } => {
                if defer_waiters {
                    let mut combined = accumulated.clone();
                    combined.merge_from(pending.clone());
                    if needs_catchup || provider_affected_by_batch(provider_id, snapshot, &combined)
                    {
                        deferred_init_waiters.extend(
                            waiters
                                .into_iter()
                                .map(|tx| DeferredInitWaiter { provider_id, tx }),
                        );
                        return (None, Vec::new());
                    }
                }
                (None, waiters)
            }
        }
    }
}

fn deferred_init_result_for_provider(
    provider_id: u64,
    snapshot: &RegistrySnapshot,
    results_by_provider: &ReconcileResults,
) -> Result<(), EvaluationError> {
    let find_binding = || {
        if snapshot.default_binding.provider_id == provider_id {
            Some(&snapshot.default_binding)
        } else {
            snapshot
                .domain_bindings
                .values()
                .find(|b| b.provider_id == provider_id)
        }
    };

    let mut found_entry = false;
    for ((_, entry_provider_id), entry) in results_by_provider {
        if *entry_provider_id == provider_id {
            found_entry = true;
            if let Err(err) = &entry.result {
                let recovered = err.code != EvaluationErrorCode::ProviderFatal
                    && find_binding().is_some_and(|b| {
                        b.recovery_revision > entry.recovery_revision
                            && b.status == ProviderStatus::Ready
                    });
                if !recovered {
                    return Err(err.clone());
                }
            }
        }
    }
    if found_entry {
        return Ok(());
    }

    if let Some(binding) = find_binding()
        && binding.status == ProviderStatus::Fatal
    {
        let msg = binding
            .provider
            .last_error()
            .unwrap_or_else(|| "provider entered fatal state during catch-up".to_owned());
        return Err(EvaluationError::provider_fatal(msg));
    }
    Ok(())
}

fn provider_affected_by_batch(
    provider_id: u64,
    snapshot: &RegistrySnapshot,
    batch: &ContextUpdateBatch,
) -> bool {
    if snapshot.default_binding.provider_id == provider_id
        && ContextUpdateBatch::target_for_domain(
            None,
            &snapshot.default_binding,
            snapshot,
            batch,
            batch,
        )
        .is_some()
    {
        return true;
    }
    snapshot.domain_bindings.iter().any(|(domain, binding)| {
        binding.provider_id == provider_id
            && ContextUpdateBatch::target_for_domain(Some(domain), binding, snapshot, batch, batch)
                .is_some()
    })
}

/// OF-2.4.2: Resolves whether `provider` is already bound in `snapshot`.
/// If already bound, reuses its `provider_id`, copies its current status, and
/// attaches any waiter to its in-flight initialization instead of re-initializing.
fn resolve_binding_identity(
    state: &mut WriteState,
    snapshot: &RegistrySnapshot,
    provider: &ProviderKind,
    init_context: &EvaluationContext,
    init_target_epoch: u64,
    want_waiter: bool,
) -> ResolvedBindingIdentity {
    let existing_match = if matches!(provider, ProviderKind::NoOp(_)) {
        None
    } else {
        snapshot.find_binding_by_instance(provider).map(|b| {
            (
                b.provider_id,
                b.status,
                b.initialized,
                b.applied_context.clone(),
                b.applied_target_epoch,
                b.needs_reconcile,
                b.snapshot_cleared,
                b.recovery_revision,
            )
        })
    };

    if let Some((
        existing_id,
        existing_status,
        existing_initialized,
        existing_applied_context,
        existing_applied_target_epoch,
        existing_needs_reconcile,
        existing_snapshot_cleared,
        existing_recovery_revision,
    )) = existing_match
    {
        let rx = if want_waiter {
            state.in_flight_inits.get_mut(&existing_id).map(|entry| {
                let (tx, rx) = oneshot::channel();
                entry.waiters.push(tx);
                rx
            })
        } else {
            None
        };
        return ResolvedBindingIdentity {
            provider_id: existing_id,
            status: existing_status,
            initialized: existing_initialized,
            applied_context: existing_applied_context,
            applied_target_epoch: existing_applied_target_epoch,
            needs_reconcile: existing_needs_reconcile,
            snapshot_cleared: existing_snapshot_cleared,
            recovery_revision: existing_recovery_revision,
            should_spawn_init: false,
            init_rx: rx,
        };
    }

    let id = state.next_provider_id;
    state.next_provider_id = state.next_provider_id.wrapping_add(1);
    let async_init = provider.has_async_init();
    let status = if async_init {
        ProviderStatus::NotReady
    } else {
        provider
            .initial_status_override()
            .unwrap_or(ProviderStatus::Ready)
    };
    let initialized = !async_init;
    let rx = if async_init {
        let mut waiters = Vec::new();
        let rx = if want_waiter {
            let (tx, rx) = oneshot::channel();
            waiters.push(tx);
            Some(rx)
        } else {
            None
        };
        state.in_flight_inits.insert(
            id,
            InFlightInit {
                waiters,
                ready_emitted: false,
                error_emitted: false,
            },
        );
        rx
    } else {
        None
    };
    ResolvedBindingIdentity {
        provider_id: id,
        status,
        initialized,
        applied_context: init_context.clone(),
        applied_target_epoch: init_target_epoch,
        needs_reconcile: false,
        snapshot_cleared: false,
        recovery_revision: 0,
        should_spawn_init: async_init,
        init_rx: rx,
    }
}

fn schedule_old_provider_shutdown(
    tracker: &TaskTracker,
    old_provider: ProviderKind,
    old_binding_token: Option<u64>,
    shutdown_timeout: Duration,
    want_waiter: bool,
) -> Option<oneshot::Receiver<()>> {
    let provider_name = Arc::clone(old_provider.metadata().name_arc());
    let (sd_tx, sd_rx) = oneshot::channel();
    let tracked_provider = old_provider.clone();
    match tracker.spawn(async move {
        if run_provider_shutdown_isolated(tracked_provider.clone(), shutdown_timeout).await
            && let Some(token) = old_binding_token
        {
            tracked_provider.release_binding(token);
        }
        let _ = sd_tx.send(());
    }) {
        Ok(_handle) => want_waiter.then_some(sd_rx),
        Err(RuntimeError::TrackerClosed) => {
            // Registry shutdown raced with provider replacement and closed the tracker.
            // Fall back to an untracked runtime task so old-provider `shutdown()` is
            // never silently skipped.
            let (fallback_tx, fallback_rx) = oneshot::channel();
            match crate::runtime::tasks::spawn(async move {
                if run_provider_shutdown_isolated(old_provider.clone(), shutdown_timeout).await
                    && let Some(token) = old_binding_token
                {
                    old_provider.release_binding(token);
                }
                let _ = fallback_tx.send(());
            }) {
                Ok(_handle) => want_waiter.then_some(fallback_rx),
                Err(err) => {
                    tracing::error!(
                        provider = provider_name.as_ref(),
                        error = %err,
                        "failed to spawn fallback old provider shutdown task"
                    );
                    None
                }
            }
        }
        Err(err) => {
            tracing::error!(
                provider = provider_name.as_ref(),
                error = %err,
                "failed to spawn old provider shutdown task"
            );
            None
        }
    }
}

/// Runs all provider `shutdown()` hooks concurrently, each in its own panic-isolated,
/// timeout-bounded task so one panicking or hung provider never blocks or skips others.
async fn run_all_provider_shutdowns(
    providers: Vec<ProviderKind>,
    binding_tokens: &[(ProviderKind, u64)],
    shutdown_timeout: Duration,
) {
    let mut handles = Vec::with_capacity(providers.len());
    for provider in providers {
        if !provider.has_async_shutdown() {
            continue;
        }
        let provider_name = Arc::clone(provider.metadata().name_arc());
        let tokens_for_provider: Vec<u64> = binding_tokens
            .iter()
            .filter(|(p, _)| p.same_instance(&provider))
            .map(|(_, token)| *token)
            .collect();
        match crate::runtime::tasks::spawn(async move {
            if run_provider_shutdown_isolated(provider.clone(), shutdown_timeout).await {
                for token in tokens_for_provider {
                    provider.release_binding(token);
                }
            }
        }) {
            Ok(handle) => handles.push(handle),
            Err(err) => {
                tracing::error!(
                    provider = provider_name.as_ref(),
                    error = %err,
                    "failed to spawn supervised provider shutdown task"
                );
            }
        }
    }

    for handle in handles {
        let _ = handle.await;
    }
}

/// Executes a single provider's `shutdown()` inside a spawned task for panic isolation,
/// bounded by `shutdown_timeout`. Returns `true` if `shutdown()` completed cleanly.
async fn run_provider_shutdown_isolated(
    provider: ProviderKind,
    shutdown_timeout: Duration,
) -> bool {
    let provider_name = Arc::clone(provider.metadata().name_arc());
    let mut inner = match crate::runtime::tasks::spawn(async move {
        provider.shutdown().await;
    }) {
        Ok(h) => h,
        Err(err) => {
            tracing::error!(
                provider = provider_name.as_ref(),
                error = %err,
                "failed to spawn isolated provider shutdown task"
            );
            return false;
        }
    };

    match crate::runtime::clock::timeout(shutdown_timeout, &mut inner).await {
        Ok(Ok(())) => true,
        Ok(Err(join_err)) => {
            tracing::error!(
                provider = provider_name.as_ref(),
                is_panic = join_err.is_panic(),
                "openfeature provider shutdown panicked or was aborted"
            );
            false
        }
        Err(_elapsed) => {
            inner.abort();
            let _ = inner.await;
            tracing::error!(
                provider = provider_name.as_ref(),
                timeout_ms = shutdown_timeout.as_millis(),
                "openfeature provider shutdown timed out"
            );
            false
        }
    }
}

async fn run_single_provider_reconcile(
    tracker: &TaskTracker,
    token: &tokio_util::sync::CancellationToken,
    provider: &ProviderKind,
    old_context: &EvaluationContext,
    target_context: &EvaluationContext,
    pass_epoch: u64,
    reconcile_timeout: Duration,
) -> Option<Result<(), EvaluationError>> {
    let provider_clone = provider.clone();
    let old_ctx = old_context.clone();
    let new_ctx = target_context.clone();
    let provider_name = Arc::clone(provider.metadata().name_arc());

    let mut handle = match tracker.spawn(async move {
        provider_clone
            .on_context_changed(old_ctx, new_ctx, pass_epoch)
            .await
    }) {
        Ok(h) => h,
        Err(err) => {
            tracing::error!(
                provider = provider_name.as_ref(),
                error = %err,
                "failed to spawn provider on_context_changed task"
            );
            return Some(Err(EvaluationError::general(format!(
                "cannot run provider context reconciliation: {err}"
            ))));
        }
    };

    let Some(timed_res) = select_cancelled_or(
        token.cancelled(),
        crate::runtime::clock::timeout(reconcile_timeout, &mut handle),
    )
    .await
    else {
        handle.abort();
        let _ = handle.await;
        return None;
    };

    match timed_res {
        Ok(Ok(res)) => Some(res),
        Ok(Err(join_err)) => {
            tracing::error!(
                provider = provider_name.as_ref(),
                is_panic = join_err.is_panic(),
                "openfeature provider on_context_changed panicked or was aborted"
            );
            Some(Err(EvaluationError::general(
                "provider on_context_changed panicked",
            )))
        }
        Err(_elapsed) => {
            handle.abort();
            let _ = handle.await;
            tracing::error!(
                provider = provider_name.as_ref(),
                timeout_ms = reconcile_timeout.as_millis(),
                "openfeature provider on_context_changed timed out"
            );
            Some(Err(EvaluationError::general(
                "provider reconciliation timed out",
            )))
        }
    }
}

fn update_binding_after_intermediate_pass(
    domain: Option<&Arc<str>>,
    binding: &mut ProviderBinding,
    affected: bool,
    pass_epoch: u64,
    reconciled_for_pass: &HashSet<ReconcileKey>,
    results_by_provider: &ReconcileResults,
) -> bool {
    let key = (domain.cloned(), binding.provider_id);
    if reconciled_for_pass.contains(&key) {
        if binding.status == ProviderStatus::Fatal {
            let mut mutated = false;
            if binding.needs_reconcile {
                binding.needs_reconcile = false;
                mutated = true;
            }
            if binding.snapshot_cleared {
                binding.snapshot_cleared = false;
                mutated = true;
            }
            return mutated;
        }
        if let Some(entry) = results_by_provider.get(&key) {
            match &entry.result {
                Ok(()) => {
                    let superseded = binding
                        .provider
                        .is_registry_epoch_superseded(entry.target_epoch);
                    let live_status = binding.provider.live_status();
                    let snapshot_unsatisfied = binding.snapshot_cleared
                        && (live_status == Some(ProviderStatus::NotReady)
                            || !binding.provider.has_live_snapshot());
                    if superseded || snapshot_unsatisfied {
                        // This intermediate pass was superseded before or during fetch (for
                        // example returning an early `Ok(())` at `registry_epoch <
                        // registry_target_epoch`) or left a cleared snapshot empty. Do NOT
                        // record `entry.target_context` as applied or clear `snapshot_cleared`;
                        // keep `needs_reconcile = true` so the pending pass must reconcile it.
                        if !binding.needs_reconcile {
                            binding.needs_reconcile = true;
                            return true;
                        }
                        return false;
                    }
                    binding.applied_context = entry.target_context.clone();
                    binding.applied_target_epoch =
                        binding.applied_target_epoch.max(entry.target_epoch);
                    binding.needs_reconcile = false;
                    if matches!(live_status, None | Some(ProviderStatus::Ready))
                        && binding.provider.has_live_snapshot()
                    {
                        binding.snapshot_cleared = false;
                    }
                    return true;
                }
                Err(err)
                    if err.code != EvaluationErrorCode::ProviderFatal
                        && binding.recovery_revision > entry.recovery_revision
                        && binding.status == ProviderStatus::Ready =>
                {
                    let superseded = binding
                        .provider
                        .is_registry_epoch_superseded(entry.target_epoch);
                    let snapshot_unsatisfied =
                        binding.snapshot_cleared && !binding.provider.has_live_snapshot();
                    if superseded || snapshot_unsatisfied {
                        if !binding.needs_reconcile {
                            binding.needs_reconcile = true;
                            return true;
                        }
                        return false;
                    }
                    // A live background `Ready` recovery superseded this earlier
                    // non-fatal failure; preserve the recovered state and context.
                    binding.applied_context = entry.target_context.clone();
                    binding.applied_target_epoch =
                        binding.applied_target_epoch.max(entry.target_epoch);
                    binding.needs_reconcile = false;
                    binding.snapshot_cleared = false;
                    return true;
                }
                Err(_) => {}
            }
        }
        // Failed provider keeps its prior `applied_context` so the next pass passes
        // the true last-applied context (Opus SF2).
        return false;
    }

    if affected
        && binding.status != ProviderStatus::Fatal
        && binding.provider.supports_context_reconciliation()
        && !binding.needs_reconcile
        && !(binding.provider.requires_static_context()
            && binding.applied_target_epoch >= pass_epoch
            && !binding.snapshot_cleared)
    {
        binding.needs_reconcile = true;
        return true;
    }

    false
}

fn apply_init_result_to_binding(
    domain: Option<&Arc<str>>,
    binding: &mut ProviderBinding,
    result: &Result<(), EvaluationError>,
    ready_emitted_during_init: bool,
    error_emitted_during_init: bool,
    dispatcher: &Arc<EventDispatcher>,
    permits: &mut Vec<DrainPermit>,
) {
    let provider_name = Arc::clone(binding.provider.metadata().name_arc());
    match result {
        Ok(()) => {
            binding.initialized = true;
            if binding.provider.requires_static_context()
                && binding.provider.live_status() == Some(ProviderStatus::NotReady)
            {
                // Initial fetch was superseded by a newer context target before
                // publishing the obsolete identity's snapshot: remain `NotReady`,
                // mark `needs_reconcile` so catch-up is guaranteed even if the
                // superseding batch settled or coalesced back to the prior context,
                // and suppress `ProviderEvent::Ready` until catch-up loads the
                // committed target context.
                binding.status = ProviderStatus::NotReady;
                binding.needs_reconcile = true;
                dispatcher.set_status_silent(
                    domain.cloned(),
                    provider_name,
                    ProviderStatus::NotReady,
                );
                return;
            }
            if binding.provider.has_live_snapshot() {
                binding.snapshot_cleared = false;
            }
            let already_ready =
                ready_emitted_during_init || binding.status == ProviderStatus::Ready;
            if already_ready {
                if binding.status == ProviderStatus::NotReady {
                    binding.status = ProviderStatus::Ready;
                }
                // Provider already emitted Ready during initialize; avoid duplicate emission
                // while preserving any recorded sticky message.
                dispatcher.set_status_silent_with_fallback(
                    domain.cloned(),
                    provider_name,
                    binding.status,
                    None,
                    None,
                );
            } else {
                binding.status = ProviderStatus::Ready;
                let details = EventDetails::new(provider_name).with_domain(domain.cloned());
                permits.push(dispatcher.enqueue_transition(
                    domain,
                    Some(ProviderStatus::Ready),
                    ProviderEvent::Ready,
                    details,
                ));
            }
        }
        Err(err) => {
            binding.initialized = false;
            let new_status = if err.code == EvaluationErrorCode::ProviderFatal {
                binding.snapshot_cleared = false;
                ProviderStatus::Fatal
            } else {
                ProviderStatus::Error
            };
            let already_errored = error_emitted_during_init && binding.status == new_status;
            binding.status = new_status;
            if already_errored {
                // Provider already emitted matching Error/Fatal during initialize; avoid duplicate
                // emission while preserving its original sticky error_code and message.
                dispatcher.set_status_silent_with_fallback(
                    domain.cloned(),
                    provider_name,
                    new_status,
                    Some(err.code),
                    err.message.clone(),
                );
            } else {
                let mut details = EventDetails::new(provider_name)
                    .with_domain(domain.cloned())
                    .with_error_code(err.code);
                details.message.clone_from(&err.message);
                permits.push(dispatcher.enqueue_transition(
                    domain,
                    Some(new_status),
                    ProviderEvent::Error,
                    details,
                ));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_reconcile_result_to_binding(
    domain: Option<&Arc<str>>,
    binding: &mut ProviderBinding,
    affected: bool,
    settled_epoch: u64,
    results_by_provider: &ReconcileResults,
    dispatcher: &Arc<EventDispatcher>,
    permits: &mut Vec<DrainPermit>,
) {
    let key = (domain.cloned(), binding.provider_id);
    let Some(entry) = results_by_provider.get(&key) else {
        // Provider was not reconciled in this cycle (e.g. still `NotReady` initializing
        // or temporarily `NotReady`); mark `needs_reconcile` if its domain was affected
        // and it is not already initializing for `settled_epoch`, so catch-up runs once
        // it finishes initializing.
        if binding.status != ProviderStatus::Reconciling
            && binding.status != ProviderStatus::Fatal
            && affected
            && (!binding.initialized || binding.status == ProviderStatus::NotReady)
            && binding.provider.supports_context_reconciliation()
            && !(binding.provider.requires_static_context()
                && binding.applied_target_epoch >= settled_epoch
                && !binding.snapshot_cleared)
        {
            binding.needs_reconcile = true;
        }
        return;
    };

    binding.needs_reconcile = false;

    if binding.status == ProviderStatus::Fatal {
        // Fatal is terminal: never promote back to Ready, downgrade to Error,
        // or emit ContextChanged after a provider entered Fatal mid-reconciliation.
        binding.snapshot_cleared = false;
        return;
    }

    let target_ctx = &entry.target_context;
    let recorded_recovery_revision = entry.recovery_revision;
    let provider_name = Arc::clone(binding.provider.metadata().name_arc());
    match &entry.result {
        Ok(()) => {
            binding.initialized = true;
            binding.applied_context = target_ctx.clone();
            binding.applied_target_epoch = binding.applied_target_epoch.max(entry.target_epoch);
            apply_reconcile_ok_to_binding(domain, binding, provider_name, dispatcher, permits);
        }
        Err(err) => {
            if err.code != EvaluationErrorCode::ProviderFatal
                && binding.recovery_revision > recorded_recovery_revision
                && binding.status == ProviderStatus::Ready
            {
                // A live background `Ready` recovery superseded this earlier
                // non-fatal reconciliation failure while other providers in the
                // batch were still finishing; preserve `Ready` without overwriting
                // it back to `Error` or emitting a stale `Error` event.
                binding.applied_context = target_ctx.clone();
                binding.applied_target_epoch = binding.applied_target_epoch.max(entry.target_epoch);
                if binding.provider.has_live_snapshot() {
                    binding.snapshot_cleared = false;
                }
                return;
            }
            // Keep `binding.applied_context` unchanged on failure so subsequent
            // reconciliations pass the last-applied context as `old_context`.
            let live_status = binding.provider.live_status();
            if err.code == EvaluationErrorCode::ProviderFatal
                || live_status == Some(ProviderStatus::Fatal)
            {
                binding.status = ProviderStatus::Fatal;
                binding.snapshot_cleared = false;
                let mut details = EventDetails::new(provider_name)
                    .with_domain(domain.cloned())
                    .with_error_code(EvaluationErrorCode::ProviderFatal);
                details.message.clone_from(&err.message);
                permits.push(dispatcher.enqueue_transition(
                    domain,
                    Some(ProviderStatus::Fatal),
                    ProviderEvent::Error,
                    details,
                ));
            } else if live_status == Some(ProviderStatus::Stale) {
                // Provider retained its cached snapshot (e.g. same-identity
                // update under ClearOnIdentityChange or AlwaysKeep) and entered
                // `Stale`; align the registry binding and emit `Stale` once
                // instead of a conflicting `Error` event.
                binding.status = ProviderStatus::Stale;
                let mut details = EventDetails::new(provider_name).with_domain(domain.cloned());
                details.message.clone_from(&err.message);
                permits.push(dispatcher.enqueue_transition(
                    domain,
                    Some(ProviderStatus::Stale),
                    ProviderEvent::Stale,
                    details,
                ));
            } else {
                binding.status = ProviderStatus::Error;
                let mut details = EventDetails::new(provider_name)
                    .with_domain(domain.cloned())
                    .with_error_code(err.code);
                details.message.clone_from(&err.message);
                permits.push(dispatcher.enqueue_transition(
                    domain,
                    Some(ProviderStatus::Error),
                    ProviderEvent::Error,
                    details,
                ));
            }
        }
    }
}

fn apply_reconcile_ok_to_binding(
    domain: Option<&Arc<str>>,
    binding: &mut ProviderBinding,
    provider_name: Arc<str>,
    dispatcher: &Arc<EventDispatcher>,
    permits: &mut Vec<DrainPermit>,
) {
    match binding.provider.live_status() {
        None | Some(ProviderStatus::Ready) => {
            if binding.provider.has_live_snapshot() {
                binding.snapshot_cleared = false;
            }
            binding.status = ProviderStatus::Ready;
            let details = EventDetails::new(provider_name).with_domain(domain.cloned());
            permits.push(dispatcher.enqueue_transition(
                domain,
                Some(ProviderStatus::Ready),
                ProviderEvent::ContextChanged,
                details,
            ));
        }
        Some(ProviderStatus::Reconciling) => {
            // A concurrent `resume()` fetch is still in flight; keep both the
            // binding and `EventDispatcher` at `Reconciling` without emitting
            // `ContextChanged` so the completing fetch emits `Ready`, `Error`,
            // or `Stale` through the provider sink.
            binding.status = ProviderStatus::Reconciling;
            dispatcher.set_status_silent(
                domain.cloned(),
                provider_name,
                ProviderStatus::Reconciling,
            );
        }
        Some(ProviderStatus::Stale) => {
            // Reconciliation settled while network work was deferred (for example
            // `FlagshipClientProvider::pause()`); preserve `Stale` instead of
            // overwriting the binding status back to `Ready`.
            if binding.provider.has_live_snapshot() {
                binding.snapshot_cleared = false;
            }
            let already_stale = binding.status == ProviderStatus::Stale;
            binding.status = ProviderStatus::Stale;
            let details =
                EventDetails::new(Arc::clone(&provider_name)).with_domain(domain.cloned());
            permits.push(dispatcher.enqueue_transition(
                domain,
                (!already_stale).then_some(ProviderStatus::Stale),
                ProviderEvent::ContextChanged,
                details,
            ));
            if !already_stale {
                let stale_details = EventDetails::new(provider_name).with_domain(domain.cloned());
                permits.push(dispatcher.enqueue_transition(
                    domain,
                    Some(ProviderStatus::Stale),
                    ProviderEvent::Stale,
                    stale_details,
                ));
            }
        }
        Some(ProviderStatus::NotReady) => {
            // Reconciliation settled while paused with a cleared snapshot (e.g.
            // identity change under `ReconcileSnapshotPolicy::ClearOnIdentityChange`);
            // preserve `NotReady` until `resume()` loads the new identity's snapshot.
            // Keep `binding.snapshot_cleared` intact while the snapshot remains empty.
            // Update the dispatcher status silently without emitting `ContextChanged`
            // (which OpenFeature treats as `Ready`) so later `Reconciling` subscribers
            // never receive a bogus sticky `Reconciling` replay.
            binding.status = ProviderStatus::NotReady;
            dispatcher.set_status_silent(domain.cloned(), provider_name, ProviderStatus::NotReady);
        }
        Some(ProviderStatus::Error) => {
            // Reconciliation settled while paused after a prior cleared-snapshot
            // failure (e.g. identity clear -> failed fetch -> pause() -> set_context());
            // keep `Error` in both the binding and dispatcher instead of promoting
            // an empty snapshot to `Ready`, emitting `ProviderEvent::Error` when
            // leaving `Reconciling` so live subscribers never remain stuck in
            // `Reconciling`, while preserving error code and message for sticky
            // `Error` replays.
            let was_error = binding.status == ProviderStatus::Error;
            binding.status = ProviderStatus::Error;
            if was_error {
                dispatcher.set_status_silent_with_fallback(
                    domain.cloned(),
                    provider_name,
                    ProviderStatus::Error,
                    Some(EvaluationErrorCode::General),
                    binding.provider.last_error(),
                );
            } else {
                let mut details = EventDetails::new(provider_name)
                    .with_domain(domain.cloned())
                    .with_error_code(EvaluationErrorCode::General);
                details.message = binding.provider.last_error();
                permits.push(dispatcher.enqueue_transition(
                    domain,
                    Some(ProviderStatus::Error),
                    ProviderEvent::Error,
                    details,
                ));
            }
        }
        Some(ProviderStatus::Fatal) => {
            binding.snapshot_cleared = false;
            binding.status = ProviderStatus::Fatal;
            dispatcher.set_status_silent_with_fallback(
                domain.cloned(),
                provider_name,
                ProviderStatus::Fatal,
                Some(EvaluationErrorCode::ProviderFatal),
                binding.provider.last_error(),
            );
        }
    }
}

impl EventDispatcher {
    pub(crate) const fn enqueue_transition_noop(&self) -> DrainPermit {
        let _ = self;
        DrainPermit::noop()
    }
}
