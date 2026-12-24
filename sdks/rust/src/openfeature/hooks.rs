//! OpenFeature v0.9.0 hook traits, lazy per-hook [`HookData`], [`HookHints`],
//! [`EvaluationOptions`], and built-in [`LoggingHook`].

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::eval::Value;

use super::context::{ContextView, EvaluationContext};
use super::details::{EvaluationDetails, EvaluationReason};
use super::error::{EvaluationError, EvaluationErrorCode};
use super::metadata::{ClientMetadata, ProviderMetadata};

/// OpenFeature flag value type passed to hooks via [`HookContext`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FlagType {
    /// Boolean flag evaluation.
    Boolean,
    /// String flag evaluation.
    String,
    /// Integer (`i64`) flag evaluation.
    Integer,
    /// Floating-point (`f64`) flag evaluation.
    Float,
    /// Structured object / [`Value`] flag evaluation.
    Object,
}

impl FlagType {
    /// Returns the canonical OpenFeature type name.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Boolean => "boolean",
            Self::String => "string",
            Self::Integer => "integer",
            Self::Float => "float",
            Self::Object => "object",
        }
    }
}

impl fmt::Display for FlagType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Immutable, cheaply cloneable key-value hints passed to hooks.
///
/// [`HookHints::empty`] performs zero heap allocations. Its [`fmt::Debug`]
/// implementation intentionally redacts hint keys and values, printing only `len`.
#[derive(Clone, PartialEq, Default)]
pub struct HookHints {
    entries: Option<Arc<BTreeMap<String, Value>>>,
}

impl fmt::Debug for HookHints {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HookHints")
            .field("len", &self.len())
            .finish()
    }
}

impl HookHints {
    /// Returns an empty [`HookHints`] with zero heap allocations.
    #[must_use]
    pub const fn empty() -> Self {
        Self { entries: None }
    }

    /// Creates [`HookHints`] from an owned map.
    #[must_use]
    pub fn from_map(entries: BTreeMap<String, Value>) -> Self {
        if entries.is_empty() {
            Self::empty()
        } else {
            Self {
                entries: Some(Arc::new(entries)),
            }
        }
    }

    /// Returns a new [`HookHints`] with `key` set to `value`.
    #[must_use]
    pub fn with(self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        let mut map = match self.entries {
            Some(arc) => (*arc).clone(),
            None => BTreeMap::new(),
        };
        map.insert(key.into(), value.into());
        Self::from_map(map)
    }

    /// Returns `true` if no hints are present.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.as_ref().is_none_or(|m| m.is_empty())
    }

    /// Returns the number of hint entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.as_ref().map_or(0, |m| m.len())
    }

    /// Looks up a hint value by `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.entries.as_ref().and_then(|m| m.get(key))
    }

    /// Iterates over all `(key, value)` hint pairs.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.entries
            .iter()
            .flat_map(|m| m.iter().map(|(k, v)| (k.as_str(), v)))
    }
}

impl From<BTreeMap<String, Value>> for HookHints {
    fn from(entries: BTreeMap<String, Value>) -> Self {
        Self::from_map(entries)
    }
}

type HookDataEntry = Arc<dyn Any + Send + Sync>;

/// Lazy per-hook scratchpad shared across `before`, `after`, `error`, and `finally`
/// stages of a single hook within one flag evaluation.
///
/// Each hook receives its own isolated [`HookData`] instance. The underlying [`HashMap`]
/// is allocated lazily on the first call to [`HookData::set`], so hooks that do not
/// store state incur zero heap allocations.
#[derive(Default)]
pub struct HookData {
    inner: OnceLock<Mutex<HashMap<String, HookDataEntry>>>,
}

impl fmt::Debug for HookData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let len = self.inner.get().map_or(0, |mutex| {
            mutex.lock().unwrap_or_else(PoisonError::into_inner).len()
        });
        f.debug_struct("HookData").field("entries", &len).finish()
    }
}

impl HookData {
    /// Creates an empty [`HookData`] without allocating a map.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            inner: OnceLock::new(),
        }
    }

    /// Stores a typed value under `key`, lazily allocating the backing map on first insert.
    ///
    /// Key conversion, wrapping, and dropping any previously stored value all happen
    /// strictly outside the map mutex.
    pub fn set<T: Any + Send + Sync + 'static>(&self, key: impl Into<String>, value: T) {
        let key = key.into();
        let entry: HookDataEntry = Arc::new(value);
        let mutex = self.inner.get_or_init(|| Mutex::new(HashMap::new()));
        let previous = {
            let mut guard = mutex.lock().unwrap_or_else(PoisonError::into_inner);
            guard.insert(key, entry)
        };
        drop(previous);
    }

    /// Returns a cloned copy of the value stored under `key` if its runtime type matches `T`.
    ///
    /// Clones only the backing [`Arc`] under the map mutex and invokes `T::clone`
    /// completely outside every lock, preventing deadlocks even if `T::clone`
    /// re-entrantly inspects or mutates the same key.
    #[must_use]
    pub fn get_cloned<T: Any + Clone + Send + Sync + 'static>(&self, key: &str) -> Option<T> {
        let mutex = self.inner.get()?;
        let entry = {
            let guard = mutex.lock().unwrap_or_else(PoisonError::into_inner);
            guard.get(key).cloned()?
        };
        let cloned = entry.downcast_ref::<T>().cloned();
        drop(entry);
        cloned
    }

    /// Removes and returns the value stored under `key` if its runtime type matches `T`.
    ///
    /// If the key exists with a different type, the entry is left intact and `None` is returned.
    /// If a concurrent [`HookData::get_cloned`] is actively cloning the same entry (for example
    /// re-entrant `take` from inside `T::clone`), the entry is removed from the map and `None`
    /// is returned without deadlocking.
    #[must_use]
    pub fn take<T: Any + Send + Sync + 'static>(&self, key: &str) -> Option<T> {
        let mutex = self.inner.get()?;
        let removed = {
            let mut guard = mutex.lock().unwrap_or_else(PoisonError::into_inner);
            if !guard.get(key).is_some_and(|entry| entry.is::<T>()) {
                return None;
            }
            guard.remove(key)?
        };
        removed.downcast::<T>().ok().and_then(Arc::into_inner)
    }

    /// Returns `true` if `key` is present in this hook data store.
    #[must_use]
    pub fn contains_key(&self, key: &str) -> bool {
        let Some(mutex) = self.inner.get() else {
            return false;
        };
        mutex
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(key)
    }

    /// Removes `key` if present, returning `true` if an entry was removed.
    pub fn remove(&self, key: &str) -> bool {
        let Some(mutex) = self.inner.get() else {
            return false;
        };
        let removed = {
            let mut guard = mutex.lock().unwrap_or_else(PoisonError::into_inner);
            guard.remove(key)
        };
        let had_value = removed.is_some();
        drop(removed);
        had_value
    }
}

/// Immutable evaluation snapshot passed to each [`Hook`] lifecycle stage.
///
/// Its [`fmt::Debug`] implementation intentionally redacts `default_value` and
/// `evaluation_context` to prevent accidentally leaking caller PII into logs.
pub struct HookContext<'a> {
    flag_key: &'a str,
    flag_type: FlagType,
    default_value: &'a Value,
    client_metadata: &'a ClientMetadata,
    provider_metadata: &'a ProviderMetadata,
    context: ContextView<'a>,
    data: &'a HookData,
}

impl fmt::Debug for HookContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HookContext")
            .field("flag_key", &self.flag_key)
            .field("flag_type", &self.flag_type)
            .field("default_value", &"<redacted>")
            .field("client_metadata", &self.client_metadata)
            .field("provider_metadata", &self.provider_metadata)
            .field("evaluation_context", &self.context)
            .field("data", &self.data)
            .finish()
    }
}

impl<'a> HookContext<'a> {
    /// Creates a new [`HookContext`].
    #[must_use]
    pub const fn new(
        flag_key: &'a str,
        flag_type: FlagType,
        default_value: &'a Value,
        client_metadata: &'a ClientMetadata,
        provider_metadata: &'a ProviderMetadata,
        context: ContextView<'a>,
        data: &'a HookData,
    ) -> Self {
        Self {
            flag_key,
            flag_type,
            default_value,
            client_metadata,
            provider_metadata,
            context,
            data,
        }
    }

    /// Returns the flag key being evaluated.
    #[must_use]
    pub const fn flag_key(&self) -> &'a str {
        self.flag_key
    }

    /// Returns the requested [`FlagType`].
    #[must_use]
    pub const fn flag_type(&self) -> FlagType {
        self.flag_type
    }

    /// Returns the default value supplied by the caller.
    #[must_use]
    pub const fn default_value(&self) -> &'a Value {
        self.default_value
    }

    /// Returns metadata for the client executing the evaluation.
    #[must_use]
    pub const fn client_metadata(&self) -> &'a ClientMetadata {
        self.client_metadata
    }

    /// Returns metadata for the active provider.
    #[must_use]
    pub const fn provider_metadata(&self) -> &'a ProviderMetadata {
        self.provider_metadata
    }

    /// Returns the layered [`ContextView`] active at this hook stage.
    #[must_use]
    pub const fn evaluation_context(&self) -> &ContextView<'a> {
        &self.context
    }

    /// Returns the per-hook isolated [`HookData`] scratchpad.
    #[must_use]
    pub const fn hook_data(&self) -> &'a HookData {
        self.data
    }
}

/// Synchronous OpenFeature v0.9.0 lifecycle hook.
///
/// Every method defaults to a no-op so implementations only override the stages they need.
/// Stage execution order:
/// - `before`: API -> Client -> Invocation -> Provider
/// - `after`, `error`, `finally`: Provider -> Invocation -> Client -> API
pub trait Hook: Send + Sync + 'static {
    /// Runs before flag evaluation.
    ///
    /// In the dynamic-context paradigm ([`super::client::DynamicClient`]), returning
    /// `Ok(Some(ctx))` merges `ctx` into subsequent `before` hooks and the provider
    /// resolution call. In the static-context paradigm ([`super::client::StaticClient`]),
    /// returned context overrides are ignored per OpenFeature v0.9.0 §3 / §4.3.2.
    ///
    /// # Errors
    ///
    /// Returning `Err` aborts remaining `before` hooks and flag resolution,
    /// triggering `error` and `finally` hooks and falling back to the default value.
    fn before(
        &self,
        _ctx: &HookContext<'_>,
        _hints: &HookHints,
    ) -> Result<Option<EvaluationContext>, EvaluationError> {
        Ok(None)
    }

    /// Runs after successful flag evaluation in reverse registration order.
    ///
    /// # Errors
    ///
    /// Returning `Err` aborts remaining `after` hooks, runs `error` hooks,
    /// and causes evaluation to fall back to the default value.
    fn after(
        &self,
        _ctx: &HookContext<'_>,
        _details: &EvaluationDetails<Value>,
        _hints: &HookHints,
    ) -> Result<(), EvaluationError> {
        Ok(())
    }

    /// Runs in reverse order if an error occurs during short-circuiting, `before`,
    /// provider resolution, or `after`.
    fn error(&self, _ctx: &HookContext<'_>, _error: &EvaluationError, _hints: &HookHints) {}

    /// Runs unconditionally in reverse order after all other stages complete,
    /// receiving the final [`EvaluationDetails`].
    fn finally(
        &self,
        _ctx: &HookContext<'_>,
        _details: &EvaluationDetails<Value>,
        _hints: &HookHints,
    ) {
    }
}

/// Per-invocation evaluation options carrying invocation-scoped hooks and [`HookHints`].
#[derive(Clone, Default)]
pub struct EvaluationOptions {
    /// Invocation-scoped hooks executed after client hooks and before provider hooks.
    pub hooks: Vec<Arc<dyn Hook>>,
    /// Immutable hints forwarded to all hooks in the evaluation.
    pub hints: HookHints,
}

impl fmt::Debug for EvaluationOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EvaluationOptions")
            .field("hooks_len", &self.hooks.len())
            .field("hints", &self.hints)
            .finish()
    }
}

impl EvaluationOptions {
    /// Creates empty [`EvaluationOptions`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            hooks: Vec::new(),
            hints: HookHints::empty(),
        }
    }

    /// Appends a single invocation-scoped hook.
    #[must_use]
    pub fn with_hook(mut self, hook: Arc<dyn Hook>) -> Self {
        self.hooks.push(hook);
        self
    }

    /// Appends multiple invocation-scoped hooks.
    #[must_use]
    pub fn with_hooks(mut self, hooks: impl IntoIterator<Item = Arc<dyn Hook>>) -> Self {
        self.hooks.extend(hooks);
        self
    }

    /// Replaces the [`HookHints`] passed to hooks.
    #[must_use]
    pub fn with_hints(mut self, hints: HookHints) -> Self {
        self.hints = hints;
        self
    }

    /// Adds a single hint key-value pair.
    #[must_use]
    pub fn with_hint(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.hints = self.hints.with(key, value);
        self
    }
}

/// Lifecycle stage reported in a [`LoggingEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoggingEventKind {
    /// Evaluation starting (`Hook::before`).
    Before,
    /// Evaluation succeeded (`Hook::after`).
    After,
    /// Evaluation failed (`Hook::error`).
    Error,
    /// Evaluation completed (`Hook::finally`).
    Finally,
}

/// Structured lifecycle event delivered to [`LoggingHook::with_sink`] callbacks.
///
/// All string and reason fields are borrowed for the duration of the callback so
/// lifecycle logging incurs zero heap allocations. Omits evaluation context and
/// resolved flag values so logging callbacks do not accidentally leak sensitive
/// customer data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct LoggingEvent<'a> {
    /// OpenFeature hook lifecycle stage.
    pub kind: LoggingEventKind,
    /// Evaluated flag key.
    pub flag_key: &'a str,
    /// Expected flag value type.
    pub flag_type: FlagType,
    /// Active provider name.
    pub provider_name: &'a str,
    /// Client domain, if scoped.
    pub domain: Option<&'a str>,
    /// Selected variation key on `After` / `Finally`, if any.
    pub variant: Option<&'a str>,
    /// Evaluation reason on `After` / `Error` / `Finally`, if available.
    pub reason: Option<&'a EvaluationReason>,
    /// Error code on `Error` / `Finally`, if available.
    pub error_code: Option<EvaluationErrorCode>,
    /// Optional error message on `Error` / `Finally` (only populated when
    /// [`LoggingHook::with_evaluation_context`] is enabled).
    pub error_message: Option<&'a str>,
    /// `true` when the evaluation resolved to an error outcome.
    pub is_error: bool,
}

type LoggingSink = Arc<dyn for<'a> Fn(&LoggingEvent<'a>) + Send + Sync>;

/// Built-in OpenFeature evaluation lifecycle logging hook.
///
/// By default ([`LoggingHook::new`]), emits structured [`tracing`] events with
/// `include_evaluation_context = false`, omitting caller evaluation context
/// attributes and raw error message strings to avoid accidentally leaking
/// sensitive user data into logs (only safe fields such as `flag_key`,
/// `flag_type`, `reason`, and `error_code` are logged).
///
/// Services using `log`, `slog`, or another logging backend can supply a
/// callback via [`LoggingHook::with_sink`].
#[derive(Clone)]
pub struct LoggingHook {
    include_evaluation_context: bool,
    emit_tracing: bool,
    sink: Option<LoggingSink>,
}

impl Default for LoggingHook {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for LoggingHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoggingHook")
            .field(
                "include_evaluation_context",
                &self.include_evaluation_context,
            )
            .field("emit_tracing", &self.emit_tracing)
            .field("has_sink", &self.sink.is_some())
            .finish()
    }
}

impl LoggingHook {
    /// Creates a [`LoggingHook`] emitting [`tracing`] events with
    /// `include_evaluation_context = false`.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            include_evaluation_context: false,
            emit_tracing: true,
            sink: None,
        }
    }

    /// Creates a [`LoggingHook`] that delivers redacted [`LoggingEvent`]s to a
    /// caller-supplied callback instead of [`tracing`].
    ///
    /// Call [`Self::also_emit_tracing`] if you want both the callback and
    /// [`tracing`] events. Unwinding panics inside `sink` are caught (under
    /// `panic = "unwind"`) so logging failures never disrupt flag evaluation.
    #[must_use]
    pub fn with_sink(sink: impl for<'a> Fn(&LoggingEvent<'a>) + Send + Sync + 'static) -> Self {
        Self {
            include_evaluation_context: false,
            emit_tracing: false,
            sink: Some(Arc::new(sink)),
        }
    }

    /// Controls whether [`tracing`] events are emitted (defaults to `true` for
    /// [`Self::new`] and `false` for [`Self::with_sink`]).
    #[must_use]
    pub const fn also_emit_tracing(mut self, emit_tracing: bool) -> Self {
        self.emit_tracing = emit_tracing;
        self
    }

    /// Configures whether detailed error messages (and, for `tracing` output,
    /// caller evaluation context fields) are included in structured log events.
    ///
    /// For [`Self::with_sink`] callbacks, enabling this populates
    /// [`LoggingEvent::error_message`] while continuing to omit caller
    /// evaluation context attributes.
    #[must_use]
    pub const fn with_evaluation_context(mut self, include: bool) -> Self {
        self.include_evaluation_context = include;
        self
    }

    /// Returns `true` if evaluation context logging is enabled.
    #[must_use]
    pub const fn includes_evaluation_context(&self) -> bool {
        self.include_evaluation_context
    }

    fn dispatch_sink(&self, event: &LoggingEvent<'_>) {
        if let Some(sink) = &self.sink {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(event)));
        }
    }
}

impl Hook for LoggingHook {
    fn before(
        &self,
        ctx: &HookContext<'_>,
        _hints: &HookHints,
    ) -> Result<Option<EvaluationContext>, EvaluationError> {
        if self.emit_tracing {
            if self.include_evaluation_context {
                let materialized = ctx.evaluation_context().to_owned_context();
                tracing::debug!(
                    stage = "before",
                    flag_key = ctx.flag_key(),
                    flag_type = %ctx.flag_type(),
                    provider = ctx.provider_metadata().name(),
                    domain = ctx.client_metadata().domain().unwrap_or(""),
                    targeting_key = materialized.targeting_key().unwrap_or(""),
                    evaluation_context = ?materialized.fields(),
                    "openfeature flag evaluation starting"
                );
            } else {
                tracing::debug!(
                    stage = "before",
                    flag_key = ctx.flag_key(),
                    flag_type = %ctx.flag_type(),
                    provider = ctx.provider_metadata().name(),
                    domain = ctx.client_metadata().domain().unwrap_or(""),
                    "openfeature flag evaluation starting"
                );
            }
        }
        if self.sink.is_some() {
            let event = LoggingEvent {
                kind: LoggingEventKind::Before,
                flag_key: ctx.flag_key(),
                flag_type: ctx.flag_type(),
                provider_name: ctx.provider_metadata().name(),
                domain: ctx.client_metadata().domain(),
                variant: None,
                reason: None,
                error_code: None,
                error_message: None,
                is_error: false,
            };
            self.dispatch_sink(&event);
        }
        Ok(None)
    }

    fn after(
        &self,
        ctx: &HookContext<'_>,
        details: &EvaluationDetails<Value>,
        _hints: &HookHints,
    ) -> Result<(), EvaluationError> {
        if self.emit_tracing {
            tracing::debug!(
                stage = "after",
                flag_key = ctx.flag_key(),
                flag_type = %ctx.flag_type(),
                provider = ctx.provider_metadata().name(),
                domain = ctx.client_metadata().domain().unwrap_or(""),
                reason = %details.reason,
                variant = details.variant.as_deref().unwrap_or(""),
                "openfeature flag evaluation succeeded"
            );
        }
        if self.sink.is_some() {
            let event = LoggingEvent {
                kind: LoggingEventKind::After,
                flag_key: ctx.flag_key(),
                flag_type: ctx.flag_type(),
                provider_name: ctx.provider_metadata().name(),
                domain: ctx.client_metadata().domain(),
                variant: details.variant.as_deref(),
                reason: Some(&details.reason),
                error_code: None,
                error_message: None,
                is_error: false,
            };
            self.dispatch_sink(&event);
        }
        Ok(())
    }

    fn error(&self, ctx: &HookContext<'_>, error: &EvaluationError, _hints: &HookHints) {
        if self.emit_tracing {
            if self.include_evaluation_context {
                tracing::warn!(
                    stage = "error",
                    flag_key = ctx.flag_key(),
                    flag_type = %ctx.flag_type(),
                    provider = ctx.provider_metadata().name(),
                    domain = ctx.client_metadata().domain().unwrap_or(""),
                    error_code = %error.code,
                    error_message = error.message.as_deref().unwrap_or(""),
                    "openfeature flag evaluation failed"
                );
            } else {
                tracing::warn!(
                    stage = "error",
                    flag_key = ctx.flag_key(),
                    flag_type = %ctx.flag_type(),
                    provider = ctx.provider_metadata().name(),
                    domain = ctx.client_metadata().domain().unwrap_or(""),
                    error_code = %error.code,
                    "openfeature flag evaluation failed"
                );
            }
        }
        if self.sink.is_some() {
            let error_reason = EvaluationReason::Error;
            let event = LoggingEvent {
                kind: LoggingEventKind::Error,
                flag_key: ctx.flag_key(),
                flag_type: ctx.flag_type(),
                provider_name: ctx.provider_metadata().name(),
                domain: ctx.client_metadata().domain(),
                variant: None,
                reason: Some(&error_reason),
                error_code: Some(error.code),
                error_message: if self.include_evaluation_context {
                    error.message.as_deref()
                } else {
                    None
                },
                is_error: true,
            };
            self.dispatch_sink(&event);
        }
    }

    fn finally(
        &self,
        ctx: &HookContext<'_>,
        details: &EvaluationDetails<Value>,
        _hints: &HookHints,
    ) {
        if self.emit_tracing {
            tracing::trace!(
                stage = "finally",
                flag_key = ctx.flag_key(),
                flag_type = %ctx.flag_type(),
                provider = ctx.provider_metadata().name(),
                domain = ctx.client_metadata().domain().unwrap_or(""),
                reason = %details.reason,
                is_error = details.is_error(),
                "openfeature flag evaluation finished"
            );
        }
        if self.sink.is_some() {
            let event = LoggingEvent {
                kind: LoggingEventKind::Finally,
                flag_key: ctx.flag_key(),
                flag_type: ctx.flag_type(),
                provider_name: ctx.provider_metadata().name(),
                domain: ctx.client_metadata().domain(),
                variant: details.variant.as_deref(),
                reason: Some(&details.reason),
                error_code: details.error_code,
                error_message: if self.include_evaluation_context {
                    details.error_message.as_deref()
                } else {
                    None
                },
                is_error: details.is_error(),
            };
            self.dispatch_sink(&event);
        }
    }
}
