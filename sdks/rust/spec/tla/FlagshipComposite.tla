------------------------- MODULE FlagshipComposite -------------------------
(*
 * Compact composite TLA+ spec of cross-layer concurrency seams in the
 * Flagship Rust SDK (`cloudflare-flagship`):
 *   - Static-context registry (`openfeature/registry.rs`)
 *   - Single-writer owner & transport (`providers/client.rs`, ClearOnIdentity)
 *   - Split-step wait-free atomic PublishedClientState reader (`ArcSwap` + `required_context_epoch`)
 *   - Environment-owned `Retry-After` deadline across Pause / Resume / SetContext
 *)

EXTENDS Integers

CONSTANTS
    Users,            \* Finite user identities, e.g. {"Alice", "Bob"}
    MaxEpoch,         \* Bound on monotonic target_epoch, e.g. 3
    MaxTime,          \* Bound on discrete virtual time `now`, e.g. 4
    RetryAfterDelay   \* Discrete Retry-After window on HTTP 429, e.g. 2

ASSUME Users # {} /\ MaxEpoch >= 1 /\ RetryAfterDelay >= 1 /\ MaxTime >= RetryAfterDelay

None == "None"
Statuses == {"NotReady", "Ready", "Stale", "Reconciling", "Error", "Fatal"}
ReconciliationStates == {"Idle", "Pending", "Running", "RunningDirty"}
NoFetch == [epoch |-> 0, ctx |-> None, sent_at |-> 0]
NoSnap == [status |-> None, epoch |-> 0, snap_ctx |-> None]

VARIABLES
    target_ctx,                    \* Active static target identity in Users (StaticOpenFeature registry)
    target_epoch,                  \* Monotonic 1..MaxEpoch (StaticOpenFeature registry)
    owner_ctx,                     \* Latest context identity delivered to owner via on_context_changed
    owner_epoch,                   \* Latest context epoch delivered to owner (1..target_epoch)
    owner_has_snapshot,            \* Mirrors proto/lifecycle.rs `state.has_snapshot()`
    required_epoch,                \* SDK atomic `required_context_epoch` in 0..MaxEpoch
    last_clear_epoch,              \* Ghost: epoch of most recent identity clear (independent of SDK)
    published,                     \* Atomic PublishedClientState: [status, epoch, snap_ctx]
    in_flight,                     \* NoFetch or [epoch: 1..MaxEpoch, ctx: Users, sent_at: 0..MaxTime]
    reader_snap,                   \* Split-step reader capture: NoSnap or PublishedDomain
    cross_identity_read_occurred,  \* Ghost: TRUE if ReaderFinish serves a pre-clear snapshot
    paused,                        \* BOOLEAN: provider paused
    refresh_pending,               \* BOOLEAN: background refresh requested on Resume
    reconciliation,                \* Mirrors proto/lifecycle.rs ReconciliationState: Idle/Pending/Running/RunningDirty
    registry_busy,                 \* BOOLEAN: StaticOpenFeature init/set_context pass actively awaiting fetch
    fatal,                         \* BOOLEAN: terminal 401/403 fatal state
    shut_down,                     \* BOOLEAN: provider shut down
    now,                           \* Discrete virtual clock 0..MaxTime
    sdk_rate_limit_until,          \* SDK-stored Retry-After deadline
    server_rate_limit_until,       \* Environment oracle: server Retry-After deadline
    server_saw_early_fetch         \* Ghost: TRUE if any StartFetch fires while now < server_rate_limit_until

vars == <<
    target_ctx, target_epoch, owner_ctx, owner_epoch, owner_has_snapshot,
    required_epoch, last_clear_epoch, published, in_flight, reader_snap,
    cross_identity_read_occurred, paused, refresh_pending, reconciliation,
    registry_busy, fatal, shut_down, now,
    sdk_rate_limit_until, server_rate_limit_until, server_saw_early_fetch
>>

PublishedDomain == [status : Statuses, epoch : 0..MaxEpoch, snap_ctx : {None} \cup Users]
ReaderSnapDomain == {NoSnap} \cup PublishedDomain
InFlightDomain == {NoFetch} \cup [epoch : 1..MaxEpoch, ctx : Users, sent_at : 0..MaxTime]

Converged ==
    published.status = "Ready" /\ published.snap_ctx = target_ctx /\ published.epoch = target_epoch

NeedsFetch ==
    \/ published.snap_ctx # target_ctx
    \/ published.epoch < target_epoch
    \/ published.status \in {"NotReady", "Reconciling", "Stale", "Error"}

Init ==
    /\ target_ctx = "Alice"
    /\ target_epoch = 1
    /\ owner_ctx = "Alice"
    /\ owner_epoch = 1
    /\ owner_has_snapshot = FALSE
    /\ required_epoch = 0
    /\ last_clear_epoch = 0
    /\ published = [status |-> "NotReady", epoch |-> 0, snap_ctx |-> None]
    /\ in_flight = NoFetch
    /\ reader_snap = NoSnap
    /\ cross_identity_read_occurred = FALSE
    /\ paused = FALSE
    /\ refresh_pending = FALSE
    /\ reconciliation = "Idle"
    /\ registry_busy = TRUE
    /\ fatal = FALSE
    /\ shut_down = FALSE
    /\ now = 0
    /\ sdk_rate_limit_until = 0
    /\ server_rate_limit_until = 0
    /\ server_saw_early_fetch = FALSE

\* Helper: deferred paused settlement (`providers/client.rs:3010-3043`)
SettledPausedPublished(pub) ==
    IF pub.snap_ctx # None THEN
        [pub EXCEPT !.status = "Stale"]
    ELSE IF pub.status \notin {"Fatal", "Error"} THEN
        [pub EXCEPT !.status = "NotReady"]
    ELSE
        pub

\* Registry + Provider: StaticOpenFeature::set_context (`openfeature/registry.rs:1387,1612`)
\*   - While `registry_busy` is TRUE (bootstrap init or active awaited reconcile pass),
\*     `set_context` queues the target in the registry (`target_ctx`/`target_epoch` advance
\*     while `owner_ctx`/`owner_epoch`/`owner_has_snapshot` stay untouched) and runs only
\*     synchronous `notify_context_superseded` (`providers/client.rs:1677`, epoch bump +
\*     ClearOnIdentity snapshot clear), leaving owner `reconciliation` and `published.status`
\*     unchanged until the active fetch settles.
\*   - While `registry_busy` is FALSE (idle, paused, or background refresh/retry fetch),
\*     `on_context_changed` runs immediately on the owner (`proto/lifecycle.rs:2607-2671`),
\*     delivering `(owner_ctx', owner_epoch') = (u, new_epoch)` and syncing `owner_has_snapshot`.
\* Note: Assumes the provider is attached (`set_provider_and_wait` started).
SetContext(u) ==
    /\ u \in Users
    /\ ~shut_down
    /\ target_epoch < MaxEpoch
    /\ LET new_epoch == target_epoch + 1
           identity_changed == (u # target_ctx)
           no_snapshot == (published.snap_ctx = None)
           base_pub ==
               IF identity_changed
               THEN [status |-> published.status, epoch |-> 0, snap_ctx |-> None]
               ELSE published
       IN /\ target_ctx' = u
          /\ target_epoch' = new_epoch
          /\ IF fatal THEN
                 /\ owner_ctx' = owner_ctx
                 /\ owner_epoch' = owner_epoch
                 /\ owner_has_snapshot' = FALSE
                 /\ required_epoch' = required_epoch
                 /\ last_clear_epoch' = last_clear_epoch
                 /\ reconciliation' = "Idle"
                 /\ registry_busy' = FALSE
                 /\ published' = [status |-> "Fatal", epoch |-> 0, snap_ctx |-> None]
             ELSE IF registry_busy THEN
                 \* Queued in StaticOpenFeature behind active init/reconcile pass:
                 \* only `notify_context_superseded` runs synchronously.
                 /\ owner_ctx' = owner_ctx
                 /\ owner_epoch' = owner_epoch
                 /\ owner_has_snapshot' = owner_has_snapshot
                 /\ required_epoch' =
                        IF identity_changed \/ no_snapshot THEN new_epoch ELSE required_epoch
                 /\ last_clear_epoch' =
                        IF identity_changed THEN new_epoch ELSE last_clear_epoch
                 /\ reconciliation' = reconciliation
                 /\ registry_busy' = TRUE
                 /\ published' = base_pub
             ELSE IF paused THEN
                 \* Registry idle + paused: `handle_context_changed` + `settle_deferred_paused_reconciliation`.
                 /\ owner_ctx' = u
                 /\ owner_epoch' = new_epoch
                 /\ owner_has_snapshot' = (base_pub.snap_ctx # None)
                 /\ required_epoch' =
                        IF identity_changed \/ no_snapshot THEN new_epoch ELSE required_epoch
                 /\ last_clear_epoch' =
                        IF identity_changed THEN new_epoch ELSE last_clear_epoch
                 /\ reconciliation' =
                        IF reconciliation \in {"Idle", "Pending"} THEN "Pending" ELSE "RunningDirty"
                 /\ registry_busy' = FALSE
                 /\ published' = SettledPausedPublished(base_pub)
             ELSE
                 \* Registry idle + unpaused: `on_context_changed` runs immediately.
                 /\ owner_ctx' = u
                 /\ owner_epoch' = new_epoch
                 /\ owner_has_snapshot' = (base_pub.snap_ctx # None)
                 /\ required_epoch' =
                        IF identity_changed \/ no_snapshot THEN new_epoch ELSE required_epoch
                 /\ last_clear_epoch' =
                        IF identity_changed THEN new_epoch ELSE last_clear_epoch
                 /\ registry_busy' = TRUE
                 /\ IF reconciliation \in {"Idle", "Pending"} THEN
                        IF in_flight # NoFetch THEN
                            /\ reconciliation' = "RunningDirty"
                            /\ published' = [base_pub EXCEPT !.status = "Reconciling"]
                        ELSE
                            /\ reconciliation' = "Pending"
                            /\ published' = [base_pub EXCEPT !.status = "Reconciling"]
                    ELSE
                        \* `Running` / `RunningDirty` -> `RunningDirty` (e.g. during a Stale retry fetch):
                        \* emits no status change (`proto/lifecycle.rs:2649-2670`).
                        /\ reconciliation' = "RunningDirty"
                        /\ published' = base_pub
          /\ UNCHANGED <<in_flight, reader_snap, cross_identity_read_occurred,
                         paused, refresh_pending, fatal, shut_down, now,
                         sdk_rate_limit_until, server_rate_limit_until,
                         server_saw_early_fetch>>

\* Owner + Transport: launch OFREP bulk fetch for the owner's applied `(owner_epoch, owner_ctx)`
\* (`providers/client.rs:2916`). Mirrors `start_bulk_fetch` (`proto/lifecycle.rs:2864`):
\* promotes `Pending -> Running` and never changes `published.status` directly.
StartFetch ==
    /\ ~paused /\ ~fatal /\ ~shut_down
    /\ in_flight = NoFetch
    /\ (NeedsFetch \/ refresh_pending)
    /\ now >= sdk_rate_limit_until
    /\ in_flight' = [epoch |-> owner_epoch, ctx |-> owner_ctx, sent_at |-> now]
    /\ refresh_pending' = FALSE
    /\ reconciliation' = IF reconciliation = "Pending" THEN "Running" ELSE reconciliation
    /\ server_saw_early_fetch' = (server_saw_early_fetch \/ (now < server_rate_limit_until))
    /\ UNCHANGED <<target_ctx, target_epoch, owner_ctx, owner_epoch, owner_has_snapshot,
                   required_epoch, last_clear_epoch, published, reader_snap,
                   cross_identity_read_occurred, paused, registry_busy, fatal, shut_down,
                   now, sdk_rate_limit_until, server_rate_limit_until>>

\* Transport -> Owner: 200 OK; atomic publish iff fresh & matching full target context
\* (`f.epoch >= required_epoch` + `f.epoch = target_epoch`, mirroring `providers/client.rs:1153-1154`).
\* Distinguishes:
\*   1. Current completion (`is_current`): publishes Ready and clears `registry_busy`.
\*   2. Owner-superseded (`f.epoch < owner_epoch`, e.g. `RunningDirty`): advances owner to
\*      `Pending` for `(owner_ctx, owner_epoch)` without yet draining any registry-queued target.
\*   3. Registry-superseded (`f.epoch = owner_epoch /\ owner_epoch < target_epoch`): drops
\*      the response and immediately delivers the registry's queued `(target_ctx, target_epoch)`
\*      to the owner (settling if paused, or emitting `Reconciling` if unpaused).
CompleteFetchOk ==
    /\ ~shut_down /\ ~fatal /\ in_flight # NoFetch
    /\ LET f == in_flight
           is_current == (f.epoch >= required_epoch /\ f.epoch = target_epoch)
           owner_behind == (f.epoch < owner_epoch)
       IN /\ in_flight' = NoFetch
          /\ IF is_current THEN
                 /\ owner_ctx' = owner_ctx
                 /\ owner_epoch' = owner_epoch
                 /\ owner_has_snapshot' = TRUE
                 /\ reconciliation' = "Idle"
                 /\ registry_busy' = FALSE
                 /\ published' = [status |-> "Ready", epoch |-> f.epoch, snap_ctx |-> f.ctx]
             ELSE IF owner_behind THEN
                 /\ owner_ctx' = owner_ctx
                 /\ owner_epoch' = owner_epoch
                 /\ owner_has_snapshot' = owner_has_snapshot
                 /\ reconciliation' = "Pending"
                 /\ registry_busy' = registry_busy
                 /\ published' =
                        IF ~paused /\ reconciliation # "RunningDirty"
                        THEN [published EXCEPT !.status = "Reconciling"]
                        ELSE published
             ELSE
                 \* `f.epoch = owner_epoch /\ owner_epoch < target_epoch`: registry catch-up!
                 /\ owner_ctx' = target_ctx
                 /\ owner_epoch' = target_epoch
                 /\ owner_has_snapshot' = (published.snap_ctx # None)
                 /\ reconciliation' = "Pending"
                 /\ IF paused THEN
                        /\ registry_busy' = FALSE
                        /\ published' = SettledPausedPublished(published)
                    ELSE
                        /\ registry_busy' = TRUE
                        /\ published' = [published EXCEPT !.status = "Reconciling"]
          /\ UNCHANGED <<target_ctx, target_epoch, required_epoch, last_clear_epoch,
                         reader_snap, cross_identity_read_occurred, paused,
                         refresh_pending, fatal, shut_down, now, sdk_rate_limit_until,
                         server_rate_limit_until, server_saw_early_fetch>>

\* Transport -> Owner: 429 Too Many Requests; bounded so virtual time escapes Retry-After.
\* Owner computes `status_after_429` from its own `owner_has_snapshot` (`proto/lifecycle.rs:2275`).
\* If a newer context was queued in the registry (`registry_busy /\ owner_epoch < target_epoch`),
\* the registry immediately delivers `(target_ctx, target_epoch)` to the owner (settling paused
\* or emitting `Reconciling` under `Retry-After`). Otherwise (`owner_epoch = target_epoch`,
\* including `RunningDirty` with no queued registry pass), releases waiters (`registry_busy' = FALSE`).
CompleteFetch429 ==
    /\ ~shut_down /\ ~fatal /\ in_flight # NoFetch
    /\ now + RetryAfterDelay <= MaxTime
    /\ LET status_after_429 == IF owner_has_snapshot THEN "Stale" ELSE "Error"
           pub_after_429 == [published EXCEPT !.status = status_after_429]
           queued_catchup == (owner_epoch < target_epoch)
       IN /\ in_flight' = NoFetch
          /\ sdk_rate_limit_until' = now + RetryAfterDelay
          /\ server_rate_limit_until' = now + RetryAfterDelay
          /\ IF queued_catchup THEN
                 /\ owner_ctx' = target_ctx
                 /\ owner_epoch' = target_epoch
                 /\ owner_has_snapshot' = (published.snap_ctx # None)
                 /\ reconciliation' = "Pending"
                 /\ IF paused THEN
                        /\ registry_busy' = FALSE
                        /\ published' = SettledPausedPublished(pub_after_429)
                    ELSE
                        /\ registry_busy' = TRUE
                        /\ published' = [pub_after_429 EXCEPT !.status = "Reconciling"]
             ELSE
                 /\ owner_ctx' = owner_ctx
                 /\ owner_epoch' = owner_epoch
                 /\ owner_has_snapshot' = owner_has_snapshot
                 /\ reconciliation' =
                        IF reconciliation \in {"Running", "RunningDirty"} THEN "Pending" ELSE reconciliation
                 /\ registry_busy' = FALSE
                 /\ published' = pub_after_429
          /\ UNCHANGED <<target_ctx, target_epoch, required_epoch, last_clear_epoch,
                         reader_snap, cross_identity_read_occurred, paused,
                         refresh_pending, fatal, shut_down, now, server_saw_early_fetch>>

\* Transport -> Owner: 401/403 fatal auth failure atomically clears snapshot
CompleteFetchFatal ==
    /\ ~shut_down /\ ~fatal /\ in_flight # NoFetch
    /\ in_flight' = NoFetch
    /\ owner_has_snapshot' = FALSE
    /\ refresh_pending' = FALSE
    /\ reconciliation' = "Idle"
    /\ registry_busy' = FALSE
    /\ fatal' = TRUE
    /\ published' = [status |-> "Fatal", epoch |-> 0, snap_ctx |-> None]
    /\ UNCHANGED <<target_ctx, target_epoch, owner_ctx, owner_epoch,
                   required_epoch, last_clear_epoch, reader_snap,
                   cross_identity_read_occurred, paused, shut_down,
                   now, sdk_rate_limit_until, server_rate_limit_until,
                   server_saw_early_fetch>>

\* Wait-free reader step 1 (`FlagshipClientProvider::snapshot`): load `published` (`Acquire`)
ReaderBegin ==
    /\ ~shut_down
    /\ reader_snap = NoSnap
    /\ reader_snap' = published
    /\ UNCHANGED <<target_ctx, target_epoch, owner_ctx, owner_epoch, owner_has_snapshot,
                   required_epoch, last_clear_epoch, published, in_flight,
                   cross_identity_read_occurred, paused, refresh_pending, reconciliation,
                   registry_busy, fatal, shut_down, now, sdk_rate_limit_until,
                   server_rate_limit_until, server_saw_early_fetch>>

\* Wait-free reader step 2: check `status # Fatal`, `snap_ctx # None`, and `epoch >= required_epoch`
ReaderFinish ==
    /\ reader_snap # NoSnap
    /\ LET served ==
               /\ reader_snap.status # "Fatal"
               /\ reader_snap.snap_ctx # None
               /\ reader_snap.epoch >= required_epoch
       IN /\ cross_identity_read_occurred' =
                 (cross_identity_read_occurred \/ (served /\ reader_snap.epoch < last_clear_epoch))
          /\ reader_snap' = NoSnap
          /\ UNCHANGED <<target_ctx, target_epoch, owner_ctx, owner_epoch, owner_has_snapshot,
                         required_epoch, last_clear_epoch, published, in_flight, paused,
                         refresh_pending, reconciliation, registry_busy, fatal, shut_down,
                         now, sdk_rate_limit_until, server_rate_limit_until,
                         server_saw_early_fetch>>

\* Provider pause & resume (Retry-After deadline persists across both).
\* `Pause` mirrors `apply_pause_state` + `settle_deferred_paused_reconciliation`
\* (`providers/client.rs:3010-3055`) + registry catch-up (`openfeature/registry.rs:1931`):
\* when `Pending` or `RunningDirty`, settles status, drains reconciliation waiters
\* (`registry_busy' = FALSE`), and delivers any queued `(target_ctx, target_epoch)` to
\* the paused owner so no queued update is ever orphaned. When `Running` (even if a newer
\* `set_context` is queued in the registry), `Pause` leaves `published`, owner state, and
\* `registry_busy` unchanged until the in-flight fetch completes.
\* `Resume` mirrors `handle_resume` (`proto/lifecycle.rs:2717-2758`):
\*   - Returns early without scheduling a refresh when a fetch is already in flight.
\*   - Emits `Reconciling` iff `reconciliation = "Pending"`.
Pause ==
    /\ ~shut_down /\ ~paused
    /\ paused' = TRUE
    /\ refresh_pending' = FALSE
    /\ IF ~fatal /\ reconciliation \in {"Pending", "RunningDirty"} THEN
           /\ published' = SettledPausedPublished(published)
           /\ registry_busy' = FALSE
           /\ IF registry_busy /\ owner_epoch < target_epoch THEN
                  /\ owner_ctx' = target_ctx
                  /\ owner_epoch' = target_epoch
                  /\ owner_has_snapshot' = (published.snap_ctx # None)
              ELSE
                  /\ owner_ctx' = owner_ctx
                  /\ owner_epoch' = owner_epoch
                  /\ owner_has_snapshot' = owner_has_snapshot
       ELSE
           /\ published' = published
           /\ registry_busy' = registry_busy
           /\ owner_ctx' = owner_ctx
           /\ owner_epoch' = owner_epoch
           /\ owner_has_snapshot' = owner_has_snapshot
    /\ UNCHANGED <<target_ctx, target_epoch, required_epoch, last_clear_epoch,
                   in_flight, reader_snap, cross_identity_read_occurred,
                   reconciliation, fatal, shut_down, now,
                   sdk_rate_limit_until, server_rate_limit_until, server_saw_early_fetch>>

Resume ==
    /\ ~shut_down /\ paused
    /\ paused' = FALSE
    /\ refresh_pending' = (~fatal /\ in_flight = NoFetch)
    /\ IF ~fatal /\ reconciliation = "Pending" THEN
           /\ published' = [published EXCEPT !.status = "Reconciling"]
           /\ reconciliation' =
                  IF in_flight # NoFetch THEN
                      IF in_flight.epoch = owner_epoch THEN "Running" ELSE "RunningDirty"
                  ELSE
                      "Pending"
       ELSE
           /\ published' = published
           /\ reconciliation' = reconciliation
    /\ UNCHANGED <<target_ctx, target_epoch, owner_ctx, owner_epoch, owner_has_snapshot,
                   required_epoch, last_clear_epoch, in_flight, reader_snap,
                   cross_identity_read_occurred, registry_busy, fatal, shut_down, now,
                   sdk_rate_limit_until, server_rate_limit_until, server_saw_early_fetch>>

\* Virtual clock tick (`TokioVirtualClock` / `tokio::time::advance`)
AdvanceTime ==
    /\ ~shut_down /\ now < MaxTime
    /\ now' = now + 1
    /\ UNCHANGED <<target_ctx, target_epoch, owner_ctx, owner_epoch, owner_has_snapshot,
                   required_epoch, last_clear_epoch, published, in_flight, reader_snap,
                   cross_identity_read_occurred, paused, refresh_pending, reconciliation,
                   registry_busy, fatal, shut_down, sdk_rate_limit_until,
                   server_rate_limit_until, server_saw_early_fetch>>

\* Provider shutdown cancels in-flight fetch and resets published to NotReady (`providers/client.rs:2188`)
Shutdown ==
    /\ ~shut_down
    /\ shut_down' = TRUE
    /\ in_flight' = NoFetch
    /\ owner_has_snapshot' = FALSE
    /\ refresh_pending' = FALSE
    /\ reconciliation' = "Idle"
    /\ registry_busy' = FALSE
    /\ published' = [status |-> "NotReady", epoch |-> 0, snap_ctx |-> None]
    /\ UNCHANGED <<target_ctx, target_epoch, owner_ctx, owner_epoch,
                   required_epoch, last_clear_epoch, reader_snap,
                   cross_identity_read_occurred, paused, fatal, now,
                   sdk_rate_limit_until, server_rate_limit_until,
                   server_saw_early_fetch>>

\* Explicit terminal/quiescent stutter so liveness behaviors can remain in quiescent states
Stutter ==
    /\ (fatal \/ shut_down \/ paused \/ (Converged /\ in_flight = NoFetch /\ ~refresh_pending))
    /\ UNCHANGED vars

Next ==
    \/ \E u \in Users : SetContext(u)
    \/ StartFetch
    \/ CompleteFetchOk
    \/ CompleteFetch429
    \/ CompleteFetchFatal
    \/ ReaderBegin
    \/ ReaderFinish
    \/ Pause
    \/ Resume
    \/ AdvanceTime
    \/ Shutdown
    \/ Stutter

Fairness ==
    /\ WF_vars(StartFetch)
    /\ WF_vars(CompleteFetchOk)
    /\ WF_vars(AdvanceTime)

Spec == Init /\ [][Next]_vars /\ Fairness

-----------------------------------------------------------------------------
(* Safety Invariants & Temporal Properties *)

TypeOK ==
    /\ target_ctx \in Users
    /\ target_epoch \in 1..MaxEpoch
    /\ owner_ctx \in Users
    /\ owner_epoch \in 1..MaxEpoch /\ owner_epoch <= target_epoch
    /\ owner_has_snapshot \in BOOLEAN
    /\ required_epoch \in 0..MaxEpoch /\ required_epoch <= target_epoch
    /\ last_clear_epoch \in 0..MaxEpoch /\ last_clear_epoch <= target_epoch
    /\ published \in PublishedDomain
    /\ in_flight \in InFlightDomain
    /\ reader_snap \in ReaderSnapDomain
    /\ cross_identity_read_occurred \in BOOLEAN
    /\ paused \in BOOLEAN /\ refresh_pending \in BOOLEAN
    /\ reconciliation \in ReconciliationStates /\ registry_busy \in BOOLEAN
    /\ fatal \in BOOLEAN /\ shut_down \in BOOLEAN
    /\ now \in 0..MaxTime
    /\ sdk_rate_limit_until \in 0..(MaxTime + RetryAfterDelay)
    /\ server_rate_limit_until \in 0..(MaxTime + RetryAfterDelay)
    /\ server_saw_early_fetch \in BOOLEAN

NoCrossIdentityRead ==
    /\ ~cross_identity_read_occurred
    /\ (published.snap_ctx # None => published.snap_ctx = target_ctx)

NoStaleEpochPublished ==
    published.snap_ctx # None => published.epoch >= last_clear_epoch

RetryAfterNeverViolated == ~server_saw_early_fetch

FatalIsTerminalAndClearsSnapshot ==
    fatal => (published.snap_ctx = None /\ (~shut_down => published.status = "Fatal"))

ShutdownClearsSnapshot ==
    shut_down => (published.status = "NotReady" /\ published.snap_ctx = None)

RegistryQueueNeverOrphaned ==
    (~fatal /\ ~shut_down /\ ~registry_busy) =>
        (owner_epoch = target_epoch /\ owner_ctx = target_ctx)

RequiredEpochMonotonic == [][required_epoch' >= required_epoch]_vars
FatalMonotonic == [][fatal => fatal']_vars
ReconciliationLiveness == <>[](~paused /\ ~fatal /\ ~shut_down) => <>[]Converged

=============================================================================
