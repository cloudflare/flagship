# Flagship Rust SDK TLA+ Specifications

Formal TLA+ models of the Flagship Rust SDK client lifecycle and cross-layer concurrency seams, checked with [`everystate`](https://github.com/cloudflare/everystate) (TLC-compatible Rust model checker) and trace-verified against live SDK executions via `everystate conform`.

## Files

- `FlagshipClientLifecycle.tla` & `FlagshipClientLifecycle.cfg`: Detailed protocol specification mirroring `ClientStreamState::transition` (`sdks/rust/src/proto/lifecycle.rs`) and its helper methods, verifying 22 safety and anti-stranding invariants across `Versions = {"v1", "v2"}`, `MaxContextRev = 2`, `MaxGeneration = 4`, `AuthGraceMax = 2`.
- `FlagshipComposite.tla` & `FlagshipComposite.cfg`: Compact cross-layer composite specification modeling the concurrency seams between the static-context registry (`openfeature/registry.rs`), single-writer owner/transport (`providers/client.rs`, `ClearOnIdentity` clearing contract), a split-step wait-free atomic `PublishedClientState` reader (`ReaderBegin` / `ReaderFinish` modeling `ArcSwap::load` + `required_context_epoch`), and an independent environment-oracle `Retry-After` deadline (`server_rate_limit_until` separated from SDK `sdk_rate_limit_until`) across `Pause` / `Resume` / `SetContext`. Verifies 7 non-circular safety invariants (backed by independent ghost variables `last_clear_epoch`, `cross_identity_read_occurred`, and `server_saw_early_fetch`), 2 monotonic action properties, and conditional reconciliation liveness under weak fairness (`WF_vars(StartFetch) /\ WF_vars(CompleteFetchOk) /\ WF_vars(AdvanceTime)`).

## Running the Model Checker

```sh
# 1. Detailed single-layer ClientStreamState safety model (22 invariants)
everystate -workers auto -config spec/tla/FlagshipClientLifecycle.cfg spec/tla/FlagshipClientLifecycle.tla

# 2. Composite cross-layer safety + fairness/liveness model
everystate -workers auto -config spec/tla/FlagshipComposite.cfg spec/tla/FlagshipComposite.tla

# 3. Trace conformance against live StaticOpenFeature + FlagshipClientProvider runs
FLAGSHIP_REQUIRE_EVERYSTATE=1 cargo test --lib internal_tests::tla_conformance --all-features --locked
```

For machine-readable output:

```sh
everystate -workers auto -json -config spec/tla/FlagshipClientLifecycle.cfg spec/tla/FlagshipClientLifecycle.tla
everystate -workers auto -json -config spec/tla/FlagshipComposite.cfg spec/tla/FlagshipComposite.tla
```

## Composite Model (`FlagshipComposite.tla`)

### Action Mapping (SDK -> `FlagshipComposite.tla`)

| TLA+ Action                    | SDK Boundary                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| ------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `SetContext(u)`                | `StaticOpenFeature::set_context` (`openfeature/registry.rs:1387,1612`) -> `FlagshipClientProvider::notify_context_superseded` (`providers/client.rs:1677`, calling `record_target_and_clear_if_needed` at `:1060` and `should_clear_snapshot_for` at `:1093`) + `settle_deferred_paused_reconciliation` (`providers/client.rs:3010`) + `handle_context_changed` (`proto/lifecycle.rs:2607-2671`); assumes the provider is attached; while `registry_busy` is `TRUE` (bootstrap init or active awaited reconcile pass), queues `(target_ctx, target_epoch)` in the registry while leaving `(owner_ctx, owner_epoch, owner_has_snapshot, reconciliation, published.status)` unchanged and running only synchronous `notify_context_superseded` (epoch bump + `ClearOnIdentity` snapshot clear); while `registry_busy` is `FALSE`, runs `on_context_changed` immediately, delivering `(owner_ctx, owner_epoch)` and syncing `owner_has_snapshot` |
| `StartFetch`                   | Owner task dispatching OFREP bulk fetch (`POST /ofrep/v1/evaluate/flags`) for the owner's applied `(owner_epoch, owner_ctx)` (`providers/client.rs:2916`) when `NeedsFetch \/ refresh_pending`, guarded by SDK `now >= sdk_rate_limit_until`, while environment oracle `server_rate_limit_until` records `server_saw_early_fetch` if `now < server_rate_limit_until`; mirrors `start_bulk_fetch` (`proto/lifecycle.rs:2864`) by promoting `Pending -> Running` and never changing `published.status` directly                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `CompleteFetchOk`              | `200 OK` completion -> `try_publish_snapshot_if_current` (publishes atomically iff `~fatal /\ ~shut_down /\ f.epoch >= required_epoch /\ f.epoch = target_epoch`, mirroring full-context currency in `providers/client.rs:1153-1154`); distinguishes current completion (`Ready`, `owner_has_snapshot = TRUE`, `registry_busy = FALSE`), owner-superseded `f.epoch < owner_epoch` (advances owner `RunningDirty` to `Pending` for `(owner_ctx, owner_epoch)` before draining any queued registry target), and registry-superseded `f.epoch = owner_epoch /\ owner_epoch < target_epoch` (drops and delivers queued `(target_ctx, target_epoch)` to the owner, settling if paused or emitting `Reconciling` if unpaused)                                                                                                                                                                                                                       |
| `CompleteFetch429`             | `429 Too Many Requests` with `Retry-After` -> sets both `sdk_rate_limit_until` and environment oracle `server_rate_limit_until` to `now + RetryAfterDelay` (persisting across `Pause`/`Resume`/`SetContext`), computes `status_after_429` from `owner_has_snapshot` (`proto/lifecycle.rs:2275`), and delivers queued registry catch-up iff `owner_epoch < target_epoch` (updating `owner_has_snapshot`, settling paused via `SettledPausedPublished` or emitting `Reconciling` with `registry_busy = TRUE`); otherwise promotes `Running`/`RunningDirty -> Pending` and releases waiters (`registry_busy = FALSE`)                                                                                                                                                                                                                                                                                                                            |
| `CompleteFetchFatal`           | `401`/`403` fatal escalation -> atomically sets `fatal = TRUE`, resets `owner_has_snapshot = FALSE`, `reconciliation = "Idle"`, `registry_busy = FALSE`, and clears `published` to `[status: "Fatal", epoch: 0, snap_ctx: "None"]`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `ReaderBegin` / `ReaderFinish` | Split-step wait-free reader (`FlagshipClientProvider::snapshot`, `providers/client.rs`): `ReaderBegin` captures `published` (`ArcSwap::load`), `ReaderFinish` enforces `status # "Fatal" /\ snap_ctx # "None" /\ epoch >= required_epoch` and flips ghost `cross_identity_read_occurred` if a pre-clear snapshot (`epoch < last_clear_epoch`) is ever served                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `Pause` / `Resume`             | `FlagshipClientProvider::pause` / `resume` (preserves `sdk_rate_limit_until`); `Pause` mirrors `apply_pause_state` + `settle_deferred_paused_reconciliation` (`providers/client.rs:3010-3055`) + registry catch-up (`openfeature/registry.rs:1931`), settling `Pending`/`RunningDirty` to `Stale` (with snapshot) or `NotReady` (without snapshot, preserving `Error`/`Fatal`), draining waiters (`registry_busy' = FALSE`), and delivering any queued `(target_ctx, target_epoch)` to the paused owner, while leaving `Running` unchanged; `Resume` mirrors `handle_resume` (`proto/lifecycle.rs:2717-2758`), setting `refresh_pending = (~fatal /\ in_flight = NoFetch)` and emitting `Reconciling` iff `reconciliation = "Pending"`                                                                                                                                                                                                        |
| `AdvanceTime`                  | Virtual clock progression (`TokioVirtualClock` / `tokio::time::advance`)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `Shutdown`                     | `StaticOpenFeature::shutdown` / `FlagshipClientProvider::shutdown` (cancels in-flight fetch, resets `owner_has_snapshot = FALSE`, `reconciliation = "Idle"`, `registry_busy = FALSE`, and resets `published` to `[status: "NotReady", epoch: 0, snap_ctx: "None"]` even from `Fatal`, matching `providers/client.rs:2188`, while `fatal` remains permanently `TRUE`)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |

### Checked Safety, Action & Liveness Properties (`FlagshipComposite.cfg`)

Model checking covers 332,097 generated states (57,712 distinct states, depth 24, zero errors):

- **Safety invariants**:
  - `TypeOK`: Domain bounds (`Users = {"Alice", "Bob"}`, `MaxEpoch = 3`, `MaxTime = 4`, `RetryAfterDelay = 2`, `owner_epoch <= target_epoch`).
  - `NoCrossIdentityRead`: `~cross_identity_read_occurred /\ (published.snap_ctx # "None" => published.snap_ctx = target_ctx)` — directly fails if `ReaderFinish` drops its `reader_snap.epoch >= required_epoch` guard.
  - `NoStaleEpochPublished`: `published.snap_ctx # "None" => published.epoch >= last_clear_epoch` — phrased without referencing `required_epoch`; fails if `CompleteFetchOk` drops its staleness guards (`f.epoch >= required_epoch` and `f.epoch = target_epoch`) and publishes a pre-clear epoch.
  - `RetryAfterNeverViolated`: `~server_saw_early_fetch` — environment oracle (`now < server_rate_limit_until`) separated from `sdk_rate_limit_until`; fails if `Pause`/`Resume`/`SetContext` resets `sdk_rate_limit_until`.
  - `FatalIsTerminalAndClearsSnapshot`: `fatal => (published.snap_ctx = "None" /\ (~shut_down => published.status = "Fatal"))`.
  - `ShutdownClearsSnapshot`: `shut_down => (published.status = "NotReady" /\ published.snap_ctx = "None")`.
  - `RegistryQueueNeverOrphaned`: `(~fatal /\ ~shut_down /\ ~registry_busy) => (owner_epoch = target_epoch /\ owner_ctx = target_ctx)` — proves no queued `set_context` target can be orphaned when the registry becomes idle (including after paused settlement).
- **Action properties**:
  - `RequiredEpochMonotonic`: `[][required_epoch' >= required_epoch]_vars`.
  - `FatalMonotonic`: `[][fatal => fatal']_vars`.
- **Liveness property**:
  - `ReconciliationLiveness`: `<>[](~paused /\ ~fatal /\ ~shut_down) => <>[]Converged` under `WF_vars(StartFetch) /\ WF_vars(CompleteFetchOk) /\ WF_vars(AdvanceTime)`.

### Trace Conformance (`tests/tla_conformance.rs`)

`sdks/rust/tests/tla_conformance.rs` drives the real public `StaticOpenFeature` + `FlagshipClientProvider` API under `TokioVirtualClock` + `MockHttpBackend` (zero TCP sockets) and validates JSON Lines traces against `spec/tla/FlagshipComposite.tla` via **strict `everystate conform -json -hidden 0 -config spec/tla/FlagshipComposite.cfg`** (explicit `-hidden 0`, NO `-stutter`):

- **Observed, driver-supplied, and omitted fields**:
  - Observed from the live SDK & mock server: `published` (`status` from `FlagshipClientProvider::status()`, `snap_ctx` from wait-free `StaticClient::string_details("owner", "None")`, and driver-tagged response `epoch` label read back through `"owner"` flag metadata — recorded on every trace step including `AdvanceTime` and dropped completions), `in_flight` (`ctx`, `sent_at` sampled from `ConformanceMockBackend`'s live pending slot when observed prior to follow-up fetches, plus outgoing `context.tier` assertions for same-identity ordering), `now` (`TokioVirtualClock`), and `server_rate_limit_until` / `server_saw_early_fetch` (`ConformanceMockBackend`).
  - Driver-supplied inputs: action names/params (`SetContext(u)`, `Pause`, `Resume`, `Shutdown`) and corresponding lifecycle flags (`target_ctx`, `paused`, `fatal`, `shut_down`).
  - Omitted fields (tracked strictly by `everystate` via `Init`/`Next`): unobserved spec internals (`target_epoch`, `owner_ctx`, `owner_epoch`, `owner_has_snapshot`, `required_epoch`, `last_clear_epoch`, `refresh_pending`, `reconciliation`, `registry_busy`, `sdk_rate_limit_until`, `reader_snap`, `cross_identity_read_occurred`) and `in_flight` on reconstructed boundaries where a follow-up fetch has already arrived or after completion/shutdown.
- **Thirty-four positive traces (exit `0`, explicit `-hidden 0`, no `-stutter`)**:
  1. Init Alice + identity switch to Bob + shutdown.
  2. True `A -> B -> A` same-identity stale epoch-1 `200 OK` rejection followed by fresh Alice epoch-3 convergence.
  3. Same-identity supersession during init (Alice@1 in flight, no snapshot committed -> `SetContext(Alice, tier="pro")` -> stale Alice@1 dropped -> Alice@2 converges).
  4. Same-identity supersession during reconcile (Ready Alice@1 -> `SetContext(Alice, pro)` in flight -> `SetContext(Alice, enterprise)` -> stale Alice@2 dropped while preserving Alice@1 -> Alice@3 converges).
  5. `Pause` + `Resume` on an already-converged Ready provider triggering a refresh fetch (waiting for distinct `"refresh": 2` metadata on the reader).
  6. Plain `429 Retry-After: 2s` on identity switch (`SetContext(Bob)` -> `Error` -> retry `StartFetch` stays `Error` -> `200 OK` -> `Ready`).
  7. Plain `429 Retry-After: 2s` on same-identity update (`SetContext(Alice, pro)` -> `Stale` -> retry `StartFetch` stays `Stale` -> `200 OK` -> `Ready`).
  8. `Resume` background refresh hitting `429 Retry-After: 2s` (`Stale` -> retry `StartFetch` stays `Stale` -> `200 OK` -> `Ready`).
  9. `Resume` background refresh hitting `429 Retry-After: 2s` followed by a second `Pause` -> `Resume` staying `Stale` (reconciliation `Idle`) until timed retry succeeds.
  10. Repeated `Pause` -> `Resume` -> `Pause` during same-identity `429` reconciliation backoff settling back to `Stale` (`providers/client.rs:3010`).
  11. Repeated `Pause` -> `Resume` -> `Pause` during identity-switch `429` reconciliation backoff settling `Reconciling` -> `NotReady` (`providers/client.rs:3010`).
  12. `SetContext(Alice, enterprise)` during a `Stale` retry fetch (`Running -> RunningDirty`) staying `Stale` through the dropped stale `200 OK` and catch-up fetch until `Ready(Alice, 3)`.
  13. Queued same-identity `SetContext(Alice, enterprise)` behind active reconcile + `Pause` keeping `Reconciling` until stale Alice@2 completes and settles to `Stale` (`openfeature/registry.rs:1387,1612`).
  14. Queued identity-switch `SetContext(Alice)` behind active `SetContext(Bob)` + `Pause` keeping `Reconciling` (cleared snapshot) until stale Bob@2 completes and settles to `NotReady`.
  15. `Pause` during active reconcile + queued `SetContext(Alice, enterprise)` keeping `Reconciling` until stale Alice@2 completes and settles to `Stale`.
  16. Superseded init (`Alice@1` in flight -> `SetContext(Bob)`) hitting `429 Retry-After: 2s` catching up to `Reconciling` under `Retry-After`, then converging on retry at `t=2`.
  17. Background refresh in flight (`registry_busy = FALSE`, `Idle`) -> `SetContext(Alice, pro)` (`RunningDirty`, `Reconciling`) -> `Pause` (`Stale`) -> `Resume` (stays `Stale`) -> dropped stale refresh `200 OK` -> `Ready(Alice, 2)`.
  18. Retry fetch in flight (`registry_busy = FALSE`, `Running`, `Stale`) -> `Pause` -> paused `SetContext(Alice, enterprise)` (`RunningDirty`, `Stale`) -> `Resume` (stays `Stale`) -> dropped stale `200 OK` -> `Ready(Alice, 3)`.
  19. Background refresh -> `SetContext(Alice, pro)` (`RunningDirty`, `owner_epoch = target_epoch`) -> refresh `429` settling `Stale` and releasing waiters (`registry_busy = FALSE`), immediately pinned by `SetContext(Bob)` entering `Reconciling` with cleared snapshot before converging at `t=2`.
  20. Background `429` -> `SetContext(Bob)` (owner context `Bob`) -> queued `SetContext(Alice)` -> at `Retry-After` expiry owner fetches `Bob` first (`providers/client.rs:2916`), drops `Bob`, then catches up `Alice`.
  21. Superseded init `429` -> retry `StartFetch(Bob@2)` -> queued `SetContext(Alice)` -> `Pause` keeping `Reconciling` (`registry_busy = TRUE`).
  22. Paused queued identity switch `429` (`SetContext(Alice, pro)` -> queued `SetContext(Bob)` -> `Pause` -> `Alice@2` `429` settling `NotReady` via `owner_has_snapshot`).
  23. Owner `RunningDirty` (`SetContext(Bob)` during refresh) + queued identity switch (`SetContext(Alice)`): fetches `Bob@2`, drops it, then fetches `Alice@3`.
  24. Owner `RunningDirty` (`SetContext(Alice, pro)` during refresh) + queued same-identity (`SetContext(Alice, enterprise)`): asserts outgoing request `context.tier` is `"pro"` first, dropped, then `"enterprise"`.
  25. Refresh `RunningDirty` -> `Pause` draining waiter (`registry_busy = FALSE`) -> paused `SetContext(Bob)` clearing snapshot and settling `NotReady`.
  26. Superseded init dropped `200 OK` catch-up keeping `registry_busy = TRUE` -> `StartFetch(Bob@2)` -> queued `SetContext(Alice)` -> `Pause` keeping `Reconciling`.
  27. Refresh `RunningDirty` (`SetContext(Alice, pro)`) + queued `SetContext(Bob)` -> `Pause` (delivers `Bob@3` to paused owner, `NotReady`) -> `Resume` -> stale refresh `200 OK` -> fetches `Bob@3` directly.
  28. Background `429` -> `SetContext(Bob)` -> queued `SetContext(Alice)` -> `Pause` (delivers `Alice@3` to paused owner, `NotReady`) -> `Resume` -> at `Retry-After` expiry fetches `Alice@3` directly.
  29. Queued identity-switch `429` catch-up updating `owner_has_snapshot = FALSE` (`Alice@2` `429` -> catch-up `Bob@3` -> `Bob@3` `429` at `t=2` settling `Error`, not `Stale`).
  30. `Pause` queued-delivery updating `owner_has_snapshot = FALSE` (refresh `RunningDirty` + queued `SetContext(Bob)` -> `Pause` -> `Resume` -> stale refresh `200 OK` -> `Bob@3` `429` settling `Error`, not `Stale`).
  31. `Pause` + identity switch (`NotReady`, cleared snapshot) + same-identity `SetContext` while paused + `Resume` convergence.
  32. `Pause` + same-identity `SetContext` with live snapshot (`Stale`, keeping Alice epoch-1) + identity switch (`NotReady`, cleared) + `Resume` convergence.
  33. `429 Retry-After: 2s` persistence across `Pause`, `Resume`, and `SetContext(Bob, tier="pro")` with `server_saw_early_fetch: false`.
  34. `401 ImmediateFatal` clearing snapshot + post-fatal `SetContext(Alice)` staying `Fatal` (no fetch) + `Shutdown` resetting to `NotReady`.
- **Three negative controls built from real traces (asserting exact exit `20` and exact numeric `-json` `failed.index`)**: each verifies its unmutated real trace conforms first, then tests (A) mutating the stale `A -> B -> A` `CompleteFetchOk` line to publish epoch 1, (B) inserting an early `StartFetch` at `now: 0` right after `Resume` (rejected by `StartFetch`'s `now >= sdk_rate_limit_until` guard), and (C) mutating the post-fatal `SetContext("Alice")` line to recover to `Ready`.

## Single-Layer Model (`FlagshipClientLifecycle.tla`)

### Action Mapping (`lifecycle.rs` -> TLA+)

| TLA+ Action                  | Rust Source (`sdks/rust/src/proto/lifecycle.rs`)                                                                |
| ---------------------------- | --------------------------------------------------------------------------------------------------------------- |
| `Init`                       | `ClientStreamState::new`                                                                                        |
| `Start`                      | `ClientStreamEvent::Start`                                                                                      |
| `BulkFetchSucceededAction`   | `ClientStreamState::handle_bulk_succeeded`                                                                      |
| `BulkFetchNotModifiedAction` | `ClientStreamState::handle_bulk_not_modified`                                                                   |
| `BulkFetchFailedAction`      | `ClientStreamState::handle_bulk_failed`                                                                         |
| `StaleBulkCompletionAction`  | Stale `generation != self.generation` guard in `handle_bulk_*`                                                  |
| `StaleSseEventAction`        | Stale `connection_id != self.active_sse_connection_id` guard in `handle_sse_*`                                  |
| `SseConnected`               | `ClientStreamState::handle_sse_connected`                                                                       |
| `SseHintReceivedAction`      | `ClientStreamState::handle_sse_hint` (versioned & versionless `refetchEvaluation`)                              |
| `SseDeleted`                 | `ClientStreamState::handle_sse_deleted` (explicit `deleted` / `revoked`)                                        |
| `SseDisconnectedAction`      | `ClientStreamState::handle_sse_disconnected` (SSE 401 backoff, SSE 403 poll fallback, retryable, non-retryable) |
| `ReconnectTimerFired`        | `ClientStreamState::handle_reconnect_timer_fired`                                                               |
| `RetryTimerFired`            | `ClientStreamEvent::RetryTimerFired`                                                                            |
| `PollTimerFired`             | `ClientStreamEvent::PollTimerFired`                                                                             |
| `ContextChanged`             | `ClientStreamState::handle_context_changed`                                                                     |
| `ContextInvalidatedAction`   | `ClientStreamState::handle_context_invalidated`                                                                 |
| `Pause`                      | `ClientStreamState::handle_pause`                                                                               |
| `Resume`                     | `ClientStreamState::handle_resume`                                                                              |
| `Shutdown`                   | `ClientStreamState::handle_shutdown`                                                                            |

## Checked Invariants

1. `TypeOK`: All state, environment, and ghost variables stay within their typed domains.
2. `ReadyRequiresSnapshot`: `phase = "Ready" => has_snapshot`.
3. `SnapshotRequiredForActivePhases`: `phase \in {"Ready", "Stale", "Reconciling"} => has_snapshot`.
4. `AtMostOneFetchInFlight`: `Cardinality(active_fetches) <= 1`, synced with `refresh_in_flight`.
5. `ShutdownIsTerminal`: Once `Shutdown` runs, `phase = "ShutDown"`, `sse_state = "Stopped"`, `~refresh_in_flight`, `generation` never increments, and all timers remain disarmed.
6. `AuthStopPreventsSseReconnect`: Only bulk-API `401`/`403` (or explicit SSE `deleted`/`revoked`) sets `auth_stopped` (entering `Fatal`), keeping `sse_state = "Stopped"` permanently and preventing subsequent bulk fetches from setting `request_event_stream = true`.
7. `InvAuthFatalTerminal`: Once `phase = "Fatal"` or `auth_stopped` is entered, no snapshot remains loaded, no fetch is in flight, no timers remain armed (including `retry_after_active`), `sse_state = "Stopped"`, and `phase \in {"Fatal", "ShutDown"}`.
8. `InvAuthResetOnlyOnSuccess`: `auth_grace_count >= max_auth_grace_since_success` — the auth-grace failure counter is never decremented or reset by non-success events (`5xx`, `429`, SSE disconnects, `Pause`/`Resume`, `ContextChanged`), only by `200`/`304` success.
9. `InvNoStaleIdentityPublish`: `has_snapshot => applied_context_rev >= min_valid_context_rev` — a superseded `RunningDirty` or pre-identity-clear fetch can never publish a snapshot for an older identity after `clear_snapshot`.
10. `PausedStopsSse`: While `paused`, `sse_state \notin {"Connected", "Connecting"}`, `~pending_sse_reconnect`, and retry/reconnect/poll timers are disarmed.
11. `ReconciliationCoalesces`: Combines:
    - `ReconciliationStructure`: `RunningDirty` holds only when `refresh_in_flight` and `latest_context_rev > in_flight_context_rev`; `Running` holds only when `refresh_in_flight` with `target = in_flight_context_rev`.
    - `NoLostReconciliation` (`ReconciliationIdleWhenReady /\ AppliedContextFreshWhenReady /\ PendingHintDrainedWhenReady`): when `phase = "Ready" /\ ~paused /\ ~refresh_in_flight`, `reconciliation = Idle`, `applied_context_rev = latest_context_rev`, and `pending_hint = None`.
12. `NoSilentMissedVersion`: Alias for `HintObligationNeverLost` ensuring an active `SseHintReceived(v)` is never silently dropped.
13. `HintObligationNeverLost`: Whenever an active versioned SSE hint `v` has been received and not yet satisfied by a matching or authoritative bulk response (while active and unpaused), the client either has `v` in flight or queued in `pending_hint` (including rollback hints while a fetch is in flight and across transient fetch failures).
14. `NoSseDiscoveryDuringBackoff`: While `sse_state = "Backoff"`, no active bulk fetch may set `request_event_stream = TRUE`.
15. `SseBackoffHasTimer`: `sse_state = "Backoff" => reconnect_timer_armed`.
16. `NoStrandedPendingSseReconnect`: `(phase = "Ready" /\ ~paused /\ ~refresh_in_flight) => ~pending_sse_reconnect`.
17. `NoStrandedDisconnectedSse`: When active (`Ready`/`Stale`), unpaused, valid, not auth-stopped, and idle with `sse_state = "Disconnected"`, either `retry_timer_armed` or `poll_timer_armed` holds.
18. `PendingReconciliationHasTimer`: When unpaused, active, valid, and idle with `reconciliation = Pending`, either `retry_timer_armed` or `poll_timer_armed` holds.
19. `NoPollDuringRetryBackoff`: `retry_timer_armed => ~poll_timer_armed` — while retry / `Retry-After` backoff owns the next bulk fetch, no fallback poll timer remains armed or fires early.
20. `InvNoFetchBypassingRetryAfter`: While an authoritative `Retry-After` deadline (`retry_after_active`) is active, `retry_timer_armed` holds whenever unpaused and no bulk fetch may start or remain in flight across SSE reconnect timers, hints, deletions, `Pause`/`Resume`, or `ContextInvalidated`/`ContextChanged`.
21. `InvNoFetchWhileContextInvalid`: While the static evaluation context is invalid (`context_invalid`), no bulk fetch may start or remain in flight (including across `Pause`/`Resume` or timer fires).
22. `NoReconnectFetchDuringRetryBackoff`: `retry_timer_armed => ~refresh_in_flight /\ active_fetches = {}` — while bulk retry backoff owns the next fetch, neither SSE reconnect timers, hints, deletions, nor polls may launch a concurrent fetch.

## Bounds & Assumptions

- Finite model bounds: `Versions = {"v1", "v2"}`, `MaxContextRev = 2`, `MaxGeneration = 4`, `AuthGraceMax = 2` (with `CONSTRAINT StateConstraint` bounding `generation <= MaxGeneration`).
- **Fallback polling assumed enabled (`poll_interval = Some(_)`)**: The specification models the default configuration (`DEFAULT_CLIENT_POLL_INTERVAL`) where periodic fallback polling is enabled. Anti-stranding invariants `NoStrandedDisconnectedSse` and `PendingReconciliationHasTimer` rely on `SchedulePollTimer` to recover from SSE `403` policy rollbacks and non-retryable bulk fetch failures. When callers explicitly disable polling via `ClientStreamState::with_poll_interval(None)` (or `Some(Duration::ZERO)`), automatic periodic recovery after SSE `403` rollbacks or non-retryable failures is intentionally disabled and recovery relies on explicit `ContextChanged`, `Pause`/`Resume`, or manual retry/`Start` events.
- Concrete backoff durations, jitter values, URL sanitization, and opaque `ETag` strings are abstracted away (`has_etag: BOOLEAN` models presence/clearing of `etag`).
- `BulkFetchNotModified` is only enabled when the in-flight request carried `If-None-Match` (`has_inm = TRUE`), and `BulkFetchSucceeded` only returns an SSE ticket when the request carried `request_event_stream = TRUE`.
- `SseHintReceived` (both versioned and versionless) and `SseDeleted` are enabled while `sse_state = "Connected"`; `StaleSseEventAction` tests arbitrary stale `SseConnectionId` rejection.
