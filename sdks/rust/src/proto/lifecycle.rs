//! Pure deterministic lifecycle state-machine reducers for polling and
//! SSE-driven Flagship providers.
//!
//! Zero async, zero I/O, zero clocks: callers advance each reducer via
//! `transition(state, event) -> (state, Vec<Effect>)` and execute the returned
//! effect descriptions on their own runtime.
//!
//! # Timer Replace Semantics
//!
//! Every `Schedule*Timer` effect (`PollingEffect::ScheduleTimer`,
//! `ClientStreamEffect::ScheduleRetryTimer`,
//! `ClientStreamEffect::ScheduleReconnectTimer`, and
//! `ClientStreamEffect::SchedulePollTimer`) **replaces** any previously armed
//! timer of that same kind. Additionally, `ScheduleRetryTimer` cancels any
//! armed fallback poll timer so retry / `Retry-After` backoff owns the next
//! bulk fetch. `CancelRetryTimer` cancels only an armed bulk-fetch retry timer,
//! while `CancelTimers` cancels all armed timers.

use std::fmt;
use std::time::{Duration, Instant};

use http::StatusCode;
use url::Url;

use crate::openfeature::ProviderEvent;

use super::retry::{MAX_RETRY_AFTER_CAP, RetryPolicy};
use super::sanitize::sanitize_url;
use super::types::{ConfigVersion, Etag, EventTicket, ProviderGeneration};

/// Default periodic poll interval used by [`FlagshipClientProvider`](crate::providers::FlagshipClientProvider) when SSE is
/// unavailable (e.g., non-SSE rollout cohort or after an SSE `403` rollback).
pub const DEFAULT_CLIENT_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Default minimum consecutive post-initialization `401`/`403` failures
/// required before [`AuthFailurePolicy::Grace`] escalates to `Fatal`.
pub const DEFAULT_AUTH_GRACE_MIN_FAILURES: u32 = 3;

/// Default minimum active (unpaused) grace duration elapsed since the first
/// post-initialization `401`/`403` before [`AuthFailurePolicy::Grace`]
/// escalates to `Fatal` (120 seconds).
pub const DEFAULT_AUTH_GRACE_PERIOD: Duration = Duration::from_secs(120);

/// Policy governing how post-initialization HTTP `401` / `403` authentication
/// failures escalate to [`ProviderStatus::Fatal`](crate::openfeature::ProviderStatus::Fatal).
///
/// Initial startup before any valid snapshot has been loaded (`!ever_loaded`)
/// always fails immediately to `Fatal` on `401`/`403` (after an optional single
/// retry inside the HTTP transport when a
/// dynamic [`HeaderFactory`](crate::providers::HeaderFactory) is configured).
///
/// Post-initialization `401`/`403` responses (background polling, SSE-hinted
/// refreshes, and static context reconciliation) follow the configured policy:
///
/// - [`Self::Grace`] *(default: `min_consecutive_failures: 3`,
///   `active_grace_period: 120s`)*: stays non-fatal (`Stale` if a snapshot is
///   loaded, `Error` if cleared) and retries with exponential backoff,
///   escalating to `Fatal` only once **both** the failure count and active
///   (unpaused) elapsed duration thresholds are met.
/// - [`Self::ImmediateFatal`]: escalates immediately to `Fatal` on the first
///   post-initialization `401`/`403`.
/// - [`Self::NeverFatal`]: never escalates post-initialization `401`/`403` to
///   `Fatal`; stays non-fatal (`Stale` / `Error`) and keeps retrying
///   indefinitely.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthFailurePolicy {
    /// Tolerate transient post-initialization `401`/`403` failures (for example
    /// during credential rotation) until both `min_consecutive_failures` and
    /// `active_grace_period` of unpaused elapsed time have been reached.
    #[non_exhaustive]
    Grace {
        /// Minimum `401`/`403` authentication failures observed since the last
        /// successful `200`/`304` refresh before escalating to `Fatal` (must be
        /// at least `1`).
        ///
        /// Non-authentication transient failures (such as `5xx`, `429`, or
        /// transport timeouts) are strictly neutral and do not reset this count;
        /// only a successful `200`/`304` response resets the streak. Escalation
        /// to `Fatal` occurs on a subsequent authentication failure once **both**
        /// this failure count and `active_grace_period` of active (unpaused)
        /// elapsed time are satisfied.
        min_consecutive_failures: u32,
        /// Minimum active (unpaused) duration elapsed since the first
        /// `401`/`403` in the current streak before escalating to `Fatal`.
        active_grace_period: Duration,
    },
    /// Escalate immediately to `Fatal` on the first post-initialization
    /// `401`/`403`.
    ImmediateFatal,
    /// Never escalate post-initialization `401`/`403` to `Fatal`. Initial
    /// startup before the first snapshot still fails immediately to `Fatal`.
    NeverFatal,
}

impl AuthFailurePolicy {
    /// Creates an [`AuthFailurePolicy::Grace`] policy with the given
    /// `min_consecutive_failures` and `active_grace_period` thresholds.
    #[must_use]
    pub const fn grace(min_consecutive_failures: u32, active_grace_period: Duration) -> Self {
        Self::Grace {
            min_consecutive_failures,
            active_grace_period,
        }
    }
}

impl Default for AuthFailurePolicy {
    fn default() -> Self {
        Self::grace(DEFAULT_AUTH_GRACE_MIN_FAILURES, DEFAULT_AUTH_GRACE_PERIOD)
    }
}

const fn normalize_auth_failure_policy(policy: AuthFailurePolicy) -> AuthFailurePolicy {
    match policy {
        AuthFailurePolicy::Grace {
            min_consecutive_failures: 0,
            active_grace_period,
        } => AuthFailurePolicy::Grace {
            min_consecutive_failures: 1,
            active_grace_period,
        },
        other => other,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AuthGraceTracker {
    policy: AuthFailurePolicy,
    consecutive_failures: u32,
    active_elapsed: Duration,
    anchor: Option<Instant>,
}

impl AuthGraceTracker {
    const fn new(policy: AuthFailurePolicy) -> Self {
        Self {
            policy: normalize_auth_failure_policy(policy),
            consecutive_failures: 0,
            active_elapsed: Duration::ZERO,
            anchor: None,
        }
    }

    const fn default_policy() -> Self {
        Self::new(AuthFailurePolicy::Grace {
            min_consecutive_failures: DEFAULT_AUTH_GRACE_MIN_FAILURES,
            active_grace_period: DEFAULT_AUTH_GRACE_PERIOD,
        })
    }

    const fn policy(&self) -> AuthFailurePolicy {
        self.policy
    }

    const fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    fn set_policy(&mut self, policy: AuthFailurePolicy) {
        self.policy = normalize_auth_failure_policy(policy);
    }

    fn reset(&mut self) {
        self.consecutive_failures = 0;
        self.active_elapsed = Duration::ZERO;
        self.anchor = None;
    }

    fn on_pause(&mut self, now: Instant) {
        if let Some(anchor) = self.anchor.take() {
            self.active_elapsed = self
                .active_elapsed
                .saturating_add(now.saturating_duration_since(anchor));
        }
    }

    fn on_resume(&mut self, now: Instant) {
        if self.consecutive_failures > 0 && self.anchor.is_none() {
            self.anchor = Some(now);
        }
    }

    /// Records a post-initialization `401`/`403` failure at `now` and returns
    /// `true` iff the configured policy escalates to `Fatal`.
    fn record_post_init_failure(&mut self, now: Instant, is_paused: bool) -> bool {
        match self.policy {
            AuthFailurePolicy::ImmediateFatal => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                true
            }
            AuthFailurePolicy::NeverFatal => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                false
            }
            AuthFailurePolicy::Grace {
                min_consecutive_failures,
                active_grace_period,
            } => {
                let elapsed = if self.consecutive_failures == 0 {
                    self.consecutive_failures = 1;
                    self.active_elapsed = Duration::ZERO;
                    self.anchor = if is_paused { None } else { Some(now) };
                    Duration::ZERO
                } else {
                    self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                    if let Some(anchor) = self.anchor {
                        let delta = now.saturating_duration_since(anchor);
                        if is_paused {
                            self.anchor = None;
                            self.active_elapsed = self.active_elapsed.saturating_add(delta);
                            self.active_elapsed
                        } else {
                            self.active_elapsed.saturating_add(delta)
                        }
                    } else {
                        if !is_paused {
                            self.anchor = Some(now);
                        }
                        self.active_elapsed
                    }
                };
                self.consecutive_failures >= min_consecutive_failures
                    && elapsed >= active_grace_period
            }
        }
    }
}

// ============================================================================
// Server / Definitions Polling State Machine
// ============================================================================

/// Lifecycle phase of [`PollingState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PollingPhase {
    /// No valid definitions snapshot has been fetched yet.
    Uninitialized,
    /// A valid definitions snapshot is loaded and polling is healthy.
    Ready,
    /// A snapshot is loaded, but consecutive polling failures have made it stale.
    Stale,
    /// An unrecoverable error (such as `401`/`403`) stopped polling until shutdown.
    Fatal,
    /// Terminal state entered after [`PollingEvent::Shutdown`].
    ShutDown,
}

/// Successful outcome of a definitions fetch handed to [`PollingState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollingFetchOutcome {
    /// HTTP `200 OK` carrying a freshly compiled definitions snapshot.
    Updated {
        /// Optional `ETag` validator from the response.
        etag: Option<Etag>,
        /// Optional configuration version from `metadata.version`.
        version: Option<ConfigVersion>,
        /// Whether any compiled flag entry was added, removed, or modified
        /// compared to the previously loaded snapshot.
        flags_changed: bool,
    },
    /// HTTP `304 Not Modified` confirming the cached snapshot is unchanged.
    NotModified {
        /// Optional refreshed `ETag` header returned with `304`.
        etag: Option<Etag>,
    },
}

/// Input events driving [`PollingState`].
#[derive(Debug, Clone, PartialEq)]
pub enum PollingEvent {
    /// Starts initial polling if idle.
    Start,
    /// Scheduled poll or retry timer elapsed.
    TimerFired,
    /// An in-flight definitions fetch succeeded (`200` or `304`).
    FetchSucceeded {
        /// Generation token issued by the corresponding [`PollingEffect::FetchDefinitions`].
        generation: ProviderGeneration,
        /// Parsed response outcome.
        response: PollingFetchOutcome,
    },
    /// An in-flight definitions fetch failed.
    FetchFailed {
        /// Generation token issued by the corresponding [`PollingEffect::FetchDefinitions`].
        generation: ProviderGeneration,
        /// Optional HTTP status code if the server responded.
        status: Option<StatusCode>,
        /// Optional parsed `Retry-After` duration.
        retry_after: Option<Duration>,
        /// Whether the failure is transient and eligible for backoff retry.
        retryable: bool,
        /// Deterministic jitter input in `[0.0, 1.0)`.
        jitter_unit: f64,
        /// Injected monotonic timestamp of the failure (used for [`AuthFailurePolicy::Grace`]).
        now: Instant,
    },
    /// Permanently shuts down the polling loop.
    Shutdown,
}

/// Side-effect commands emitted by [`PollingState::transition`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollingEffect {
    /// Issue a `GET /definitions` request tagged with `generation`.
    FetchDefinitions {
        /// Monotonic generation token to match the response against.
        generation: ProviderGeneration,
        /// Optional `If-None-Match` validator for conditional GETs.
        if_none_match: Option<Etag>,
    },
    /// Arm (replacing any previously armed) timer to deliver
    /// [`PollingEvent::TimerFired`] after `delay`.
    ScheduleTimer {
        /// Delay before the next poll or retry attempt.
        delay: Duration,
    },
    /// Cancel any pending poll/retry timers.
    CancelTimers,
    /// Emit an OpenFeature provider lifecycle status event.
    EmitStatus {
        /// OpenFeature event kind.
        event: ProviderEvent,
        /// `true` when transitioning into [`PollingPhase::Fatal`].
        fatal: bool,
    },
}

/// Pure state machine governing definitions polling for server-side evaluation.
#[derive(Debug, Clone, PartialEq)]
pub struct PollingState {
    phase: PollingPhase,
    generation: ProviderGeneration,
    has_snapshot: bool,
    emitted_init_error: bool,
    etag: Option<Etag>,
    version: Option<ConfigVersion>,
    in_flight: bool,
    consecutive_failures: u32,
    auth_grace: AuthGraceTracker,
    poll_interval: Duration,
    stale_after_failures: u32,
    retry_policy: RetryPolicy,
}

impl PollingState {
    /// Creates a new [`PollingState`] in [`PollingPhase::Uninitialized`].
    #[must_use]
    pub const fn new(poll_interval: Duration, retry_policy: RetryPolicy) -> Self {
        Self {
            phase: PollingPhase::Uninitialized,
            generation: ProviderGeneration::INITIAL,
            has_snapshot: false,
            emitted_init_error: false,
            etag: None,
            version: None,
            in_flight: false,
            consecutive_failures: 0,
            auth_grace: AuthGraceTracker::default_policy(),
            poll_interval,
            stale_after_failures: 1,
            retry_policy,
        }
    }

    /// Configures how many consecutive failures while `Ready` trigger [`PollingPhase::Stale`].
    #[must_use]
    pub fn with_stale_after_failures(mut self, threshold: u32) -> Self {
        self.stale_after_failures = threshold.max(1);
        self
    }

    /// Configures the [`AuthFailurePolicy`] governing post-initialization
    /// `401`/`403` escalation to [`PollingPhase::Fatal`].
    #[must_use]
    pub fn with_auth_failure_policy(mut self, policy: AuthFailurePolicy) -> Self {
        self.auth_grace.set_policy(policy);
        self
    }

    /// Returns the configured [`AuthFailurePolicy`].
    #[must_use]
    pub const fn auth_failure_policy(&self) -> AuthFailurePolicy {
        self.auth_grace.policy()
    }

    /// Returns the count of consecutive post-init `401`/`403` failures in the
    /// current auth-grace streak.
    #[must_use]
    pub const fn consecutive_auth_failures(&self) -> u32 {
        self.auth_grace.consecutive_failures()
    }

    /// Returns the current lifecycle phase.
    #[must_use]
    pub const fn phase(&self) -> PollingPhase {
        self.phase
    }

    /// Returns the most recently issued generation token.
    #[must_use]
    pub const fn generation(&self) -> ProviderGeneration {
        self.generation
    }

    /// Returns `true` once at least one valid definitions snapshot has been stored.
    #[must_use]
    pub const fn has_snapshot(&self) -> bool {
        self.has_snapshot
    }

    /// Returns the current `ETag` validator, if any.
    #[must_use]
    pub const fn etag(&self) -> Option<&Etag> {
        self.etag.as_ref()
    }

    /// Returns the current configuration version, if any.
    #[must_use]
    pub const fn version(&self) -> Option<&ConfigVersion> {
        self.version.as_ref()
    }

    /// Returns `true` if a definitions fetch is currently in flight.
    #[must_use]
    pub const fn in_flight(&self) -> bool {
        self.in_flight
    }

    /// Returns the count of consecutive fetch failures since the last success.
    #[must_use]
    pub const fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    /// Pure state transition function: consumes `(self, event)` and returns
    /// `(next_state, effects)`.
    #[must_use]
    pub fn transition(mut self, event: PollingEvent) -> (Self, Vec<PollingEffect>) {
        if self.phase == PollingPhase::ShutDown {
            return (self, Vec::new());
        }

        let mut effects = Vec::new();
        match event {
            PollingEvent::Shutdown => {
                self.phase = PollingPhase::ShutDown;
                self.in_flight = false;
                effects.push(PollingEffect::CancelTimers);
            }
            PollingEvent::Start | PollingEvent::TimerFired => {
                if self.phase != PollingPhase::Fatal && !self.in_flight {
                    self.generation = self.generation.next();
                    self.in_flight = true;
                    effects.push(PollingEffect::FetchDefinitions {
                        generation: self.generation,
                        if_none_match: self.etag.clone(),
                    });
                }
            }
            PollingEvent::FetchSucceeded {
                generation,
                response,
            } => {
                self.handle_fetch_succeeded(generation, response, &mut effects);
            }
            PollingEvent::FetchFailed {
                generation,
                status,
                retry_after,
                retryable,
                jitter_unit,
                now,
            } => {
                self.handle_fetch_failed(
                    generation,
                    status,
                    retry_after,
                    retryable,
                    jitter_unit,
                    now,
                    &mut effects,
                );
            }
        }

        (self, effects)
    }

    fn handle_fetch_succeeded(
        &mut self,
        generation: ProviderGeneration,
        response: PollingFetchOutcome,
        effects: &mut Vec<PollingEffect>,
    ) {
        if self.phase == PollingPhase::Fatal || !self.in_flight || generation != self.generation {
            return;
        }

        self.in_flight = false;
        self.consecutive_failures = 0;
        self.auth_grace.reset();

        match response {
            PollingFetchOutcome::Updated {
                etag,
                version,
                flags_changed,
            } => {
                let config_changed = self.has_snapshot && flags_changed;

                self.etag = etag;
                self.version = version;

                if !self.has_snapshot {
                    self.has_snapshot = true;
                    self.emitted_init_error = false;
                    self.phase = PollingPhase::Ready;
                    effects.push(PollingEffect::EmitStatus {
                        event: ProviderEvent::Ready,
                        fatal: false,
                    });
                } else if self.phase != PollingPhase::Ready {
                    self.phase = PollingPhase::Ready;
                    effects.push(PollingEffect::EmitStatus {
                        event: ProviderEvent::Ready,
                        fatal: false,
                    });
                    if config_changed {
                        effects.push(PollingEffect::EmitStatus {
                            event: ProviderEvent::ConfigurationChanged,
                            fatal: false,
                        });
                    }
                } else if config_changed {
                    effects.push(PollingEffect::EmitStatus {
                        event: ProviderEvent::ConfigurationChanged,
                        fatal: false,
                    });
                }
            }
            PollingFetchOutcome::NotModified { etag } => {
                if etag.is_some() {
                    self.etag = etag;
                }
                // Never emit Ready before a valid snapshot exists.
                if self.has_snapshot && self.phase == PollingPhase::Stale {
                    self.phase = PollingPhase::Ready;
                    effects.push(PollingEffect::EmitStatus {
                        event: ProviderEvent::Ready,
                        fatal: false,
                    });
                }
            }
        }

        effects.push(PollingEffect::ScheduleTimer {
            delay: self.poll_interval,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_fetch_failed(
        &mut self,
        generation: ProviderGeneration,
        status: Option<StatusCode>,
        retry_after: Option<Duration>,
        retryable: bool,
        jitter_unit: f64,
        now: Instant,
        effects: &mut Vec<PollingEffect>,
    ) {
        if self.phase == PollingPhase::Fatal || !self.in_flight || generation != self.generation {
            return;
        }

        self.in_flight = false;

        let is_auth = is_auth_failure(status);
        if is_auth {
            let escalate_fatal =
                !self.has_snapshot || self.auth_grace.record_post_init_failure(now, false);
            if escalate_fatal {
                self.phase = PollingPhase::Fatal;
                effects.push(PollingEffect::CancelTimers);
                effects.push(PollingEffect::EmitStatus {
                    event: ProviderEvent::Error,
                    fatal: true,
                });
                return;
            }
        }

        self.consecutive_failures = self.consecutive_failures.saturating_add(1);

        if self.has_snapshot {
            if self.phase != PollingPhase::Stale
                && (is_auth || self.consecutive_failures >= self.stale_after_failures)
            {
                self.phase = PollingPhase::Stale;
                effects.push(PollingEffect::EmitStatus {
                    event: ProviderEvent::Stale,
                    fatal: false,
                });
            }
        } else if !self.emitted_init_error {
            self.emitted_init_error = true;
            effects.push(PollingEffect::EmitStatus {
                event: ProviderEvent::Error,
                fatal: false,
            });
        }

        let effective_retryable = retryable || is_auth;
        let delay = if let Some(ra) = retry_after {
            ra.min(MAX_RETRY_AFTER_CAP)
        } else if effective_retryable {
            self.retry_policy
                .next_delay(
                    self.consecutive_failures.saturating_sub(1),
                    None,
                    jitter_unit,
                )
                .unwrap_or(self.poll_interval)
        } else {
            self.poll_interval
        };

        effects.push(PollingEffect::ScheduleTimer { delay });
    }
}

// ============================================================================
// Client / OFREP Bulk + SSE Streaming State Machine
// ============================================================================

/// Monotonic generation identifier for a single SSE connection attempt.
///
/// Emitted in [`ClientStreamEffect::ConnectSse`] and echoed on every SSE input
/// event so stale events from a previously replaced, paused, or closed stream
/// are deterministically ignored.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SseConnectionId(u64);

impl SseConnectionId {
    /// Initial connection identifier (`0`) before any SSE connection has opened.
    pub const INITIAL: Self = Self(0);

    /// Creates an [`SseConnectionId`] from a raw integer value.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Returns the numeric connection identifier.
    #[must_use]
    pub const fn value(self) -> u64 {
        self.0
    }

    /// Advances to the next monotonic connection identifier.
    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

impl fmt::Display for SseConnectionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// High-level provider lifecycle phase for [`ClientStreamState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClientStreamPhase {
    /// No bulk snapshot has been loaded yet.
    Uninitialized,
    /// A valid bulk snapshot is loaded for the active context.
    Ready,
    /// A snapshot is loaded, but recent refresh/stream failures marked it stale.
    Stale,
    /// A static context change is actively reconciling against the server.
    Reconciling,
    /// Fatal bulk-API authentication error (`401`/`403`) stopped operations until shutdown.
    Fatal,
    /// Terminal state after [`ClientStreamEvent::Shutdown`].
    ShutDown,
}

/// 3-state static context reconciliation status ensuring fetches never overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReconciliationState {
    /// No context reconciliation is currently active.
    Idle,
    /// A context change occurred while paused or after a transient error and
    /// awaits the next resume, retry, or poll tick.
    Pending,
    /// A bulk evaluation fetch for `target_context_rev` is in flight.
    Running {
        /// Context revision being reconciled by the active fetch.
        target_context_rev: u64,
    },
    /// A fetch is in flight, and a newer context revision arrived in the meantime.
    RunningDirty {
        /// Context revision of the currently executing fetch.
        active_context_rev: u64,
        /// Latest context revision queued to run after the active fetch finishes.
        pending_context_rev: u64,
    },
}

/// Coalesced SSE refetch hint queued while a bulk fetch is already in flight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingHint {
    /// Follow-up versioned fetch carrying `?flagConfigEtag=<version>`.
    Versioned(ConfigVersion),
    /// Follow-up unversioned fetch from a versionless `refetchEvaluation` frame
    /// (keeps SSE discovery enabled if disconnected).
    Unversioned,
    /// Follow-up unversioned fetch after an explicit `deleted`/`revoked` frame
    /// (does not request a new SSE ticket).
    Deleted,
}

/// SSE transport connection state tracked inside [`ClientStreamState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SseConnectionState {
    /// Not connected and no reconnect timer is armed.
    Disconnected,
    /// A single-use ticket was issued and the SSE stream is opening.
    Connecting,
    /// The SSE stream is open and delivering configuration hints.
    Connected,
    /// Waiting for [`ClientStreamEvent::ReconnectTimerFired`] before reconnecting.
    Backoff,
    /// Permanently stopped (due to bulk-API `401`/`403` auth revocation or shutdown).
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthStatus {
    Active,
    Revoked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SseMode {
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapshotStatus {
    Unloaded { init_error_emitted: bool },
    Loaded,
}

/// Mutually exclusive bulk-fetch timer ownership: retry / `Retry-After` backoff
/// and periodic fallback polling never overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BulkTimerState {
    None,
    RetryArmed {
        /// `true` when this retry timer represents an authoritative server
        /// `Retry-After` deadline (e.g. `429` / `503` with `Retry-After`).
        retry_after: bool,
    },
    PollArmed,
}

impl BulkTimerState {
    const fn is_retry_armed(self) -> bool {
        matches!(self, Self::RetryArmed { .. })
    }

    const fn is_retry_after_active(self) -> bool {
        matches!(self, Self::RetryArmed { retry_after: true })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InFlightFetch {
    context_rev: u64,
    requested_sse: bool,
    /// Unapplied versioned SSE hint targeted by this fetch, if any.
    ///
    /// Restored into `pending_hint` if the fetch fails without a newer
    /// superseding hint so retries keep `?flagConfigEtag=<version>`.
    active_hint: Option<ConfigVersion>,
    /// Whether this fetch carried `?flagConfigEtag=...` (from either
    /// `active_hint` or `hinted_version_floor`).
    used_versioned_refresh: bool,
}

/// Input events driving [`ClientStreamState`].
pub enum ClientStreamEvent {
    /// Starts initial bulk evaluation and SSE discovery.
    Start,
    /// An in-flight OFREP bulk fetch returned `200 OK`.
    BulkFetchSucceeded {
        /// Generation token from the originating [`ClientStreamEffect::FetchBulk`].
        generation: ProviderGeneration,
        /// Context revision evaluated by the request.
        context_rev: u64,
        /// Optional configuration version from `metadata.version`.
        version: Option<ConfigVersion>,
        /// Optional `ETag` header from the response.
        etag: Option<Etag>,
        /// Whether any evaluated flag entry was added, removed, or modified compared
        /// to the previously loaded snapshot.
        flags_changed: bool,
        /// Optional move-only single-use SSE ticket.
        ticket: Option<EventTicket>,
        /// Optional sanitized SSE stream URL paired with `ticket`.
        stream_url: Option<Url>,
    },
    /// An in-flight OFREP bulk fetch returned `304 Not Modified`.
    BulkFetchNotModified {
        /// Generation token from the originating [`ClientStreamEffect::FetchBulk`].
        generation: ProviderGeneration,
        /// Context revision evaluated by the request.
        context_rev: u64,
        /// Optional refreshed `ETag` header.
        etag: Option<Etag>,
    },
    /// An in-flight OFREP bulk fetch failed.
    BulkFetchFailed {
        /// Generation token from the originating [`ClientStreamEffect::FetchBulk`].
        generation: ProviderGeneration,
        /// Context revision evaluated by the request.
        context_rev: u64,
        /// Optional HTTP status code if the server responded.
        status: Option<StatusCode>,
        /// Optional parsed `Retry-After` duration.
        retry_after: Option<Duration>,
        /// Whether the failure is transient.
        retryable: bool,
        /// Deterministic jitter input in `[0.0, 1.0)`.
        jitter_unit: f64,
        /// Injected monotonic timestamp of the failure (used for [`AuthFailurePolicy::Grace`]).
        now: Instant,
    },
    /// The SSE stream handshake completed and is now receiving events.
    SseConnected {
        /// Connection generation token from [`ClientStreamEffect::ConnectSse`].
        connection_id: SseConnectionId,
    },
    /// An SSE `changed` / `refetchEvaluation` hint arrived.
    ///
    /// `version: Some(v)` triggers a versioned `?flagConfigEtag=v` fetch;
    /// `version: None` (versionless `refetchEvaluation`) triggers an unversioned
    /// bulk fetch while keeping SSE discovery enabled.
    SseHintReceived {
        /// Connection generation token from [`ClientStreamEffect::ConnectSse`].
        connection_id: SseConnectionId,
        /// Target configuration version advertised by the SSE stream, if present.
        version: Option<ConfigVersion>,
    },
    /// An explicit SSE `deleted` / `revoked` frame arrived.
    SseDeleted {
        /// Connection generation token from [`ClientStreamEffect::ConnectSse`].
        connection_id: SseConnectionId,
    },
    /// The SSE stream closed or failed to connect.
    ///
    /// - HTTP `401` (expired/rejected single-use ticket) transitions SSE to
    ///   `Backoff` to rediscover a fresh ticket on the next bulk fetch without
    ///   revoking provider auth.
    /// - HTTP `403` (policy rollback / notifications disabled) drops SSE to
    ///   polling fallback (`Disconnected` + `SchedulePollTimer`) without
    ///   revoking provider auth.
    SseDisconnected {
        /// Connection generation token from [`ClientStreamEffect::ConnectSse`].
        connection_id: SseConnectionId,
        /// Whether reconnecting after backoff is permitted.
        retryable: bool,
        /// Optional HTTP status code from the SSE endpoint.
        status: Option<StatusCode>,
        /// Optional parsed `Retry-After` duration.
        retry_after: Option<Duration>,
        /// Deterministic jitter input in `[0.0, 1.0)`.
        jitter_unit: f64,
    },
    /// The SSE reconnect backoff timer fired.
    ReconnectTimerFired,
    /// The bulk-fetch retry timer fired.
    RetryTimerFired,
    /// The periodic fallback poll timer fired (non-SSE cohort / rollback / recovery).
    PollTimerFired,
    /// The static evaluation context changed to `context_rev`.
    ContextChanged {
        /// Monotonic revision identifying the new static context.
        context_rev: u64,
        /// Whether the caller cleared the cached snapshot (for example due to an
        /// identity change under [`ReconcileSnapshotPolicy`](crate::providers::ReconcileSnapshotPolicy)).
        ///
        /// Clearing resets snapshot presence, `ETag`, and `version` while preserving
        /// `ever_loaded` so post-init `401`/`403` failures continue using [`AuthFailurePolicy`].
        clear_snapshot: bool,
        /// Injected monotonic timestamp used to evaluate any active
        /// `Retry-After` rate-limit deadline.
        now: Instant,
    },
    /// The static evaluation context failed validation and is now invalid until
    /// replaced by a subsequent valid [`Self::ContextChanged`].
    ContextInvalidated {
        /// Monotonic revision identifying the invalid static context.
        context_rev: u64,
        /// Whether the caller cleared the cached snapshot (for example due to an
        /// identity change under [`ReconcileSnapshotPolicy`](crate::providers::ReconcileSnapshotPolicy)).
        clear_snapshot: bool,
        /// Injected monotonic timestamp used to evaluate and preserve any active
        /// `Retry-After` rate-limit deadline.
        now: Instant,
    },
    /// Pauses background SSE/polling cleanly without signaling an error.
    Pause {
        /// Injected monotonic timestamp used to freeze any active auth-grace timer.
        now: Instant,
    },
    /// Resumes background refreshes and SSE reconnection after [`Self::Pause`].
    Resume {
        /// Injected monotonic timestamp used to re-anchor any active auth-grace timer
        /// and evaluate any remaining `Retry-After` rate-limit deadline.
        now: Instant,
    },
    /// Permanently shuts down the client stream state machine.
    Shutdown,
}

impl fmt::Debug for ClientStreamEvent {
    #[allow(clippy::too_many_lines)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Start => f.write_str("Start"),
            Self::BulkFetchSucceeded {
                generation,
                context_rev,
                version,
                etag,
                flags_changed,
                ticket,
                stream_url,
            } => f
                .debug_struct("BulkFetchSucceeded")
                .field("generation", generation)
                .field("context_rev", context_rev)
                .field("version", version)
                .field("etag", etag)
                .field("flags_changed", flags_changed)
                .field("has_ticket", &ticket.is_some())
                .field("stream_url", &stream_url.as_ref().map(sanitize_url))
                .finish(),
            Self::BulkFetchNotModified {
                generation,
                context_rev,
                etag,
            } => f
                .debug_struct("BulkFetchNotModified")
                .field("generation", generation)
                .field("context_rev", context_rev)
                .field("etag", etag)
                .finish(),
            Self::BulkFetchFailed {
                generation,
                context_rev,
                status,
                retry_after,
                retryable,
                jitter_unit,
                now,
            } => f
                .debug_struct("BulkFetchFailed")
                .field("generation", generation)
                .field("context_rev", context_rev)
                .field("status", status)
                .field("retry_after", retry_after)
                .field("retryable", retryable)
                .field("jitter_unit", jitter_unit)
                .field("now", now)
                .finish(),
            Self::SseConnected { connection_id } => f
                .debug_struct("SseConnected")
                .field("connection_id", connection_id)
                .finish(),
            Self::SseHintReceived {
                connection_id,
                version,
            } => f
                .debug_struct("SseHintReceived")
                .field("connection_id", connection_id)
                .field("version", version)
                .finish(),
            Self::SseDeleted { connection_id } => f
                .debug_struct("SseDeleted")
                .field("connection_id", connection_id)
                .finish(),
            Self::SseDisconnected {
                connection_id,
                retryable,
                status,
                retry_after,
                jitter_unit,
            } => f
                .debug_struct("SseDisconnected")
                .field("connection_id", connection_id)
                .field("retryable", retryable)
                .field("status", status)
                .field("retry_after", retry_after)
                .field("jitter_unit", jitter_unit)
                .finish(),
            Self::ReconnectTimerFired => f.write_str("ReconnectTimerFired"),
            Self::RetryTimerFired => f.write_str("RetryTimerFired"),
            Self::PollTimerFired => f.write_str("PollTimerFired"),
            Self::ContextChanged {
                context_rev,
                clear_snapshot,
                now,
            } => f
                .debug_struct("ContextChanged")
                .field("context_rev", context_rev)
                .field("clear_snapshot", clear_snapshot)
                .field("now", now)
                .finish(),
            Self::ContextInvalidated {
                context_rev,
                clear_snapshot,
                now,
            } => f
                .debug_struct("ContextInvalidated")
                .field("context_rev", context_rev)
                .field("clear_snapshot", clear_snapshot)
                .field("now", now)
                .finish(),
            Self::Pause { now } => f.debug_struct("Pause").field("now", now).finish(),
            Self::Resume { now } => f.debug_struct("Resume").field("now", now).finish(),
            Self::Shutdown => f.write_str("Shutdown"),
        }
    }
}

/// Side-effect commands emitted by [`ClientStreamState::transition`].
///
/// Every `Schedule*Timer` effect replaces any existing timer of that kind.
pub enum ClientStreamEffect {
    /// Execute a `POST /ofrep/v1/evaluate/flags` request.
    FetchBulk {
        /// Monotonic generation token for stale-response rejection.
        generation: ProviderGeneration,
        /// Static context revision to evaluate.
        context_rev: u64,
        /// Optional `If-None-Match` validator.
        if_none_match: Option<Etag>,
        /// Optional `?flagConfigEtag=<version>` hint from an SSE event.
        flag_config_etag: Option<ConfigVersion>,
        /// Whether to send `flagship-event-stream: sse` to discover an SSE ticket.
        request_event_stream: bool,
    },
    /// Open an SSE stream tagged with `connection_id`, consuming the move-only
    /// single-use `ticket`.
    ConnectSse {
        /// Monotonic connection generation ID echoed back on all SSE events.
        connection_id: SseConnectionId,
        /// Base SSE endpoint URL (ticket stripped).
        stream_url: Url,
        /// Move-only single-use SSE ticket.
        ticket: EventTicket,
    },
    /// Cleanly close any active or connecting SSE connection.
    DisconnectSse,
    /// Schedule (replacing any existing retry timer and cancelling any armed
    /// fallback poll timer) [`ClientStreamEvent::RetryTimerFired`] after `delay`.
    ScheduleRetryTimer {
        /// Backoff delay before retrying the bulk fetch.
        delay: Duration,
    },
    /// Schedule (replacing any existing reconnect timer)
    /// [`ClientStreamEvent::ReconnectTimerFired`] after `delay`.
    ScheduleReconnectTimer {
        /// Backoff delay before discovering a fresh SSE ticket and reconnecting.
        delay: Duration,
    },
    /// Schedule (replacing any existing poll timer)
    /// [`ClientStreamEvent::PollTimerFired`] after `delay`.
    SchedulePollTimer {
        /// Polling interval for non-SSE accounts, SSE `403` rollback, or recovery.
        delay: Duration,
    },
    /// Cancel an armed bulk-fetch retry timer without disturbing SSE reconnect
    /// or fallback poll timers (emitted when an out-of-band bulk fetch succeeds).
    CancelRetryTimer,
    /// Cancel an armed SSE reconnect backoff timer without disturbing bulk-fetch
    /// retry timers (emitted when post-init auth grace disconnects SSE so the
    /// recovering bulk retry rediscovers a fresh ticket).
    CancelReconnectTimer,
    /// Cancel an armed fallback poll timer without disturbing bulk-fetch retry
    /// timers (emitted when context invalidation preserves an active
    /// `Retry-After` timer).
    CancelPollTimer,
    /// Cancel all pending retry, reconnect, and poll timers.
    CancelTimers,
    /// Emit an OpenFeature provider lifecycle status event.
    EmitStatus {
        /// OpenFeature event kind.
        event: ProviderEvent,
        /// `true` when entering [`ClientStreamPhase::Fatal`].
        fatal: bool,
    },
}

impl fmt::Debug for ClientStreamEffect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FetchBulk {
                generation,
                context_rev,
                if_none_match,
                flag_config_etag,
                request_event_stream,
            } => f
                .debug_struct("FetchBulk")
                .field("generation", generation)
                .field("context_rev", context_rev)
                .field("if_none_match", if_none_match)
                .field("flag_config_etag", flag_config_etag)
                .field("request_event_stream", request_event_stream)
                .finish(),
            Self::ConnectSse {
                connection_id,
                stream_url,
                ticket,
            } => f
                .debug_struct("ConnectSse")
                .field("connection_id", connection_id)
                .field("stream_url", &sanitize_url(stream_url))
                .field("ticket", ticket)
                .finish(),
            Self::DisconnectSse => f.write_str("DisconnectSse"),
            Self::ScheduleRetryTimer { delay } => f
                .debug_struct("ScheduleRetryTimer")
                .field("delay", delay)
                .finish(),
            Self::ScheduleReconnectTimer { delay } => f
                .debug_struct("ScheduleReconnectTimer")
                .field("delay", delay)
                .finish(),
            Self::SchedulePollTimer { delay } => f
                .debug_struct("SchedulePollTimer")
                .field("delay", delay)
                .finish(),
            Self::CancelRetryTimer => f.write_str("CancelRetryTimer"),
            Self::CancelReconnectTimer => f.write_str("CancelReconnectTimer"),
            Self::CancelPollTimer => f.write_str("CancelPollTimer"),
            Self::CancelTimers => f.write_str("CancelTimers"),
            Self::EmitStatus { event, fatal } => f
                .debug_struct("EmitStatus")
                .field("event", event)
                .field("fatal", fatal)
                .finish(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContextValidity {
    Valid,
    Invalid,
}

impl ContextValidity {
    const fn is_invalid(self) -> bool {
        matches!(self, Self::Invalid)
    }
}

/// Pure deterministic state machine coordinating OFREP bulk fetches, SSE
/// configuration notifications, fallback polling, pause/resume, and 3-state
/// static context reconciliation.
///
/// # `flagConfigEtag` and `ContextChanged` Interaction
///
/// Ordinary unhinted bulk evaluations may be served from a short-lived edge
/// cache, whereas requests carrying `?flagConfigEtag=<version>` request a
/// version-consistent evaluation response (and may return `503` if the hinted
/// refresh path is temporarily unavailable).
///
/// - When an SSE versioned hint is pending, `ContextChanged` carries that hint
///   as `flag_config_etag` (and tracks it as an unapplied `active_hint` so any
///   transient failure preserves it across retries).
/// - When the current snapshot was obtained via a versioned refresh,
///   `hinted_version_floor` remembers that version so an immediate
///   `ContextChanged` passes `flag_config_etag = Some(floor)` and cannot
///   regress to an older cached configuration version. If a floor-only fetch
///   fails (e.g. `503`), the floor is cleared so retry can fall back to
///   ordinary unhinted reads, whereas unapplied SSE hints remain
///   pinned until satisfied or superseded.
/// - If an ordinary `ContextChanged` fetch completes with an older cached
///   version while a newer versioned hint arrived in flight, post-fetch hint
///   draining immediately launches a follow-up `?flagConfigEtag=<version>`
///   refresh.
#[derive(Debug, Clone, PartialEq)]
pub struct ClientStreamState {
    phase: ClientStreamPhase,
    generation: ProviderGeneration,
    snapshot_status: SnapshotStatus,
    ever_loaded: bool,
    version: Option<ConfigVersion>,
    hinted_version_floor: Option<ConfigVersion>,
    etag: Option<Etag>,
    context_revision: u64,
    context_validity: ContextValidity,
    in_flight: Option<InFlightFetch>,
    reconciliation: ReconciliationState,
    paused: bool,
    auth_status: AuthStatus,
    auth_grace: AuthGraceTracker,
    sse_mode: SseMode,
    sse_state: SseConnectionState,
    active_sse_connection_id: SseConnectionId,
    pending_hint: Option<PendingHint>,
    pending_sse_reconnect: bool,
    bulk_timer: BulkTimerState,
    rate_limit_until: Option<Instant>,
    consecutive_fetch_failures: u32,
    consecutive_sse_failures: u32,
    poll_interval: Option<Duration>,
    retry_policy: RetryPolicy,
    sse_retry_policy: RetryPolicy,
}

impl ClientStreamState {
    /// Creates a new [`ClientStreamState`] in [`ClientStreamPhase::Uninitialized`]
    /// with [`DEFAULT_CLIENT_POLL_INTERVAL`] fallback polling enabled.
    #[must_use]
    pub const fn new(retry_policy: RetryPolicy, sse_retry_policy: RetryPolicy) -> Self {
        Self {
            phase: ClientStreamPhase::Uninitialized,
            generation: ProviderGeneration::INITIAL,
            snapshot_status: SnapshotStatus::Unloaded {
                init_error_emitted: false,
            },
            ever_loaded: false,
            version: None,
            hinted_version_floor: None,
            etag: None,
            context_revision: 0,
            context_validity: ContextValidity::Valid,
            in_flight: None,
            reconciliation: ReconciliationState::Idle,
            paused: false,
            auth_status: AuthStatus::Active,
            auth_grace: AuthGraceTracker::default_policy(),
            sse_mode: SseMode::Enabled,
            sse_state: SseConnectionState::Disconnected,
            active_sse_connection_id: SseConnectionId::INITIAL,
            pending_hint: None,
            pending_sse_reconnect: false,
            bulk_timer: BulkTimerState::None,
            rate_limit_until: None,
            consecutive_fetch_failures: 0,
            consecutive_sse_failures: 0,
            poll_interval: Some(DEFAULT_CLIENT_POLL_INTERVAL),
            retry_policy,
            sse_retry_policy,
        }
    }

    /// Configures the [`AuthFailurePolicy`] governing post-initialization
    /// `401`/`403` escalation to [`ClientStreamPhase::Fatal`].
    #[must_use]
    pub fn with_auth_failure_policy(mut self, policy: AuthFailurePolicy) -> Self {
        self.auth_grace.set_policy(policy);
        self
    }

    /// Returns the configured [`AuthFailurePolicy`].
    #[must_use]
    pub const fn auth_failure_policy(&self) -> AuthFailurePolicy {
        self.auth_grace.policy()
    }

    /// Returns the count of consecutive post-init bulk `401`/`403` failures
    /// in the current auth-grace streak.
    #[must_use]
    pub const fn consecutive_auth_failures(&self) -> u32 {
        self.auth_grace.consecutive_failures()
    }

    /// Returns `true` once at least one current-context bulk snapshot has been
    /// loaded during this provider's lifetime (preserved even if a subsequent
    /// identity change temporarily clears the snapshot).
    #[must_use]
    pub const fn ever_loaded(&self) -> bool {
        self.ever_loaded
    }

    /// Configures the fallback poll interval used when SSE is unavailable
    /// (non-SSE accounts, SSE `403` rollback, or non-retryable failures).
    ///
    /// Passing `None` or `Some(Duration::ZERO)` disables fallback polling.
    ///
    /// # Caveats When Disabling Polling
    ///
    /// Disabling fallback polling (`None` or `Some(Duration::ZERO)`) disables
    /// automatic periodic recovery after non-retryable bulk fetch failures
    /// (e.g., HTTP `400`/`404`) or SSE `403` policy rollbacks /
    /// notifications-disabled responses. When polling is disabled and one of
    /// those conditions occurs, the reducer will not arm a
    /// [`ClientStreamEffect::SchedulePollTimer`]; recovery relies on an
    /// explicit trigger such as [`ClientStreamEvent::ContextChanged`],
    /// [`ClientStreamEvent::Pause`] / [`ClientStreamEvent::Resume`], or a
    /// manual retry / [`ClientStreamEvent::Start`].
    #[must_use]
    pub fn with_poll_interval(mut self, interval: Option<Duration>) -> Self {
        self.poll_interval = interval.filter(|d| !d.is_zero());
        self
    }

    /// Returns the configured fallback poll interval, if enabled.
    #[must_use]
    pub const fn poll_interval(&self) -> Option<Duration> {
        self.poll_interval
    }

    /// Enables or disables SSE configuration notification discovery (default `true`).
    ///
    /// When set to `false`, [`SseConnectionState`] starts in
    /// [`SseConnectionState::Stopped`], bulk fetches never set
    /// `request_event_stream = true`, and ordinary periodic polls attach
    /// `If-None-Match` so servers can answer with `304 Not Modified`.
    #[must_use]
    pub const fn with_sse_enabled(mut self, enabled: bool) -> Self {
        self.sse_mode = if enabled {
            SseMode::Enabled
        } else {
            SseMode::Disabled
        };
        if !enabled {
            self.sse_state = SseConnectionState::Stopped;
        } else if !self.is_auth_stopped()
            && !matches!(
                self.phase,
                ClientStreamPhase::Fatal | ClientStreamPhase::ShutDown
            )
            && matches!(self.sse_state, SseConnectionState::Stopped)
        {
            self.sse_state = SseConnectionState::Disconnected;
        }
        self
    }

    /// Returns whether SSE notification discovery is enabled.
    #[must_use]
    pub const fn sse_enabled(&self) -> bool {
        matches!(self.sse_mode, SseMode::Enabled)
    }

    /// Returns the current lifecycle phase.
    #[must_use]
    pub const fn phase(&self) -> ClientStreamPhase {
        self.phase
    }

    /// Returns the current bulk-fetch generation token.
    #[must_use]
    pub const fn generation(&self) -> ProviderGeneration {
        self.generation
    }

    /// Returns the active SSE connection generation identifier.
    #[must_use]
    pub const fn active_sse_connection_id(&self) -> SseConnectionId {
        self.active_sse_connection_id
    }

    /// Returns `true` once a valid bulk snapshot has been stored.
    #[must_use]
    pub const fn has_snapshot(&self) -> bool {
        matches!(self.snapshot_status, SnapshotStatus::Loaded)
    }

    /// Returns the current configuration version, if known.
    #[must_use]
    pub const fn version(&self) -> Option<&ConfigVersion> {
        self.version.as_ref()
    }

    /// Returns the current `ETag` validator, if known.
    #[must_use]
    pub const fn etag(&self) -> Option<&Etag> {
        self.etag.as_ref()
    }

    /// Returns the active static context revision.
    #[must_use]
    pub const fn context_revision(&self) -> u64 {
        self.context_revision
    }

    /// Returns the current 3-state static reconciliation status.
    #[must_use]
    pub const fn reconciliation(&self) -> ReconciliationState {
        self.reconciliation
    }

    /// Returns `true` if the provider is currently paused.
    #[must_use]
    pub const fn is_paused(&self) -> bool {
        self.paused
    }

    /// Returns `true` if authentication was permanently revoked by a bulk-API `401`/`403`.
    #[must_use]
    pub const fn is_auth_stopped(&self) -> bool {
        matches!(self.auth_status, AuthStatus::Revoked)
    }

    /// Returns the current SSE connection state.
    #[must_use]
    pub const fn sse_state(&self) -> SseConnectionState {
        self.sse_state
    }

    /// Returns `true` if a bulk evaluation fetch is currently in flight.
    #[must_use]
    pub const fn refresh_in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    /// Returns `true` if an SSE discovery/reconnect fetch is queued to run once
    /// the current non-SSE bulk fetch finishes.
    #[must_use]
    pub const fn pending_sse_reconnect(&self) -> bool {
        self.pending_sse_reconnect
    }

    /// Returns the currently coalesced pending SSE hint, if any.
    #[must_use]
    pub const fn pending_hint(&self) -> Option<&PendingHint> {
        self.pending_hint.as_ref()
    }

    /// Returns `true` if the active static evaluation context is invalid until
    /// replaced by a valid [`ClientStreamEvent::ContextChanged`].
    #[must_use]
    pub const fn is_context_invalid(&self) -> bool {
        self.context_validity.is_invalid()
    }

    /// Returns the active authoritative `Retry-After` rate-limit deadline, if any.
    #[must_use]
    pub const fn rate_limit_until(&self) -> Option<Instant> {
        self.rate_limit_until
    }

    /// Returns `true` while an authoritative server `Retry-After` backoff window
    /// owns the next bulk fetch (including across pause/resume or context invalidation
    /// until the deadline elapses).
    #[must_use]
    pub const fn is_retry_after_active(&self) -> bool {
        self.bulk_timer.is_retry_after_active() || self.rate_limit_until.is_some()
    }

    /// Completes an in-flight bulk fetch whose response was superseded by a newer
    /// context target before `OwnerCommand::ContextChanged` was processed.
    ///
    /// Clears `in_flight` and resets retry/auth-grace counters without publishing
    /// a snapshot, advancing `ever_loaded`, updating `version`/`etag`, or emitting
    /// `Ready`/`ContextChanged`/`ConfigurationChanged`.
    pub(crate) fn complete_superseded_bulk_fetch(
        &mut self,
        generation: ProviderGeneration,
        clear_snapshot: bool,
    ) -> Vec<ClientStreamEffect> {
        let mut effects = Vec::new();
        if matches!(
            self.phase,
            ClientStreamPhase::Fatal | ClientStreamPhase::ShutDown
        ) || generation != self.generation
        {
            return effects;
        }
        let Some(active) = self.in_flight.take() else {
            return effects;
        };

        self.consecutive_fetch_failures = 0;
        self.auth_grace.reset();
        self.rate_limit_until = None;
        if self.bulk_timer.is_retry_armed() {
            self.bulk_timer = BulkTimerState::None;
            effects.push(ClientStreamEffect::CancelRetryTimer);
        }

        if clear_snapshot {
            self.snapshot_status = SnapshotStatus::Unloaded {
                init_error_emitted: false,
            };
            self.version = None;
            self.etag = None;
            if matches!(
                self.phase,
                ClientStreamPhase::Ready
                    | ClientStreamPhase::Stale
                    | ClientStreamPhase::Reconciling
            ) {
                self.phase = ClientStreamPhase::Uninitialized;
            }
        }

        if let Some(hint_ver) = active.active_hint
            && !self.paused
            && !matches!(
                self.pending_hint,
                Some(PendingHint::Versioned(_) | PendingHint::Deleted)
            )
        {
            self.pending_hint = Some(PendingHint::Versioned(hint_ver));
        }

        if matches!(
            self.reconciliation,
            ReconciliationState::Running { .. } | ReconciliationState::RunningDirty { .. }
        ) {
            self.reconciliation = ReconciliationState::Idle;
        }

        if !self.paused
            && !self.context_validity.is_invalid()
            && self.has_snapshot()
            && self.reconciliation == ReconciliationState::Idle
            && self.bulk_timer == BulkTimerState::None
            && (self.sse_state == SseConnectionState::Disconnected || !self.sse_enabled())
        {
            self.maybe_schedule_poll_timer(&mut effects);
        }

        effects
    }

    #[allow(clippy::too_many_lines)]
    fn handle_context_invalidated(
        &mut self,
        context_rev: u64,
        clear_snapshot: bool,
        now: Instant,
        effects: &mut Vec<ClientStreamEffect>,
    ) {
        if matches!(
            self.phase,
            ClientStreamPhase::Fatal | ClientStreamPhase::ShutDown
        ) {
            return;
        }
        self.context_validity = ContextValidity::Invalid;
        if self
            .rate_limit_until
            .is_some_and(|deadline| now >= deadline)
        {
            self.rate_limit_until = None;
        }
        let active_rate_limit = self.rate_limit_until;

        if clear_snapshot {
            self.snapshot_status = SnapshotStatus::Unloaded {
                init_error_emitted: true,
            };
            self.version = None;
            self.etag = None;
            self.hinted_version_floor = None;
            self.context_revision = context_rev;
            self.generation = self.generation.next();
            self.in_flight = None;
            self.reconciliation = ReconciliationState::Idle;
            self.pending_hint = None;
            self.pending_sse_reconnect = false;
            if matches!(
                self.phase,
                ClientStreamPhase::Ready
                    | ClientStreamPhase::Stale
                    | ClientStreamPhase::Reconciling
            ) {
                self.phase = ClientStreamPhase::Uninitialized;
            }
            self.disconnect_sse_if_needed(SseConnectionState::Disconnected, effects);

            if let Some(deadline) = active_rate_limit {
                if self.paused {
                    self.bulk_timer = BulkTimerState::None;
                    effects.push(ClientStreamEffect::CancelTimers);
                } else {
                    if !self.bulk_timer.is_retry_after_active() {
                        self.bulk_timer = BulkTimerState::RetryArmed { retry_after: true };
                        effects.push(ClientStreamEffect::ScheduleRetryTimer {
                            delay: deadline.saturating_duration_since(now),
                        });
                    }
                    effects.push(ClientStreamEffect::CancelPollTimer);
                    effects.push(ClientStreamEffect::CancelReconnectTimer);
                }
            } else {
                self.bulk_timer = BulkTimerState::None;
                effects.push(ClientStreamEffect::CancelTimers);
            }
        } else {
            // Same-identity invalid context: retain cached snapshot as Stale,
            // cancel any doomed in-flight fetch (preserving unapplied versioned
            // SSE hints), and block background fetches until replaced by a valid
            // `ContextChanged` — while keeping any active `Retry-After` deadline.
            self.context_revision = context_rev;
            if let Some(active) = self.in_flight.take() {
                self.generation = self.generation.next();
                if let Some(hint_ver) = active.active_hint {
                    if !self.paused
                        && !matches!(
                            self.pending_hint,
                            Some(PendingHint::Versioned(_) | PendingHint::Deleted)
                        )
                    {
                        self.pending_hint = Some(PendingHint::Versioned(hint_ver));
                    }
                } else if active.used_versioned_refresh {
                    self.hinted_version_floor = None;
                }
            }
            self.reconciliation = ReconciliationState::Idle;
            if self.has_snapshot() && self.phase != ClientStreamPhase::Stale {
                self.phase = ClientStreamPhase::Stale;
            }
            if self.sse_state == SseConnectionState::Backoff {
                self.sse_state = SseConnectionState::Disconnected;
                self.pending_sse_reconnect = false;
                effects.push(ClientStreamEffect::CancelReconnectTimer);
            }
            if let Some(deadline) = active_rate_limit {
                if self.paused {
                    self.bulk_timer = BulkTimerState::None;
                    effects.push(ClientStreamEffect::CancelTimers);
                } else {
                    if !self.bulk_timer.is_retry_after_active() {
                        self.bulk_timer = BulkTimerState::RetryArmed { retry_after: true };
                        effects.push(ClientStreamEffect::ScheduleRetryTimer {
                            delay: deadline.saturating_duration_since(now),
                        });
                    }
                    effects.push(ClientStreamEffect::CancelPollTimer);
                }
            } else {
                match self.bulk_timer {
                    BulkTimerState::None => {}
                    BulkTimerState::PollArmed => {
                        self.bulk_timer = BulkTimerState::None;
                        effects.push(ClientStreamEffect::CancelPollTimer);
                    }
                    BulkTimerState::RetryArmed { .. } => {
                        self.bulk_timer = BulkTimerState::None;
                        effects.push(ClientStreamEffect::CancelRetryTimer);
                    }
                }
            }
        }
    }

    /// Pure state transition function: consumes `(self, event)` and returns
    /// `(next_state, effects)`.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn transition(mut self, event: ClientStreamEvent) -> (Self, Vec<ClientStreamEffect>) {
        if self.phase == ClientStreamPhase::ShutDown {
            return (self, Vec::new());
        }

        let mut effects = Vec::new();
        match event {
            ClientStreamEvent::Shutdown => self.handle_shutdown(&mut effects),
            ClientStreamEvent::Start => {
                self.handle_start_or_poll(&mut effects);
            }
            ClientStreamEvent::PollTimerFired => {
                self.handle_poll_timer_fired(&mut effects);
            }
            ClientStreamEvent::RetryTimerFired => {
                self.handle_retry_timer_fired(&mut effects);
            }
            ClientStreamEvent::BulkFetchSucceeded {
                generation,
                context_rev,
                version,
                etag,
                flags_changed,
                ticket,
                stream_url,
            } => self.handle_bulk_succeeded(
                generation,
                context_rev,
                version,
                etag,
                flags_changed,
                ticket,
                stream_url,
                &mut effects,
            ),
            ClientStreamEvent::BulkFetchNotModified {
                generation,
                context_rev,
                etag,
            } => self.handle_bulk_not_modified(generation, context_rev, etag, &mut effects),
            ClientStreamEvent::BulkFetchFailed {
                generation,
                status,
                retry_after,
                retryable,
                jitter_unit,
                now,
                ..
            } => self.handle_bulk_failed(
                generation,
                status,
                retry_after,
                retryable,
                jitter_unit,
                now,
                &mut effects,
            ),
            ClientStreamEvent::SseConnected { connection_id } => {
                self.handle_sse_connected(connection_id, &mut effects);
            }
            ClientStreamEvent::SseHintReceived {
                connection_id,
                version,
            } => {
                self.handle_sse_hint(connection_id, version, &mut effects);
            }
            ClientStreamEvent::SseDeleted { connection_id } => {
                self.handle_sse_deleted(connection_id, &mut effects);
            }
            ClientStreamEvent::SseDisconnected {
                connection_id,
                retryable,
                status,
                retry_after,
                jitter_unit,
            } => {
                self.handle_sse_disconnected(
                    connection_id,
                    retryable,
                    status,
                    retry_after,
                    jitter_unit,
                    &mut effects,
                );
            }
            ClientStreamEvent::ReconnectTimerFired => {
                self.handle_reconnect_timer_fired(&mut effects);
            }
            ClientStreamEvent::ContextChanged {
                context_rev,
                clear_snapshot,
                now,
            } => {
                self.handle_context_changed(context_rev, clear_snapshot, now, &mut effects);
            }
            ClientStreamEvent::ContextInvalidated {
                context_rev,
                clear_snapshot,
                now,
            } => {
                self.handle_context_invalidated(context_rev, clear_snapshot, now, &mut effects);
            }
            ClientStreamEvent::Pause { now } => self.handle_pause(now, &mut effects),
            ClientStreamEvent::Resume { now } => self.handle_resume(now, &mut effects),
        }

        (self, effects)
    }

    fn handle_start_or_poll(&mut self, effects: &mut Vec<ClientStreamEffect>) {
        if self.phase != ClientStreamPhase::Fatal
            && !self.paused
            && !self.context_validity.is_invalid()
            && self.in_flight.is_none()
            && !self.bulk_timer.is_retry_armed()
        {
            match self.pending_hint.take() {
                Some(PendingHint::Versioned(ver)) => {
                    let want_sse = self.wants_sse_discovery();
                    self.start_bulk_fetch(effects, Some(ver.clone()), Some(ver), want_sse);
                }
                Some(PendingHint::Deleted) => {
                    self.start_bulk_fetch(effects, None, None, false);
                }
                Some(PendingHint::Unversioned) | None => {
                    let want_sse = self.wants_sse_discovery();
                    self.start_bulk_fetch(effects, None, None, want_sse);
                }
            }
        }
    }

    fn handle_poll_timer_fired(&mut self, effects: &mut Vec<ClientStreamEffect>) {
        if self.bulk_timer.is_retry_armed() {
            return;
        }
        if self.bulk_timer == BulkTimerState::PollArmed {
            self.bulk_timer = BulkTimerState::None;
        }
        self.handle_start_or_poll(effects);
    }

    fn handle_retry_timer_fired(&mut self, effects: &mut Vec<ClientStreamEffect>) {
        if self.bulk_timer.is_retry_armed() {
            self.bulk_timer = BulkTimerState::None;
            self.rate_limit_until = None;
            self.handle_start_or_poll(effects);
        }
    }

    fn handle_shutdown(&mut self, effects: &mut Vec<ClientStreamEffect>) {
        self.phase = ClientStreamPhase::ShutDown;
        self.in_flight = None;
        self.hinted_version_floor = None;
        self.pending_hint = None;
        self.pending_sse_reconnect = false;
        self.bulk_timer = BulkTimerState::None;
        self.rate_limit_until = None;
        self.context_validity = ContextValidity::Valid;
        self.reconciliation = ReconciliationState::Idle;
        self.paused = false;
        self.disconnect_sse_if_needed(SseConnectionState::Stopped, effects);
        effects.push(ClientStreamEffect::CancelTimers);
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_bulk_succeeded(
        &mut self,
        generation: ProviderGeneration,
        context_rev: u64,
        version: Option<ConfigVersion>,
        etag: Option<Etag>,
        flags_changed: bool,
        ticket: Option<EventTicket>,
        stream_url: Option<Url>,
        effects: &mut Vec<ClientStreamEffect>,
    ) {
        if self.phase == ClientStreamPhase::Fatal || generation != self.generation {
            return;
        }
        let Some(active) = self.in_flight.take() else {
            return;
        };

        self.consecutive_fetch_failures = 0;
        self.auth_grace.reset();
        self.rate_limit_until = None;
        if self.bulk_timer.is_retry_armed() {
            self.bulk_timer = BulkTimerState::None;
            effects.push(ClientStreamEffect::CancelRetryTimer);
        }

        let is_current_context = context_rev == self.context_revision;
        let (was_uninitialized, emit_ready_on_reconcile, config_changed) = if is_current_context {
            let config_changed = self.has_snapshot() && flags_changed;
            // Replace validators on 200 OK instead of preserving the predecessor
            // snapshot's ETag/version when omitted.
            self.version = version;
            self.etag = etag;
            self.hinted_version_floor = if active.used_versioned_refresh {
                self.version.clone()
            } else {
                None
            };

            let was_uninitialized = !self.has_snapshot();
            // Emit `Ready` before `ContextChanged` only on the very first snapshot
            // load (`!ever_loaded`) or when recovering from a cleared-snapshot Error
            // (`init_error_emitted`), never as a duplicate `Ready` on a normal
            // `Ready -> Reconciling (clear_snapshot) -> ContextChanged` cycle.
            let emit_ready_on_reconcile = !self.ever_loaded
                || matches!(
                    self.snapshot_status,
                    SnapshotStatus::Unloaded {
                        init_error_emitted: true
                    }
                );
            self.snapshot_status = SnapshotStatus::Loaded;
            self.ever_loaded = true;
            (was_uninitialized, emit_ready_on_reconcile, config_changed)
        } else {
            // Superseded RunningDirty completion: do NOT mark snapshot loaded or
            // overwrite current snapshot validators (the runtime discards the stale
            // context's snapshot). Preserve any unapplied versioned hint or floor so
            // the follow-up fetch for `self.context_revision` cannot regress to an
            // older cached configuration version.
            if let Some(hint_ver) = active.active_hint {
                if !self.paused
                    && !matches!(
                        self.pending_hint,
                        Some(PendingHint::Versioned(_) | PendingHint::Deleted)
                    )
                {
                    self.pending_hint = Some(PendingHint::Versioned(hint_ver));
                }
            } else if active.used_versioned_refresh && version.is_some() {
                self.hinted_version_floor = version;
            }
            (false, false, false)
        };

        // Only accept/connect a ticket while SSE discovery is active
        // (`Disconnected` and not paused/revoked) — NEVER during `Backoff`.
        if self.wants_sse_discovery()
            && let (Some(url), Some(tk)) = (stream_url, ticket)
        {
            self.active_sse_connection_id = self.active_sse_connection_id.next();
            self.sse_state = SseConnectionState::Connecting;
            // Intentionally do NOT reset `consecutive_sse_failures` here; reset
            // only in `handle_sse_connected` so repeated ConnectSse -> 503/401
            // failure cycles escalate exponentially instead of looping at base_delay.
            self.pending_sse_reconnect = false;
            effects.push(ClientStreamEffect::ConnectSse {
                connection_id: self.active_sse_connection_id,
                stream_url: url,
                ticket: tk,
            });
        }

        if self.settle_succeeded_reconciliation(
            context_rev,
            was_uninitialized,
            emit_ready_on_reconcile,
            config_changed,
            effects,
        ) {
            self.drain_post_fetch_work(effects);
        }
    }

    /// Settles reconciliation state after `BulkFetchSucceeded`.
    /// Returns `true` if callers should proceed to `drain_post_fetch_work`.
    fn settle_succeeded_reconciliation(
        &mut self,
        context_rev: u64,
        was_uninitialized: bool,
        emit_ready_on_reconcile: bool,
        flags_changed: bool,
        effects: &mut Vec<ClientStreamEffect>,
    ) -> bool {
        match self.reconciliation {
            ReconciliationState::RunningDirty {
                pending_context_rev,
                ..
            } => {
                // A `RunningDirty` completion is always for a superseded context revision
                // and never marks a snapshot loaded or emits `Ready`.
                self.advance_running_dirty(pending_context_rev, effects);
                false
            }
            ReconciliationState::Pending
            | ReconciliationState::Running { .. }
            | ReconciliationState::Idle
                if context_rev != self.context_revision =>
            {
                if self.paused {
                    self.reconciliation = ReconciliationState::Pending;
                    if self.has_snapshot() {
                        self.phase = ClientStreamPhase::Ready;
                    }
                } else {
                    self.emit_reconciling(effects);
                    self.advance_running_dirty(self.context_revision, effects);
                }
                false
            }
            ReconciliationState::Pending => {
                self.reconciliation = ReconciliationState::Idle;
                self.phase = ClientStreamPhase::Ready;
                if emit_ready_on_reconcile {
                    effects.push(ClientStreamEffect::EmitStatus {
                        event: ProviderEvent::Ready,
                        fatal: false,
                    });
                }
                effects.push(ClientStreamEffect::EmitStatus {
                    event: ProviderEvent::ContextChanged,
                    fatal: false,
                });
                true
            }
            ReconciliationState::Running { target_context_rev }
                if context_rev == target_context_rev =>
            {
                self.reconciliation = ReconciliationState::Idle;
                self.phase = ClientStreamPhase::Ready;
                if emit_ready_on_reconcile {
                    effects.push(ClientStreamEffect::EmitStatus {
                        event: ProviderEvent::Ready,
                        fatal: false,
                    });
                }
                effects.push(ClientStreamEffect::EmitStatus {
                    event: ProviderEvent::ContextChanged,
                    fatal: false,
                });
                true
            }
            ReconciliationState::Running { .. } | ReconciliationState::Idle => {
                self.reconciliation = ReconciliationState::Idle;
                if was_uninitialized {
                    self.phase = ClientStreamPhase::Ready;
                    effects.push(ClientStreamEffect::EmitStatus {
                        event: ProviderEvent::Ready,
                        fatal: false,
                    });
                } else if self.phase != ClientStreamPhase::Ready {
                    self.phase = ClientStreamPhase::Ready;
                    effects.push(ClientStreamEffect::EmitStatus {
                        event: ProviderEvent::Ready,
                        fatal: false,
                    });
                    if flags_changed {
                        effects.push(ClientStreamEffect::EmitStatus {
                            event: ProviderEvent::ConfigurationChanged,
                            fatal: false,
                        });
                    }
                } else if flags_changed {
                    effects.push(ClientStreamEffect::EmitStatus {
                        event: ProviderEvent::ConfigurationChanged,
                        fatal: false,
                    });
                }
                true
            }
        }
    }

    fn handle_bulk_not_modified(
        &mut self,
        generation: ProviderGeneration,
        context_rev: u64,
        etag: Option<Etag>,
        effects: &mut Vec<ClientStreamEffect>,
    ) {
        if self.phase == ClientStreamPhase::Fatal || generation != self.generation {
            return;
        }
        let Some(active) = self.in_flight.take() else {
            return;
        };

        if context_rev == self.context_revision && !self.has_snapshot() {
            // Unsolicited `304 Not Modified` without a cached snapshot (e.g. before
            // initial load or after an identity-clear): treat as a retryable non-auth
            // protocol failure instead of settling to Idle/Ready.
            self.record_bulk_failure_after_auth(active, false, None, true, 0.0, None, effects);
            return;
        }

        self.consecutive_fetch_failures = 0;
        self.auth_grace.reset();
        self.rate_limit_until = None;
        if self.bulk_timer.is_retry_armed() {
            self.bulk_timer = BulkTimerState::None;
            effects.push(ClientStreamEffect::CancelRetryTimer);
        }

        if context_rev == self.context_revision {
            if etag.is_some() {
                self.etag = etag;
            }
            if !active.used_versioned_refresh {
                self.hinted_version_floor = None;
            }
        }

        match self.reconciliation {
            ReconciliationState::RunningDirty {
                pending_context_rev,
                ..
            } => {
                self.advance_running_dirty(pending_context_rev, effects);
                return;
            }
            ReconciliationState::Pending
            | ReconciliationState::Running { .. }
            | ReconciliationState::Idle
                if context_rev != self.context_revision =>
            {
                if self.paused {
                    self.reconciliation = ReconciliationState::Pending;
                } else {
                    self.emit_reconciling(effects);
                    self.advance_running_dirty(self.context_revision, effects);
                }
                return;
            }
            ReconciliationState::Pending => {
                self.reconciliation = ReconciliationState::Idle;
                if self.has_snapshot() {
                    self.phase = ClientStreamPhase::Ready;
                    effects.push(ClientStreamEffect::EmitStatus {
                        event: ProviderEvent::ContextChanged,
                        fatal: false,
                    });
                }
            }
            ReconciliationState::Running { target_context_rev }
                if context_rev == target_context_rev =>
            {
                self.reconciliation = ReconciliationState::Idle;
                if self.has_snapshot() {
                    self.phase = ClientStreamPhase::Ready;
                    effects.push(ClientStreamEffect::EmitStatus {
                        event: ProviderEvent::ContextChanged,
                        fatal: false,
                    });
                }
            }
            ReconciliationState::Running { .. } | ReconciliationState::Idle => {
                self.reconciliation = ReconciliationState::Idle;
                if self.has_snapshot() && self.phase == ClientStreamPhase::Stale {
                    self.phase = ClientStreamPhase::Ready;
                    effects.push(ClientStreamEffect::EmitStatus {
                        event: ProviderEvent::Ready,
                        fatal: false,
                    });
                }
            }
        }

        self.drain_post_fetch_work(effects);
    }

    fn handle_bulk_auth_failure(
        &mut self,
        now: Instant,
        effects: &mut Vec<ClientStreamEffect>,
    ) -> bool {
        let escalate_fatal =
            !self.ever_loaded || self.auth_grace.record_post_init_failure(now, self.paused);
        if escalate_fatal {
            self.auth_status = AuthStatus::Revoked;
            self.phase = ClientStreamPhase::Fatal;
            self.snapshot_status = SnapshotStatus::Unloaded {
                init_error_emitted: true,
            };
            self.version = None;
            self.etag = None;
            self.reconciliation = ReconciliationState::Idle;
            self.hinted_version_floor = None;
            self.pending_hint = None;
            self.pending_sse_reconnect = false;
            self.bulk_timer = BulkTimerState::None;
            self.rate_limit_until = None;
            self.context_validity = ContextValidity::Valid;
            self.disconnect_sse_if_needed(SseConnectionState::Stopped, effects);
            effects.push(ClientStreamEffect::CancelTimers);
            effects.push(ClientStreamEffect::EmitStatus {
                event: ProviderEvent::Error,
                fatal: true,
            });
            return true;
        }

        // Entering/continuing post-init auth grace (non-fatal): immediately
        // disconnect any active/connecting/backoff SSE stream so an authorized
        // socket cannot outlive IAM revocation, and let the recovering bulk
        // retry request a fresh SSE ticket via `wants_sse_discovery()`.
        self.pending_sse_reconnect = false;
        self.disconnect_sse_if_needed(SseConnectionState::Disconnected, effects);
        effects.push(ClientStreamEffect::CancelReconnectTimer);
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_bulk_failed(
        &mut self,
        generation: ProviderGeneration,
        status: Option<StatusCode>,
        retry_after: Option<Duration>,
        retryable: bool,
        jitter_unit: f64,
        now: Instant,
        effects: &mut Vec<ClientStreamEffect>,
    ) {
        if self.phase == ClientStreamPhase::Fatal || generation != self.generation {
            return;
        }
        let Some(active) = self.in_flight.take() else {
            return;
        };

        // Bulk/API 401/403: initial boot (!ever_loaded) is always immediate Fatal.
        // Post-init (ever_loaded) follows `auth_failure_policy` (default: Grace).
        let is_auth = is_auth_failure(status);
        if is_auth && self.handle_bulk_auth_failure(now, effects) {
            return;
        }

        self.record_bulk_failure_after_auth(
            active,
            is_auth,
            retry_after,
            retryable,
            jitter_unit,
            Some(now),
            effects,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn record_bulk_failure_after_auth(
        &mut self,
        active: InFlightFetch,
        is_auth: bool,
        retry_after: Option<Duration>,
        retryable: bool,
        jitter_unit: f64,
        now: Option<Instant>,
        effects: &mut Vec<ClientStreamEffect>,
    ) {
        // Record any authoritative server `Retry-After` deadline even if the
        // provider paused while the fetch was in flight, so a subsequent `Resume`
        // or `ContextInvalidated -> ContextChanged` cycle cannot bypass the window.
        if let (Some(ra), Some(now_ts)) = (retry_after, now) {
            let clamped = self.retry_policy.backoff_delay(0, Some(ra), 0.0);
            if !clamped.is_zero() {
                let deadline = now_ts.checked_add(clamped).unwrap_or(now_ts);
                self.rate_limit_until = Some(
                    self.rate_limit_until
                        .map_or(deadline, |prev| prev.max(deadline)),
                );
            }
        }
        // Preserve any unapplied versioned SSE hint from the failed fetch unless a
        // newer versioned or deleted hint already superseded it while in flight.
        if let Some(hint_ver) = active.active_hint {
            if !self.paused
                && !matches!(
                    self.pending_hint,
                    Some(PendingHint::Versioned(_) | PendingHint::Deleted)
                )
            {
                self.pending_hint = Some(PendingHint::Versioned(hint_ver));
            }
        } else if active.used_versioned_refresh {
            // A floor-only versioned context fetch failed (e.g. HTTP 503); drop
            // the floor so the retry can fall back to ordinary unhinted reads.
            self.hinted_version_floor = None;
        }

        let effective_retryable = retryable || is_auth;

        if let ReconciliationState::RunningDirty {
            pending_context_rev,
            ..
        } = self.reconciliation
        {
            // Honor Retry-After / transient backoff during RunningDirty instead of
            // refetching immediately in a tight loop. Only advance immediately when
            // the superseded context failed non-retryably (e.g. HTTP 400).
            if !effective_retryable && retry_after.is_none() {
                self.advance_running_dirty(pending_context_rev, effects);
                return;
            }
            self.reconciliation = ReconciliationState::Pending;
        } else if matches!(self.reconciliation, ReconciliationState::Running { .. }) {
            self.reconciliation = ReconciliationState::Pending;
        }

        self.consecutive_fetch_failures = self.consecutive_fetch_failures.saturating_add(1);

        match &mut self.snapshot_status {
            SnapshotStatus::Loaded => {
                if self.phase != ClientStreamPhase::Stale {
                    self.phase = ClientStreamPhase::Stale;
                    effects.push(ClientStreamEffect::EmitStatus {
                        event: ProviderEvent::Stale,
                        fatal: false,
                    });
                }
            }
            SnapshotStatus::Unloaded { init_error_emitted } => {
                if !*init_error_emitted {
                    *init_error_emitted = true;
                    effects.push(ClientStreamEffect::EmitStatus {
                        event: ProviderEvent::Error,
                        fatal: false,
                    });
                }
            }
        }

        if !self.paused {
            self.schedule_post_failure_timer(
                retry_after,
                effective_retryable,
                jitter_unit,
                effects,
            );
        }
    }

    fn schedule_post_failure_timer(
        &mut self,
        retry_after: Option<Duration>,
        retryable: bool,
        jitter_unit: f64,
        effects: &mut Vec<ClientStreamEffect>,
    ) {
        if retryable || retry_after.is_some() {
            // The upcoming retry fetch will also request SSE if disconnected.
            // Cancel/suppress any armed poll timer so Retry-After / retry
            // backoff owns the next bulk fetch.
            self.pending_sse_reconnect = false;
            self.bulk_timer = BulkTimerState::RetryArmed {
                retry_after: retry_after.is_some(),
            };
            let delay = self.retry_policy.backoff_delay(
                self.consecutive_fetch_failures.saturating_sub(1),
                retry_after,
                jitter_unit,
            );
            effects.push(ClientStreamEffect::ScheduleRetryTimer { delay });
        } else if let Some(delay) = self.poll_interval {
            // Non-retryable failure (e.g. 400/404): schedule fallback poll so
            // pending reconciliation or SSE discovery is never stranded
            // (unless retry backoff already owns the next fetch).
            self.pending_sse_reconnect = false;
            if !self.bulk_timer.is_retry_armed() {
                self.bulk_timer = BulkTimerState::PollArmed;
                effects.push(ClientStreamEffect::SchedulePollTimer { delay });
            }
        } else if self.pending_sse_reconnect && self.wants_sse_discovery() {
            // Poll fallback disabled, but an SSE reconnect was waiting: arm backoff.
            self.pending_sse_reconnect = false;
            self.consecutive_sse_failures = self.consecutive_sse_failures.saturating_add(1);
            self.sse_state = SseConnectionState::Backoff;
            let delay = self.sse_retry_policy.backoff_delay(
                self.consecutive_sse_failures.saturating_sub(1),
                None,
                jitter_unit,
            );
            effects.push(ClientStreamEffect::ScheduleReconnectTimer { delay });
        }
    }

    fn handle_sse_connected(
        &mut self,
        connection_id: SseConnectionId,
        effects: &mut Vec<ClientStreamEffect>,
    ) {
        if connection_id != self.active_sse_connection_id {
            return;
        }
        if self.phase == ClientStreamPhase::Fatal || self.paused || self.is_auth_stopped() {
            if !matches!(
                self.sse_state,
                SseConnectionState::Disconnected | SseConnectionState::Stopped
            ) {
                self.active_sse_connection_id = self.active_sse_connection_id.next();
                effects.push(ClientStreamEffect::DisconnectSse);
            }
            return;
        }
        if self.sse_state == SseConnectionState::Connecting {
            self.sse_state = SseConnectionState::Connected;
            self.consecutive_sse_failures = 0;
            self.pending_sse_reconnect = false;
        }
    }

    fn handle_sse_hint(
        &mut self,
        connection_id: SseConnectionId,
        version: Option<ConfigVersion>,
        effects: &mut Vec<ClientStreamEffect>,
    ) {
        if connection_id != self.active_sse_connection_id
            || self.sse_state != SseConnectionState::Connected
            || self.phase == ClientStreamPhase::Fatal
            || self.paused
        {
            return;
        }

        if self.in_flight.is_some()
            || self.bulk_timer.is_retry_armed()
            || self.context_validity.is_invalid()
        {
            // Always queue hints while a fetch is in flight, while retry /
            // Retry-After backoff owns the next bulk fetch, OR while the static
            // evaluation context is invalid — so rapid SSE hints never bypass
            // backoff into a retry storm or refetch an invalid/superseded context.
            match version {
                Some(v) => {
                    self.pending_hint = Some(PendingHint::Versioned(v));
                }
                None => {
                    // Preserve any already-queued Versioned hint so the follow-up
                    // bulk fetch retains `?flagConfigEtag=<version>`.
                    if !matches!(self.pending_hint, Some(PendingHint::Versioned(_))) {
                        self.pending_hint = Some(PendingHint::Unversioned);
                    }
                }
            }
            return;
        }

        // Idle (no fetch in flight): skip only when the hinted version already
        // matches our loaded snapshot, clearing any superseded pending_hint left
        // over from a prior failed fetch.
        if let Some(ref target) = version
            && self.version.as_ref() == Some(target)
        {
            self.pending_hint = None;
            return;
        }

        let want_sse = self.wants_sse_discovery();
        if let Some(v) = version {
            // Supersede any older pending_hint left over from a prior failed fetch.
            self.pending_hint = None;
            self.start_bulk_fetch(effects, Some(v.clone()), Some(v), want_sse);
        } else {
            // Preserve any queued Versioned hint left over from a failed fetch
            // so a versionless `refetchEvaluation` never downgrades it to unhinted.
            let preserved = match self.pending_hint.take() {
                Some(PendingHint::Versioned(v)) => Some(v),
                _ => None,
            };
            self.start_bulk_fetch(effects, preserved.clone(), preserved, want_sse);
        }
    }

    fn handle_sse_deleted(
        &mut self,
        connection_id: SseConnectionId,
        effects: &mut Vec<ClientStreamEffect>,
    ) {
        if connection_id != self.active_sse_connection_id
            || self.sse_state != SseConnectionState::Connected
            || self.phase == ClientStreamPhase::Fatal
        {
            return;
        }
        self.pending_sse_reconnect = false;
        self.hinted_version_floor = None;
        self.disconnect_sse_if_needed(SseConnectionState::Disconnected, effects);
        if !self.paused {
            if self.in_flight.is_some()
                || self.bulk_timer.is_retry_armed()
                || self.context_validity.is_invalid()
            {
                self.pending_hint = Some(PendingHint::Deleted);
            } else {
                self.pending_hint = None;
                self.start_bulk_fetch(effects, None, None, false);
            }
        }
    }

    fn handle_sse_disconnected(
        &mut self,
        connection_id: SseConnectionId,
        retryable: bool,
        status: Option<StatusCode>,
        retry_after: Option<Duration>,
        jitter_unit: f64,
        effects: &mut Vec<ClientStreamEffect>,
    ) {
        if connection_id != self.active_sse_connection_id
            || !matches!(
                self.sse_state,
                SseConnectionState::Connecting | SseConnectionState::Connected
            )
        {
            return;
        }

        // Invalidate the closed connection ID so duplicate disconnect events are ignored.
        self.active_sse_connection_id = self.active_sse_connection_id.next();

        if self.phase == ClientStreamPhase::Fatal || self.is_auth_stopped() {
            self.sse_state = SseConnectionState::Stopped;
            return;
        }

        if self.paused || self.context_validity.is_invalid() {
            self.sse_state = SseConnectionState::Disconnected;
            self.pending_sse_reconnect = false;
            return;
        }

        // SSE 401 = expired/rejected 60s single-use ticket: transition to Backoff
        // so the provider rediscovers a fresh ticket via bulk fetch (NOT fatal!).
        if status == Some(StatusCode::UNAUTHORIZED) {
            self.consecutive_sse_failures = self.consecutive_sse_failures.saturating_add(1);
            self.sse_state = SseConnectionState::Backoff;
            let delay = self.sse_retry_policy.backoff_delay(
                self.consecutive_sse_failures.saturating_sub(1),
                retry_after,
                jitter_unit,
            );
            effects.push(ClientStreamEffect::ScheduleReconnectTimer { delay });
            return;
        }

        // SSE 403 = policy rollback / notifications disabled: drop SSE to polling
        // fallback and retry SSE discovery on the poll cadence (NOT fatal!).
        if status == Some(StatusCode::FORBIDDEN) {
            self.sse_state = SseConnectionState::Disconnected;
            self.pending_sse_reconnect = false;
            self.maybe_schedule_poll_timer(effects);
            return;
        }

        if retryable || retry_after.is_some() {
            self.consecutive_sse_failures = self.consecutive_sse_failures.saturating_add(1);
            self.sse_state = SseConnectionState::Backoff;
            let delay = self.sse_retry_policy.backoff_delay(
                self.consecutive_sse_failures.saturating_sub(1),
                retry_after,
                jitter_unit,
            );
            effects.push(ClientStreamEffect::ScheduleReconnectTimer { delay });
        } else {
            self.sse_state = SseConnectionState::Disconnected;
            self.pending_sse_reconnect = false;
            self.maybe_schedule_poll_timer(effects);
        }
    }

    fn handle_reconnect_timer_fired(&mut self, effects: &mut Vec<ClientStreamEffect>) {
        if self.phase == ClientStreamPhase::Fatal
            || self.paused
            || self.is_auth_stopped()
            || self.sse_state != SseConnectionState::Backoff
        {
            return;
        }

        // Leave Backoff immediately because the reconnect timer has fired.
        self.sse_state = SseConnectionState::Disconnected;

        if self.context_validity.is_invalid() {
            self.pending_sse_reconnect = false;
            return;
        }

        if let Some(ref active) = self.in_flight {
            // Remember the reconnect intent if the in-flight fetch did not already
            // ask for an SSE ticket so we never strand SSE in Disconnected/Backoff.
            if !active.requested_sse {
                self.pending_sse_reconnect = true;
            }
        } else if self.bulk_timer.is_retry_armed() {
            // Bulk fetch retry / Retry-After backoff owns the next bulk fetch:
            // defer SSE rediscovery until `RetryTimerFired` completes so an
            // earlier SSE reconnect timer cannot bypass bulk backoff.
            self.pending_sse_reconnect = true;
        } else {
            self.pending_sse_reconnect = false;
            let (flag_config_etag, active_hint) = self.take_pending_versioned_hint(false);
            self.start_bulk_fetch(effects, flag_config_etag, active_hint, true);
        }
    }

    fn handle_context_changed(
        &mut self,
        context_rev: u64,
        clear_snapshot: bool,
        now: Instant,
        effects: &mut Vec<ClientStreamEffect>,
    ) {
        if self.phase == ClientStreamPhase::Fatal {
            return;
        }
        self.context_validity = ContextValidity::Valid;
        if self
            .rate_limit_until
            .is_some_and(|deadline| now >= deadline)
        {
            self.rate_limit_until = None;
        }
        if clear_snapshot {
            // Reset snapshot presence and validators while keeping `ever_loaded`
            // intact so post-init `401`/`403` failures continue using auth grace.
            self.snapshot_status = SnapshotStatus::Unloaded {
                init_error_emitted: false,
            };
            self.version = None;
            if matches!(
                self.phase,
                ClientStreamPhase::Ready
                    | ClientStreamPhase::Stale
                    | ClientStreamPhase::Reconciling
            ) {
                self.phase = ClientStreamPhase::Uninitialized;
            }
        }
        self.context_revision = context_rev;
        self.etag = None;

        match self.reconciliation {
            ReconciliationState::Idle | ReconciliationState::Pending => {
                if self.paused {
                    self.reconciliation = ReconciliationState::Pending;
                } else if let Some(ref active) = self.in_flight {
                    if context_rev == active.context_rev {
                        self.reconciliation = ReconciliationState::Running {
                            target_context_rev: context_rev,
                        };
                    } else {
                        self.reconciliation = ReconciliationState::RunningDirty {
                            active_context_rev: active.context_rev,
                            pending_context_rev: context_rev,
                        };
                    }
                    self.emit_reconciling(effects);
                } else if let Some(deadline) = self.rate_limit_until {
                    // An authoritative server `Retry-After` deadline is active:
                    // honor the rate-limit window and defer fetching the new
                    // context until `RetryTimerFired` fires.
                    self.reconciliation = ReconciliationState::Pending;
                    self.emit_reconciling(effects);
                    if !self.bulk_timer.is_retry_after_active() {
                        self.bulk_timer = BulkTimerState::RetryArmed { retry_after: true };
                        effects.push(ClientStreamEffect::ScheduleRetryTimer {
                            delay: deadline.saturating_duration_since(now),
                        });
                    }
                } else {
                    if self.bulk_timer.is_retry_armed() {
                        self.bulk_timer = BulkTimerState::None;
                        effects.push(ClientStreamEffect::CancelRetryTimer);
                    }
                    self.reconciliation = ReconciliationState::Running {
                        target_context_rev: context_rev,
                    };
                    self.emit_reconciling(effects);
                    let (flag_config_etag, active_hint) = self.take_pending_versioned_hint(true);
                    let want_sse = self.wants_sse_discovery();
                    self.start_bulk_fetch(effects, flag_config_etag, active_hint, want_sse);
                }
            }
            ReconciliationState::Running { target_context_rev } => {
                if context_rev != target_context_rev {
                    self.reconciliation = ReconciliationState::RunningDirty {
                        active_context_rev: target_context_rev,
                        pending_context_rev: context_rev,
                    };
                }
            }
            ReconciliationState::RunningDirty {
                active_context_rev, ..
            } => {
                if context_rev == active_context_rev {
                    self.reconciliation = ReconciliationState::Running {
                        target_context_rev: context_rev,
                    };
                } else {
                    self.reconciliation = ReconciliationState::RunningDirty {
                        active_context_rev,
                        pending_context_rev: context_rev,
                    };
                }
            }
        }
    }

    fn handle_pause(&mut self, now: Instant, effects: &mut Vec<ClientStreamEffect>) {
        if self.phase == ClientStreamPhase::Fatal || self.paused {
            return;
        }
        self.paused = true;
        self.auth_grace.on_pause(now);
        if self
            .rate_limit_until
            .is_some_and(|deadline| now >= deadline)
        {
            self.rate_limit_until = None;
        }
        self.hinted_version_floor = None;
        self.pending_hint = None;
        self.pending_sse_reconnect = false;
        self.bulk_timer = BulkTimerState::None;
        self.disconnect_sse_if_needed(SseConnectionState::Disconnected, effects);
        effects.push(ClientStreamEffect::CancelTimers);
    }

    fn handle_resume(&mut self, now: Instant, effects: &mut Vec<ClientStreamEffect>) {
        if self.phase == ClientStreamPhase::Fatal || !self.paused {
            return;
        }
        self.paused = false;
        self.auth_grace.on_resume(now);
        if self
            .rate_limit_until
            .is_some_and(|deadline| now >= deadline)
        {
            self.rate_limit_until = None;
        }

        if self.context_validity.is_invalid() {
            if let Some(deadline) = self.rate_limit_until {
                self.bulk_timer = BulkTimerState::RetryArmed { retry_after: true };
                effects.push(ClientStreamEffect::ScheduleRetryTimer {
                    delay: deadline.saturating_duration_since(now),
                });
            }
            return;
        }

        if let Some(ref active) = self.in_flight {
            let active_context_rev = active.context_rev;
            let active_requested_sse = active.requested_sse;
            if self.reconciliation == ReconciliationState::Pending {
                if active_context_rev == self.context_revision {
                    self.reconciliation = ReconciliationState::Running {
                        target_context_rev: self.context_revision,
                    };
                } else {
                    self.reconciliation = ReconciliationState::RunningDirty {
                        active_context_rev,
                        pending_context_rev: self.context_revision,
                    };
                }
                self.emit_reconciling(effects);
            }
            if self.wants_sse_discovery() && !active_requested_sse {
                self.pending_sse_reconnect = true;
            }
            return;
        }

        if let Some(deadline) = self.rate_limit_until {
            if self.reconciliation == ReconciliationState::Pending {
                self.emit_reconciling(effects);
            }
            self.bulk_timer = BulkTimerState::RetryArmed { retry_after: true };
            effects.push(ClientStreamEffect::ScheduleRetryTimer {
                delay: deadline.saturating_duration_since(now),
            });
            return;
        }

        if self.reconciliation == ReconciliationState::Pending {
            self.reconciliation = ReconciliationState::Running {
                target_context_rev: self.context_revision,
            };
            self.emit_reconciling(effects);
        }
        let (flag_config_etag, active_hint) = self.take_pending_versioned_hint(false);
        let want_sse = self.wants_sse_discovery();
        self.start_bulk_fetch(effects, flag_config_etag, active_hint, want_sse);
    }

    fn emit_reconciling(&mut self, effects: &mut Vec<ClientStreamEffect>) {
        match &mut self.snapshot_status {
            SnapshotStatus::Loaded => {
                self.phase = ClientStreamPhase::Reconciling;
            }
            SnapshotStatus::Unloaded { init_error_emitted } => {
                // Reset `init_error_emitted` whenever emitting `Reconciling` while
                // unloaded so a subsequent failure emits `ProviderEvent::Error`
                // instead of leaving the provider stuck in `Reconciling`.
                *init_error_emitted = false;
            }
        }
        effects.push(ClientStreamEffect::EmitStatus {
            event: ProviderEvent::Reconciling,
            fatal: false,
        });
    }

    fn disconnect_sse_if_needed(
        &mut self,
        target_state: SseConnectionState,
        effects: &mut Vec<ClientStreamEffect>,
    ) {
        let should_disconnect = !matches!(
            self.sse_state,
            SseConnectionState::Disconnected | SseConnectionState::Stopped
        );
        if matches!(
            self.sse_state,
            SseConnectionState::Connecting | SseConnectionState::Connected
        ) {
            self.active_sse_connection_id = self.active_sse_connection_id.next();
        }
        if target_state == SseConnectionState::Stopped
            || self.sse_state != SseConnectionState::Stopped
        {
            self.sse_state = target_state;
        }
        if should_disconnect {
            effects.push(ClientStreamEffect::DisconnectSse);
        }
    }

    fn advance_running_dirty(
        &mut self,
        pending_context_rev: u64,
        effects: &mut Vec<ClientStreamEffect>,
    ) {
        if self.paused || self.context_validity.is_invalid() {
            self.reconciliation = ReconciliationState::Pending;
        } else {
            self.reconciliation = ReconciliationState::Running {
                target_context_rev: pending_context_rev,
            };
            // Preserve any queued versioned hint (or recently applied hinted version floor)
            // so the follow-up bulk fetch passes `?flagConfigEtag=` and avoids a stale
            // cached configuration response.
            let (flag_config_etag, active_hint) = self.take_pending_versioned_hint(true);
            let want_sse = self.wants_sse_discovery();
            self.start_bulk_fetch(effects, flag_config_etag, active_hint, want_sse);
        }
    }

    /// Returns `true` only when SSE discovery is permitted: SSE enabled, active
    /// (not paused, not context-invalid, not auth-revoked, not fatal/shutdown),
    /// and strictly `Disconnected` — NEVER during `Backoff`, `Connecting`,
    /// `Connected`, or `Stopped`.
    const fn wants_sse_discovery(&self) -> bool {
        self.sse_enabled()
            && !self.paused
            && !self.context_validity.is_invalid()
            && !self.is_auth_stopped()
            && !matches!(
                self.phase,
                ClientStreamPhase::Fatal | ClientStreamPhase::ShutDown
            )
            && matches!(self.sse_state, SseConnectionState::Disconnected)
    }

    /// Extracts `(flag_config_etag, active_hint)` for a bulk fetch about to start.
    ///
    /// - A queued `PendingHint::Versioned(ver)` populates both `flag_config_etag`
    ///   and `active_hint` so a transient failure restores it into `pending_hint`.
    /// - Otherwise, when `use_version_floor` is `true` (static context
    ///   reconciliation) and `self.hinted_version_floor` is set, returns
    ///   `(Some(floor), None)` so `?flagConfigEtag={floor}` prevents regressing
    ///   to an older cached configuration version.
    fn take_pending_versioned_hint(
        &mut self,
        use_version_floor: bool,
    ) -> (Option<ConfigVersion>, Option<ConfigVersion>) {
        match self.pending_hint.take() {
            Some(PendingHint::Versioned(ver)) => (Some(ver.clone()), Some(ver)),
            Some(PendingHint::Unversioned | PendingHint::Deleted) | None => {
                if use_version_floor && let Some(ref floor) = self.hinted_version_floor {
                    (Some(floor.clone()), None)
                } else {
                    (None, None)
                }
            }
        }
    }

    fn start_bulk_fetch(
        &mut self,
        effects: &mut Vec<ClientStreamEffect>,
        flag_config_etag: Option<ConfigVersion>,
        active_hint: Option<ConfigVersion>,
        request_event_stream: bool,
    ) {
        if self.in_flight.is_some()
            || self.context_validity.is_invalid()
            || self.phase == ClientStreamPhase::Fatal
            || self.phase == ClientStreamPhase::ShutDown
        {
            return;
        }

        if self.reconciliation == ReconciliationState::Pending {
            self.reconciliation = ReconciliationState::Running {
                target_context_rev: self.context_revision,
            };
        }

        let used_versioned_refresh = flag_config_etag.is_some();
        self.generation = self.generation.next();
        self.in_flight = Some(InFlightFetch {
            context_rev: self.context_revision,
            requested_sse: request_event_stream,
            active_hint,
            used_versioned_refresh,
        });
        if request_event_stream {
            self.pending_sse_reconnect = false;
        }

        let if_none_match = if used_versioned_refresh || request_event_stream {
            None
        } else {
            self.etag.clone()
        };

        effects.push(ClientStreamEffect::FetchBulk {
            generation: self.generation,
            context_rev: self.context_revision,
            if_none_match,
            flag_config_etag,
            request_event_stream,
        });
    }

    fn drain_post_fetch_work(&mut self, effects: &mut Vec<ClientStreamEffect>) {
        self.drain_pending_hint(effects);

        if !self.paused
            && !self.context_validity.is_invalid()
            && self.in_flight.is_none()
            && self.pending_sse_reconnect
            && self.wants_sse_discovery()
        {
            self.pending_sse_reconnect = false;
            self.start_bulk_fetch(effects, None, None, true);
            return;
        }

        if !self.paused
            && !self.context_validity.is_invalid()
            && self.in_flight.is_none()
            && !self.is_auth_stopped()
            && (self.sse_state == SseConnectionState::Disconnected || !self.sse_enabled())
        {
            self.maybe_schedule_poll_timer(effects);
        }
    }

    fn drain_pending_hint(&mut self, effects: &mut Vec<ClientStreamEffect>) {
        if self.paused || self.context_validity.is_invalid() || self.in_flight.is_some() {
            return;
        }
        let Some(hint) = self.pending_hint.take() else {
            return;
        };

        match hint {
            PendingHint::Versioned(hinted_version) => {
                if self.version.as_ref() != Some(&hinted_version) {
                    let want_sse = self.wants_sse_discovery();
                    self.start_bulk_fetch(
                        effects,
                        Some(hinted_version.clone()),
                        Some(hinted_version),
                        want_sse,
                    );
                }
            }
            PendingHint::Unversioned => {
                let want_sse = self.wants_sse_discovery();
                self.start_bulk_fetch(effects, None, None, want_sse);
            }
            PendingHint::Deleted => {
                self.start_bulk_fetch(effects, None, None, false);
            }
        }
    }

    fn maybe_schedule_poll_timer(&mut self, effects: &mut Vec<ClientStreamEffect>) {
        if !self.paused
            && !self.context_validity.is_invalid()
            && !self.is_auth_stopped()
            && !self.bulk_timer.is_retry_armed()
            && self.phase != ClientStreamPhase::Fatal
            && self.phase != ClientStreamPhase::ShutDown
            && let Some(delay) = self.poll_interval
        {
            self.bulk_timer = BulkTimerState::PollArmed;
            effects.push(ClientStreamEffect::SchedulePollTimer { delay });
        }
    }
}

const fn is_auth_failure(status: Option<StatusCode>) -> bool {
    match status {
        Some(code) => matches!(code.as_u16(), 401 | 403),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{Clock, ManualClock};

    #[test]
    fn opus_sf1_complete_superseded_bulk_fetch_rearms_poll_timer_when_idle_with_snapshot() {
        let retry = RetryPolicy::new(3, Duration::from_secs(1), Duration::from_secs(10), 0.0);
        let poll = Duration::from_secs(5);
        let state = ClientStreamState::new(retry, retry)
            .with_sse_enabled(false)
            .with_poll_interval(Some(poll));

        // 1) Initial load succeeds -> snapshot loaded, poll armed.
        let (state, _) = state.transition(ClientStreamEvent::Start);
        let g1 = state.generation();
        let (state, fx_ok) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
            generation: g1,
            context_rev: 0,
            version: None,
            etag: None,
            flags_changed: true,
            ticket: None,
            stream_url: None,
        });
        assert!(fx_ok.iter().any(|e| matches!(
            e,
            ClientStreamEffect::SchedulePollTimer { delay } if *delay == poll
        )));

        // 2) Poll fires -> bulk fetch in flight, bulk_timer == None.
        let (mut state, _) = state.transition(ClientStreamEvent::PollTimerFired);
        let g2 = state.generation();
        assert!(state.refresh_in_flight());

        // 3) External supersession with retained snapshot (`clear_snapshot == false`):
        //    must re-arm fallback poll timer so polling is never stranded.
        let fx_superseded = state.complete_superseded_bulk_fetch(g2, false);
        assert!(!state.refresh_in_flight());
        assert!(
            fx_superseded.iter().any(|e| matches!(
                e,
                ClientStreamEffect::SchedulePollTimer { delay } if *delay == poll
            )),
            "complete_superseded_bulk_fetch must re-arm poll timer when unpaused, valid, idle, and snapshot loaded"
        );
    }

    #[test]
    fn opus_sf1_complete_superseded_bulk_fetch_does_not_arm_poll_when_paused_or_cleared() {
        let retry = RetryPolicy::new(3, Duration::from_secs(1), Duration::from_secs(10), 0.0);
        let poll = Duration::from_secs(5);
        let now = ManualClock::default().now().into_std();
        let state = ClientStreamState::new(retry, retry)
            .with_sse_enabled(false)
            .with_poll_interval(Some(poll));

        let (state, _) = state.transition(ClientStreamEvent::Start);
        let g1 = state.generation();
        let (state, _) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
            generation: g1,
            context_rev: 0,
            version: None,
            etag: None,
            flags_changed: true,
            ticket: None,
            stream_url: None,
        });
        let (state, _) = state.transition(ClientStreamEvent::PollTimerFired);
        let g2 = state.generation();
        let (mut paused_state, _) = state.clone().transition(ClientStreamEvent::Pause { now });
        let fx_paused = paused_state.complete_superseded_bulk_fetch(g2, false);
        assert!(
            !fx_paused
                .iter()
                .any(|e| matches!(e, ClientStreamEffect::SchedulePollTimer { .. })),
            "paused superseded completion must not arm poll timer"
        );

        let mut cleared_state = state;
        let fx_cleared = cleared_state.complete_superseded_bulk_fetch(g2, true);
        assert!(
            !fx_cleared
                .iter()
                .any(|e| matches!(e, ClientStreamEffect::SchedulePollTimer { .. })),
            "cleared-snapshot superseded completion must not arm poll timer"
        );
    }
}
