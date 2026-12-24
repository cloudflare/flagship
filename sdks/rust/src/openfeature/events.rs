//! OpenFeature v0.9.0 provider status, events, single-queue draining [`EventDispatcher`],
//! RAII [`Subscription`], and async [`EventStream`].

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::eval::Value;
use tokio::sync::mpsc;

use super::error::EvaluationErrorCode;

/// Maximum number of buffered events per [`EventStream`] before newer events
/// are dropped and counted via [`EventStream::lagged_count`].
pub const EVENT_STREAM_CAPACITY: usize = 256;

/// Globally unique identifier for a registered provider event sink.
///
/// Allocated from a process-wide atomic counter so independent [`super::api::OpenFeature`]
/// and [`super::api::StaticOpenFeature`] instances sharing an `Arc<InMemoryProvider>`
/// never collide on sink IDs when detaching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct SinkId(u64);

static NEXT_SINK_ID: AtomicU64 = AtomicU64::new(1);

impl SinkId {
    fn next() -> Self {
        Self(NEXT_SINK_ID.fetch_add(1, Ordering::Relaxed))
    }
}

/// Callback type registered by a [`super::registry::ProviderRegistry`] onto a
/// provider's [`ProviderEventEmitter`].
pub(crate) type EventSinkFn =
    Arc<dyn Fn(Option<ProviderStatus>, Option<ProviderEvent>, EventDetails) + Send + Sync>;

struct ProviderEventSink {
    id: SinkId,
    callback: EventSinkFn,
}

/// Reusable thread-safe event-sink registry embedded by OpenFeature providers
/// to forward lifecycle status changes and configuration updates to bound
/// registries without duplicating mutex/sink plumbing.
#[derive(Default)]
pub(crate) struct ProviderEventEmitter {
    sinks: Mutex<Vec<ProviderEventSink>>,
}

impl fmt::Debug for ProviderEventEmitter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let len = self
            .sinks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        f.debug_struct("ProviderEventEmitter")
            .field("sinks_len", &len)
            .finish()
    }
}

impl ProviderEventEmitter {
    pub(crate) const fn new() -> Self {
        Self {
            sinks: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn attach(&self, callback: EventSinkFn) -> SinkId {
        let id = SinkId::next();
        let mut guard = self.sinks.lock().unwrap_or_else(PoisonError::into_inner);
        guard.push(ProviderEventSink { id, callback });
        id
    }

    pub(crate) fn detach(&self, id: SinkId) {
        let removed = {
            let mut guard = self.sinks.lock().unwrap_or_else(PoisonError::into_inner);
            guard
                .iter()
                .position(|sink| sink.id == id)
                .map(|pos| guard.remove(pos))
        };
        drop(removed);
    }

    pub(crate) fn emit(
        &self,
        new_status: Option<ProviderStatus>,
        event: Option<ProviderEvent>,
        details: &EventDetails,
    ) {
        let sinks: Vec<EventSinkFn> = {
            let guard = self.sinks.lock().unwrap_or_else(PoisonError::into_inner);
            guard.iter().map(|s| Arc::clone(&s.callback)).collect()
        };
        for sink in sinks {
            if catch_unwind(AssertUnwindSafe(|| {
                sink(new_status, event, details.clone());
            }))
            .is_err()
            {
                tracing::error!(
                    provider = details.provider_name.as_ref(),
                    event = ?event,
                    "provider event sink panicked; continuing delivery"
                );
            }
        }
    }
}

/// Lifecycle readiness state of an OpenFeature provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum ProviderStatus {
    /// The provider has not been initialized yet.
    #[default]
    NotReady,
    /// The provider is initialized and ready to evaluate flags.
    Ready,
    /// The provider encountered a recoverable error.
    Error,
    /// The provider is operating on potentially stale cached flag data.
    Stale,
    /// The provider is actively reconciling an updated evaluation context.
    Reconciling,
    /// The provider has entered an irrecoverable fatal error state.
    Fatal,
}

impl ProviderStatus {
    /// Returns the canonical OpenFeature wire string representation.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::NotReady => "NOT_READY",
            Self::Ready => "READY",
            Self::Error => "ERROR",
            Self::Stale => "STALE",
            Self::Reconciling => "RECONCILING",
            Self::Fatal => "FATAL",
        }
    }
}

impl fmt::Display for ProviderStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Events emitted by OpenFeature providers during their lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ProviderEvent {
    /// The provider transitioned to [`ProviderStatus::Ready`].
    Ready,
    /// The provider encountered an error or fatal state.
    Error,
    /// One or more flag configurations changed.
    ConfigurationChanged,
    /// The provider's cached configuration became stale.
    Stale,
    /// The provider began reconciling a new static evaluation context.
    Reconciling,
    /// The provider finished reconciling a new static evaluation context.
    ContextChanged,
}

impl ProviderEvent {
    /// Returns the canonical OpenFeature wire string representation.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Ready => "PROVIDER_READY",
            Self::Error => "PROVIDER_ERROR",
            Self::ConfigurationChanged => "PROVIDER_CONFIGURATION_CHANGED",
            Self::Stale => "PROVIDER_STALE",
            Self::Reconciling => "PROVIDER_RECONCILING",
            Self::ContextChanged => "PROVIDER_CONTEXT_CHANGED",
        }
    }
}

impl fmt::Display for ProviderEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Payload delivered to event handlers and [`EventStream`] consumers.
#[derive(Debug, Clone, PartialEq)]
pub struct EventDetails {
    /// Name of the provider that emitted the event.
    pub provider_name: Arc<str>,
    /// Optional domain name to which the provider is bound.
    pub domain: Option<Arc<str>>,
    /// Optional diagnostic message describing the event.
    pub message: Option<String>,
    /// Flag keys affected by a configuration change, if known.
    pub flags_changed: Vec<String>,
    /// Optional error code associated with an error event.
    pub error_code: Option<EvaluationErrorCode>,
    /// Arbitrary metadata attached to the event.
    pub event_metadata: BTreeMap<String, Value>,
}

impl EventDetails {
    /// Creates an [`EventDetails`] for `provider_name`.
    #[must_use]
    pub fn new(provider_name: impl Into<Arc<str>>) -> Self {
        Self {
            provider_name: provider_name.into(),
            domain: None,
            message: None,
            flags_changed: Vec::new(),
            error_code: None,
            event_metadata: BTreeMap::new(),
        }
    }

    /// Sets the domain associated with this event.
    #[must_use]
    pub fn with_domain(mut self, domain: Option<Arc<str>>) -> Self {
        self.domain = domain;
        self
    }

    /// Sets an optional diagnostic message.
    #[must_use]
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    /// Sets the list of changed flag keys.
    #[must_use]
    pub fn with_flags_changed(mut self, flags_changed: Vec<String>) -> Self {
        self.flags_changed = flags_changed;
        self
    }

    /// Sets the associated [`EvaluationErrorCode`].
    #[must_use]
    pub const fn with_error_code(mut self, error_code: EvaluationErrorCode) -> Self {
        self.error_code = Some(error_code);
        self
    }

    /// Inserts a key-value entry into `event_metadata`.
    #[must_use]
    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.event_metadata.insert(key.into(), value.into());
        self
    }
}

/// Callback type accepted by synchronous event subscriptions.
pub type EventHandler = Arc<dyn Fn(&EventDetails) + Send + Sync + 'static>;

/// Visibility scope of a registered event handler.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum HandlerScope {
    /// API-level handler: observes events from all providers; sticky replay checks the default provider.
    Api,
    /// Client-level handler bound to an optional domain (falls back to default if domain has no dedicated provider).
    Client(Option<Arc<str>>),
}

#[derive(Clone)]
struct StatusRecord {
    status: ProviderStatus,
    provider_name: Arc<str>,
    last_error_code: Option<EvaluationErrorCode>,
    last_message: Option<String>,
}

struct HandlerEntry {
    id: u64,
    scope: HandlerScope,
    event: ProviderEvent,
    callback: EventHandler,
}

struct QueuedDelivery {
    handler_id: u64,
    details: Arc<EventDetails>,
}

struct DispatcherState {
    statuses: HashMap<Option<Arc<str>>, StatusRecord>,
    next_id: u64,
    handlers: Vec<HandlerEntry>,
    queue: VecDeque<QueuedDelivery>,
    draining: bool,
}

/// RAII guard token indicating the caller claimed the single-drainer slot and
/// must call [`DrainPermit::drain`] after releasing any external locks.
///
/// If dropped without calling [`DrainPermit::drain`] (for example during stack
/// unwinding after a panic), the [`Drop`] implementation clears `draining = false`
/// so future event deliveries are never permanently wedged.
#[must_use = "must call DrainPermit::drain after releasing external locks"]
pub(crate) struct DrainPermit {
    dispatcher: Option<Arc<EventDispatcher>>,
}

impl DrainPermit {
    pub(crate) const fn noop() -> Self {
        Self { dispatcher: None }
    }

    /// Consumes this permit and drains all queued event deliveries outside any
    /// external locks if this permit claimed the single-drainer slot.
    pub(crate) fn drain(mut self) {
        if let Some(dispatcher) = self.dispatcher.take() {
            dispatcher.drain();
        }
    }
}

impl Drop for DrainPermit {
    fn drop(&mut self) {
        if let Some(dispatcher) = self.dispatcher.take() {
            let mut guard = dispatcher
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.draining = false;
        }
    }
}

/// Deferred drop handle returned by [`EventDispatcher::reset_all`] so cleared
/// event handlers and queued deliveries are dropped strictly outside all locks.
#[must_use = "drop outside any external locks"]
pub(crate) struct DispatcherResetCleanup {
    _handlers: Vec<HandlerEntry>,
    _queue: VecDeque<QueuedDelivery>,
}

/// Thread-safe, re-entrant, single-queue draining event dispatcher.
///
/// Guarantees:
/// - Status transitions and event enqueues happen atomically under one short mutex.
/// - Handler registration and immediate sticky replay (`Ready`/`Error`/`Fatal`/`Stale`/`Reconciling`)
///   happen atomically under the same mutex.
/// - Callbacks are NEVER invoked while holding the mutex, preventing deadlocks when handlers
///   register new handlers, drop their own [`Subscription`], or inspect provider status.
/// - Panics in user handlers are caught and logged without aborting subsequent handlers.
pub struct EventDispatcher {
    state: Mutex<DispatcherState>,
}

impl fmt::Debug for EventDispatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("EventDispatcher")
            .field("handlers_len", &guard.handlers.len())
            .field("queue_len", &guard.queue.len())
            .field("draining", &guard.draining)
            .finish()
    }
}

impl EventDispatcher {
    /// Creates a new [`EventDispatcher`] with the initial default provider status.
    #[must_use]
    pub fn new(initial_provider_name: Arc<str>, initial_status: ProviderStatus) -> Self {
        let mut statuses = HashMap::new();
        statuses.insert(
            None,
            StatusRecord {
                status: initial_status,
                provider_name: initial_provider_name,
                last_error_code: None,
                last_message: None,
            },
        );
        Self {
            state: Mutex::new(DispatcherState {
                statuses,
                next_id: 1,
                handlers: Vec::new(),
                queue: VecDeque::new(),
                draining: false,
            }),
        }
    }

    /// Updates a domain's recorded provider status without emitting an event
    /// (for example when resetting to `NotReady` before async initialization begins).
    pub(crate) fn set_status_silent(
        &self,
        domain: Option<Arc<str>>,
        provider_name: Arc<str>,
        status: ProviderStatus,
    ) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.statuses.insert(
            domain,
            StatusRecord {
                status,
                provider_name,
                last_error_code: None,
                last_message: None,
            },
        );
    }

    /// Updates a domain's recorded provider status without emitting an event,
    /// preserving any existing sticky `last_error_code` and `last_message` when
    /// the recorded provider name and status already match (used when suppressing
    /// duplicate `Ready`/`Error` emissions at the end of `initialize`).
    pub(crate) fn set_status_silent_with_fallback(
        &self,
        domain: Option<Arc<str>>,
        provider_name: Arc<str>,
        status: ProviderStatus,
        fallback_error_code: Option<EvaluationErrorCode>,
        fallback_message: Option<String>,
    ) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = guard.statuses.get_mut(&domain)
            && existing.status == status
            && existing.provider_name == provider_name
        {
            if existing.last_error_code.is_none() {
                existing.last_error_code = fallback_error_code;
            }
            if existing.last_message.is_none() {
                existing.last_message = fallback_message;
            }
            return;
        }
        guard.statuses.insert(
            domain,
            StatusRecord {
                status,
                provider_name,
                last_error_code: fallback_error_code,
                last_message: fallback_message,
            },
        );
    }

    /// Resets all statuses, clears all registered handlers, and discards all
    /// queued deliveries (used during API `shutdown` per OpenFeature §1.6.2).
    ///
    /// Returns a [`DispatcherResetCleanup`] handle that MUST be dropped after
    /// releasing any outer locks so dropping handler closures (which may own
    /// [`Subscription`]s or call back into the API) can never deadlock.
    pub(crate) fn reset_all(
        &self,
        default_name: Arc<str>,
        default_status: ProviderStatus,
    ) -> DispatcherResetCleanup {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.statuses.clear();
        guard.statuses.insert(
            None,
            StatusRecord {
                status: default_status,
                provider_name: default_name,
                last_error_code: None,
                last_message: None,
            },
        );
        let handlers = std::mem::take(&mut guard.handlers);
        let queue = std::mem::take(&mut guard.queue);
        DispatcherResetCleanup {
            _handlers: handlers,
            _queue: queue,
        }
    }

    /// Atomically updates status (if `new_status` is `Some`) and enqueues matching
    /// handler deliveries, returning an RAII [`DrainPermit`].
    ///
    /// Callers MUST drop any outer locks before calling [`DrainPermit::drain`].
    pub(crate) fn enqueue_transition(
        self: &Arc<Self>,
        domain: Option<&Arc<str>>,
        new_status: Option<ProviderStatus>,
        event: ProviderEvent,
        details: EventDetails,
    ) -> DrainPermit {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);

        if let Some(status) = new_status {
            guard.statuses.insert(
                domain.cloned(),
                StatusRecord {
                    status,
                    provider_name: Arc::clone(&details.provider_name),
                    last_error_code: details.error_code,
                    last_message: details.message.clone(),
                },
            );
        }

        let details = Arc::new(details);
        let matching_ids: Vec<u64> = guard
            .handlers
            .iter()
            .filter(|entry| {
                entry.event == event && scope_matches_domain(&entry.scope, domain, &guard.statuses)
            })
            .map(|entry| entry.id)
            .collect();

        for handler_id in matching_ids {
            guard.queue.push_back(QueuedDelivery {
                handler_id,
                details: Arc::clone(&details),
            });
        }

        let dispatcher = if !guard.draining && !guard.queue.is_empty() {
            guard.draining = true;
            Some(Arc::clone(self))
        } else {
            None
        };

        DrainPermit { dispatcher }
    }

    /// Registers a handler atomically with sticky replay for the current provider status,
    /// drains if this call claimed the drain slot, and returns an RAII [`Subscription`].
    pub(crate) fn subscribe(
        self: &Arc<Self>,
        scope: HandlerScope,
        event: ProviderEvent,
        callback: EventHandler,
    ) -> Subscription {
        let (handler_id, permit) = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let id = guard.next_id;
            guard.next_id = guard.next_id.wrapping_add(1);

            let effective_domain = match &scope {
                HandlerScope::Client(Some(d))
                    if guard.statuses.contains_key(&Some(Arc::clone(d))) =>
                {
                    Some(Arc::clone(d))
                }
                HandlerScope::Api | HandlerScope::Client(_) => None,
            };

            let replay_details = guard
                .statuses
                .get(&effective_domain)
                .and_then(|rec| sticky_replay_details(rec, event, effective_domain.clone()));

            guard.handlers.push(HandlerEntry {
                id,
                scope,
                event,
                callback,
            });

            if let Some(details) = replay_details {
                guard.queue.push_back(QueuedDelivery {
                    handler_id: id,
                    details: Arc::new(details),
                });
            }

            let dispatcher = if !guard.draining && !guard.queue.is_empty() {
                guard.draining = true;
                Some(Arc::clone(self))
            } else {
                None
            };

            (id, DrainPermit { dispatcher })
        };

        permit.drain();

        Subscription {
            dispatcher: Arc::clone(self),
            handler_id,
            active: true,
        }
    }

    /// Creates an async [`EventStream`] backed by a bounded MPSC channel of
    /// capacity [`EVENT_STREAM_CAPACITY`].
    ///
    /// When the buffer is full (for example on an unpolled stream), newest
    /// events are dropped without blocking the dispatcher and counted via
    /// [`EventStream::lagged_count`].
    pub(crate) fn subscribe_stream(
        self: &Arc<Self>,
        scope: HandlerScope,
        event: ProviderEvent,
    ) -> EventStream {
        let (tx, rx) = mpsc::channel(EVENT_STREAM_CAPACITY);
        let lagged = Arc::new(AtomicU64::new(0));
        let lagged_cb = Arc::clone(&lagged);
        let subscription = self.subscribe(
            scope,
            event,
            Arc::new(
                move |details: &EventDetails| match tx.try_send(details.clone()) {
                    Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        lagged_cb.fetch_add(1, Ordering::Relaxed);
                    }
                },
            ),
        );
        EventStream {
            _subscription: subscription,
            rx,
            lagged,
        }
    }

    /// Unregisters the handler identified by `handler_id`.
    ///
    /// Extracts the removed handler under the mutex and drops it AFTER releasing
    /// the mutex guard so a handler closure owning another [`Subscription`] on
    /// this dispatcher can never deadlock on drop.
    pub(crate) fn unsubscribe(&self, handler_id: u64) {
        let removed = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard
                .handlers
                .iter()
                .position(|entry| entry.id == handler_id)
                .map(|pos| guard.handlers.remove(pos))
        };
        drop(removed);
    }

    /// Drains all queued event deliveries FIFO outside the dispatcher lock.
    ///
    /// Called by [`DrainPermit::drain`] when the caller owns the single-drainer slot.
    fn drain(&self) {
        struct DrainResetGuard<'a> {
            state: &'a Mutex<DispatcherState>,
            done: bool,
        }

        impl Drop for DrainResetGuard<'_> {
            fn drop(&mut self) {
                if !self.done {
                    let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                    guard.draining = false;
                }
            }
        }

        let mut reset_guard = DrainResetGuard {
            state: &self.state,
            done: false,
        };

        loop {
            let next_item = {
                let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                loop {
                    let Some(delivery) = guard.queue.pop_front() else {
                        guard.draining = false;
                        reset_guard.done = true;
                        return;
                    };
                    if let Some(entry) = guard
                        .handlers
                        .iter()
                        .find(|entry| entry.id == delivery.handler_id)
                    {
                        break Some((Arc::clone(&entry.callback), delivery.details));
                    }
                    // Handler was unsubscribed before delivery; skip and continue draining.
                }
            };

            if let Some((callback, details)) = next_item {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    callback(&details);
                }));
                if result.is_err() {
                    tracing::error!(
                        provider = details.provider_name.as_ref(),
                        domain = details.domain.as_deref().unwrap_or(""),
                        "openfeature event handler panicked; continuing delivery"
                    );
                }
            }
        }
    }
}

fn scope_matches_domain(
    scope: &HandlerScope,
    event_domain: Option<&Arc<str>>,
    statuses: &HashMap<Option<Arc<str>>, StatusRecord>,
) -> bool {
    match scope {
        HandlerScope::Api => true,
        HandlerScope::Client(None) => event_domain.is_none(),
        HandlerScope::Client(Some(client_domain)) => {
            if statuses.contains_key(&Some(Arc::clone(client_domain))) {
                event_domain == Some(client_domain)
            } else {
                event_domain.is_none()
            }
        }
    }
}

fn sticky_replay_details(
    record: &StatusRecord,
    requested_event: ProviderEvent,
    domain: Option<Arc<str>>,
) -> Option<EventDetails> {
    let matches = matches!(
        (record.status, requested_event),
        (ProviderStatus::Ready, ProviderEvent::Ready)
            | (
                ProviderStatus::Error | ProviderStatus::Fatal,
                ProviderEvent::Error
            )
            | (ProviderStatus::Stale, ProviderEvent::Stale)
            | (ProviderStatus::Reconciling, ProviderEvent::Reconciling)
    );

    if !matches {
        return None;
    }

    let mut details = EventDetails::new(Arc::clone(&record.provider_name)).with_domain(domain);
    if record.status == ProviderStatus::Fatal {
        details.error_code = Some(
            record
                .last_error_code
                .unwrap_or(EvaluationErrorCode::ProviderFatal),
        );
    } else if record.status == ProviderStatus::Error {
        details.error_code = record.last_error_code;
    }
    details.message.clone_from(&record.last_message);
    Some(details)
}

/// RAII handle representing a registered OpenFeature event handler.
///
/// Dropping this handle immediately unregisters the handler. Safe to drop inside
/// the handler's own callback.
#[must_use = "dropping a Subscription immediately unregisters the event handler"]
pub struct Subscription {
    dispatcher: Arc<EventDispatcher>,
    handler_id: u64,
    active: bool,
}

impl fmt::Debug for Subscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Subscription")
            .field("handler_id", &self.handler_id)
            .field("active", &self.active)
            .finish_non_exhaustive()
    }
}

impl Subscription {
    /// Explicitly unregisters the event handler and consumes this subscription.
    pub fn unsubscribe(mut self) {
        if self.active {
            self.active = false;
            self.dispatcher.unsubscribe(self.handler_id);
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            self.dispatcher.unsubscribe(self.handler_id);
        }
    }
}

/// Async stream of [`EventDetails`] for a subscribed [`ProviderEvent`].
///
/// Backed by a bounded channel of capacity [`EVENT_STREAM_CAPACITY`] to prevent
/// unbounded memory growth when a consumer stops polling; excess events are
/// dropped (drop-newest) and tallied by [`EventStream::lagged_count`].
/// Automatically unregisters its underlying [`Subscription`] when dropped.
#[derive(Debug)]
pub struct EventStream {
    _subscription: Subscription,
    rx: mpsc::Receiver<EventDetails>,
    lagged: Arc<AtomicU64>,
}

impl EventStream {
    /// Awaits the next [`EventDetails`] emitted for the subscribed event.
    pub async fn next(&mut self) -> Option<EventDetails> {
        self.rx.recv().await
    }

    /// Attempts to receive the next queued [`EventDetails`] without awaiting.
    pub fn try_next(&mut self) -> Option<EventDetails> {
        self.rx.try_recv().ok()
    }

    /// Returns the number of events dropped because the bounded stream buffer
    /// was full.
    #[must_use]
    pub fn lagged_count(&self) -> u64 {
        self.lagged.load(Ordering::Relaxed)
    }
}
