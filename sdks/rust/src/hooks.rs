//! Built-in OpenFeature hooks for telemetry, structured tracing, and diagnostics.
//!
//! - [`LoggingHook`]: emits lifecycle debug/warn logs via [`tracing`] or a custom
//!   callback sink ([`LoggingHook::with_sink`]) receiving redacted [`LoggingEvent`]s.
//! - [`TelemetryHook`]: emits OpenTelemetry Feature Flag semantic convention events
//!   via [`tracing`] or a custom callback sink ([`TelemetryHook::with_sink`])
//!   receiving redacted [`TelemetryEvent`]s, while strictly prohibiting caller
//!   context or `targetingKey` leakage.

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

pub use crate::openfeature::{LoggingEvent, LoggingEventKind, LoggingHook};

use crate::openfeature::{
    EvaluationDetails, EvaluationError, EvaluationErrorCode, EvaluationReason, Hook, HookContext,
    HookHints, Value,
};

/// Flag metadata key carrying an explicit, flag-configured telemetry context ID.
const CONTEXT_ID_METADATA_KEY: &str = "contextId";
/// Flag metadata keys carrying an optional flag set identifier.
const FLAG_SET_ID_METADATA_KEY: &str = "flagSetId";
const SET_ID_METADATA_KEY: &str = "setId";
const SET_ID_SNAKE_METADATA_KEY: &str = "set_id";
/// Flag metadata key carrying an optional flag configuration version.
const VERSION_METADATA_KEY: &str = "version";

/// Lifecycle outcome reported in a [`TelemetryEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TelemetryEventKind {
    /// Flag evaluation completed (invoked from [`Hook::after`]).
    Evaluated,
    /// Flag evaluation failed (invoked from [`Hook::error`]).
    Error,
}

/// Redacted, OpenTelemetry-aligned evaluation telemetry event delivered to
/// [`TelemetryHook::with_sink`] callbacks.
///
/// All string fields are borrowed for the duration of the callback so normal
/// evaluations incur zero heap allocations when `emit_value` is `false`.
///
/// Never contains caller evaluation context or `targetingKey`; `context_id` is
/// populated exclusively from flag-configured `"contextId"` metadata, and
/// `value_json` is only populated when [`TelemetryHook::with_emit_value`] is
/// explicitly enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TelemetryEvent<'a> {
    /// Whether the evaluation succeeded or errored.
    pub kind: TelemetryEventKind,
    /// Evaluated flag key (`feature_flag.key`).
    pub flag_key: &'a str,
    /// Active provider name (`feature_flag.provider.name`).
    pub provider_name: &'a str,
    /// Selected variation key (`feature_flag.result.variant`), if any.
    pub variant: Option<&'a str>,
    /// Lowercase OpenTelemetry evaluation reason (`feature_flag.result.reason`).
    pub reason: &'a str,
    /// Lowercase OpenTelemetry error type (`error.type`) when `kind == TelemetryEventKind::Error`.
    pub error_type: Option<&'a str>,
    /// Flag-configured metadata `"contextId"` (`feature_flag.context.id`), never caller context.
    pub context_id: Option<&'a str>,
    /// Flag-configured set identifier (`feature_flag.set.id`), if present.
    pub set_id: Option<&'a str>,
    /// Flag-configured version (`feature_flag.version`), if present.
    pub version: Option<&'a str>,
    /// JSON-serialized resolved value (`feature_flag.result.value`), only when `emit_value` is `true`.
    pub value_json: Option<&'a str>,
}

type TelemetrySink = Arc<dyn for<'a> Fn(&TelemetryEvent<'a>) + Send + Sync>;

/// OpenFeature hook emitting structured events aligned with OpenTelemetry
/// Feature Flag semantic conventions and Cloudflare Flagship's
/// `openTelemetryEvaluationAttributes` schema.
///
/// By default ([`TelemetryHook::new`]), events are emitted via [`tracing`].
/// Services that use another metrics or telemetry backend (such as `metrics`,
/// Prometheus, or a custom OpenTelemetry exporter) can instead pass a callback
/// via [`TelemetryHook::with_sink`], which receives the same PII-safe
/// [`TelemetryEvent`] shape.
///
/// Emitted fields:
/// - `feature_flag.key`
/// - `feature_flag.provider.name`
/// - `feature_flag.result.variant` (when selected)
/// - `feature_flag.result.reason` (lowercase, e.g. `"targeting_match"`, `"static"`, `"error"`)
/// - `error.type` (lowercase on error, e.g. `"flag_not_found"`, `"parse_error"`)
/// - `feature_flag.context.id` — populated **only** when
///   [`EvaluationDetails::flag_metadata`] explicitly contains a non-empty string
///   under `"contextId"`, **never** from the caller's evaluation context or
///   `targetingKey`.
/// - `feature_flag.set.id` — populated when flag metadata contains a non-empty
///   string under `"flagSetId"`, `"setId"`, or `"set_id"`.
/// - `feature_flag.version` — populated when flag metadata contains a non-empty
///   string under `"version"`.
/// - `feature_flag.result.value` — emitted as JSON **only** when
///   [`Self::with_emit_value`] is explicitly set to `true` (default `false`).
#[derive(Clone)]
pub struct TelemetryHook {
    emit_value: bool,
    emit_tracing: bool,
    sink: Option<TelemetrySink>,
}

impl Default for TelemetryHook {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for TelemetryHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelemetryHook")
            .field("emit_value", &self.emit_value)
            .field("emit_tracing", &self.emit_tracing)
            .field("has_sink", &self.sink.is_some())
            .finish()
    }
}

impl TelemetryHook {
    /// Creates a new [`TelemetryHook`] emitting [`tracing`] events with
    /// `emit_value = false`.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            emit_value: false,
            emit_tracing: true,
            sink: None,
        }
    }

    /// Creates a [`TelemetryHook`] that delivers redacted [`TelemetryEvent`]s
    /// to a caller-supplied callback instead of [`tracing`].
    ///
    /// Call [`Self::also_emit_tracing`] if you want both the callback and
    /// [`tracing`] events. Unwinding panics inside `sink` are caught (under
    /// `panic = "unwind"`) so telemetry failures never disrupt flag evaluation.
    #[must_use]
    pub fn with_sink(sink: impl for<'a> Fn(&TelemetryEvent<'a>) + Send + Sync + 'static) -> Self {
        Self {
            emit_value: false,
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

    /// Configures whether resolved flag values are emitted as JSON under
    /// `feature_flag.result.value` (default `false`).
    #[must_use]
    pub const fn with_emit_value(mut self, emit_value: bool) -> Self {
        self.emit_value = emit_value;
        self
    }

    /// Returns `true` if `feature_flag.result.value` emission is enabled.
    #[must_use]
    pub const fn emits_value(&self) -> bool {
        self.emit_value
    }

    fn dispatch_sink(&self, event: &TelemetryEvent<'_>) {
        if let Some(sink) = &self.sink {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(event)));
        }
    }
}

fn otel_reason(reason: &EvaluationReason) -> Cow<'static, str> {
    match reason {
        EvaluationReason::Static => Cow::Borrowed("static"),
        EvaluationReason::Default => Cow::Borrowed("default"),
        EvaluationReason::TargetingMatch => Cow::Borrowed("targeting_match"),
        EvaluationReason::Split => Cow::Borrowed("split"),
        EvaluationReason::Cached => Cow::Borrowed("cached"),
        EvaluationReason::Disabled => Cow::Borrowed("disabled"),
        EvaluationReason::Unknown => Cow::Borrowed("unknown"),
        EvaluationReason::Stale => Cow::Borrowed("stale"),
        EvaluationReason::Error => Cow::Borrowed("error"),
        EvaluationReason::Other(custom) => Cow::Owned(custom.to_ascii_lowercase()),
    }
}

const fn otel_error_type(code: EvaluationErrorCode) -> &'static str {
    match code {
        EvaluationErrorCode::ProviderNotReady => "provider_not_ready",
        EvaluationErrorCode::ProviderFatal => "provider_fatal",
        EvaluationErrorCode::FlagNotFound => "flag_not_found",
        EvaluationErrorCode::ParseError => "parse_error",
        EvaluationErrorCode::TypeMismatch => "type_mismatch",
        EvaluationErrorCode::TargetingKeyMissing => "targeting_key_missing",
        EvaluationErrorCode::InvalidContext => "invalid_context",
        EvaluationErrorCode::General => "general",
    }
}

impl Hook for TelemetryHook {
    fn after(
        &self,
        ctx: &HookContext<'_>,
        details: &EvaluationDetails<Value>,
        _hints: &HookHints,
    ) -> Result<(), EvaluationError> {
        // Security & privacy invariant: `feature_flag.context.id` comes EXCLUSIVELY
        // from flag-configured metadata `"contextId"`, NEVER from caller evaluation
        // context or `targetingKey`.
        let context_id = details
            .flag_metadata
            .get_str(CONTEXT_ID_METADATA_KEY)
            .filter(|id| !id.is_empty());
        let set_id = details
            .flag_metadata
            .get_str(FLAG_SET_ID_METADATA_KEY)
            .or_else(|| details.flag_metadata.get_str(SET_ID_METADATA_KEY))
            .or_else(|| details.flag_metadata.get_str(SET_ID_SNAKE_METADATA_KEY))
            .filter(|id| !id.is_empty());
        let version = details
            .flag_metadata
            .get_str(VERSION_METADATA_KEY)
            .filter(|v| !v.is_empty());
        let variant = details.variant.as_deref();
        let reason = otel_reason(&details.reason);
        let value_json = if self.emit_value {
            serde_json::to_string(&details.value).ok()
        } else {
            None
        };

        if self.emit_tracing {
            if self.emit_value {
                tracing::event!(
                    name: "feature_flag.evaluation",
                    tracing::Level::INFO,
                    feature_flag.key = ctx.flag_key(),
                    feature_flag.provider.name = ctx.provider_metadata().name(),
                    feature_flag.result.variant = variant,
                    feature_flag.result.reason = reason.as_ref(),
                    feature_flag.context.id = context_id,
                    feature_flag.set.id = set_id,
                    feature_flag.version = version,
                    feature_flag.result.value = value_json.as_deref(),
                    "feature flag evaluated"
                );
            } else {
                tracing::event!(
                    name: "feature_flag.evaluation",
                    tracing::Level::INFO,
                    feature_flag.key = ctx.flag_key(),
                    feature_flag.provider.name = ctx.provider_metadata().name(),
                    feature_flag.result.variant = variant,
                    feature_flag.result.reason = reason.as_ref(),
                    feature_flag.context.id = context_id,
                    feature_flag.set.id = set_id,
                    feature_flag.version = version,
                    "feature flag evaluated"
                );
            }
        }

        if self.sink.is_some() {
            let event = TelemetryEvent {
                kind: TelemetryEventKind::Evaluated,
                flag_key: ctx.flag_key(),
                provider_name: ctx.provider_metadata().name(),
                variant,
                reason: reason.as_ref(),
                error_type: None,
                context_id,
                set_id,
                version,
                value_json: value_json.as_deref(),
            };
            self.dispatch_sink(&event);
        }

        Ok(())
    }

    fn error(&self, ctx: &HookContext<'_>, error: &EvaluationError, _hints: &HookHints) {
        let error_type = otel_error_type(error.code);
        if self.emit_tracing {
            match error.code {
                EvaluationErrorCode::ProviderFatal | EvaluationErrorCode::ParseError => {
                    tracing::event!(
                        name: "feature_flag.evaluation",
                        tracing::Level::ERROR,
                        feature_flag.key = ctx.flag_key(),
                        feature_flag.provider.name = ctx.provider_metadata().name(),
                        feature_flag.result.reason = "error",
                        error.type = error_type,
                        "feature flag evaluation failed"
                    );
                }
                _ => {
                    tracing::event!(
                        name: "feature_flag.evaluation",
                        tracing::Level::WARN,
                        feature_flag.key = ctx.flag_key(),
                        feature_flag.provider.name = ctx.provider_metadata().name(),
                        feature_flag.result.reason = "error",
                        error.type = error_type,
                        "feature flag evaluation failed"
                    );
                }
            }
        }

        if self.sink.is_some() {
            let event = TelemetryEvent {
                kind: TelemetryEventKind::Error,
                flag_key: ctx.flag_key(),
                provider_name: ctx.provider_metadata().name(),
                variant: None,
                reason: "error",
                error_type: Some(error_type),
                context_id: None,
                set_id: None,
                version: None,
                value_json: None,
            };
            self.dispatch_sink(&event);
        }
    }
}
