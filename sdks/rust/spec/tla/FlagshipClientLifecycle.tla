---------------------- MODULE FlagshipClientLifecycle ----------------------
(*
 * Formal TLA+ specification of the Flagship Rust SDK client lifecycle protocol:
 *   sdks/rust/src/proto/lifecycle.rs :: ClientStreamState
 *
 * Models:
 *   - OFREP bulk fetch lifecycle with provider generation tokens & stale completions
 *   - 200 OK validator replacement (etag/version) vs 304 NotModified preservation
 *   - RunningDirty stale-publish guard: superseded context completions never
 *     publish snapshots or overwrite current-context validators
 *   - ReconcileSnapshotPolicy snapshot clearing (`clear_snapshot` on ContextChanged)
 *     preserving `ever_loaded` while preventing cross-identity snapshot leaks
 *   - Post-init AuthFailurePolicy::Grace tracker (`ever_loaded`, `auth_grace_count`,
 *     `auth_grace_elapsed`), immediate fatal on initial `!ever_loaded` 401/403,
 *     SSE disconnect on auth-grace entry, Pause freezing active grace clock,
 *     reset strictly on 200/304 success, non-auth failures strictly neutral
 *   - SSE discovery (strictly Disconnected only, never during Backoff — Astra MF4),
 *     connection generation IDs (SseConnectionId), handshake, versioned and
 *     versionless refetchEvaluation hints, in-flight & RetryArmed hint queuing,
 *     failed hinted refresh version preservation & hinted version floor across
 *     ContextChanged (Astra MF2), explicit deleted/revoked frames, SSE 401
 *     ticket-expiry backoff, SSE 403 policy-rollback poll fallback, and
 *     pending_sse_reconnect handoff
 *   - 3-state static context reconciliation (Idle / Pending / Running / RunningDirty)
 *     preserving pending_hint and respecting Retry-After on RunningDirty failures
 *   - Periodic poll fallback (PollTimerFired)
 *   - Pause / Resume and terminal Shutdown
 *)

EXTENDS Integers, FiniteSets

CONSTANTS
    Versions,       \* Finite set of config version strings, e.g. {"v1", "v2"}
    MaxContextRev,  \* Bound on monotonic static context revisions, e.g. 2
    MaxGeneration,  \* Bound on ProviderGeneration increments, e.g. 4
    AuthGraceMax    \* Bound on consecutive post-init auth failures for escalation, e.g. 2

NoVersion == "NONE"

Phases == {"Uninitialized", "Ready", "Stale", "Reconciling", "Fatal", "ShutDown"}
SseStates == {"Disconnected", "Connecting", "Connected", "Backoff", "Stopped"}
SseDisconnectKinds == {"Sse401", "Sse403", "Retryable", "NonRetryable"}
BulkRetryKinds == {"NonRetryable", "Retryable", "RetryAfter"}

ReconIdle == [kind |-> "Idle", active |-> 0, pending |-> 0]
ReconPending == [kind |-> "Pending", active |-> 0, pending |-> 0]
ReconRunning(t) == [kind |-> "Running", active |-> t, pending |-> 0]
ReconRunningDirty(a, p) == [kind |-> "RunningDirty", active |-> a, pending |-> p]

NoHint == [kind |-> "None", version |-> NoVersion]
UnversionedHint == [kind |-> "Unversioned", version |-> NoVersion]
DeletedHint == [kind |-> "Deleted", version |-> NoVersion]
VersionedHint(v) == [kind |-> "Versioned", version |-> v]

VARIABLES
    \* --- ClientStreamState fields (lifecycle.rs) ---
    phase,                   \* ClientStreamPhase
    generation,              \* ProviderGeneration (u64, starts at 0)
    has_snapshot,            \* bool
    ever_loaded,             \* bool (sticky once first current-context snapshot loads)
    current_version,         \* Option<ConfigVersion> (NoVersion for None)
    hinted_version_floor,    \* Option<ConfigVersion> (NoVersion for None)
    has_etag,                \* bool (etag.is_some())
    latest_context_rev,      \* context_revision: u64
    context_invalid,         \* bool (TRUE while static context is invalid)
    in_flight_context_rev,   \* in_flight.context_rev: u64
    reconciliation,          \* ReconciliationState
    paused,                  \* bool
    auth_stopped,            \* auth_status == AuthStatus::Revoked (bulk 401/403 only)
    auth_grace_count,        \* Consecutive post-init bulk 401/403 count (0..AuthGraceMax)
    auth_grace_elapsed,      \* Whether active_grace_period has elapsed (frozen while paused)
    sse_state,               \* SseConnectionState
    active_sse_conn_id,      \* SseConnectionId (u64, starts at 0)
    refresh_in_flight,       \* bool
    in_flight_requested_sse, \* bool
    in_flight_hint,          \* in_flight.active_hint: Option<ConfigVersion>
    in_flight_used_versioned,\* in_flight.used_versioned_refresh: bool
    pending_hint,            \* Option<PendingHint>
    pending_sse_reconnect,   \* bool
    retry_after_active,      \* bool (TRUE while an authoritative Retry-After timer is armed)

    \* --- Minimal runtime environment (effects in flight) ---
    active_fetches,          \* Set of in-flight FetchBulk descriptors
    sse_connecting_conn_id,  \* Active ConnectSse handshake conn_id, or 0 if none pending
    retry_timer_armed,       \* TRUE while ScheduleRetryTimer is armed
    reconnect_timer_armed,   \* TRUE while ScheduleReconnectTimer is armed
    poll_timer_armed,        \* TRUE while SchedulePollTimer is armed

    \* --- Ghost / observer variables for safety invariants ---
    ever_shutdown,               \* TRUE once Shutdown has been processed
    shutdown_gen,                \* generation at the moment Shutdown ran
    auth_stopped_gen,            \* generation at the moment auth_stopped became TRUE
    applied_context_rev,         \* context_rev of the most recently applied snapshot
    min_valid_context_rev,       \* Minimum context_rev eligible to publish after clear_snapshot
    max_auth_grace_since_success,\* High-water mark of auth_grace_count since last 200/304
    required_hint_version        \* Latest active versioned SSE hint not yet satisfied

clientVars == <<
    phase, generation, has_snapshot, ever_loaded, current_version, hinted_version_floor,
    has_etag, latest_context_rev, context_invalid, in_flight_context_rev, reconciliation,
    paused, auth_stopped, auth_grace_count, auth_grace_elapsed,
    sse_state, active_sse_conn_id,
    refresh_in_flight, in_flight_requested_sse, in_flight_hint,
    in_flight_used_versioned, pending_hint, pending_sse_reconnect, retry_after_active
>>

envVars == <<
    active_fetches, sse_connecting_conn_id, retry_timer_armed,
    reconnect_timer_armed, poll_timer_armed
>>

ghostVars == <<
    ever_shutdown, shutdown_gen, auth_stopped_gen, applied_context_rev,
    min_valid_context_rev, max_auth_grace_since_success, required_hint_version
>>

vars == <<
    phase, generation, has_snapshot, ever_loaded, current_version, hinted_version_floor,
    has_etag, latest_context_rev, context_invalid, in_flight_context_rev, reconciliation,
    paused, auth_stopped, auth_grace_count, auth_grace_elapsed,
    sse_state, active_sse_conn_id,
    refresh_in_flight, in_flight_requested_sse, in_flight_hint,
    in_flight_used_versioned, pending_hint, pending_sse_reconnect, retry_after_active,
    active_fetches, sse_connecting_conn_id, retry_timer_armed,
    reconnect_timer_armed, poll_timer_armed,
    ever_shutdown, shutdown_gen, auth_stopped_gen, applied_context_rev,
    min_valid_context_rev, max_auth_grace_since_success, required_hint_version
>>

-----------------------------------------------------------------------------
(* Helper predicates mirroring ClientStreamState methods *)

ContextRevs == 0..MaxContextRev
Generations == 0..(MaxGeneration + 1)
AuthGraceCounts == 0..AuthGraceMax
\* Each ConnectSse (bounded by MaxGeneration) can bump active_sse_conn_id at most
\* twice: once on ConnectSse and once on disconnect/pause/shutdown/auth-grace.
SseConnIds == 0..(2 * (MaxGeneration + 1) + 2)

FetchDescriptorDomain ==
    [gen : 1..(MaxGeneration + 1),
     ctx_rev : ContextRevs,
     has_inm : BOOLEAN,
     hint_ver : Versions \cup {NoVersion},
     req_sse : BOOLEAN]

ReconciliationDomain ==
    {ReconIdle, ReconPending}
    \cup {ReconRunning(t) : t \in ContextRevs}
    \cup {ReconRunningDirty(a, p) : a \in ContextRevs, p \in ContextRevs}

PendingHintDomain ==
    {NoHint, UnversionedHint, DeletedHint}
    \cup {VersionedHint(v) : v \in Versions}

\* ClientStreamState::wants_sse_discovery (Astra MF4: strictly Disconnected, NEVER Backoff!)
WantsSseDiscovery(cur_phase, is_paused, is_invalid, is_auth_stop, cur_sse) ==
    /\ ~is_paused
    /\ ~is_invalid
    /\ ~is_auth_stop
    /\ cur_phase \notin {"Fatal", "ShutDown"}
    /\ cur_sse = "Disconnected"

\* Extract active_hint from PendingHint (Astra MF1 & MF2)
PendingActiveHint(hint) ==
    IF hint.kind = "Versioned" THEN hint.version ELSE NoVersion

\* Extract flag_config_etag for ContextChanged / AdvanceRunningDirty (Astra MF2)
ContextFetchHint(hint, floor) ==
    IF hint.kind = "Versioned" THEN hint.version ELSE floor

\* Build FetchBulk descriptor emitted by start_bulk_fetch
MakeFetch(g, ctx_rev, cur_has_etag, hint_ver, req_sse) ==
    [gen |-> g,
     ctx_rev |-> ctx_rev,
     has_inm |-> (hint_ver = NoVersion /\ ~req_sse /\ cur_has_etag),
     hint_ver |-> hint_ver,
     req_sse |-> req_sse]

\* Next active_sse_conn_id when disconnecting an active/connecting SSE stream
NextConnIdIfActive(cur_sse, cur_id) ==
    IF cur_sse \in {"Connecting", "Connected"} THEN cur_id + 1 ELSE cur_id

-----------------------------------------------------------------------------
(* Initial state: ClientStreamState::new *)

Init ==
    /\ phase = "Uninitialized"
    /\ generation = 0
    /\ has_snapshot = FALSE
    /\ ever_loaded = FALSE
    /\ current_version = NoVersion
    /\ hinted_version_floor = NoVersion
    /\ has_etag = FALSE
    /\ latest_context_rev = 0
    /\ context_invalid = FALSE
    /\ in_flight_context_rev = 0
    /\ reconciliation = ReconIdle
    /\ paused = FALSE
    /\ auth_stopped = FALSE
    /\ auth_grace_count = 0
    /\ auth_grace_elapsed = FALSE
    /\ sse_state = "Disconnected"
    /\ active_sse_conn_id = 0
    /\ refresh_in_flight = FALSE
    /\ in_flight_requested_sse = FALSE
    /\ in_flight_hint = NoVersion
    /\ in_flight_used_versioned = FALSE
    /\ pending_hint = NoHint
    /\ pending_sse_reconnect = FALSE
    /\ retry_after_active = FALSE
    /\ active_fetches = {}
    /\ sse_connecting_conn_id = 0
    /\ retry_timer_armed = FALSE
    /\ reconnect_timer_armed = FALSE
    /\ poll_timer_armed = FALSE
    /\ ever_shutdown = FALSE
    /\ shutdown_gen = 0
    /\ auth_stopped_gen = 0
    /\ applied_context_rev = 0
    /\ min_valid_context_rev = 0
    /\ max_auth_grace_since_success = 0
    /\ required_hint_version = NoVersion

-----------------------------------------------------------------------------
(* Internal helpers for shared sub-transitions *)

\* Mirrors ClientStreamState::advance_running_dirty (preserves pending_hint & floor!)
AdvanceRunningDirty(pending_rev, base_fetches, cur_sse, cur_hint, cur_floor, cur_has_etag, next_phase, cur_pending_sse, next_req_hint) ==
    /\ phase' = next_phase
    /\ sse_state' = cur_sse
    /\ hinted_version_floor' = cur_floor
    /\ required_hint_version' = next_req_hint
    /\ IF paused \/ context_invalid THEN
           /\ reconciliation' = ReconPending
           /\ refresh_in_flight' = FALSE
           /\ in_flight_requested_sse' = FALSE
           /\ in_flight_hint' = NoVersion
           /\ in_flight_used_versioned' = FALSE
           /\ pending_hint' = cur_hint
           /\ pending_sse_reconnect' = cur_pending_sse
           /\ generation' = generation
           /\ in_flight_context_rev' = in_flight_context_rev
           /\ active_fetches' = base_fetches
           /\ poll_timer_armed' = poll_timer_armed
       ELSE
           LET want_sse == WantsSseDiscovery(next_phase, paused, context_invalid, auth_stopped, cur_sse)
               act_hint == PendingActiveHint(cur_hint)
               hint_ver == ContextFetchHint(cur_hint, cur_floor)
               next_gen == generation + 1
           IN /\ reconciliation' = ReconRunning(pending_rev)
              /\ generation' = next_gen
              /\ refresh_in_flight' = TRUE
              /\ in_flight_context_rev' = latest_context_rev
              /\ in_flight_requested_sse' = want_sse
              /\ in_flight_hint' = act_hint
              /\ in_flight_used_versioned' = (hint_ver # NoVersion)
              /\ pending_hint' = NoHint
              /\ pending_sse_reconnect' = IF want_sse THEN FALSE ELSE cur_pending_sse
              /\ active_fetches' = base_fetches \cup
                     {MakeFetch(next_gen, latest_context_rev, cur_has_etag, hint_ver, want_sse)}
              /\ poll_timer_armed' = poll_timer_armed

\* Mirrors ClientStreamState::drain_post_fetch_work (drain_pending_hint + pending_sse_reconnect + poll timer)
DrainPostFetchWork(base_fetches, next_phase, cur_sse, new_ver, cur_floor, cur_has_etag, cur_pending_sse, next_req_hint) ==
    /\ hinted_version_floor' = cur_floor
    /\ required_hint_version' = next_req_hint
    /\ IF paused \/ context_invalid THEN
           /\ pending_hint' = pending_hint
           /\ pending_sse_reconnect' = cur_pending_sse
           /\ refresh_in_flight' = FALSE
           /\ in_flight_requested_sse' = FALSE
           /\ in_flight_hint' = NoVersion
           /\ in_flight_used_versioned' = FALSE
           /\ generation' = generation
           /\ in_flight_context_rev' = in_flight_context_rev
           /\ active_fetches' = base_fetches
           /\ poll_timer_armed' = poll_timer_armed
       ELSE IF pending_hint.kind = "Versioned" /\ new_ver # pending_hint.version THEN
           LET want_sse == WantsSseDiscovery(next_phase, paused, context_invalid, auth_stopped, cur_sse)
               next_gen == generation + 1
           IN /\ pending_hint' = NoHint
              /\ pending_sse_reconnect' = IF want_sse THEN FALSE ELSE cur_pending_sse
              /\ generation' = next_gen
              /\ refresh_in_flight' = TRUE
              /\ in_flight_context_rev' = latest_context_rev
              /\ in_flight_requested_sse' = want_sse
              /\ in_flight_hint' = pending_hint.version
              /\ in_flight_used_versioned' = TRUE
              /\ active_fetches' = base_fetches \cup
                     {MakeFetch(next_gen, latest_context_rev, cur_has_etag, pending_hint.version, want_sse)}
              /\ poll_timer_armed' = poll_timer_armed
       ELSE IF pending_hint.kind = "Unversioned" THEN
           LET want_sse == WantsSseDiscovery(next_phase, paused, context_invalid, auth_stopped, cur_sse)
               next_gen == generation + 1
           IN /\ pending_hint' = NoHint
              /\ pending_sse_reconnect' = IF want_sse THEN FALSE ELSE cur_pending_sse
              /\ generation' = next_gen
              /\ refresh_in_flight' = TRUE
              /\ in_flight_context_rev' = latest_context_rev
              /\ in_flight_requested_sse' = want_sse
              /\ in_flight_hint' = NoVersion
              /\ in_flight_used_versioned' = FALSE
              /\ active_fetches' = base_fetches \cup
                     {MakeFetch(next_gen, latest_context_rev, cur_has_etag, NoVersion, want_sse)}
              /\ poll_timer_armed' = poll_timer_armed
       ELSE IF pending_hint.kind = "Deleted" THEN
           LET next_gen == generation + 1
           IN /\ pending_hint' = NoHint
              /\ pending_sse_reconnect' = cur_pending_sse
              /\ generation' = next_gen
              /\ refresh_in_flight' = TRUE
              /\ in_flight_context_rev' = latest_context_rev
              /\ in_flight_requested_sse' = FALSE
              /\ in_flight_hint' = NoVersion
              /\ in_flight_used_versioned' = FALSE
              /\ active_fetches' = base_fetches \cup
                     {MakeFetch(next_gen, latest_context_rev, cur_has_etag, NoVersion, FALSE)}
              /\ poll_timer_armed' = poll_timer_armed
       ELSE IF cur_pending_sse /\ WantsSseDiscovery(next_phase, paused, context_invalid, auth_stopped, cur_sse) THEN
           LET next_gen == generation + 1
           IN /\ pending_hint' = NoHint
              /\ pending_sse_reconnect' = FALSE
              /\ generation' = next_gen
              /\ refresh_in_flight' = TRUE
              /\ in_flight_context_rev' = latest_context_rev
              /\ in_flight_requested_sse' = TRUE
              /\ in_flight_hint' = NoVersion
              /\ in_flight_used_versioned' = FALSE
              /\ active_fetches' = base_fetches \cup
                     {MakeFetch(next_gen, latest_context_rev, cur_has_etag, NoVersion, TRUE)}
              /\ poll_timer_armed' = poll_timer_armed
       ELSE
           /\ pending_hint' = NoHint
           /\ pending_sse_reconnect' = cur_pending_sse
           /\ refresh_in_flight' = FALSE
           /\ in_flight_requested_sse' = FALSE
           /\ in_flight_hint' = NoVersion
           /\ in_flight_used_versioned' = FALSE
           /\ generation' = generation
           /\ in_flight_context_rev' = in_flight_context_rev
           /\ active_fetches' = base_fetches
           /\ poll_timer_armed' =
                  IF ~auth_stopped /\ cur_sse = "Disconnected" THEN TRUE ELSE poll_timer_armed

-----------------------------------------------------------------------------
(* Actions mirroring ClientStreamEvent variants *)

\* ClientStreamEvent::Start
Start ==
    IF phase \in {"ShutDown", "Fatal"} \/ paused \/ context_invalid \/ refresh_in_flight \/ retry_timer_armed THEN
        UNCHANGED vars
    ELSE
        LET is_deleted == pending_hint.kind = "Deleted"
            want_sse == IF is_deleted THEN FALSE ELSE WantsSseDiscovery(phase, paused, context_invalid, auth_stopped, sse_state)
            act_hint == PendingActiveHint(pending_hint)
            next_gen == generation + 1
        IN /\ reconciliation' =
                  IF reconciliation.kind = "Pending"
                  THEN ReconRunning(latest_context_rev)
                  ELSE reconciliation
           /\ generation' = next_gen
           /\ refresh_in_flight' = TRUE
           /\ in_flight_context_rev' = latest_context_rev
           /\ in_flight_requested_sse' = want_sse
           /\ in_flight_hint' = act_hint
           /\ in_flight_used_versioned' = (act_hint # NoVersion)
           /\ pending_hint' = NoHint
           /\ pending_sse_reconnect' = IF want_sse THEN FALSE ELSE pending_sse_reconnect
           /\ active_fetches' = active_fetches \cup
                  {MakeFetch(next_gen, latest_context_rev, has_etag, act_hint, want_sse)}
           /\ UNCHANGED <<phase, has_snapshot, ever_loaded, current_version, hinted_version_floor,
                          has_etag, latest_context_rev, context_invalid, paused, auth_stopped,
                          auth_grace_count, auth_grace_elapsed,
                          sse_state, active_sse_conn_id, retry_after_active,
                          sse_connecting_conn_id, retry_timer_armed,
                          reconnect_timer_armed, poll_timer_armed,
                          ghostVars>>

\* ClientStreamEvent::BulkFetchSucceeded
\* Guard: only publish snapshot / validators / applied_context_rev when f.ctx_rev = latest_context_rev.
\* Reset auth_grace strictly on 200 OK success.
BulkFetchSucceeded(f, resp_ver, resp_has_etag, has_ticket) ==
    LET base_fetches == active_fetches \ {f}
    IN IF phase \in {"ShutDown", "Fatal"} \/ ~refresh_in_flight \/ f.gen # generation THEN
           /\ active_fetches' = base_fetches
           /\ UNCHANGED <<clientVars, sse_connecting_conn_id, retry_timer_armed,
                          reconnect_timer_armed, poll_timer_armed, ghostVars>>
       ELSE
           LET is_current_ctx == f.ctx_rev = latest_context_rev
               new_has_snapshot == IF is_current_ctx THEN TRUE ELSE has_snapshot
               new_ever_loaded == IF is_current_ctx THEN TRUE ELSE ever_loaded
               new_ver == IF is_current_ctx THEN resp_ver ELSE current_version
               new_has_etag == IF is_current_ctx THEN resp_has_etag ELSE has_etag
               new_floor ==
                   IF is_current_ctx THEN
                       IF in_flight_used_versioned THEN resp_ver ELSE NoVersion
                   ELSE IF in_flight_hint = NoVersion /\ in_flight_used_versioned /\ resp_ver # NoVersion THEN
                       resp_ver
                   ELSE
                       hinted_version_floor
               superseded_hint ==
                   IF ~is_current_ctx /\ in_flight_hint # NoVersion
                      /\ ~paused
                      /\ pending_hint.kind \notin {"Versioned", "Deleted"}
                   THEN VersionedHint(in_flight_hint)
                   ELSE pending_hint
               \* Astra MF4: NEVER connect SSE ticket during Backoff!
               connect_sse ==
                   WantsSseDiscovery(phase, paused, context_invalid, auth_stopped, sse_state)
                   /\ has_ticket
               next_sse == IF connect_sse THEN "Connecting" ELSE sse_state
               next_conn_id == IF connect_sse THEN active_sse_conn_id + 1 ELSE active_sse_conn_id
               next_pending_sse == IF connect_sse THEN FALSE ELSE pending_sse_reconnect
               \* Clear required_hint_version only when a current-context response applies it
               \* or authoritatively completes a hinted fetch for that exact version.
               next_req_hint ==
                   IF is_current_ctx /\ required_hint_version # NoVersion
                      /\ (resp_ver = required_hint_version \/ in_flight_hint = required_hint_version)
                   THEN NoVersion
                   ELSE required_hint_version
           IN /\ has_snapshot' = new_has_snapshot
              /\ ever_loaded' = new_ever_loaded
              /\ current_version' = new_ver
              /\ has_etag' = new_has_etag
              /\ auth_grace_count' = 0
              /\ auth_grace_elapsed' = FALSE
              /\ max_auth_grace_since_success' = 0
              /\ active_sse_conn_id' = next_conn_id
              /\ applied_context_rev' = IF is_current_ctx THEN f.ctx_rev ELSE applied_context_rev
              /\ sse_connecting_conn_id' =
                     IF connect_sse THEN next_conn_id ELSE sse_connecting_conn_id
              /\ retry_timer_armed' = FALSE
              /\ retry_after_active' = FALSE
              /\ UNCHANGED <<latest_context_rev, context_invalid, paused, auth_stopped,
                             reconnect_timer_armed,
                             ever_shutdown, shutdown_gen, auth_stopped_gen,
                             min_valid_context_rev>>
              /\ IF reconciliation.kind = "RunningDirty" THEN
                     AdvanceRunningDirty(
                         reconciliation.pending, base_fetches, next_sse,
                         superseded_hint, new_floor, new_has_etag, phase,
                         next_pending_sse, next_req_hint)
                 ELSE IF reconciliation.kind = "Pending" /\ ~is_current_ctx THEN
                     IF paused THEN
                         /\ reconciliation' = ReconPending
                         /\ phase' = IF new_has_snapshot THEN "Ready" ELSE phase
                         /\ sse_state' = next_sse
                         /\ hinted_version_floor' = new_floor
                         /\ refresh_in_flight' = FALSE
                         /\ in_flight_requested_sse' = FALSE
                         /\ in_flight_hint' = NoVersion
                         /\ in_flight_used_versioned' = FALSE
                         /\ pending_hint' = superseded_hint
                         /\ pending_sse_reconnect' = next_pending_sse
                         /\ generation' = generation
                         /\ in_flight_context_rev' = in_flight_context_rev
                         /\ active_fetches' = base_fetches
                         /\ poll_timer_armed' = poll_timer_armed
                         /\ required_hint_version' = next_req_hint
                     ELSE
                         LET next_phase == IF new_has_snapshot THEN "Reconciling" ELSE phase
                         IN AdvanceRunningDirty(
                                latest_context_rev, base_fetches, next_sse,
                                superseded_hint, new_floor, new_has_etag, next_phase,
                                next_pending_sse, next_req_hint)
                 ELSE IF reconciliation.kind = "Pending" THEN
                     /\ reconciliation' = ReconIdle
                     /\ phase' = "Ready"
                     /\ sse_state' = next_sse
                     /\ DrainPostFetchWork(
                            base_fetches, "Ready", next_sse, new_ver, new_floor,
                            new_has_etag, next_pending_sse, next_req_hint)
                 ELSE IF reconciliation.kind = "Running"
                         /\ f.ctx_rev = reconciliation.active
                         /\ is_current_ctx THEN
                     /\ reconciliation' = ReconIdle
                     /\ phase' = "Ready"
                     /\ sse_state' = next_sse
                     /\ DrainPostFetchWork(
                            base_fetches, "Ready", next_sse, new_ver, new_floor,
                            new_has_etag, next_pending_sse, next_req_hint)
                 ELSE IF ~is_current_ctx THEN
                     IF paused THEN
                         /\ reconciliation' = ReconPending
                         /\ phase' = IF new_has_snapshot THEN "Ready" ELSE phase
                         /\ sse_state' = next_sse
                         /\ hinted_version_floor' = new_floor
                         /\ refresh_in_flight' = FALSE
                         /\ in_flight_requested_sse' = FALSE
                         /\ in_flight_hint' = NoVersion
                         /\ in_flight_used_versioned' = FALSE
                         /\ pending_hint' = superseded_hint
                         /\ pending_sse_reconnect' = next_pending_sse
                         /\ generation' = generation
                         /\ in_flight_context_rev' = in_flight_context_rev
                         /\ active_fetches' = base_fetches
                         /\ poll_timer_armed' = poll_timer_armed
                         /\ required_hint_version' = next_req_hint
                     ELSE
                         LET next_phase == IF new_has_snapshot THEN "Reconciling" ELSE phase
                         IN AdvanceRunningDirty(
                                latest_context_rev, base_fetches, next_sse,
                                superseded_hint, new_floor, new_has_etag, next_phase,
                                next_pending_sse, next_req_hint)
                 ELSE
                     /\ reconciliation' = ReconIdle
                     /\ phase' = "Ready"
                     /\ sse_state' = next_sse
                     /\ DrainPostFetchWork(
                            base_fetches, "Ready", next_sse, new_ver, new_floor,
                            new_has_etag, next_pending_sse, next_req_hint)

\* ClientStreamEvent::BulkFetchNotModified (resets auth_grace strictly on 304 success)
BulkFetchNotModified(f, resp_has_etag) ==
    LET base_fetches == active_fetches \ {f}
    IN IF phase \in {"ShutDown", "Fatal"} \/ ~refresh_in_flight \/ f.gen # generation THEN
           /\ active_fetches' = base_fetches
           /\ UNCHANGED <<clientVars, sse_connecting_conn_id, retry_timer_armed,
                          reconnect_timer_armed, poll_timer_armed, ghostVars>>
       ELSE
           LET is_current_ctx == f.ctx_rev = latest_context_rev
               new_has_etag == IF is_current_ctx /\ resp_has_etag THEN TRUE ELSE has_etag
               new_floor ==
                   IF is_current_ctx /\ ~in_flight_used_versioned THEN NoVersion
                   ELSE hinted_version_floor
               next_req_hint ==
                   IF is_current_ctx /\ required_hint_version # NoVersion /\ current_version = required_hint_version
                   THEN NoVersion
                   ELSE required_hint_version
           IN /\ has_etag' = new_has_etag
              /\ auth_grace_count' = 0
              /\ auth_grace_elapsed' = FALSE
              /\ max_auth_grace_since_success' = 0
              /\ applied_context_rev' =
                     IF has_snapshot /\ is_current_ctx THEN f.ctx_rev ELSE applied_context_rev
              /\ retry_timer_armed' = FALSE
              /\ retry_after_active' = FALSE
              /\ UNCHANGED <<has_snapshot, ever_loaded, current_version, latest_context_rev,
                             context_invalid, paused, auth_stopped, active_sse_conn_id,
                             sse_connecting_conn_id,
                             reconnect_timer_armed, ever_shutdown, shutdown_gen,
                             auth_stopped_gen, min_valid_context_rev>>
              /\ IF reconciliation.kind = "RunningDirty" THEN
                     AdvanceRunningDirty(
                         reconciliation.pending, base_fetches, sse_state,
                         pending_hint, new_floor, new_has_etag, phase,
                         pending_sse_reconnect, next_req_hint)
                 ELSE IF reconciliation.kind = "Pending" /\ ~is_current_ctx THEN
                     IF paused THEN
                         /\ reconciliation' = ReconPending
                         /\ phase' = phase
                         /\ sse_state' = sse_state
                         /\ hinted_version_floor' = new_floor
                         /\ refresh_in_flight' = FALSE
                         /\ in_flight_requested_sse' = FALSE
                         /\ in_flight_hint' = NoVersion
                         /\ in_flight_used_versioned' = FALSE
                         /\ pending_hint' = pending_hint
                         /\ pending_sse_reconnect' = pending_sse_reconnect
                         /\ generation' = generation
                         /\ in_flight_context_rev' = in_flight_context_rev
                         /\ active_fetches' = base_fetches
                         /\ poll_timer_armed' = poll_timer_armed
                         /\ required_hint_version' = next_req_hint
                     ELSE
                         LET next_phase == IF has_snapshot THEN "Reconciling" ELSE phase
                         IN AdvanceRunningDirty(
                                latest_context_rev, base_fetches, sse_state,
                                pending_hint, new_floor, new_has_etag, next_phase,
                                pending_sse_reconnect, next_req_hint)
                 ELSE IF reconciliation.kind = "Pending" THEN
                     LET next_phase == IF has_snapshot THEN "Ready" ELSE phase
                     IN /\ reconciliation' = ReconIdle
                        /\ phase' = next_phase
                        /\ sse_state' = sse_state
                        /\ DrainPostFetchWork(
                               base_fetches, next_phase, sse_state, current_version,
                               new_floor, new_has_etag, pending_sse_reconnect, next_req_hint)
                 ELSE IF reconciliation.kind = "Running"
                         /\ f.ctx_rev = reconciliation.active
                         /\ is_current_ctx THEN
                     LET next_phase == IF has_snapshot THEN "Ready" ELSE phase
                     IN /\ reconciliation' = ReconIdle
                        /\ phase' = next_phase
                        /\ sse_state' = sse_state
                        /\ DrainPostFetchWork(
                               base_fetches, next_phase, sse_state, current_version,
                               new_floor, new_has_etag, pending_sse_reconnect, next_req_hint)
                 ELSE IF ~is_current_ctx THEN
                     IF paused THEN
                         /\ reconciliation' = ReconPending
                         /\ phase' = phase
                         /\ sse_state' = sse_state
                         /\ hinted_version_floor' = new_floor
                         /\ refresh_in_flight' = FALSE
                         /\ in_flight_requested_sse' = FALSE
                         /\ in_flight_hint' = NoVersion
                         /\ in_flight_used_versioned' = FALSE
                         /\ pending_hint' = pending_hint
                         /\ pending_sse_reconnect' = pending_sse_reconnect
                         /\ generation' = generation
                         /\ in_flight_context_rev' = in_flight_context_rev
                         /\ active_fetches' = base_fetches
                         /\ poll_timer_armed' = poll_timer_armed
                         /\ required_hint_version' = next_req_hint
                     ELSE
                         LET next_phase == IF has_snapshot THEN "Reconciling" ELSE phase
                         IN AdvanceRunningDirty(
                                latest_context_rev, base_fetches, sse_state,
                                pending_hint, new_floor, new_has_etag, next_phase,
                                pending_sse_reconnect, next_req_hint)
                 ELSE
                     LET next_phase == IF has_snapshot /\ phase = "Stale" THEN "Ready" ELSE phase
                     IN /\ reconciliation' = ReconIdle
                        /\ phase' = next_phase
                        /\ sse_state' = sse_state
                        /\ DrainPostFetchWork(
                               base_fetches, next_phase, sse_state, current_version,
                               new_floor, new_has_etag, pending_sse_reconnect, next_req_hint)

\* ClientStreamEvent::BulkFetchFailed (with AuthFailurePolicy::Grace & SSE auth-grace disconnect)
BulkFetchFailed(f, is_auth_err, retry_kind) ==
    LET base_fetches == active_fetches \ {f}
        retryable_or_ra == retry_kind # "NonRetryable"
        has_retry_after == retry_kind = "RetryAfter"
    IN IF phase \in {"ShutDown", "Fatal"} \/ ~refresh_in_flight \/ f.gen # generation THEN
           /\ active_fetches' = base_fetches
           /\ UNCHANGED <<clientVars, sse_connecting_conn_id, retry_timer_armed,
                          reconnect_timer_armed, poll_timer_armed, ghostVars>>
       ELSE IF is_auth_err THEN
           LET next_grace_count ==
                   IF auth_grace_count < AuthGraceMax THEN auth_grace_count + 1 ELSE AuthGraceMax
               escalate_fatal ==
                   ~ever_loaded \/ (next_grace_count >= AuthGraceMax /\ auth_grace_elapsed)
               restored_hint ==
                   IF in_flight_hint # NoVersion
                      /\ ~paused
                      /\ pending_hint.kind \notin {"Versioned", "Deleted"}
                   THEN VersionedHint(in_flight_hint)
                   ELSE pending_hint
               restored_floor ==
                   IF in_flight_hint = NoVersion /\ in_flight_used_versioned
                   THEN NoVersion
                   ELSE hinted_version_floor
           IN IF escalate_fatal THEN
                  \* Initial !ever_loaded 401/403 OR exhausted post-init Grace -> terminal Fatal.
                  /\ refresh_in_flight' = FALSE
                  /\ in_flight_requested_sse' = FALSE
                  /\ in_flight_hint' = NoVersion
                  /\ in_flight_used_versioned' = FALSE
                  /\ auth_stopped' = TRUE
                  /\ auth_grace_count' = IF ever_loaded THEN next_grace_count ELSE auth_grace_count
                  /\ max_auth_grace_since_success' =
                         IF ever_loaded /\ next_grace_count > max_auth_grace_since_success
                         THEN next_grace_count
                         ELSE max_auth_grace_since_success
                  /\ auth_stopped_gen' = IF auth_stopped THEN auth_stopped_gen ELSE generation
                  /\ phase' = "Fatal"
                  /\ has_snapshot' = FALSE
                  /\ current_version' = NoVersion
                  /\ has_etag' = FALSE
                  /\ active_sse_conn_id' = NextConnIdIfActive(sse_state, active_sse_conn_id)
                  /\ sse_state' = "Stopped"
                  /\ reconciliation' = ReconIdle
                  /\ hinted_version_floor' = NoVersion
                  /\ pending_hint' = NoHint
                  /\ pending_sse_reconnect' = FALSE
                  /\ retry_timer_armed' = FALSE
                  /\ retry_after_active' = FALSE
                  /\ context_invalid' = FALSE
                  /\ reconnect_timer_armed' = FALSE
                  /\ poll_timer_armed' = FALSE
                  /\ sse_connecting_conn_id' = 0
                  /\ active_fetches' = base_fetches
                  /\ required_hint_version' = NoVersion
                  /\ UNCHANGED <<generation, ever_loaded, latest_context_rev,
                                 in_flight_context_rev, paused, auth_grace_elapsed,
                                 ever_shutdown, shutdown_gen, applied_context_rev,
                                 min_valid_context_rev>>
              ELSE
                  \* Post-init AuthFailurePolicy::Grace: disconnect SSE & cancel reconnect timer,
                  \* preserve hints, remain non-fatal (Stale if snapshot loaded), arm RetryTimer.
                  /\ refresh_in_flight' = FALSE
                  /\ in_flight_requested_sse' = FALSE
                  /\ in_flight_hint' = NoVersion
                  /\ in_flight_used_versioned' = FALSE
                  /\ auth_grace_count' = next_grace_count
                  /\ max_auth_grace_since_success' =
                         IF next_grace_count > max_auth_grace_since_success
                         THEN next_grace_count
                         ELSE max_auth_grace_since_success
                  /\ active_sse_conn_id' = NextConnIdIfActive(sse_state, active_sse_conn_id)
                  /\ sse_state' = IF sse_state # "Stopped" THEN "Disconnected" ELSE sse_state
                  /\ sse_connecting_conn_id' = 0
                  /\ reconnect_timer_armed' = FALSE
                  /\ pending_sse_reconnect' = FALSE
                  /\ pending_hint' = restored_hint
                  /\ hinted_version_floor' = restored_floor
                  /\ reconciliation' =
                         IF reconciliation.kind \in {"Running", "RunningDirty"}
                         THEN ReconPending
                         ELSE reconciliation
                  /\ phase' = IF has_snapshot THEN "Stale" ELSE phase
                  /\ retry_timer_armed' = IF ~paused THEN TRUE ELSE retry_timer_armed
                  /\ retry_after_active' = IF has_retry_after THEN TRUE ELSE retry_after_active
                  /\ poll_timer_armed' = IF ~paused THEN FALSE ELSE poll_timer_armed
                  /\ active_fetches' = base_fetches
                  /\ UNCHANGED <<generation, has_snapshot, ever_loaded, current_version, has_etag,
                                 latest_context_rev, context_invalid, in_flight_context_rev, paused,
                                 auth_stopped, auth_grace_elapsed,
                                 ever_shutdown, shutdown_gen, auth_stopped_gen,
                                 applied_context_rev, min_valid_context_rev,
                                 required_hint_version>>
       ELSE
           \* Non-auth failure: strictly neutral on auth_grace_count & auth_grace_elapsed!
           LET restored_hint ==
                   IF in_flight_hint # NoVersion
                      /\ ~paused
                      /\ pending_hint.kind \notin {"Versioned", "Deleted"}
                   THEN VersionedHint(in_flight_hint)
                   ELSE pending_hint
               restored_floor ==
                   IF in_flight_hint = NoVersion /\ in_flight_used_versioned
                   THEN NoVersion
                   ELSE hinted_version_floor
           IN IF reconciliation.kind = "RunningDirty" /\ ~retryable_or_ra THEN
                  \* Non-retryable failure on superseded context: immediately advance to latest context.
                  /\ AdvanceRunningDirty(
                         reconciliation.pending, base_fetches, sse_state,
                         restored_hint, restored_floor, has_etag, phase,
                         pending_sse_reconnect, required_hint_version)
                  /\ UNCHANGED <<has_snapshot, ever_loaded, current_version, has_etag, latest_context_rev,
                                 context_invalid, paused, auth_stopped, auth_grace_count, auth_grace_elapsed,
                                 active_sse_conn_id, sse_connecting_conn_id,
                                 retry_timer_armed, retry_after_active, reconnect_timer_armed,
                                 ever_shutdown, shutdown_gen, auth_stopped_gen,
                                 applied_context_rev, min_valid_context_rev,
                                 max_auth_grace_since_success>>
              ELSE
                  \* Regular failure OR RunningDirty failure honoring Retry-After / backoff.
                  /\ refresh_in_flight' = FALSE
                  /\ in_flight_requested_sse' = FALSE
                  /\ in_flight_hint' = NoVersion
                  /\ in_flight_used_versioned' = FALSE
                  /\ pending_hint' = restored_hint
                  /\ hinted_version_floor' = restored_floor
                  /\ reconciliation' =
                         IF reconciliation.kind \in {"Running", "RunningDirty"}
                         THEN ReconPending
                         ELSE reconciliation
                  /\ phase' = IF has_snapshot THEN "Stale" ELSE phase
                  /\ retry_timer_armed' =
                         IF ~paused /\ retryable_or_ra THEN TRUE ELSE retry_timer_armed
                  /\ retry_after_active' =
                         IF has_retry_after THEN TRUE ELSE retry_after_active
                  /\ poll_timer_armed' =
                         IF ~paused /\ retryable_or_ra THEN FALSE
                         ELSE IF ~paused /\ ~retryable_or_ra /\ ~retry_timer_armed THEN TRUE
                         ELSE poll_timer_armed
                  /\ pending_sse_reconnect' =
                         IF ~paused THEN FALSE ELSE pending_sse_reconnect
                  /\ active_fetches' = base_fetches
                  /\ UNCHANGED <<generation, has_snapshot, ever_loaded, current_version, has_etag,
                                 latest_context_rev, context_invalid, in_flight_context_rev, paused,
                                 auth_stopped, auth_grace_count, auth_grace_elapsed,
                                 sse_state, active_sse_conn_id,
                                 sse_connecting_conn_id, reconnect_timer_armed,
                                 ghostVars>>

\* Models active (unpaused) time reaching active_grace_period during an auth-grace streak.
\* Disabled while paused (modeling Pause freezing active elapsed grace time).
AdvanceAuthGraceClock ==
    /\ auth_grace_count > 0
    /\ ~auth_grace_elapsed
    /\ ~paused
    /\ phase \notin {"Fatal", "ShutDown"}
    /\ auth_grace_elapsed' = TRUE
    /\ UNCHANGED <<phase, generation, has_snapshot, ever_loaded, current_version,
                   hinted_version_floor, has_etag, latest_context_rev, context_invalid,
                   in_flight_context_rev,
                   reconciliation, paused, auth_stopped, auth_grace_count, sse_state,
                   active_sse_conn_id, refresh_in_flight, in_flight_requested_sse,
                   in_flight_hint, in_flight_used_versioned, pending_hint,
                   pending_sse_reconnect, retry_after_active, envVars, ghostVars>>

\* Models monotonic time advancing past an active Retry-After deadline while paused.
RetryAfterExpired ==
    /\ retry_after_active
    /\ paused
    /\ phase \notin {"Fatal", "ShutDown"}
    /\ retry_after_active' = FALSE
    /\ UNCHANGED <<phase, generation, has_snapshot, ever_loaded, current_version,
                   hinted_version_floor, has_etag, latest_context_rev, context_invalid,
                   in_flight_context_rev, reconciliation, paused, auth_stopped,
                   auth_grace_count, auth_grace_elapsed, sse_state, active_sse_conn_id,
                   refresh_in_flight, in_flight_requested_sse, in_flight_hint,
                   in_flight_used_versioned, pending_hint, pending_sse_reconnect,
                   envVars, ghostVars>>

\* Out-of-order / duplicate stale generation completion arriving after a newer fetch started.
DeliverStaleBulkCompletion(g, ctx_rev) ==
    /\ generation >= 1
    /\ g \in 0..generation
    /\ g # generation
    /\ ctx_rev \in 0..latest_context_rev
    /\ IF phase \in {"ShutDown", "Fatal"} \/ ~refresh_in_flight \/ g # generation THEN
           UNCHANGED vars
       ELSE
           FALSE

\* Out-of-order stale SSE event carrying an old SseConnectionId.
DeliverStaleSseEvent(cid) ==
    /\ active_sse_conn_id >= 1
    /\ cid \in 0..(active_sse_conn_id - 1)
    /\ IF cid # active_sse_conn_id THEN
           UNCHANGED vars
       ELSE
           FALSE

\* ClientStreamEvent::SseConnected { connection_id }
SseConnected ==
    /\ sse_connecting_conn_id > 0
    /\ LET cid == sse_connecting_conn_id
       IN /\ sse_connecting_conn_id' = 0
          /\ IF phase = "ShutDown" \/ cid # active_sse_conn_id THEN
                 UNCHANGED <<clientVars, active_fetches, retry_timer_armed,
                             reconnect_timer_armed, poll_timer_armed, ghostVars>>
             ELSE IF phase = "Fatal" \/ paused \/ auth_stopped THEN
                 /\ active_sse_conn_id' = active_sse_conn_id + 1
                 /\ UNCHANGED <<phase, generation, has_snapshot, ever_loaded, current_version,
                                hinted_version_floor, has_etag,
                                latest_context_rev, context_invalid, in_flight_context_rev, reconciliation,
                                paused, auth_stopped, auth_grace_count, auth_grace_elapsed,
                                sse_state, refresh_in_flight,
                                in_flight_requested_sse, in_flight_hint,
                                in_flight_used_versioned, pending_hint, pending_sse_reconnect,
                                retry_after_active, active_fetches, retry_timer_armed, reconnect_timer_armed,
                                poll_timer_armed, ghostVars>>
             ELSE IF sse_state = "Connecting" THEN
                 /\ sse_state' = "Connected"
                 /\ pending_sse_reconnect' = FALSE
                 /\ UNCHANGED <<phase, generation, has_snapshot, ever_loaded, current_version,
                                hinted_version_floor, has_etag,
                                latest_context_rev, context_invalid, in_flight_context_rev, reconciliation,
                                paused, auth_stopped, auth_grace_count, auth_grace_elapsed,
                                active_sse_conn_id, refresh_in_flight,
                                in_flight_requested_sse, in_flight_hint,
                                in_flight_used_versioned, pending_hint, retry_after_active,
                                active_fetches, retry_timer_armed, reconnect_timer_armed,
                                poll_timer_armed, ghostVars>>
             ELSE
                 UNCHANGED <<clientVars, active_fetches, retry_timer_armed,
                             reconnect_timer_armed, poll_timer_armed, ghostVars>>

\* ClientStreamEvent::SseHintReceived { connection_id, version: Option<ConfigVersion> }
\* Queues while refresh_in_flight OR retry_timer_armed OR context_invalid (never bypasses backoff/invalid!).
SseHintReceived(v) ==
    /\ sse_state = "Connected"
    /\ IF phase \in {"ShutDown", "Fatal"} \/ paused THEN
           UNCHANGED vars
       ELSE IF refresh_in_flight \/ retry_timer_armed \/ context_invalid THEN
           /\ pending_hint' =
                  IF v # NoVersion THEN VersionedHint(v)
                  ELSE IF pending_hint.kind = "Versioned" THEN pending_hint
                  ELSE UnversionedHint
           /\ required_hint_version' =
                  IF ~auth_stopped /\ v # NoVersion THEN v
                  ELSE required_hint_version
           /\ UNCHANGED <<phase, generation, has_snapshot, ever_loaded, current_version,
                          hinted_version_floor, has_etag,
                          latest_context_rev, context_invalid, in_flight_context_rev, reconciliation,
                          paused, auth_stopped, auth_grace_count, auth_grace_elapsed,
                          sse_state, active_sse_conn_id,
                          refresh_in_flight, in_flight_requested_sse, in_flight_hint,
                          in_flight_used_versioned, pending_sse_reconnect, retry_after_active,
                          envVars, ever_shutdown, shutdown_gen, auth_stopped_gen,
                          applied_context_rev, min_valid_context_rev,
                          max_auth_grace_since_success>>
       ELSE IF v # NoVersion /\ current_version = v THEN
           /\ pending_hint' = NoHint
           /\ required_hint_version' = NoVersion
           /\ UNCHANGED <<phase, generation, has_snapshot, ever_loaded, current_version,
                          hinted_version_floor, has_etag,
                          latest_context_rev, context_invalid, in_flight_context_rev, reconciliation,
                          paused, auth_stopped, auth_grace_count, auth_grace_elapsed,
                          sse_state, active_sse_conn_id,
                          refresh_in_flight, in_flight_requested_sse, in_flight_hint,
                          in_flight_used_versioned, pending_sse_reconnect, retry_after_active,
                          envVars, ever_shutdown, shutdown_gen, auth_stopped_gen,
                          applied_context_rev, min_valid_context_rev,
                          max_auth_grace_since_success>>
       ELSE
           LET want_sse == WantsSseDiscovery(phase, paused, context_invalid, auth_stopped, sse_state)
               fetch_hint ==
                   IF v # NoVersion THEN v
                   ELSE IF pending_hint.kind = "Versioned"
                        THEN pending_hint.version
                        ELSE NoVersion
               next_gen == generation + 1
           IN /\ reconciliation' =
                     IF reconciliation.kind = "Pending"
                     THEN ReconRunning(latest_context_rev)
                     ELSE reconciliation
              /\ generation' = next_gen
              /\ refresh_in_flight' = TRUE
              /\ in_flight_context_rev' = latest_context_rev
              /\ in_flight_requested_sse' = want_sse
              /\ in_flight_hint' = fetch_hint
              /\ in_flight_used_versioned' = (fetch_hint # NoVersion)
              /\ pending_hint' = NoHint
              /\ pending_sse_reconnect' = IF want_sse THEN FALSE ELSE pending_sse_reconnect
              /\ active_fetches' = active_fetches \cup
                     {MakeFetch(next_gen, latest_context_rev, has_etag, fetch_hint, want_sse)}
              /\ required_hint_version' =
                     IF ~auth_stopped /\ v # NoVersion THEN v
                     ELSE required_hint_version
              /\ UNCHANGED <<phase, has_snapshot, ever_loaded, current_version, hinted_version_floor,
                             has_etag, latest_context_rev, context_invalid, paused, auth_stopped,
                             auth_grace_count, auth_grace_elapsed,
                             sse_state, active_sse_conn_id, retry_after_active, sse_connecting_conn_id,
                             retry_timer_armed, reconnect_timer_armed, poll_timer_armed,
                             ever_shutdown, shutdown_gen, auth_stopped_gen,
                             applied_context_rev, min_valid_context_rev,
                             max_auth_grace_since_success>>

\* ClientStreamEvent::SseDeleted { connection_id } (explicit deleted/revoked event)
SseDeleted ==
    /\ sse_state = "Connected"
    /\ IF phase \in {"ShutDown", "Fatal"} THEN
           UNCHANGED vars
       ELSE
           /\ sse_state' = IF sse_state # "Stopped" THEN "Disconnected" ELSE sse_state
           /\ active_sse_conn_id' = active_sse_conn_id + 1
           /\ sse_connecting_conn_id' = 0
           /\ pending_sse_reconnect' = FALSE
           /\ hinted_version_floor' = NoVersion
           /\ required_hint_version' = NoVersion
           /\ IF ~paused THEN
                  IF refresh_in_flight \/ retry_timer_armed \/ context_invalid THEN
                      /\ pending_hint' = DeletedHint
                      /\ UNCHANGED <<phase, generation, has_snapshot, ever_loaded,
                                     current_version, has_etag,
                                     latest_context_rev, context_invalid, in_flight_context_rev, reconciliation,
                                     paused, auth_stopped, auth_grace_count, auth_grace_elapsed,
                                     refresh_in_flight,
                                     in_flight_requested_sse, in_flight_hint,
                                     in_flight_used_versioned, retry_after_active, active_fetches,
                                     retry_timer_armed, reconnect_timer_armed, poll_timer_armed,
                                     ever_shutdown, shutdown_gen, auth_stopped_gen,
                                     applied_context_rev, min_valid_context_rev,
                                     max_auth_grace_since_success>>
                  ELSE
                      LET next_gen == generation + 1
                      IN /\ reconciliation' =
                                IF reconciliation.kind = "Pending"
                                THEN ReconRunning(latest_context_rev)
                                ELSE reconciliation
                         /\ generation' = next_gen
                         /\ refresh_in_flight' = TRUE
                         /\ in_flight_context_rev' = latest_context_rev
                         /\ in_flight_requested_sse' = FALSE
                         /\ in_flight_hint' = NoVersion
                         /\ in_flight_used_versioned' = FALSE
                         /\ pending_hint' = NoHint
                         /\ active_fetches' = active_fetches \cup
                                {MakeFetch(next_gen, latest_context_rev, has_etag, NoVersion, FALSE)}
                         /\ UNCHANGED <<phase, has_snapshot, ever_loaded, current_version, has_etag,
                                        latest_context_rev, context_invalid, paused, auth_stopped,
                                        auth_grace_count, auth_grace_elapsed, retry_after_active,
                                        retry_timer_armed, reconnect_timer_armed, poll_timer_armed,
                                        ever_shutdown, shutdown_gen, auth_stopped_gen,
                                        applied_context_rev, min_valid_context_rev,
                                        max_auth_grace_since_success>>
              ELSE
                  UNCHANGED <<phase, generation, has_snapshot, ever_loaded, current_version, has_etag,
                              latest_context_rev, context_invalid, in_flight_context_rev, reconciliation,
                              paused, auth_stopped, auth_grace_count, auth_grace_elapsed,
                              refresh_in_flight, in_flight_requested_sse,
                              in_flight_hint, in_flight_used_versioned,
                              pending_hint, retry_after_active, active_fetches, retry_timer_armed,
                              reconnect_timer_armed, poll_timer_armed,
                              ever_shutdown, shutdown_gen, auth_stopped_gen,
                              applied_context_rev, min_valid_context_rev,
                              max_auth_grace_since_success>>

\* ClientStreamEvent::SseDisconnected { connection_id, ... }
\* SSE 401/403 NEVER touch auth_grace_count / auth_grace_elapsed!
SseDisconnected(kind) ==
    /\ sse_state \in {"Connecting", "Connected"}
    /\ sse_connecting_conn_id' = 0
    /\ IF phase = "ShutDown" THEN
           UNCHANGED <<clientVars, active_fetches, retry_timer_armed,
                       reconnect_timer_armed, poll_timer_armed, ghostVars>>
       ELSE
           /\ active_sse_conn_id' = active_sse_conn_id + 1
           /\ IF phase = "Fatal" \/ auth_stopped THEN
                  /\ sse_state' = "Stopped"
                  /\ UNCHANGED <<phase, generation, has_snapshot, ever_loaded, current_version,
                                 hinted_version_floor, has_etag,
                                 latest_context_rev, context_invalid, in_flight_context_rev, reconciliation,
                                 paused, auth_stopped, auth_grace_count, auth_grace_elapsed,
                                 refresh_in_flight,
                                 in_flight_requested_sse, in_flight_hint,
                                 in_flight_used_versioned, pending_hint, pending_sse_reconnect,
                                 retry_after_active, active_fetches, retry_timer_armed, reconnect_timer_armed,
                                 poll_timer_armed, ghostVars>>
              ELSE IF paused \/ context_invalid THEN
                  /\ sse_state' = "Disconnected"
                  /\ pending_sse_reconnect' = FALSE
                  /\ UNCHANGED <<phase, generation, has_snapshot, ever_loaded, current_version,
                                 hinted_version_floor, has_etag,
                                 latest_context_rev, context_invalid, in_flight_context_rev, reconciliation,
                                 paused, auth_stopped, auth_grace_count, auth_grace_elapsed,
                                 refresh_in_flight,
                                 in_flight_requested_sse, in_flight_hint,
                                 in_flight_used_versioned, pending_hint,
                                 retry_after_active, active_fetches, retry_timer_armed, reconnect_timer_armed,
                                 poll_timer_armed, ghostVars>>
              ELSE IF kind \in {"Sse401", "Retryable"} THEN
                  \* SSE 401 (expired ticket) or transient error: Backoff + reconnect timer.
                  /\ sse_state' = "Backoff"
                  /\ reconnect_timer_armed' = TRUE
                  /\ UNCHANGED <<phase, generation, has_snapshot, ever_loaded, current_version,
                                 hinted_version_floor, has_etag,
                                 latest_context_rev, context_invalid, in_flight_context_rev, reconciliation,
                                 paused, auth_stopped, auth_grace_count, auth_grace_elapsed,
                                 refresh_in_flight,
                                 in_flight_requested_sse, in_flight_hint,
                                 in_flight_used_versioned, pending_hint, pending_sse_reconnect,
                                 retry_after_active, active_fetches, retry_timer_armed, poll_timer_armed, ghostVars>>
              ELSE
                  \* SSE 403 (policy rollback) or non-retryable: polling fallback (NOT auth_stopped!),
                  \* suppressed while retry backoff already owns the next bulk fetch.
                  /\ sse_state' = "Disconnected"
                  /\ pending_sse_reconnect' = FALSE
                  /\ poll_timer_armed' = IF ~retry_timer_armed THEN TRUE ELSE poll_timer_armed
                  /\ UNCHANGED <<phase, generation, has_snapshot, ever_loaded, current_version,
                                 hinted_version_floor, has_etag,
                                 latest_context_rev, context_invalid, in_flight_context_rev, reconciliation,
                                 paused, auth_stopped, auth_grace_count, auth_grace_elapsed,
                                 refresh_in_flight,
                                 in_flight_requested_sse, in_flight_hint,
                                 in_flight_used_versioned, pending_hint, retry_after_active,
                                 active_fetches, retry_timer_armed, reconnect_timer_armed,
                                 ghostVars>>

\* ClientStreamEvent::ReconnectTimerFired
ReconnectTimerFired ==
    /\ reconnect_timer_armed
    /\ reconnect_timer_armed' = FALSE
    /\ IF phase \notin {"ShutDown", "Fatal"}
          /\ ~paused
          /\ ~auth_stopped
          /\ sse_state = "Backoff"
       THEN
           /\ sse_state' = "Disconnected"
           /\ IF context_invalid THEN
                  /\ pending_sse_reconnect' = FALSE
                  /\ UNCHANGED <<phase, generation, has_snapshot, ever_loaded, current_version,
                                 hinted_version_floor, has_etag,
                                 latest_context_rev, context_invalid, in_flight_context_rev, reconciliation,
                                 paused, auth_stopped, auth_grace_count, auth_grace_elapsed,
                                 active_sse_conn_id,
                                 refresh_in_flight, in_flight_requested_sse, in_flight_hint,
                                 in_flight_used_versioned, pending_hint, retry_after_active,
                                 active_fetches, sse_connecting_conn_id,
                                 retry_timer_armed, poll_timer_armed, ghostVars>>
              ELSE IF refresh_in_flight THEN
                  /\ pending_sse_reconnect' =
                         IF ~in_flight_requested_sse THEN TRUE ELSE pending_sse_reconnect
                  /\ UNCHANGED <<phase, generation, has_snapshot, ever_loaded, current_version,
                                 hinted_version_floor, has_etag,
                                 latest_context_rev, context_invalid, in_flight_context_rev, reconciliation,
                                 paused, auth_stopped, auth_grace_count, auth_grace_elapsed,
                                 active_sse_conn_id,
                                 refresh_in_flight, in_flight_requested_sse, in_flight_hint,
                                 in_flight_used_versioned, pending_hint, retry_after_active,
                                 active_fetches, sse_connecting_conn_id,
                                 retry_timer_armed, poll_timer_armed, ghostVars>>
              ELSE IF retry_timer_armed THEN
                  \* Bulk retry / Retry-After backoff owns the next bulk fetch:
                  \* defer SSE rediscovery until RetryTimerFired completes.
                  /\ pending_sse_reconnect' = TRUE
                  /\ UNCHANGED <<phase, generation, has_snapshot, ever_loaded, current_version,
                                 hinted_version_floor, has_etag,
                                 latest_context_rev, context_invalid, in_flight_context_rev, reconciliation,
                                 paused, auth_stopped, auth_grace_count, auth_grace_elapsed,
                                 active_sse_conn_id,
                                 refresh_in_flight, in_flight_requested_sse, in_flight_hint,
                                 in_flight_used_versioned, pending_hint, retry_after_active,
                                 active_fetches, sse_connecting_conn_id,
                                 retry_timer_armed, poll_timer_armed, ghostVars>>
              ELSE
                  LET act_hint == PendingActiveHint(pending_hint)
                      next_gen == generation + 1
                  IN /\ reconciliation' =
                            IF reconciliation.kind = "Pending"
                            THEN ReconRunning(latest_context_rev)
                            ELSE reconciliation
                     /\ generation' = next_gen
                     /\ refresh_in_flight' = TRUE
                     /\ in_flight_context_rev' = latest_context_rev
                     /\ in_flight_requested_sse' = TRUE
                     /\ in_flight_hint' = act_hint
                     /\ in_flight_used_versioned' = (act_hint # NoVersion)
                     /\ pending_hint' = NoHint
                     /\ pending_sse_reconnect' = FALSE
                     /\ active_fetches' = active_fetches \cup
                            {MakeFetch(next_gen, latest_context_rev, has_etag, act_hint, TRUE)}
                     /\ UNCHANGED <<phase, has_snapshot, ever_loaded, current_version, hinted_version_floor,
                                    has_etag, latest_context_rev, context_invalid, paused, auth_stopped,
                                    auth_grace_count, auth_grace_elapsed,
                                    active_sse_conn_id, retry_after_active, sse_connecting_conn_id,
                                    retry_timer_armed, poll_timer_armed,
                                    ghostVars>>
       ELSE
           UNCHANGED <<clientVars, active_fetches, sse_connecting_conn_id,
                       retry_timer_armed, poll_timer_armed, ghostVars>>

\* ClientStreamEvent::RetryTimerFired
RetryTimerFired ==
    /\ retry_timer_armed
    /\ retry_timer_armed' = FALSE
    /\ retry_after_active' = FALSE
    /\ IF phase \notin {"ShutDown", "Fatal"} /\ ~paused /\ ~context_invalid /\ ~refresh_in_flight THEN
           LET is_deleted == pending_hint.kind = "Deleted"
               want_sse == IF is_deleted THEN FALSE ELSE WantsSseDiscovery(phase, paused, context_invalid, auth_stopped, sse_state)
               act_hint == PendingActiveHint(pending_hint)
               next_gen == generation + 1
           IN /\ reconciliation' =
                     IF reconciliation.kind = "Pending"
                     THEN ReconRunning(latest_context_rev)
                     ELSE reconciliation
              /\ generation' = next_gen
              /\ refresh_in_flight' = TRUE
              /\ in_flight_context_rev' = latest_context_rev
              /\ in_flight_requested_sse' = want_sse
              /\ in_flight_hint' = act_hint
              /\ in_flight_used_versioned' = (act_hint # NoVersion)
              /\ pending_hint' = NoHint
              /\ pending_sse_reconnect' = IF want_sse THEN FALSE ELSE pending_sse_reconnect
              /\ active_fetches' = active_fetches \cup
                     {MakeFetch(next_gen, latest_context_rev, has_etag, act_hint, want_sse)}
              /\ UNCHANGED <<phase, has_snapshot, ever_loaded, current_version, hinted_version_floor,
                             has_etag, latest_context_rev, context_invalid, paused, auth_stopped,
                             auth_grace_count, auth_grace_elapsed, sse_state,
                             active_sse_conn_id, sse_connecting_conn_id,
                             reconnect_timer_armed, poll_timer_armed,
                             ghostVars>>
       ELSE
           UNCHANGED <<phase, generation, has_snapshot, ever_loaded, current_version,
                       hinted_version_floor, has_etag, latest_context_rev, context_invalid,
                       in_flight_context_rev, reconciliation, paused, auth_stopped,
                       auth_grace_count, auth_grace_elapsed, sse_state,
                       active_sse_conn_id, refresh_in_flight, in_flight_requested_sse,
                       in_flight_hint, in_flight_used_versioned, pending_hint,
                       pending_sse_reconnect, active_fetches, sse_connecting_conn_id,
                       reconnect_timer_armed, poll_timer_armed, ghostVars>>

\* ClientStreamEvent::PollTimerFired
PollTimerFired ==
    /\ poll_timer_armed
    /\ poll_timer_armed' = FALSE
    /\ IF phase \notin {"ShutDown", "Fatal"} /\ ~paused /\ ~context_invalid /\ ~refresh_in_flight /\ ~retry_timer_armed THEN
           LET is_deleted == pending_hint.kind = "Deleted"
               want_sse == IF is_deleted THEN FALSE ELSE WantsSseDiscovery(phase, paused, context_invalid, auth_stopped, sse_state)
               act_hint == PendingActiveHint(pending_hint)
               next_gen == generation + 1
           IN /\ reconciliation' =
                     IF reconciliation.kind = "Pending"
                     THEN ReconRunning(latest_context_rev)
                     ELSE reconciliation
              /\ generation' = next_gen
              /\ refresh_in_flight' = TRUE
              /\ in_flight_context_rev' = latest_context_rev
              /\ in_flight_requested_sse' = want_sse
              /\ in_flight_hint' = act_hint
              /\ in_flight_used_versioned' = (act_hint # NoVersion)
              /\ pending_hint' = NoHint
              /\ pending_sse_reconnect' = IF want_sse THEN FALSE ELSE pending_sse_reconnect
              /\ active_fetches' = active_fetches \cup
                     {MakeFetch(next_gen, latest_context_rev, has_etag, act_hint, want_sse)}
              /\ UNCHANGED <<phase, has_snapshot, ever_loaded, current_version, hinted_version_floor,
                             has_etag, latest_context_rev, context_invalid, paused, auth_stopped,
                             auth_grace_count, auth_grace_elapsed, sse_state,
                             active_sse_conn_id, retry_after_active, sse_connecting_conn_id,
                             retry_timer_armed, reconnect_timer_armed,
                             ghostVars>>
       ELSE
           UNCHANGED <<clientVars, active_fetches, sse_connecting_conn_id,
                       retry_timer_armed, reconnect_timer_armed, ghostVars>>

\* ClientStreamEvent::ContextChanged { context_rev, clear_snapshot }
ContextChanged(clear_snapshot) ==
    /\ latest_context_rev < MaxContextRev
    /\ IF phase \in {"ShutDown", "Fatal"} THEN
           UNCHANGED vars
       ELSE
           LET new_rev == latest_context_rev + 1
               cleared_has_snapshot == IF clear_snapshot THEN FALSE ELSE has_snapshot
               cleared_version == IF clear_snapshot THEN NoVersion ELSE current_version
               cleared_phase ==
                   IF clear_snapshot /\ phase \in {"Ready", "Stale", "Reconciling"}
                   THEN "Uninitialized"
                   ELSE phase
               next_min_valid == IF clear_snapshot THEN new_rev ELSE min_valid_context_rev
           IN /\ latest_context_rev' = new_rev
              /\ context_invalid' = FALSE
              /\ has_snapshot' = cleared_has_snapshot
              /\ current_version' = cleared_version
              /\ has_etag' = FALSE
              /\ min_valid_context_rev' = next_min_valid
              /\ IF reconciliation.kind \in {"Idle", "Pending"} THEN
                     IF paused THEN
                         /\ reconciliation' = ReconPending
                         /\ phase' = cleared_phase
                         /\ UNCHANGED <<generation, ever_loaded,
                                        hinted_version_floor,
                                        in_flight_context_rev, paused, auth_stopped,
                                        auth_grace_count, auth_grace_elapsed,
                                        sse_state, active_sse_conn_id, refresh_in_flight,
                                        in_flight_requested_sse, in_flight_hint,
                                        in_flight_used_versioned, pending_hint,
                                        pending_sse_reconnect, retry_after_active, envVars,
                                        ever_shutdown, shutdown_gen, auth_stopped_gen,
                                        applied_context_rev, max_auth_grace_since_success,
                                        required_hint_version>>
                     ELSE IF refresh_in_flight THEN
                         /\ reconciliation' = ReconRunningDirty(in_flight_context_rev, new_rev)
                         /\ phase' = IF cleared_has_snapshot THEN "Reconciling" ELSE cleared_phase
                         /\ UNCHANGED <<generation, ever_loaded,
                                        hinted_version_floor,
                                        in_flight_context_rev, paused, auth_stopped,
                                        auth_grace_count, auth_grace_elapsed,
                                        sse_state, active_sse_conn_id, refresh_in_flight,
                                        in_flight_requested_sse, in_flight_hint,
                                        in_flight_used_versioned, pending_hint,
                                        pending_sse_reconnect, retry_after_active, envVars,
                                        ever_shutdown, shutdown_gen, auth_stopped_gen,
                                        applied_context_rev, max_auth_grace_since_success,
                                        required_hint_version>>
                     ELSE IF retry_after_active THEN
                         \* Authoritative Retry-After deadline is active: defer fetch
                         \* until RetryTimerFired fires instead of bypassing rate limit.
                         /\ reconciliation' = ReconPending
                         /\ phase' = IF cleared_has_snapshot THEN "Reconciling" ELSE cleared_phase
                         /\ retry_timer_armed' = TRUE
                         /\ poll_timer_armed' = FALSE
                         /\ UNCHANGED <<generation, ever_loaded,
                                        hinted_version_floor,
                                        in_flight_context_rev, paused, auth_stopped,
                                        auth_grace_count, auth_grace_elapsed,
                                        sse_state, active_sse_conn_id, refresh_in_flight,
                                        in_flight_requested_sse, in_flight_hint,
                                        in_flight_used_versioned, pending_hint,
                                        pending_sse_reconnect, retry_after_active,
                                        active_fetches, sse_connecting_conn_id,
                                        reconnect_timer_armed,
                                        ever_shutdown, shutdown_gen, auth_stopped_gen,
                                        applied_context_rev, max_auth_grace_since_success,
                                        required_hint_version>>
                     ELSE
                         LET next_phase == IF cleared_has_snapshot THEN "Reconciling" ELSE cleared_phase
                             want_sse == WantsSseDiscovery(next_phase, paused, FALSE, auth_stopped, sse_state)
                             act_hint == PendingActiveHint(pending_hint)
                             hint_ver == ContextFetchHint(pending_hint, hinted_version_floor)
                             next_gen == generation + 1
                         IN /\ reconciliation' = ReconRunning(new_rev)
                            /\ phase' = next_phase
                            /\ generation' = next_gen
                            /\ refresh_in_flight' = TRUE
                            /\ in_flight_context_rev' = new_rev
                            /\ in_flight_requested_sse' = want_sse
                            /\ in_flight_hint' = act_hint
                            /\ in_flight_used_versioned' = (hint_ver # NoVersion)
                            /\ pending_hint' = NoHint
                            /\ pending_sse_reconnect' =
                                   IF want_sse THEN FALSE ELSE pending_sse_reconnect
                            /\ retry_timer_armed' = FALSE
                            /\ retry_after_active' = FALSE
                            /\ active_fetches' = active_fetches \cup
                                   {MakeFetch(next_gen, new_rev, FALSE, hint_ver, want_sse)}
                            /\ UNCHANGED <<ever_loaded, hinted_version_floor,
                                           paused, auth_stopped,
                                           auth_grace_count, auth_grace_elapsed,
                                           sse_state, active_sse_conn_id,
                                           sse_connecting_conn_id,
                                           reconnect_timer_armed, poll_timer_armed,
                                           ever_shutdown, shutdown_gen, auth_stopped_gen,
                                           applied_context_rev, max_auth_grace_since_success,
                                           required_hint_version>>
                 ELSE IF reconciliation.kind = "Running" THEN
                     /\ reconciliation' = ReconRunningDirty(reconciliation.active, new_rev)
                     /\ phase' = cleared_phase
                     /\ UNCHANGED <<generation, ever_loaded,
                                    hinted_version_floor,
                                    in_flight_context_rev, paused, auth_stopped,
                                    auth_grace_count, auth_grace_elapsed,
                                    sse_state, active_sse_conn_id, refresh_in_flight,
                                    in_flight_requested_sse, in_flight_hint,
                                    in_flight_used_versioned, pending_hint,
                                    pending_sse_reconnect, retry_after_active, envVars,
                                    ever_shutdown, shutdown_gen, auth_stopped_gen,
                                    applied_context_rev, max_auth_grace_since_success,
                                    required_hint_version>>
                 ELSE
                     /\ reconciliation' = ReconRunningDirty(reconciliation.active, new_rev)
                     /\ phase' = cleared_phase
                     /\ UNCHANGED <<generation, ever_loaded,
                                    hinted_version_floor,
                                    in_flight_context_rev, paused, auth_stopped,
                                    auth_grace_count, auth_grace_elapsed,
                                    sse_state, active_sse_conn_id, refresh_in_flight,
                                    in_flight_requested_sse, in_flight_hint,
                                    in_flight_used_versioned, pending_hint,
                                    pending_sse_reconnect, retry_after_active, envVars,
                                    ever_shutdown, shutdown_gen, auth_stopped_gen,
                                    applied_context_rev, max_auth_grace_since_success,
                                    required_hint_version>>

\* ClientStreamEvent::ContextInvalidated { context_rev, clear_snapshot }
\* Blocks all background fetches while preserving any active authoritative Retry-After window.
InvalidateContext(clear_snapshot) ==
    /\ latest_context_rev < MaxContextRev
    /\ IF phase \in {"ShutDown", "Fatal"} THEN
           UNCHANGED vars
       ELSE
           LET new_rev == latest_context_rev + 1
           IN /\ context_invalid' = TRUE
              /\ latest_context_rev' = new_rev
              /\ reconciliation' = ReconIdle
              /\ IF clear_snapshot THEN
                     /\ has_snapshot' = FALSE
                     /\ current_version' = NoVersion
                     /\ has_etag' = FALSE
                     /\ hinted_version_floor' = NoVersion
                     /\ min_valid_context_rev' = new_rev
                     /\ generation' = generation + 1
                     /\ refresh_in_flight' = FALSE
                     /\ in_flight_requested_sse' = FALSE
                     /\ in_flight_hint' = NoVersion
                     /\ in_flight_used_versioned' = FALSE
                     /\ active_fetches' = {}
                     /\ pending_hint' = NoHint
                     /\ pending_sse_reconnect' = FALSE
                     /\ required_hint_version' = NoVersion
                     /\ phase' =
                            IF phase \in {"Ready", "Stale", "Reconciling"}
                            THEN "Uninitialized"
                            ELSE phase
                     /\ active_sse_conn_id' = NextConnIdIfActive(sse_state, active_sse_conn_id)
                     /\ sse_state' = IF sse_state # "Stopped" THEN "Disconnected" ELSE sse_state
                     /\ sse_connecting_conn_id' = 0
                     /\ poll_timer_armed' = FALSE
                     /\ reconnect_timer_armed' = FALSE
                     /\ retry_timer_armed' =
                            IF retry_after_active /\ ~paused THEN TRUE ELSE FALSE
                     /\ UNCHANGED <<ever_loaded, in_flight_context_rev, paused, auth_stopped,
                                    auth_grace_count, auth_grace_elapsed, retry_after_active,
                                    ever_shutdown, shutdown_gen, auth_stopped_gen,
                                    applied_context_rev, max_auth_grace_since_success>>
                 ELSE
                     LET restored_hint ==
                             IF refresh_in_flight /\ in_flight_hint # NoVersion
                                /\ ~paused
                                /\ pending_hint.kind \notin {"Versioned", "Deleted"}
                             THEN VersionedHint(in_flight_hint)
                             ELSE pending_hint
                         restored_floor ==
                             IF refresh_in_flight /\ in_flight_hint = NoVersion /\ in_flight_used_versioned
                             THEN NoVersion
                             ELSE hinted_version_floor
                     IN /\ generation' = IF refresh_in_flight THEN generation + 1 ELSE generation
                        /\ refresh_in_flight' = FALSE
                        /\ in_flight_requested_sse' = FALSE
                        /\ in_flight_hint' = NoVersion
                        /\ in_flight_used_versioned' = FALSE
                        /\ active_fetches' = {}
                        /\ pending_hint' = restored_hint
                        /\ hinted_version_floor' = restored_floor
                        /\ phase' = IF has_snapshot THEN "Stale" ELSE phase
                        /\ sse_state' =
                               IF sse_state = "Backoff" THEN "Disconnected" ELSE sse_state
                        /\ pending_sse_reconnect' =
                               IF sse_state = "Backoff" THEN FALSE ELSE pending_sse_reconnect
                        /\ poll_timer_armed' = FALSE
                        /\ reconnect_timer_armed' =
                               IF sse_state = "Backoff" \/ paused THEN FALSE ELSE reconnect_timer_armed
                        /\ retry_timer_armed' =
                               IF retry_after_active /\ ~paused THEN TRUE ELSE FALSE
                        /\ UNCHANGED <<has_snapshot, ever_loaded, current_version, has_etag,
                                       in_flight_context_rev, paused, auth_stopped,
                                       auth_grace_count, auth_grace_elapsed,
                                       active_sse_conn_id,
                                       retry_after_active, sse_connecting_conn_id,
                                       ghostVars>>

\* ClientStreamEvent::Pause (freezes active auth-grace clock and preserves Retry-After deadline)
Pause ==
    IF phase \in {"ShutDown", "Fatal"} \/ paused THEN
        UNCHANGED vars
    ELSE
        /\ paused' = TRUE
        /\ hinted_version_floor' = NoVersion
        /\ pending_hint' = NoHint
        /\ pending_sse_reconnect' = FALSE
        /\ active_sse_conn_id' = NextConnIdIfActive(sse_state, active_sse_conn_id)
        /\ sse_state' = IF sse_state # "Stopped" THEN "Disconnected" ELSE sse_state
        /\ retry_timer_armed' = FALSE
        /\ reconnect_timer_armed' = FALSE
        /\ poll_timer_armed' = FALSE
        /\ required_hint_version' = NoVersion
        /\ UNCHANGED <<phase, generation, has_snapshot, ever_loaded, current_version, has_etag,
                       latest_context_rev, context_invalid, in_flight_context_rev, reconciliation,
                       auth_stopped, auth_grace_count, auth_grace_elapsed,
                       refresh_in_flight, in_flight_requested_sse,
                       in_flight_hint, in_flight_used_versioned, retry_after_active,
                       active_fetches, sse_connecting_conn_id, ever_shutdown,
                       shutdown_gen, auth_stopped_gen, applied_context_rev,
                       min_valid_context_rev, max_auth_grace_since_success>>

\* ClientStreamEvent::Resume (re-anchors active auth-grace clock and enforces unexpired Retry-After)
Resume ==
    IF phase \in {"ShutDown", "Fatal"} \/ ~paused THEN
        UNCHANGED vars
    ELSE
        /\ paused' = FALSE
        /\ IF context_invalid THEN
               /\ retry_timer_armed' = IF retry_after_active THEN TRUE ELSE retry_timer_armed
               /\ UNCHANGED <<phase, generation, has_snapshot, ever_loaded, current_version,
                              hinted_version_floor, has_etag, latest_context_rev, context_invalid,
                              in_flight_context_rev, reconciliation, auth_stopped,
                              auth_grace_count, auth_grace_elapsed, sse_state, active_sse_conn_id,
                              refresh_in_flight, in_flight_requested_sse, in_flight_hint,
                              in_flight_used_versioned, pending_hint, pending_sse_reconnect,
                              retry_after_active, active_fetches, sse_connecting_conn_id,
                              reconnect_timer_armed, poll_timer_armed, ghostVars>>
           ELSE IF refresh_in_flight THEN
               LET next_phase ==
                       IF reconciliation.kind = "Pending" /\ has_snapshot
                       THEN "Reconciling"
                       ELSE phase
               IN /\ reconciliation' =
                         IF reconciliation.kind = "Pending" THEN
                             IF in_flight_context_rev # latest_context_rev
                             THEN ReconRunningDirty(in_flight_context_rev, latest_context_rev)
                             ELSE ReconRunning(latest_context_rev)
                         ELSE reconciliation
                  /\ phase' = next_phase
                  /\ pending_sse_reconnect' =
                         IF WantsSseDiscovery(next_phase, FALSE, FALSE, auth_stopped, sse_state)
                            /\ ~in_flight_requested_sse
                         THEN TRUE
                         ELSE pending_sse_reconnect
                  /\ UNCHANGED <<generation, has_snapshot, ever_loaded, current_version,
                                 hinted_version_floor, has_etag,
                                 latest_context_rev, context_invalid, in_flight_context_rev,
                                 auth_stopped, auth_grace_count, auth_grace_elapsed,
                                 sse_state, active_sse_conn_id,
                                 refresh_in_flight, in_flight_requested_sse, in_flight_hint,
                                 in_flight_used_versioned, pending_hint, retry_after_active,
                                 envVars, ghostVars>>
           ELSE IF retry_after_active THEN
               LET next_phase ==
                       IF reconciliation.kind = "Pending" /\ has_snapshot
                       THEN "Reconciling"
                       ELSE phase
               IN /\ phase' = next_phase
                  /\ retry_timer_armed' = TRUE
                  /\ poll_timer_armed' = FALSE
                  /\ UNCHANGED <<generation, has_snapshot, ever_loaded, current_version,
                                 hinted_version_floor, has_etag, latest_context_rev,
                                 context_invalid, in_flight_context_rev, reconciliation,
                                 auth_stopped, auth_grace_count, auth_grace_elapsed,
                                 sse_state, active_sse_conn_id, refresh_in_flight,
                                 in_flight_requested_sse, in_flight_hint,
                                 in_flight_used_versioned, pending_hint,
                                 pending_sse_reconnect, retry_after_active,
                                 active_fetches, sse_connecting_conn_id,
                                 reconnect_timer_armed, ghostVars>>
           ELSE
               LET next_phase ==
                       IF reconciliation.kind = "Pending" /\ has_snapshot
                       THEN "Reconciling"
                       ELSE phase
                   want_sse == WantsSseDiscovery(next_phase, FALSE, FALSE, auth_stopped, sse_state)
                   act_hint == PendingActiveHint(pending_hint)
                   next_gen == generation + 1
               IN /\ reconciliation' =
                         IF reconciliation.kind = "Pending"
                         THEN ReconRunning(latest_context_rev)
                         ELSE reconciliation
                  /\ phase' = next_phase
                  /\ generation' = next_gen
                  /\ refresh_in_flight' = TRUE
                  /\ in_flight_context_rev' = latest_context_rev
                  /\ in_flight_requested_sse' = want_sse
                  /\ in_flight_hint' = act_hint
                  /\ in_flight_used_versioned' = (act_hint # NoVersion)
                  /\ pending_hint' = NoHint
                  /\ pending_sse_reconnect' = IF want_sse THEN FALSE ELSE pending_sse_reconnect
                  /\ active_fetches' = active_fetches \cup
                         {MakeFetch(next_gen, latest_context_rev, has_etag, act_hint, want_sse)}
                  /\ UNCHANGED <<has_snapshot, ever_loaded, current_version, hinted_version_floor,
                                 has_etag, latest_context_rev, context_invalid, auth_stopped,
                                 auth_grace_count, auth_grace_elapsed, sse_state,
                                 active_sse_conn_id, retry_after_active, sse_connecting_conn_id,
                                 retry_timer_armed, reconnect_timer_armed, poll_timer_armed,
                                 ghostVars>>

\* ClientStreamEvent::Shutdown
Shutdown ==
    IF phase = "ShutDown" THEN
        UNCHANGED vars
    ELSE
        /\ phase' = "ShutDown"
        /\ active_sse_conn_id' = NextConnIdIfActive(sse_state, active_sse_conn_id)
        /\ sse_state' = "Stopped"
        /\ refresh_in_flight' = FALSE
        /\ in_flight_requested_sse' = FALSE
        /\ in_flight_hint' = NoVersion
        /\ in_flight_used_versioned' = FALSE
        /\ hinted_version_floor' = NoVersion
        /\ pending_hint' = NoHint
        /\ pending_sse_reconnect' = FALSE
        /\ reconciliation' = ReconIdle
        /\ paused' = FALSE
        /\ context_invalid' = FALSE
        /\ retry_timer_armed' = FALSE
        /\ retry_after_active' = FALSE
        /\ reconnect_timer_armed' = FALSE
        /\ poll_timer_armed' = FALSE
        /\ sse_connecting_conn_id' = 0
        /\ ever_shutdown' = TRUE
        /\ shutdown_gen' = IF ever_shutdown THEN shutdown_gen ELSE generation
        /\ required_hint_version' = NoVersion
        /\ UNCHANGED <<generation, has_snapshot, ever_loaded, current_version, has_etag,
                       latest_context_rev, in_flight_context_rev, auth_stopped,
                       auth_grace_count, auth_grace_elapsed,
                       active_fetches, auth_stopped_gen, applied_context_rev,
                       min_valid_context_rev, max_auth_grace_since_success>>

-----------------------------------------------------------------------------
(* Next-state relation *)

BulkFetchSucceededAction ==
    \E f \in active_fetches :
        \E v \in Versions \cup {NoVersion}, e \in BOOLEAN,
           t \in (IF f.req_sse THEN BOOLEAN ELSE {FALSE}) :
            BulkFetchSucceeded(f, v, e, t)

BulkFetchNotModifiedAction ==
    \E f \in active_fetches :
        f.has_inm /\ \E e \in BOOLEAN : BulkFetchNotModified(f, e)

BulkFetchFailedAction ==
    \E f \in active_fetches :
        \E auth_err \in BOOLEAN, retry_kind \in BulkRetryKinds :
            BulkFetchFailed(f, auth_err, retry_kind)

StaleBulkCompletionAction ==
    \E g \in 0..generation, r \in 0..latest_context_rev :
        DeliverStaleBulkCompletion(g, r)

StaleSseEventAction ==
    \E cid \in 0..active_sse_conn_id :
        DeliverStaleSseEvent(cid)

SseHintReceivedAction ==
    \E v \in Versions \cup {NoVersion} : SseHintReceived(v)

SseDisconnectedAction ==
    \E kind \in SseDisconnectKinds : SseDisconnected(kind)

ContextChangedAction ==
    \E clear_snap \in BOOLEAN : ContextChanged(clear_snap)

ContextInvalidatedAction ==
    \E clear_snap \in BOOLEAN : InvalidateContext(clear_snap)

Next ==
    \/ Start
    \/ BulkFetchSucceededAction
    \/ BulkFetchNotModifiedAction
    \/ BulkFetchFailedAction
    \/ AdvanceAuthGraceClock
    \/ RetryAfterExpired
    \/ StaleBulkCompletionAction
    \/ StaleSseEventAction
    \/ SseConnected
    \/ SseHintReceivedAction
    \/ SseDeleted
    \/ SseDisconnectedAction
    \/ ReconnectTimerFired
    \/ RetryTimerFired
    \/ PollTimerFired
    \/ ContextChangedAction
    \/ ContextInvalidatedAction
    \/ Pause
    \/ Resume
    \/ Shutdown

Spec == Init /\ [][Next]_vars

\* State constraint to keep monotonic ProviderGeneration finite during exhaustive search.
StateConstraint == generation <= MaxGeneration

-----------------------------------------------------------------------------
(* Safety Invariants *)

TypeOK ==
    /\ phase \in Phases
    /\ generation \in Generations
    /\ has_snapshot \in BOOLEAN
    /\ ever_loaded \in BOOLEAN
    /\ current_version \in Versions \cup {NoVersion}
    /\ hinted_version_floor \in Versions \cup {NoVersion}
    /\ has_etag \in BOOLEAN
    /\ latest_context_rev \in ContextRevs
    /\ context_invalid \in BOOLEAN
    /\ in_flight_context_rev \in ContextRevs
    /\ reconciliation \in ReconciliationDomain
    /\ paused \in BOOLEAN
    /\ auth_stopped \in BOOLEAN
    /\ auth_grace_count \in AuthGraceCounts
    /\ auth_grace_elapsed \in BOOLEAN
    /\ sse_state \in SseStates
    /\ active_sse_conn_id \in SseConnIds
    /\ refresh_in_flight \in BOOLEAN
    /\ in_flight_requested_sse \in BOOLEAN
    /\ in_flight_hint \in Versions \cup {NoVersion}
    /\ in_flight_used_versioned \in BOOLEAN
    /\ pending_hint \in PendingHintDomain
    /\ pending_sse_reconnect \in BOOLEAN
    /\ retry_after_active \in BOOLEAN
    /\ active_fetches \subseteq FetchDescriptorDomain
    /\ sse_connecting_conn_id \in SseConnIds
    /\ retry_timer_armed \in BOOLEAN
    /\ reconnect_timer_armed \in BOOLEAN
    /\ poll_timer_armed \in BOOLEAN
    /\ ever_shutdown \in BOOLEAN
    /\ shutdown_gen \in Generations
    /\ auth_stopped_gen \in Generations
    /\ applied_context_rev \in ContextRevs
    /\ min_valid_context_rev \in ContextRevs
    /\ max_auth_grace_since_success \in AuthGraceCounts
    /\ required_hint_version \in Versions \cup {NoVersion}

\* Never report Ready before at least one bulk snapshot has been stored.
ReadyRequiresSnapshot ==
    phase = "Ready" => has_snapshot

\* Stronger snapshot invariant: Ready, Stale, and Reconciling all require a snapshot.
SnapshotRequiredForActivePhases ==
    phase \in {"Ready", "Stale", "Reconciling"} => has_snapshot

\* Never more than one active bulk fetch in flight, matching refresh_in_flight.
AtMostOneFetchInFlight ==
    /\ Cardinality(active_fetches) <= 1
    /\ (refresh_in_flight => Cardinality(active_fetches) = 1)
    /\ (~refresh_in_flight /\ phase # "ShutDown" => Cardinality(active_fetches) = 0)

\* Once Shutdown has been processed, no new fetch starts, SSE stays Stopped,
\* timers stay cancelled, and phase remains ShutDown.
ShutdownIsTerminal ==
    ever_shutdown =>
        /\ phase = "ShutDown"
        /\ sse_state = "Stopped"
        /\ ~refresh_in_flight
        /\ generation = shutdown_gen
        /\ pending_hint = NoHint
        /\ ~pending_sse_reconnect
        /\ reconciliation = ReconIdle
        /\ ~paused
        /\ ~retry_timer_armed
        /\ ~retry_after_active
        /\ ~reconnect_timer_armed
        /\ ~poll_timer_armed

\* Once bulk-API 401/403 sets auth_stopped, phase is Fatal/ShutDown, SSE stays
\* permanently Stopped, and no subsequent bulk fetch requests SSE discovery.
AuthStopPreventsSseReconnect ==
    auth_stopped =>
        /\ phase \in {"Fatal", "ShutDown"}
        /\ sse_state = "Stopped"
        /\ ~pending_sse_reconnect
        /\ \A f \in active_fetches : (f.gen > auth_stopped_gen => ~f.req_sse)

\* Terminal Fatal invariant: once auth_stopped/Fatal is entered, no snapshot
\* remains loaded, no timers remain armed, SSE is Stopped, and phase stays Fatal/ShutDown.
InvAuthFatalTerminal ==
    (phase = "Fatal" \/ auth_stopped) =>
        /\ auth_stopped
        /\ phase \in {"Fatal", "ShutDown"}
        /\ ~has_snapshot
        /\ sse_state = "Stopped"
        /\ ~refresh_in_flight
        /\ ~pending_sse_reconnect
        /\ ~retry_timer_armed
        /\ ~retry_after_active
        /\ ~reconnect_timer_armed
        /\ ~poll_timer_armed

\* Auth grace counter is NEVER decremented or reset by non-success events (5xx,
\* 429, SSE disconnects, Pause/Resume, ContextChanged) — ONLY by 200/304 success.
InvAuthResetOnlyOnSuccess ==
    auth_grace_count >= max_auth_grace_since_success

\* A superseded RunningDirty or pre-identity-clear fetch can NEVER publish a
\* snapshot for an older identity after `clear_snapshot`.
InvNoStaleIdentityPublish ==
    has_snapshot => applied_context_rev >= min_valid_context_rev

\* While paused, SSE is neither Connected nor Connecting, and all timers are disarmed
\* (while preserving any active authoritative Retry-After deadline until Resume/expiry).
PausedStopsSse ==
    paused =>
        /\ sse_state \notin {"Connected", "Connecting"}
        /\ ~pending_sse_reconnect
        /\ ~reconnect_timer_armed
        /\ ~retry_timer_armed
        /\ ~poll_timer_armed

\* Structural invariant for 3-state reconciliation:
\* RunningDirty only occurs while refresh_in_flight with latest_context_rev > in_flight_context_rev;
\* Running only occurs while refresh_in_flight with target == in_flight_context_rev.
ReconciliationStructure ==
    /\ (reconciliation.kind = "RunningDirty" =>
            /\ refresh_in_flight
            /\ latest_context_rev > in_flight_context_rev
            /\ reconciliation.active = in_flight_context_rev
            /\ reconciliation.pending = latest_context_rev)
    /\ (reconciliation.kind = "Running" =>
            /\ refresh_in_flight
            /\ reconciliation.active = in_flight_context_rev)

\* Once refresh_in_flight ends in Ready (unpaused, not shut down/fatal),
\* neither a dirty context revision nor an unapplied hint nor a pending SSE
\* reconnect may be silently lost.
ReconciliationIdleWhenReady ==
    (phase = "Ready" /\ ~paused /\ ~refresh_in_flight) =>
        reconciliation.kind = "Idle"

AppliedContextFreshWhenReady ==
    (phase = "Ready" /\ ~paused /\ ~refresh_in_flight) =>
        applied_context_rev = latest_context_rev

PendingHintDrainedWhenReady ==
    (phase = "Ready" /\ ~paused /\ ~refresh_in_flight) =>
        pending_hint = NoHint

NoStrandedPendingSseReconnect ==
    (phase = "Ready" /\ ~paused /\ ~refresh_in_flight) =>
        ~pending_sse_reconnect

NoLostReconciliation ==
    /\ ReconciliationIdleWhenReady
    /\ AppliedContextFreshWhenReady
    /\ PendingHintDrainedWhenReady

ReconciliationCoalesces ==
    /\ ReconciliationStructure
    /\ NoLostReconciliation

\* Astra MF1 & MF2: Whenever an active versioned SSE hint has been received and
\* not yet satisfied by a matching/authoritative bulk response (while active and
\* unpaused), the client MUST either have that exact versioned hint in flight or
\* queued in pending_hint — including rollback hints while a fetch is in flight
\* (MF1), queued hints during retry backoff, and across transient failures (MF2).
HintObligationNeverLost ==
    (required_hint_version # NoVersion
     /\ phase \notin {"Fatal", "ShutDown"}
     /\ ~paused
     /\ ~auth_stopped
     /\ (current_version # required_hint_version \/ refresh_in_flight))
    => (in_flight_hint = required_hint_version
        \/ pending_hint = VersionedHint(required_hint_version))

NoSilentMissedVersion == HintObligationNeverLost

\* Astra MF4: While SSE is in Backoff, NO active fetch may request SSE discovery.
NoSseDiscoveryDuringBackoff ==
    sse_state = "Backoff" =>
        /\ ~in_flight_requested_sse
        /\ \A f \in active_fetches : ~f.req_sse

\* SSE in Backoff MUST ALWAYS have a reconnect timer armed.
SseBackoffHasTimer ==
    sse_state = "Backoff" => reconnect_timer_armed

\* When unpaused, active, valid, and idle with SSE Disconnected, either a retry or poll
\* timer MUST be armed so SSE discovery and refreshes are never stranded.
NoStrandedDisconnectedSse ==
    (phase \in {"Ready", "Stale"}
     /\ ~paused
     /\ ~context_invalid
     /\ ~auth_stopped
     /\ ~refresh_in_flight
     /\ sse_state = "Disconnected")
    => (retry_timer_armed \/ poll_timer_armed)

\* When unpaused, valid, and idle with Pending context reconciliation, a retry or poll
\* timer MUST be armed so context reconciliation is never stranded.
PendingReconciliationHasTimer ==
    (reconciliation.kind = "Pending"
     /\ phase \notin {"Fatal", "ShutDown"}
     /\ ~paused
     /\ ~context_invalid
     /\ ~auth_stopped
     /\ ~refresh_in_flight)
    => (retry_timer_armed \/ poll_timer_armed)

\* Astra M5 S3: While retry / Retry-After backoff owns the next bulk fetch,
\* no fallback poll timer may remain armed.
NoPollDuringRetryBackoff ==
    retry_timer_armed => ~poll_timer_armed

\* Astra 6.3 P1-2 & Opus MF-1: While an authoritative Retry-After deadline is active,
\* retry backoff MUST stay armed whenever unpaused and NO bulk fetch may be started
\* (neither by SSE reconnect timers, hints, deletions, Pause->Resume, nor
\* ContextInvalidated->ContextChanged).
InvNoFetchBypassingRetryAfter ==
    retry_after_active =>
        /\ (~paused => retry_timer_armed)
        /\ ~refresh_in_flight
        /\ active_fetches = {}

\* Astra 6.3 P0-1: While the static evaluation context is invalid, NO bulk fetch may
\* be started or remain in flight (including across Pause->Resume or timer fires).
InvNoFetchWhileContextInvalid ==
    context_invalid =>
        /\ ~refresh_in_flight
        /\ active_fetches = {}

\* Astra 6.3 P1-2: While bulk retry backoff owns the next fetch, neither SSE
\* reconnect timers, hints, deletions, nor polls may launch a concurrent fetch.
NoReconnectFetchDuringRetryBackoff ==
    retry_timer_armed =>
        /\ ~refresh_in_flight
        /\ active_fetches = {}

=============================================================================
