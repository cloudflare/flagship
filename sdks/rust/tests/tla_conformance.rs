#![forbid(unsafe_code)]
//! Strict deterministic `everystate conform` trace-conformance suite driving
//! the real public `StaticOpenFeature` + `FlagshipClientProvider` API with
//! `TokioVirtualClock` and an in-process `MockHttpBackend` (zero TCP sockets).
//!
//! Each positive test runs `everystate conform` with **strict `-hidden 0` and
//! NO `-stutter`** against `spec/tla/FlagshipComposite.tla`:
//! - `published.status` is observed directly from `FlagshipClientProvider::status()`.
//! - `published.snap_ctx` and `published.epoch` are observed directly via wait-free
//!   `StaticClient::string_details("owner", "None")` (reading the `"epoch"` flag
//!   metadata embedded in each `200 OK` response).
//! - `in_flight` (`ctx`, `sent_at`) and `server_rate_limit_until` /
//!   `server_saw_early_fetch` are observed directly from `ConformanceMockBackend`.
//! - `now` is observed directly from `TokioVirtualClock`.
//! - Internal SDK/spec variables (`target_epoch`, `owner_ctx`, `owner_epoch`,
//!   `owner_has_snapshot`, `required_epoch`, `last_clear_epoch`,
//!   `refresh_pending`, `reconciliation`, `registry_busy`,
//!   `sdk_rate_limit_until`, `reader_snap`, `cross_identity_read_occurred`) are
//!   omitted from trace lines so `everystate` tracks them strictly through
//!   `Init` and `Next`.
//!
//! Negative control tests take REAL recorded positive traces from the harness
//! above and mutate/inject a single step to prove `everystate conform -json`
//! rejects stale-epoch publication, early `Retry-After` fetches, and post-`Fatal`
//! recovery with exact exit code `20` and exact numeric `failed.index`.

use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cloudflare_flagship::openfeature::{
    EvaluationContext, EvaluationErrorCode, EvaluationReason, ProviderStatus, StaticClient,
    StaticOpenFeature,
};
use cloudflare_flagship::proto::{AuthFailurePolicy, RetryPolicy};
use cloudflare_flagship::providers::{
    FlagshipClientConfig, FlagshipClientProvider, ReconcileSnapshotPolicy, TransportError,
};
use cloudflare_flagship::runtime::clock::{Clock, TokioVirtualClock, timeout};
use cloudflare_flagship::runtime::tasks;
use cloudflare_flagship::test_support::{MockHttpBackend, MockSseResponse};
use http::header::{CONTENT_TYPE, RETRY_AFTER};
use http::{Request, Response, StatusCode};
use serde_json::{Value as JsonValue, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

const MOCK_BASE_URL: &str = "https://mock.flagship.test";
const CONFORM_TIMEOUT: Duration = Duration::from_secs(10);

static TEMP_TRACE_SEQ: AtomicU64 = AtomicU64::new(0);

// ============================================================================
// `everystate conform` Runner (Strict `-hidden 0`, NO `-stutter`)
// ============================================================================

struct TempTraceFile {
    path: PathBuf,
}

impl TempTraceFile {
    fn create(contents: &str) -> Result<Self, String> {
        let seq = TEMP_TRACE_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("flagship_tla_conform_{pid}_{seq}.jsonl"));
        std::fs::write(&path, contents)
            .map_err(|err| format!("failed to write temp trace {}: {err}", path.display()))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTraceFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn require_everystate_env() -> bool {
    std::env::var("FLAGSHIP_REQUIRE_EVERYSTATE").is_ok_and(|val| {
        let trimmed = val.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    })
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn everystate_available() -> bool {
    Command::new("everystate")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

/// Runs `everystate conform` strictly (zero hidden steps, no stuttering) on
/// `trace_jsonl` against `spec/tla/FlagshipComposite.tla`.
fn run_everystate_conform(trace_jsonl: &str) -> Result<Option<(i32, String, String)>, String> {
    if !everystate_available() {
        if require_everystate_env() {
            return Err(
                "FLAGSHIP_REQUIRE_EVERYSTATE is set, but `everystate` was not found on PATH; \
                 install it with `cargo install --locked everystate`"
                    .to_owned(),
            );
        }
        eprintln!(
            "SKIPPING tla_conformance: everystate not found on PATH \
             (set FLAGSHIP_REQUIRE_EVERYSTATE=1 to require it)"
        );
        return Ok(None);
    }

    let root = workspace_root();
    let cfg_path = root.join("spec/tla/FlagshipComposite.cfg");
    let tla_path = root.join("spec/tla/FlagshipComposite.tla");
    let trace_file = TempTraceFile::create(trace_jsonl)?;

    let output = Command::new("everystate")
        .arg("conform")
        .arg("-json")
        .arg("-hidden")
        .arg("0")
        .arg("-config")
        .arg(&cfg_path)
        .arg("-trace")
        .arg(trace_file.path())
        .arg(&tla_path)
        .output()
        .map_err(|err| format!("failed to spawn `everystate conform`: {err}"))?;

    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    Ok(Some((code, stdout, stderr)))
}

fn entries_to_jsonl(entries: &[JsonValue]) -> Result<String, String> {
    let mut out = String::new();
    for entry in entries {
        let line = serde_json::to_string(entry)
            .map_err(|err| format!("serialize trace line failed: {err}"))?;
        out.push_str(&line);
        out.push('\n');
    }
    Ok(out)
}

fn check_trace_conforms(label: &str, entries: &[JsonValue]) -> Result<(), String> {
    let trace_jsonl = entries_to_jsonl(entries)?;
    let Some((code, stdout, stderr)) = run_everystate_conform(&trace_jsonl)? else {
        return Ok(());
    };
    if code != 0 {
        return Err(format!(
            "positive trace `{label}` failed strict everystate conform (exit={code})\n\
             --- TRACE ---\n{trace_jsonl}\n\
             --- STDOUT ---\n{stdout}\n\
             --- STDERR ---\n{stderr}"
        ));
    }
    Ok(())
}

fn check_trace_rejected_at(
    label: &str,
    entries: &[JsonValue],
    expected_code: i32,
    expected_obs_index: usize,
) -> Result<(), String> {
    let trace_jsonl = entries_to_jsonl(entries)?;
    let Some((code, stdout, stderr)) = run_everystate_conform(&trace_jsonl)? else {
        return Ok(());
    };
    if code != expected_code {
        return Err(format!(
            "negative control `{label}` expected exit {expected_code}, \
             got exit={code}\n--- TRACE ---\n{trace_jsonl}\n--- STDOUT ---\n{stdout}\n--- STDERR ---\n{stderr}"
        ));
    }
    let parsed: JsonValue = serde_json::from_str(&stdout).map_err(|err| {
        format!(
            "negative control `{label}` did not emit valid JSON on stdout: {err}\n\
             --- STDOUT ---\n{stdout}\n--- STDERR ---\n{stderr}"
        )
    })?;
    let expected_index = u64::try_from(expected_obs_index + 1)
        .map_err(|err| format!("expected index overflow: {err}"))?;
    let actual_index = parsed
        .get("failed")
        .and_then(|failed| failed.get("index"))
        .and_then(JsonValue::as_u64);
    if actual_index != Some(expected_index) {
        return Err(format!(
            "negative control `{label}` expected failed.index={expected_index}, \
             got {actual_index:?}\n--- STDOUT ---\n{stdout}\n--- STDERR ---\n{stderr}"
        ));
    }
    Ok(())
}

// ============================================================================
// Interactive Zero-Socket Mock Backend + Real-SDK Trace Recorder
// ============================================================================

struct PendingBulkFetch {
    ctx: String,
    tier: Option<String>,
    sent_at_secs: u64,
    reply_tx: oneshot::Sender<Result<Response<Vec<u8>>, TransportError>>,
    live_in_flight: Arc<Mutex<Option<(String, u64)>>>,
}

impl PendingBulkFetch {
    fn reply(self, resp: Result<Response<Vec<u8>>, TransportError>) {
        *self
            .live_in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        let _ = self.reply_tx.send(resp);
    }
}

#[derive(Debug)]
struct ConformanceMockBackend {
    clock: Arc<dyn Clock>,
    t0: Instant,
    server_rate_limit_until_secs: AtomicU64,
    server_saw_early_fetch: AtomicBool,
    live_in_flight: Arc<Mutex<Option<(String, u64)>>>,
    request_tx: mpsc::UnboundedSender<PendingBulkFetch>,
}

impl ConformanceMockBackend {
    fn new(
        clock: Arc<dyn Clock>,
        t0: Instant,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<PendingBulkFetch>) {
        let (request_tx, request_rx) = mpsc::unbounded_channel();
        let backend = Arc::new(Self {
            clock,
            t0,
            server_rate_limit_until_secs: AtomicU64::new(0),
            server_saw_early_fetch: AtomicBool::new(false),
            live_in_flight: Arc::new(Mutex::new(None)),
            request_tx,
        });
        (backend, request_rx)
    }

    fn elapsed_secs(&self) -> u64 {
        self.clock
            .now()
            .saturating_duration_since(self.t0)
            .as_secs()
    }

    fn set_server_rate_limit_until(&self, until_secs: u64) {
        self.server_rate_limit_until_secs
            .store(until_secs, Ordering::SeqCst);
    }

    fn server_rate_limit_until(&self) -> u64 {
        self.server_rate_limit_until_secs.load(Ordering::SeqCst)
    }

    fn saw_early_fetch(&self) -> bool {
        self.server_saw_early_fetch.load(Ordering::SeqCst)
    }

    fn in_flight_json(&self) -> JsonValue {
        let guard = self
            .live_in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match guard.as_ref() {
            Some((ctx, sent_at)) => json!({ "ctx": ctx, "sent_at": sent_at, "...": 0 }),
            None => no_fetch_json(),
        }
    }
}

impl MockHttpBackend for ConformanceMockBackend {
    fn send_buffered(
        &self,
        req: Request<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Response<Vec<u8>>, TransportError>> + Send + '_>> {
        let ctx = extract_targeting_key(req.body());
        let tier = extract_context_tier(req.body());
        let sent_at_secs = self.elapsed_secs();
        let limit = self.server_rate_limit_until();
        if sent_at_secs < limit {
            self.server_saw_early_fetch.store(true, Ordering::SeqCst);
        }

        *self
            .live_in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((ctx.clone(), sent_at_secs));

        let (reply_tx, reply_rx) = oneshot::channel();
        let _ = self.request_tx.send(PendingBulkFetch {
            ctx,
            tier,
            sent_at_secs,
            reply_tx,
            live_in_flight: Arc::clone(&self.live_in_flight),
        });

        Box::pin(async move { reply_rx.await.unwrap_or(Err(TransportError::Cancelled)) })
    }

    fn open_sse(
        &self,
        _req: Request<()>,
    ) -> Pin<Box<dyn Future<Output = Result<MockSseResponse, TransportError>> + Send + '_>> {
        Box::pin(async { Err(TransportError::Network("SSE disabled in test".into())) })
    }
}

fn extract_targeting_key(body: &[u8]) -> String {
    serde_json::from_slice::<JsonValue>(body)
        .ok()
        .and_then(|v| {
            v.get("context")
                .and_then(|c| c.get("targetingKey"))
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "None".to_owned())
}

fn extract_context_tier(body: &[u8]) -> Option<String> {
    serde_json::from_slice::<JsonValue>(body)
        .ok()
        .and_then(|v| {
            v.get("context")
                .and_then(|c| c.get("tier"))
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        })
}

/// Builds an OFREP `200 OK` bulk evaluation response embedding both the user
/// identity (`value`) and the real monotonic epoch (`metadata.epoch`) on the
/// `"owner"` flag so wait-free `StaticClient::string_details` observes both.
fn build_ok_response(owner: &str, response_epoch: u64) -> Response<Vec<u8>> {
    build_ok_response_with_refresh(owner, response_epoch, 1)
}

fn build_ok_response_with_refresh(
    owner: &str,
    response_epoch: u64,
    refresh_seq: u64,
) -> Response<Vec<u8>> {
    let mut version = String::with_capacity(64);
    let _ = write!(&mut version, "{response_epoch:032x}{refresh_seq:032x}");
    let body = serde_json::to_vec(&json!({
        "flags": [
            {
                "key": "owner",
                "value": owner,
                "reason": "TARGETING_MATCH",
                "variant": "v1",
                "metadata": { "epoch": response_epoch, "refresh": refresh_seq }
            }
        ],
        "metadata": { "version": version }
    }))
    .unwrap_or_default();

    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    resp
}

fn build_429_response(retry_after_secs: u64) -> Response<Vec<u8>> {
    let mut resp =
        Response::new(br#"{"errorCode":"GENERAL","errorDetails":"rate limited"}"#.to_vec());
    *resp.status_mut() = StatusCode::TOO_MANY_REQUESTS;
    resp.headers_mut().insert(
        CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    if let Ok(val) = http::HeaderValue::from_str(&retry_after_secs.to_string()) {
        resp.headers_mut().insert(RETRY_AFTER, val);
    }
    resp
}

fn build_401_response() -> Response<Vec<u8>> {
    let mut resp =
        Response::new(br#"{"errorCode":"GENERAL","errorDetails":"unauthorized"}"#.to_vec());
    *resp.status_mut() = StatusCode::UNAUTHORIZED;
    resp.headers_mut().insert(
        CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    resp
}

const fn status_to_tla(status: ProviderStatus) -> &'static str {
    match status {
        ProviderStatus::NotReady => "NotReady",
        ProviderStatus::Ready => "Ready",
        ProviderStatus::Stale => "Stale",
        ProviderStatus::Reconciling => "Reconciling",
        ProviderStatus::Fatal => "Fatal",
        _ => "Error",
    }
}

/// Queries the real wait-free reader (`StaticClient::string_details`) to observe
/// both the readable snapshot identity (`snap_ctx`) and its embedded epoch
/// (`flag_metadata.get_int("epoch")`), returning `("None", 0)` when cleared,
/// not ready, or fatal.
fn observed_published_snapshot(client: &StaticClient) -> (String, u64) {
    let details = client.string_details("owner", "None");
    if details.error_code.is_none() && details.reason == EvaluationReason::TargetingMatch {
        let epoch = details
            .flag_metadata
            .get_i64("epoch")
            .and_then(|v| u64::try_from(v).ok())
            .unwrap_or(0);
        (details.value, epoch)
    } else {
        ("None".to_owned(), 0)
    }
}

fn published_json(status: ProviderStatus, client: &StaticClient) -> JsonValue {
    let (snap_ctx, epoch) = observed_published_snapshot(client);
    json!({
        "status": status_to_tla(status),
        "epoch": epoch,
        "snap_ctx": snap_ctx
    })
}

fn observed_refresh_seq(client: &StaticClient) -> u64 {
    let details = client.string_details("owner", "None");
    if details.error_code.is_none() && details.reason == EvaluationReason::TargetingMatch {
        details
            .flag_metadata
            .get_i64("refresh")
            .and_then(|v| u64::try_from(v).ok())
            .unwrap_or(0)
    } else {
        0
    }
}

fn no_fetch_json() -> JsonValue {
    json!({ "epoch": 0, "ctx": "None", "sent_at": 0 })
}

async fn yield_ticks(n: usize) {
    for _ in 0..n {
        tokio::task::yield_now().await;
    }
}

async fn recv_fetch(
    rx: &mut mpsc::UnboundedReceiver<PendingBulkFetch>,
) -> Result<PendingBulkFetch, String> {
    timeout(CONFORM_TIMEOUT, rx.recv())
        .await
        .map_err(|_| "timed out waiting for mock HTTP bulk fetch".to_owned())?
        .ok_or_else(|| "mock HTTP channel closed unexpectedly".to_owned())
}

async fn wait_for_condition(desc: &str, mut cond: impl FnMut() -> bool) -> Result<(), String> {
    for _ in 0..500 {
        if cond() {
            return Ok(());
        }
        tokio::task::yield_now().await;
    }
    Err(format!(
        "condition did not become true within 500 yields: {desc}"
    ))
}

fn user_ctx(user: &str) -> EvaluationContext {
    EvaluationContext::new().with_targeting_key(user)
}

struct ConformanceHarness {
    api: Arc<StaticOpenFeature>,
    client: StaticClient,
    provider: Arc<FlagshipClientProvider>,
    backend: Arc<ConformanceMockBackend>,
    req_rx: mpsc::UnboundedReceiver<PendingBulkFetch>,
    entries: Vec<JsonValue>,
}

impl ConformanceHarness {
    async fn start_uninitialized(auth_policy: AuthFailurePolicy) -> Result<Self, String> {
        let clock = TokioVirtualClock::at_epoch(1_700_000_000).shared();
        let t0 = clock.now();
        let (backend, req_rx) = ConformanceMockBackend::new(Arc::clone(&clock), t0);

        let config = FlagshipClientConfig::builder("acct_tla", "app_tla")
            .api_token("tla-test-token")
            .base_url(MOCK_BASE_URL)
            .clock(clock)
            .mock_transport(Arc::clone(&backend) as Arc<dyn MockHttpBackend>)
            .enable_sse(false)
            .poll_interval(None)
            .retry_policy(RetryPolicy {
                base_delay: Duration::from_secs(1),
                max_delay: Duration::from_secs(4),
                max_retries: 5,
                jitter_factor: 0.0,
            })
            .auth_failure_policy(auth_policy)
            .reconcile_snapshot_policy(ReconcileSnapshotPolicy::clear_on_identity_change())
            .build()
            .map_err(|err| format!("valid config: {err}"))?;
        let provider = Arc::new(
            FlagshipClientProvider::new(config).map_err(|err| format!("valid provider: {err}"))?,
        );

        let api = Arc::new(StaticOpenFeature::new());
        let client = api.client();

        api.set_context(user_ctx("Alice"))
            .await
            .map_err(|err| format!("initial set_context(Alice): {err}"))?;

        let init_entry = json!({
            "state": {
                "target_ctx": "Alice",
                "published": published_json(provider.status(), &client),
                "in_flight": backend.in_flight_json(),
                "paused": false,
                "fatal": false,
                "shut_down": false,
                "now": backend.elapsed_secs(),
                "server_rate_limit_until": backend.server_rate_limit_until(),
                "server_saw_early_fetch": backend.saw_early_fetch()
            }
        });

        Ok(Self {
            api,
            client,
            provider,
            backend,
            req_rx,
            entries: vec![init_entry],
        })
    }

    async fn init_alice_ready(auth_policy: AuthFailurePolicy) -> Result<Self, String> {
        let mut h = Self::start_uninitialized(auth_policy).await?;

        let api_init = Arc::clone(&h.api);
        let provider_init = Arc::clone(&h.provider);
        let init_handle =
            tasks::spawn(async move { api_init.set_provider_and_wait(provider_init).await })
                .map_err(|err| format!("spawn init: {err}"))?;

        let fetch_alice = recv_fetch(&mut h.req_rx).await?;
        if fetch_alice.ctx != "Alice" {
            return Err(format!(
                "expected Alice init fetch, got {}",
                fetch_alice.ctx
            ));
        }
        h.record_start_fetch(&fetch_alice);

        fetch_alice.reply(Ok(build_ok_response("Alice", 1)));
        init_handle
            .await
            .map_err(|err| format!("init join: {err}"))?
            .map_err(|err| format!("init Alice: {err}"))?;

        h.record_complete_ok("Alice");
        Ok(h)
    }

    /// Records a `SetContext` step using a live observed `in_flight` value (when sampled
    /// directly before any follow-up fetch starts) or omitting `in_flight` at reconstructed
    /// boundaries where a subsequent fetch has already arrived.
    fn record_set_context(
        &mut self,
        user: &str,
        status: ProviderStatus,
        in_flight: Option<&JsonValue>,
    ) {
        let mut state = serde_json::Map::new();
        state.insert("target_ctx".to_owned(), json!(user));
        state.insert("published".to_owned(), published_json(status, &self.client));
        if let Some(live_in_flight) = in_flight {
            state.insert("in_flight".to_owned(), live_in_flight.clone());
        }
        state.insert("now".to_owned(), json!(self.backend.elapsed_secs()));
        state.insert(
            "server_rate_limit_until".to_owned(),
            json!(self.backend.server_rate_limit_until()),
        );
        state.insert(
            "server_saw_early_fetch".to_owned(),
            json!(self.backend.saw_early_fetch()),
        );
        self.entries.push(json!({
            "action": "SetContext",
            "params": [user],
            "state": state,
        }));
    }

    fn record_start_fetch(&mut self, fetch: &PendingBulkFetch) {
        self.entries.push(json!({
            "action": "StartFetch",
            "state": {
                "published": published_json(self.provider.status(), &self.client),
                "in_flight": { "ctx": fetch.ctx, "sent_at": fetch.sent_at_secs, "...": 0 },
                "now": self.backend.elapsed_secs(),
                "server_rate_limit_until": self.backend.server_rate_limit_until(),
                "server_saw_early_fetch": self.backend.saw_early_fetch()
            }
        }));
    }

    fn record_complete_ok(&mut self, target_ctx: &str) {
        self.entries.push(json!({
            "action": "CompleteFetchOk",
            "state": {
                "target_ctx": target_ctx,
                "published": published_json(self.provider.status(), &self.client),
                "now": self.backend.elapsed_secs(),
                "server_rate_limit_until": self.backend.server_rate_limit_until(),
                "server_saw_early_fetch": self.backend.saw_early_fetch()
            }
        }));
    }

    fn record_complete_429(&mut self) {
        self.entries.push(json!({
            "action": "CompleteFetch429",
            "state": {
                "published": published_json(self.provider.status(), &self.client),
                "now": self.backend.elapsed_secs(),
                "server_rate_limit_until": self.backend.server_rate_limit_until(),
                "server_saw_early_fetch": self.backend.saw_early_fetch()
            }
        }));
    }

    fn record_complete_fatal(&mut self) {
        self.entries.push(json!({
            "action": "CompleteFetchFatal",
            "state": {
                "fatal": true,
                "published": published_json(self.provider.status(), &self.client),
                "now": self.backend.elapsed_secs(),
                "server_rate_limit_until": self.backend.server_rate_limit_until(),
                "server_saw_early_fetch": self.backend.saw_early_fetch()
            }
        }));
    }

    fn record_pause(&mut self) {
        self.entries.push(json!({
            "action": "Pause",
            "state": {
                "paused": true,
                "published": published_json(self.provider.status(), &self.client),
                "in_flight": self.backend.in_flight_json(),
                "now": self.backend.elapsed_secs(),
                "server_rate_limit_until": self.backend.server_rate_limit_until(),
                "server_saw_early_fetch": self.backend.saw_early_fetch()
            }
        }));
    }

    fn record_resume(&mut self) {
        self.entries.push(json!({
            "action": "Resume",
            "state": {
                "paused": false,
                "published": published_json(self.provider.status(), &self.client),
                "now": self.backend.elapsed_secs(),
                "server_rate_limit_until": self.backend.server_rate_limit_until(),
                "server_saw_early_fetch": self.backend.saw_early_fetch()
            }
        }));
    }

    fn record_advance_time(&mut self) {
        self.entries.push(json!({
            "action": "AdvanceTime",
            "state": {
                "published": published_json(self.provider.status(), &self.client),
                "now": self.backend.elapsed_secs(),
                "server_rate_limit_until": self.backend.server_rate_limit_until(),
                "server_saw_early_fetch": self.backend.saw_early_fetch()
            }
        }));
    }

    fn record_shutdown(&mut self) {
        self.entries.push(json!({
            "action": "Shutdown",
            "state": {
                "shut_down": true,
                "published": published_json(self.provider.status(), &self.client),
                "now": self.backend.elapsed_secs()
            }
        }));
    }
}

// ============================================================================
// Reusable Real-SDK Scenario Recorders (Shared by Positive & Mutated Negative)
// ============================================================================

/// Records the REAL A -> B -> A same-identity stale-epoch rejection scenario:
/// Init Alice (epoch 1 stays in-flight!) -> SetContext(Bob, epoch 2) ->
/// SetContext(Alice, epoch 3) -> deliver stale Alice epoch-1 `200 OK`
/// (assert SDK drops it!) -> fresh Alice epoch-3 fetch -> Ready(Alice, epoch=3).
async fn record_a_to_b_to_a_trace() -> Result<Vec<JsonValue>, String> {
    let mut h = ConformanceHarness::start_uninitialized(AuthFailurePolicy::ImmediateFatal).await?;

    let api_init = Arc::clone(&h.api);
    let provider_init = Arc::clone(&h.provider);
    let init_handle =
        tasks::spawn(async move { api_init.set_provider_and_wait(provider_init).await })
            .map_err(|err| format!("spawn init: {err}"))?;

    // Hold Alice epoch-1 fetch in flight!
    let fetch_alice_e1 = recv_fetch(&mut h.req_rx).await?;
    if fetch_alice_e1.ctx != "Alice" {
        return Err(format!(
            "expected Alice epoch-1 fetch, got {}",
            fetch_alice_e1.ctx
        ));
    }
    h.record_start_fetch(&fetch_alice_e1);

    // Switch Alice -> Bob while Alice epoch-1 fetch is still in flight.
    let api_bob = Arc::clone(&h.api);
    let bob_handle = tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await })
        .map_err(|err| format!("spawn Bob: {err}"))?;
    yield_ticks(16).await;
    if observed_published_snapshot(&h.client) != ("None".to_owned(), 0) {
        return Err("expected cleared snapshot during SetContext(Bob)".to_owned());
    }
    h.record_set_context(
        "Bob",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    // Switch Bob -> Alice (A -> B -> A) while Alice epoch-1 fetch is STILL in flight!
    let api_alice3 = Arc::clone(&h.api);
    let alice3_handle =
        tasks::spawn(async move { api_alice3.set_context(user_ctx("Alice")).await })
            .map_err(|err| format!("spawn Alice3: {err}"))?;
    yield_ticks(16).await;
    if observed_published_snapshot(&h.client) != ("None".to_owned(), 0) {
        return Err("expected cleared snapshot during SetContext(Alice)".to_owned());
    }
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    // Deliver stale Alice epoch-1 `200 OK`: SDK MUST drop it (epoch 1 < required 3)
    // and MUST NOT expose ("Alice", 1) to wait-free readers!
    fetch_alice_e1.reply(Ok(build_ok_response("Alice", 1)));

    let fetch_alice_e3 = recv_fetch(&mut h.req_rx).await?;
    if fetch_alice_e3.ctx != "Alice" {
        return Err(format!(
            "expected fresh Alice epoch-3 fetch, got {}",
            fetch_alice_e3.ctx
        ));
    }
    let after_stale = observed_published_snapshot(&h.client);
    if after_stale != ("None".to_owned(), 0) {
        return Err(format!(
            "stale Alice epoch-1 response leaked into reader: {after_stale:?}"
        ));
    }
    // Record the dropped stale epoch-1 completion (wait-free reader observes
    // epoch=0, snap_ctx="None"), followed by the catch-up Alice epoch-3 fetch.
    h.record_complete_ok("Alice");
    h.record_start_fetch(&fetch_alice_e3);

    // Deliver fresh Alice epoch-3 `200 OK` -> Ready(Alice, epoch=3).
    fetch_alice_e3.reply(Ok(build_ok_response("Alice", 3)));
    init_handle
        .await
        .map_err(|err| format!("init join: {err}"))?
        .map_err(|err| format!("init settle: {err}"))?;
    bob_handle
        .await
        .map_err(|err| format!("Bob join: {err}"))?
        .map_err(|err| format!("Bob settle: {err}"))?;
    alice3_handle
        .await
        .map_err(|err| format!("Alice3 join: {err}"))?
        .map_err(|err| format!("Alice3 settle: {err}"))?;

    if h.provider.status() != ProviderStatus::Ready {
        return Err(format!("expected Ready, got {:?}", h.provider.status()));
    }
    let final_snap = observed_published_snapshot(&h.client);
    if final_snap != ("Alice".to_owned(), 3) {
        return Err(format!(
            "expected wait-free snapshot (\"Alice\", 3), got {final_snap:?}"
        ));
    }
    h.record_complete_ok("Alice");

    h.api.shutdown().await;
    Ok(h.entries)
}

/// Records the REAL `429 Retry-After: 2s` persistence trace across Pause,
/// Resume, and SetContext(Bob, tier="pro").
async fn record_retry_after_trace() -> Result<Vec<JsonValue>, String> {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal).await?;

    let api_bob = Arc::clone(&h.api);
    let bob_handle = tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await })
        .map_err(|err| format!("spawn Bob: {err}"))?;
    let fetch_bob_1 = recv_fetch(&mut h.req_rx).await?;
    if fetch_bob_1.ctx != "Bob" {
        return Err(format!("expected Bob fetch 1, got {}", fetch_bob_1.ctx));
    }
    h.record_set_context("Bob", h.provider.status(), None);
    h.record_start_fetch(&fetch_bob_1);

    h.backend
        .set_server_rate_limit_until(h.backend.elapsed_secs() + 2);
    fetch_bob_1.reply(Ok(build_429_response(2)));
    wait_for_condition("provider enters Error after 429", || {
        h.provider.status() == ProviderStatus::Error
    })
    .await?;
    if bob_handle
        .await
        .map_err(|err| format!("Bob join: {err}"))?
        .is_ok()
    {
        return Err("expected Bob set_context to fail on 429".to_owned());
    }
    h.record_complete_429();

    // Pause -> Resume -> SetContext(Bob, tier="pro"): Retry-After MUST persist!
    h.provider.pause();
    yield_ticks(12).await;
    if h.req_rx.try_recv().is_ok() {
        return Err("unexpected fetch while paused".to_owned());
    }
    h.record_pause();

    h.provider.resume();
    yield_ticks(12).await;
    if h.req_rx.try_recv().is_ok() {
        return Err("unexpected early fetch right after resume during Retry-After".to_owned());
    }
    h.record_resume();

    let api_bob_pro = Arc::clone(&h.api);
    let bob_pro = EvaluationContext::new()
        .with_targeting_key("Bob")
        .with("tier", "pro");
    let bob_pro_handle = tasks::spawn(async move { api_bob_pro.set_context(bob_pro).await })
        .map_err(|err| format!("spawn Bob pro: {err}"))?;
    yield_ticks(16).await;
    if h.req_rx.try_recv().is_ok() {
        return Err("unexpected early fetch on SetContext during Retry-After".to_owned());
    }
    h.record_set_context(
        "Bob",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    // Advance virtual clock 1s at a time: now=1 still blocked, now=2 retries cleanly.
    tokio::time::advance(Duration::from_secs(1)).await;
    yield_ticks(12).await;
    if h.req_rx.try_recv().is_ok() {
        return Err("unexpected early fetch at now=1 (< 2s Retry-After)".to_owned());
    }
    h.record_advance_time();

    tokio::time::advance(Duration::from_secs(1)).await;
    h.record_advance_time();

    let fetch_bob_2 = recv_fetch(&mut h.req_rx).await?;
    if fetch_bob_2.ctx != "Bob" || fetch_bob_2.sent_at_secs != 2 {
        return Err(format!(
            "expected Bob fetch at t=2, got ctx={} sent_at={}",
            fetch_bob_2.ctx, fetch_bob_2.sent_at_secs
        ));
    }
    if h.backend.saw_early_fetch() {
        return Err("server observed early fetch before Retry-After".to_owned());
    }
    h.record_start_fetch(&fetch_bob_2);

    fetch_bob_2.reply(Ok(build_ok_response("Bob", 3)));
    bob_pro_handle
        .await
        .map_err(|err| format!("Bob pro join: {err}"))?
        .map_err(|err| format!("Bob pro converge: {err}"))?;
    if h.provider.status() != ProviderStatus::Ready
        || observed_published_snapshot(&h.client) != ("Bob".to_owned(), 3)
        || h.backend.saw_early_fetch()
    {
        return Err("expected Ready(Bob, 3) with zero early fetches".to_owned());
    }
    h.record_complete_ok("Bob");

    h.api.shutdown().await;
    Ok(h.entries)
}

/// Records the REAL `401 ImmediateFatal` -> post-fatal `SetContext(Alice)` ->
/// `Shutdown` trace.
async fn record_fatal_trace() -> Result<Vec<JsonValue>, String> {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal).await?;

    let api_bob = Arc::clone(&h.api);
    let bob_handle = tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await })
        .map_err(|err| format!("spawn Bob: {err}"))?;
    let fetch_bob = recv_fetch(&mut h.req_rx).await?;
    if fetch_bob.ctx != "Bob" {
        return Err(format!("expected Bob fetch, got {}", fetch_bob.ctx));
    }
    h.record_set_context("Bob", h.provider.status(), None);
    h.record_start_fetch(&fetch_bob);

    fetch_bob.reply(Ok(build_401_response()));
    if bob_handle
        .await
        .map_err(|err| format!("Bob join: {err}"))?
        .is_ok()
    {
        return Err("expected 401 to fail Bob set_context".to_owned());
    }
    wait_for_condition("provider enters Fatal", || {
        h.provider.status() == ProviderStatus::Fatal
    })
    .await?;

    let details = h.client.string_details("owner", "None");
    if details.value != "None" || details.error_code != Some(EvaluationErrorCode::ProviderFatal) {
        return Err(format!(
            "expected ProviderFatal on reader, got value={} code={:?}",
            details.value, details.error_code
        ));
    }
    h.record_complete_fatal();

    // Post-fatal SetContext(Alice): remains Fatal, cleared snapshot, NO fetch!
    h.api
        .set_context(user_ctx("Alice"))
        .await
        .map_err(|err| format!("post-fatal set_context(Alice): {err}"))?;
    yield_ticks(12).await;
    if h.req_rx.try_recv().is_ok() {
        return Err("unexpected fetch after Fatal".to_owned());
    }
    if h.provider.status() != ProviderStatus::Fatal
        || observed_published_snapshot(&h.client) != ("None".to_owned(), 0)
    {
        return Err(
            "provider must stay Fatal with cleared snapshot after post-fatal SetContext".to_owned(),
        );
    }
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    // Shutdown resets published status to NotReady with cleared snapshot (providers/client.rs:2188).
    h.api.shutdown().await;
    if h.provider.status() != ProviderStatus::NotReady
        || observed_published_snapshot(&h.client) != ("None".to_owned(), 0)
    {
        return Err("shutdown must observe NotReady and cleared snapshot".to_owned());
    }
    h.record_shutdown();

    Ok(h.entries)
}

// ============================================================================
// Thirty-Four Positive Conformance Traces (ALL Strict `-hidden 0`, NO `-stutter`)
// ============================================================================

#[tokio::test(start_paused = true)]
async fn conform_init_identity_switch_and_converge() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");
    assert_eq!(h.provider.status(), ProviderStatus::Ready);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 1)
    );

    // Identity switch: Alice -> Bob clears wait-free snapshot immediately.
    let api_bob = Arc::clone(&h.api);
    let bob_handle =
        tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await }).expect("spawn Bob");

    let fetch_bob = recv_fetch(&mut h.req_rx).await.expect("Bob fetch");
    assert_eq!(fetch_bob.ctx, "Bob");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    h.record_set_context("Bob", h.provider.status(), None);
    h.record_start_fetch(&fetch_bob);

    fetch_bob.reply(Ok(build_ok_response("Bob", 2)));
    bob_handle
        .await
        .expect("Bob join")
        .expect("set_context(Bob) succeeds");
    assert_eq!(h.provider.status(), ProviderStatus::Ready);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Bob".to_owned(), 2)
    );
    h.record_complete_ok("Bob");

    // Supervised shutdown clears snapshot and transitions to NotReady.
    h.api.shutdown().await;
    assert_eq!(h.provider.status(), ProviderStatus::NotReady);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    h.record_shutdown();

    check_trace_conforms("conform_init_identity_switch_and_converge", &h.entries)
        .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_true_a_to_b_to_a_same_identity_stale_epoch_rejected() {
    let entries = record_a_to_b_to_a_trace()
        .await
        .expect("record real A->B->A trace");
    check_trace_conforms(
        "conform_true_a_to_b_to_a_same_identity_stale_epoch_rejected",
        &entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_same_identity_superseded_during_init_drops_stale() {
    let mut h = ConformanceHarness::start_uninitialized(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("start uninitialized");

    let api_init = Arc::clone(&h.api);
    let provider_init = Arc::clone(&h.provider);
    let init_handle =
        tasks::spawn(async move { api_init.set_provider_and_wait(provider_init).await })
            .expect("spawn init");

    let fetch_alice_1 = recv_fetch(&mut h.req_rx).await.expect("Alice@1 fetch");
    assert_eq!(fetch_alice_1.ctx, "Alice");
    h.record_start_fetch(&fetch_alice_1);

    // Same-identity attribute change while initial Alice@1 fetch is still in flight
    // (no committed snapshot yet): providers/client.rs raises required_context_epoch AND rejects
    // stale full-context replies.
    let api_alice_pro = Arc::clone(&h.api);
    let alice_pro = EvaluationContext::new()
        .with_targeting_key("Alice")
        .with("tier", "pro");
    let alice_pro_handle = tasks::spawn(async move { api_alice_pro.set_context(alice_pro).await })
        .expect("spawn Alice pro");
    yield_ticks(16).await;
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    // Deliver stale Alice@1 200 OK: MUST be dropped (never published as Ready/1/Alice!).
    fetch_alice_1.reply(Ok(build_ok_response("Alice", 1)));

    let fetch_alice_2 = recv_fetch(&mut h.req_rx)
        .await
        .expect("fresh Alice@2 fetch");
    assert_eq!(fetch_alice_2.ctx, "Alice");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    h.record_complete_ok("Alice");
    h.record_start_fetch(&fetch_alice_2);

    // Fresh Alice@2 200 OK converges cleanly to Ready(Alice, 2).
    fetch_alice_2.reply(Ok(build_ok_response("Alice", 2)));
    init_handle
        .await
        .expect("init join")
        .expect("init settles after catch-up");
    alice_pro_handle
        .await
        .expect("Alice pro join")
        .expect("set_context(Alice, pro) succeeds");
    assert_eq!(h.provider.status(), ProviderStatus::Ready);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 2)
    );
    h.record_complete_ok("Alice");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_same_identity_superseded_during_init_drops_stale",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_same_identity_superseded_during_reconcile_drops_stale() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 1)
    );

    // Same-identity update (tier="pro") starts epoch-2 fetch while preserving Alice@1 snapshot.
    let api_pro = Arc::clone(&h.api);
    let alice_pro = EvaluationContext::new()
        .with_targeting_key("Alice")
        .with("tier", "pro");
    let pro_handle =
        tasks::spawn(async move { api_pro.set_context(alice_pro).await }).expect("spawn Alice pro");
    let fetch_alice_2 = recv_fetch(&mut h.req_rx).await.expect("Alice@2 fetch");
    assert_eq!(fetch_alice_2.ctx, "Alice");
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 1)
    );
    h.record_set_context("Alice", h.provider.status(), None);
    h.record_start_fetch(&fetch_alice_2);

    // Supersede with another same-identity update (tier="enterprise") while Alice@2 is in flight!
    let api_ent = Arc::clone(&h.api);
    let alice_ent = EvaluationContext::new()
        .with_targeting_key("Alice")
        .with("tier", "enterprise");
    let ent_handle = tasks::spawn(async move { api_ent.set_context(alice_ent).await })
        .expect("spawn Alice enterprise");
    yield_ticks(16).await;
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 1)
    );
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    // Deliver stale Alice@2 200 OK: MUST be dropped, keeping Alice@1 snapshot & Reconciling!
    fetch_alice_2.reply(Ok(build_ok_response("Alice", 2)));

    let fetch_alice_3 = recv_fetch(&mut h.req_rx)
        .await
        .expect("fresh Alice@3 fetch");
    assert_eq!(fetch_alice_3.ctx, "Alice");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 1)
    );
    h.record_complete_ok("Alice");
    h.record_start_fetch(&fetch_alice_3);

    // Fresh Alice@3 200 OK converges cleanly to Ready(Alice, 3).
    fetch_alice_3.reply(Ok(build_ok_response("Alice", 3)));
    pro_handle
        .await
        .expect("pro join")
        .expect("pro settles after catch-up");
    ent_handle
        .await
        .expect("ent join")
        .expect("set_context(Alice, enterprise) succeeds");
    assert_eq!(h.provider.status(), ProviderStatus::Ready);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 3)
    );
    h.record_complete_ok("Alice");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_same_identity_superseded_during_reconcile_drops_stale",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_pause_resume_on_converged_provider_refreshes() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");
    assert_eq!(h.provider.status(), ProviderStatus::Ready);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 1)
    );

    h.provider.pause();
    yield_ticks(12).await;
    h.record_pause();

    // Resuming an already-converged provider triggers a background refresh fetch.
    h.provider.resume();
    let fetch_refresh = recv_fetch(&mut h.req_rx)
        .await
        .expect("resume refresh fetch");
    assert_eq!(fetch_refresh.ctx, "Alice");
    h.record_resume();
    h.record_start_fetch(&fetch_refresh);

    fetch_refresh.reply(Ok(build_ok_response_with_refresh("Alice", 1, 2)));
    wait_for_condition("refresh response applied to reader", || {
        h.provider.status() == ProviderStatus::Ready && observed_refresh_seq(&h.client) == 2
    })
    .await
    .expect("refresh applied after resume");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 1)
    );
    h.record_complete_ok("Alice");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_pause_resume_on_converged_provider_refreshes",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_plain_429_retry_after_identity_switch_stays_error_until_200() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Identity switch Alice -> Bob -> 429 Retry-After: 2s -> Error (cleared snapshot).
    let api_bob = Arc::clone(&h.api);
    let bob_handle =
        tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await }).expect("spawn Bob");
    let fetch_bob_1 = recv_fetch(&mut h.req_rx).await.expect("Bob fetch 1");
    assert_eq!(fetch_bob_1.ctx, "Bob");
    h.record_set_context("Bob", h.provider.status(), None);
    h.record_start_fetch(&fetch_bob_1);

    h.backend.set_server_rate_limit_until(2);
    fetch_bob_1.reply(Ok(build_429_response(2)));
    assert!(
        bob_handle.await.expect("Bob join").is_err(),
        "429 should fail Bob set_context"
    );
    wait_for_condition("provider enters Error after 429", || {
        h.provider.status() == ProviderStatus::Error
    })
    .await
    .expect("Error status after 429");
    h.record_complete_429();

    // Advance virtual clock 2s: retry timer launches StartFetch while status STAYS Error!
    tokio::time::advance(Duration::from_secs(1)).await;
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    h.record_advance_time();

    tokio::time::advance(Duration::from_secs(1)).await;
    h.record_advance_time();

    let fetch_bob_2 = recv_fetch(&mut h.req_rx).await.expect("Bob retry fetch");
    assert_eq!(fetch_bob_2.ctx, "Bob");
    assert_eq!(fetch_bob_2.sent_at_secs, 2);
    assert_eq!(h.provider.status(), ProviderStatus::Error);
    assert!(!h.backend.saw_early_fetch());
    h.record_start_fetch(&fetch_bob_2);

    fetch_bob_2.reply(Ok(build_ok_response("Bob", 2)));
    wait_for_condition("Bob recovers Ready", || {
        h.provider.status() == ProviderStatus::Ready
    })
    .await
    .expect("Ready after retry");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Bob".to_owned(), 2)
    );
    h.record_complete_ok("Bob");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_plain_429_retry_after_identity_switch_stays_error_until_200",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_plain_429_retry_after_same_identity_stays_stale_until_200() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Same-identity SetContext(Alice, pro) -> 429 Retry-After: 2s -> Stale (keeps Alice@1).
    let api_pro = Arc::clone(&h.api);
    let alice_pro = EvaluationContext::new()
        .with_targeting_key("Alice")
        .with("tier", "pro");
    let pro_handle =
        tasks::spawn(async move { api_pro.set_context(alice_pro).await }).expect("spawn Alice pro");
    let fetch_1 = recv_fetch(&mut h.req_rx).await.expect("Alice pro fetch 1");
    assert_eq!(fetch_1.ctx, "Alice");
    h.record_set_context("Alice", h.provider.status(), None);
    h.record_start_fetch(&fetch_1);

    h.backend.set_server_rate_limit_until(2);
    fetch_1.reply(Ok(build_429_response(2)));
    assert!(
        pro_handle.await.expect("pro join").is_err(),
        "429 should fail same-identity set_context"
    );
    wait_for_condition("provider enters Stale after 429", || {
        h.provider.status() == ProviderStatus::Stale
    })
    .await
    .expect("Stale status after 429");
    h.record_complete_429();

    // Advance virtual clock 2s: retry timer launches StartFetch while status STAYS Stale!
    tokio::time::advance(Duration::from_secs(1)).await;
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    h.record_advance_time();

    tokio::time::advance(Duration::from_secs(1)).await;
    h.record_advance_time();

    let fetch_2 = recv_fetch(&mut h.req_rx).await.expect("Alice retry fetch");
    assert_eq!(fetch_2.ctx, "Alice");
    assert_eq!(fetch_2.sent_at_secs, 2);
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    assert!(!h.backend.saw_early_fetch());
    h.record_start_fetch(&fetch_2);

    fetch_2.reply(Ok(build_ok_response("Alice", 2)));
    wait_for_condition("Alice recovers Ready", || {
        h.provider.status() == ProviderStatus::Ready
    })
    .await
    .expect("Ready after retry");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 2)
    );
    h.record_complete_ok("Alice");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_plain_429_retry_after_same_identity_stays_stale_until_200",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_resume_refresh_429_retry_stays_stale_until_200() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Converge to Bob@2 first (target_epoch > 1), then Pause -> Resume -> refresh -> 429!
    let api_bob = Arc::clone(&h.api);
    let bob_handle =
        tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await }).expect("spawn Bob");
    let fetch_bob = recv_fetch(&mut h.req_rx).await.expect("Bob fetch");
    h.record_set_context("Bob", h.provider.status(), None);
    h.record_start_fetch(&fetch_bob);
    fetch_bob.reply(Ok(build_ok_response("Bob", 2)));
    bob_handle
        .await
        .expect("Bob join")
        .expect("set_context(Bob) succeeds");
    h.record_complete_ok("Bob");

    h.provider.pause();
    yield_ticks(12).await;
    h.record_pause();

    h.provider.resume();
    let fetch_refresh = recv_fetch(&mut h.req_rx).await.expect("refresh fetch");
    h.record_resume();
    h.record_start_fetch(&fetch_refresh);

    h.backend.set_server_rate_limit_until(2);
    fetch_refresh.reply(Ok(build_429_response(2)));
    wait_for_condition("Stale after refresh 429", || {
        h.provider.status() == ProviderStatus::Stale
    })
    .await
    .expect("Stale after refresh 429");
    h.record_complete_429();

    tokio::time::advance(Duration::from_secs(1)).await;
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    h.record_advance_time();

    tokio::time::advance(Duration::from_secs(1)).await;
    h.record_advance_time();

    let fetch_retry = recv_fetch(&mut h.req_rx).await.expect("retry fetch");
    assert_eq!(fetch_retry.sent_at_secs, 2);
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    h.record_start_fetch(&fetch_retry);

    fetch_retry.reply(Ok(build_ok_response_with_refresh("Bob", 2, 2)));
    wait_for_condition("Ready after refresh retry", || {
        h.provider.status() == ProviderStatus::Ready && observed_refresh_seq(&h.client) == 2
    })
    .await
    .expect("Ready after refresh retry");
    h.record_complete_ok("Bob");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_resume_refresh_429_retry_stays_stale_until_200",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_resume_refresh_429_then_pause_resume_stays_stale() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Converge to Bob@2 -> Pause -> Resume -> refresh -> 429 (Stale, reconciliation Idle)
    // -> Pause -> Resume MUST stay Stale (NOT Reconciling!), then retry after Retry-After.
    let api_bob = Arc::clone(&h.api);
    let bob_handle =
        tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await }).expect("spawn Bob");
    let fetch_bob = recv_fetch(&mut h.req_rx).await.expect("Bob fetch");
    h.record_set_context("Bob", h.provider.status(), None);
    h.record_start_fetch(&fetch_bob);
    fetch_bob.reply(Ok(build_ok_response("Bob", 2)));
    bob_handle
        .await
        .expect("Bob join")
        .expect("set_context(Bob) succeeds");
    h.record_complete_ok("Bob");

    h.provider.pause();
    yield_ticks(12).await;
    h.record_pause();

    h.provider.resume();
    let fetch_refresh = recv_fetch(&mut h.req_rx).await.expect("refresh fetch");
    h.record_resume();
    h.record_start_fetch(&fetch_refresh);

    h.backend.set_server_rate_limit_until(2);
    fetch_refresh.reply(Ok(build_429_response(2)));
    wait_for_condition("Stale after refresh 429", || {
        h.provider.status() == ProviderStatus::Stale
    })
    .await
    .expect("Stale after refresh 429");
    h.record_complete_429();

    // Second Pause -> Resume while Retry-After is active: stays Stale, NO fetch!
    h.provider.pause();
    yield_ticks(12).await;
    h.record_pause();

    h.provider.resume();
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    h.record_resume();

    tokio::time::advance(Duration::from_secs(1)).await;
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    h.record_advance_time();

    tokio::time::advance(Duration::from_secs(1)).await;
    h.record_advance_time();

    let fetch_retry = recv_fetch(&mut h.req_rx).await.expect("retry fetch");
    assert_eq!(fetch_retry.sent_at_secs, 2);
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    h.record_start_fetch(&fetch_retry);

    fetch_retry.reply(Ok(build_ok_response_with_refresh("Bob", 2, 2)));
    wait_for_condition("Ready after second resume retry", || {
        h.provider.status() == ProviderStatus::Ready && observed_refresh_seq(&h.client) == 2
    })
    .await
    .expect("Ready after second resume retry");
    h.record_complete_ok("Bob");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_resume_refresh_429_then_pause_resume_stays_stale",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_repeated_pause_during_reconcile_429_settles_stale() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Ready(Alice,1) -> SetContext(Alice, pro) -> 429 (Stale) -> Pause (Stale)
    // -> Resume (Reconciling) -> Pause (settles back to Stale!) -> Resume -> 200 OK.
    let api_pro = Arc::clone(&h.api);
    let alice_pro = EvaluationContext::new()
        .with_targeting_key("Alice")
        .with("tier", "pro");
    let pro_handle =
        tasks::spawn(async move { api_pro.set_context(alice_pro).await }).expect("spawn Alice pro");
    let fetch_1 = recv_fetch(&mut h.req_rx).await.expect("Alice pro fetch 1");
    h.record_set_context("Alice", h.provider.status(), None);
    h.record_start_fetch(&fetch_1);

    h.backend.set_server_rate_limit_until(2);
    fetch_1.reply(Ok(build_429_response(2)));
    assert!(pro_handle.await.expect("pro join").is_err());
    wait_for_condition("Stale after 429", || {
        h.provider.status() == ProviderStatus::Stale
    })
    .await
    .expect("Stale after 429");
    h.record_complete_429();

    h.provider.pause();
    yield_ticks(12).await;
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    h.record_pause();

    h.provider.resume();
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_resume();

    // Second Pause while reconciliation is Pending with live snapshot settles to Stale.
    h.provider.pause();
    yield_ticks(12).await;
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    h.record_pause();

    h.provider.resume();
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_resume();

    tokio::time::advance(Duration::from_secs(1)).await;
    yield_ticks(12).await;
    h.record_advance_time();

    tokio::time::advance(Duration::from_secs(1)).await;
    h.record_advance_time();

    let fetch_2 = recv_fetch(&mut h.req_rx).await.expect("Alice retry fetch");
    assert_eq!(fetch_2.sent_at_secs, 2);
    h.record_start_fetch(&fetch_2);

    fetch_2.reply(Ok(build_ok_response("Alice", 2)));
    wait_for_condition("Ready after retry", || {
        h.provider.status() == ProviderStatus::Ready
    })
    .await
    .expect("Ready after retry");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 2)
    );
    h.record_complete_ok("Alice");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_repeated_pause_during_reconcile_429_settles_stale",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_repeated_pause_during_identity_switch_429_settles_not_ready() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Ready(Alice,1) -> SetContext(Bob) -> 429 (Error, cleared) -> Pause (Error)
    // -> Resume (Reconciling) -> Pause (settles to NotReady!) -> Resume -> 200 OK.
    let api_bob = Arc::clone(&h.api);
    let bob_handle =
        tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await }).expect("spawn Bob");
    let fetch_1 = recv_fetch(&mut h.req_rx).await.expect("Bob fetch 1");
    h.record_set_context("Bob", h.provider.status(), None);
    h.record_start_fetch(&fetch_1);

    h.backend.set_server_rate_limit_until(2);
    fetch_1.reply(Ok(build_429_response(2)));
    assert!(bob_handle.await.expect("Bob join").is_err());
    wait_for_condition("Error after 429", || {
        h.provider.status() == ProviderStatus::Error
    })
    .await
    .expect("Error after 429");
    h.record_complete_429();

    h.provider.pause();
    yield_ticks(12).await;
    assert_eq!(h.provider.status(), ProviderStatus::Error);
    h.record_pause();

    h.provider.resume();
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_resume();

    // Second Pause while reconciliation is Pending with cleared snapshot settles to NotReady.
    h.provider.pause();
    yield_ticks(12).await;
    assert_eq!(h.provider.status(), ProviderStatus::NotReady);
    h.record_pause();

    h.provider.resume();
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_resume();

    tokio::time::advance(Duration::from_secs(1)).await;
    yield_ticks(12).await;
    h.record_advance_time();

    tokio::time::advance(Duration::from_secs(1)).await;
    h.record_advance_time();

    let fetch_2 = recv_fetch(&mut h.req_rx).await.expect("Bob retry fetch");
    assert_eq!(fetch_2.sent_at_secs, 2);
    h.record_start_fetch(&fetch_2);

    fetch_2.reply(Ok(build_ok_response("Bob", 2)));
    wait_for_condition("Ready after retry", || {
        h.provider.status() == ProviderStatus::Ready
    })
    .await
    .expect("Ready after retry");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Bob".to_owned(), 2)
    );
    h.record_complete_ok("Bob");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_repeated_pause_during_identity_switch_429_settles_not_ready",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_set_context_during_stale_retry_fetch_stays_stale_through_dropped_200() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Ready(Alice,1) -> SetContext(Alice, pro) -> 429 (Stale) -> AdvanceTime x2
    // -> StartFetch (retry, Stale, Running) -> SetContext(Alice, enterprise)
    // (Running -> RunningDirty, stays Stale!) -> stale Alice@2 200 OK dropped
    // (stays Stale!) -> catch-up Alice@3 StartFetch (stays Stale!) -> Ready(Alice, 3).
    let api_pro = Arc::clone(&h.api);
    let alice_pro = EvaluationContext::new()
        .with_targeting_key("Alice")
        .with("tier", "pro");
    let pro_handle =
        tasks::spawn(async move { api_pro.set_context(alice_pro).await }).expect("spawn Alice pro");
    let fetch_1 = recv_fetch(&mut h.req_rx).await.expect("Alice pro fetch 1");
    h.record_set_context("Alice", h.provider.status(), None);
    h.record_start_fetch(&fetch_1);

    h.backend.set_server_rate_limit_until(2);
    fetch_1.reply(Ok(build_429_response(2)));
    assert!(pro_handle.await.expect("pro join").is_err());
    wait_for_condition("Stale after 429", || {
        h.provider.status() == ProviderStatus::Stale
    })
    .await
    .expect("Stale after 429");
    h.record_complete_429();

    tokio::time::advance(Duration::from_secs(1)).await;
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    h.record_advance_time();

    tokio::time::advance(Duration::from_secs(1)).await;
    h.record_advance_time();

    let fetch_2 = recv_fetch(&mut h.req_rx).await.expect("Alice retry fetch");
    assert_eq!(fetch_2.sent_at_secs, 2);
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    h.record_start_fetch(&fetch_2);

    // Supersede with Alice(enterprise) while the Stale retry fetch is Running!
    let api_ent = Arc::clone(&h.api);
    let alice_ent = EvaluationContext::new()
        .with_targeting_key("Alice")
        .with("tier", "enterprise");
    let ent_handle = tasks::spawn(async move { api_ent.set_context(alice_ent).await })
        .expect("spawn Alice enterprise");
    yield_ticks(16).await;
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 1)
    );
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    // Deliver stale Alice@2 200 OK: MUST be dropped AND status stays Stale!
    fetch_2.reply(Ok(build_ok_response("Alice", 2)));
    let fetch_3 = recv_fetch(&mut h.req_rx)
        .await
        .expect("fresh Alice@3 fetch");
    assert_eq!(fetch_3.ctx, "Alice");
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 1)
    );
    h.record_complete_ok("Alice");
    h.record_start_fetch(&fetch_3);

    fetch_3.reply(Ok(build_ok_response("Alice", 3)));
    ent_handle
        .await
        .expect("ent join")
        .expect("set_context(Alice, enterprise) succeeds");
    assert_eq!(h.provider.status(), ProviderStatus::Ready);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 3)
    );
    h.record_complete_ok("Alice");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_set_context_during_stale_retry_fetch_stays_stale_through_dropped_200",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_queued_set_context_same_identity_then_pause_keeps_reconciling_until_complete() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Ready(Alice,1) -> SetContext(Alice, pro) -> StartFetch -> SetContext(Alice, enterprise)
    // (queued in StaticOpenFeature while owner stays Running) -> Pause (stays Reconciling!)
    // -> stale Alice@2 200 OK completes while paused (catches up & settles to Stale!)
    // -> Resume (Reconciling) -> Alice@3 200 OK -> Ready(Alice, 3).
    let api_pro = Arc::clone(&h.api);
    let pro_handle = tasks::spawn(async move {
        api_pro
            .set_context(
                EvaluationContext::new()
                    .with_targeting_key("Alice")
                    .with("tier", "pro"),
            )
            .await
    })
    .expect("spawn Alice pro");
    let fetch_2 = recv_fetch(&mut h.req_rx).await.expect("Alice@2 fetch");
    h.record_set_context("Alice", h.provider.status(), None);
    h.record_start_fetch(&fetch_2);

    let api_ent = Arc::clone(&h.api);
    let ent_handle = tasks::spawn(async move {
        api_ent
            .set_context(
                EvaluationContext::new()
                    .with_targeting_key("Alice")
                    .with("tier", "enterprise"),
            )
            .await
    })
    .expect("spawn Alice enterprise");
    yield_ticks(16).await;
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    // Pause while Alice@2 is still in flight: owner is Running (not Pending/RunningDirty),
    // so status stays Reconciling until Alice@2 completes!
    h.provider.pause();
    yield_ticks(12).await;
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_pause();

    // Deliver stale Alice@2 200 OK while paused: dropped, registry catches up Alice@3
    // under paused state and settles to Stale (preserving Alice@1 snapshot).
    fetch_2.reply(Ok(build_ok_response("Alice", 2)));
    pro_handle.await.expect("pro join").expect("pro settles ok");
    ent_handle
        .await
        .expect("ent join")
        .expect("ent settles paused ok");
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 1)
    );
    h.record_complete_ok("Alice");

    h.provider.resume();
    let fetch_3 = recv_fetch(&mut h.req_rx).await.expect("resumed Alice@3");
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_resume();
    h.record_start_fetch(&fetch_3);

    fetch_3.reply(Ok(build_ok_response("Alice", 3)));
    wait_for_condition("Ready Alice@3", || {
        h.provider.status() == ProviderStatus::Ready
    })
    .await
    .expect("Ready Alice@3");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 3)
    );
    h.record_complete_ok("Alice");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_queued_set_context_same_identity_then_pause_keeps_reconciling_until_complete",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_queued_set_context_identity_switch_then_pause_keeps_reconciling_until_complete() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Ready(Alice,1) -> SetContext(Bob) -> StartFetch -> SetContext(Alice) (queued in registry,
    // snapshot cleared) -> Pause (stays Reconciling!) -> stale Bob@2 200 OK arrives while paused
    // (catches up & settles to NotReady!) -> Resume (Reconciling) -> Alice@3 200 OK -> Ready.
    let api_bob = Arc::clone(&h.api);
    let bob_handle =
        tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await }).expect("spawn Bob");
    let fetch_bob = recv_fetch(&mut h.req_rx).await.expect("Bob@2 fetch");
    h.record_set_context("Bob", h.provider.status(), None);
    h.record_start_fetch(&fetch_bob);

    let api_alice = Arc::clone(&h.api);
    let alice_handle = tasks::spawn(async move { api_alice.set_context(user_ctx("Alice")).await })
        .expect("spawn Alice3");
    yield_ticks(16).await;
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    h.provider.pause();
    yield_ticks(12).await;
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_pause();

    fetch_bob.reply(Ok(build_ok_response("Bob", 2)));
    bob_handle.await.expect("bob join").expect("bob settles ok");
    alice_handle
        .await
        .expect("alice join")
        .expect("alice settles paused ok");
    assert_eq!(h.provider.status(), ProviderStatus::NotReady);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    h.record_complete_ok("Alice");

    h.provider.resume();
    let fetch_alice_3 = recv_fetch(&mut h.req_rx).await.expect("resumed Alice@3");
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_resume();
    h.record_start_fetch(&fetch_alice_3);

    fetch_alice_3.reply(Ok(build_ok_response("Alice", 3)));
    wait_for_condition("Ready Alice@3", || {
        h.provider.status() == ProviderStatus::Ready
    })
    .await
    .expect("Ready Alice@3");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 3)
    );
    h.record_complete_ok("Alice");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_queued_set_context_identity_switch_then_pause_keeps_reconciling_until_complete",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_pause_during_active_reconcile_then_queued_set_context_keeps_reconciling() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Ready(Alice,1) -> SetContext(Alice, pro) -> StartFetch -> Pause (stays Reconciling)
    // -> SetContext(Alice, enterprise) (queued in registry while paused, stays Reconciling!)
    // -> stale Alice@2 200 OK settles to Stale -> Resume -> Ready(Alice, 3).
    let api_pro = Arc::clone(&h.api);
    let pro_handle = tasks::spawn(async move {
        api_pro
            .set_context(
                EvaluationContext::new()
                    .with_targeting_key("Alice")
                    .with("tier", "pro"),
            )
            .await
    })
    .expect("spawn Alice pro");
    let fetch_2 = recv_fetch(&mut h.req_rx).await.expect("Alice@2 fetch");
    h.record_set_context("Alice", h.provider.status(), None);
    h.record_start_fetch(&fetch_2);

    h.provider.pause();
    yield_ticks(12).await;
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_pause();

    let api_ent = Arc::clone(&h.api);
    let ent_handle = tasks::spawn(async move {
        api_ent
            .set_context(
                EvaluationContext::new()
                    .with_targeting_key("Alice")
                    .with("tier", "enterprise"),
            )
            .await
    })
    .expect("spawn Alice enterprise");
    yield_ticks(16).await;
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    fetch_2.reply(Ok(build_ok_response("Alice", 2)));
    pro_handle.await.expect("pro join").expect("pro settles ok");
    ent_handle
        .await
        .expect("ent join")
        .expect("ent settles paused ok");
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    h.record_complete_ok("Alice");

    h.provider.resume();
    let fetch_3 = recv_fetch(&mut h.req_rx).await.expect("resumed Alice@3");
    h.record_resume();
    h.record_start_fetch(&fetch_3);

    fetch_3.reply(Ok(build_ok_response("Alice", 3)));
    wait_for_condition("Ready Alice@3", || {
        h.provider.status() == ProviderStatus::Ready
    })
    .await
    .expect("Ready Alice@3");
    h.record_complete_ok("Alice");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_pause_during_active_reconcile_then_queued_set_context_keeps_reconciling",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_init_superseded_then_429_catches_up_to_reconciling_under_retry_after() {
    let mut h = ConformanceHarness::start_uninitialized(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("start uninitialized");

    let api_init = Arc::clone(&h.api);
    let provider_init = Arc::clone(&h.provider);
    let init_handle =
        tasks::spawn(async move { api_init.set_provider_and_wait(provider_init).await })
            .expect("spawn init");
    let fetch_alice_1 = recv_fetch(&mut h.req_rx).await.expect("Alice@1 fetch");
    h.record_start_fetch(&fetch_alice_1);

    // Supersede init with Bob while Alice@1 is in flight.
    let api_bob = Arc::clone(&h.api);
    let bob_handle =
        tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await }).expect("spawn Bob");
    yield_ticks(16).await;
    assert_eq!(h.provider.status(), ProviderStatus::NotReady);
    h.record_set_context(
        "Bob",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    // Alice@1 fails with 429 Retry-After: 2s -> registry catch-up dispatches Bob under
    // Retry-After and emits Reconciling!
    h.backend.set_server_rate_limit_until(2);
    fetch_alice_1.reply(Ok(build_429_response(2)));
    let _ = init_handle.await.expect("init join");
    wait_for_condition("catch-up emits Reconciling under Retry-After", || {
        h.provider.status() == ProviderStatus::Reconciling
    })
    .await
    .expect("Reconciling after superseded init 429");
    assert!(h.req_rx.try_recv().is_err());
    h.record_complete_429();

    tokio::time::advance(Duration::from_secs(1)).await;
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    h.record_advance_time();

    tokio::time::advance(Duration::from_secs(1)).await;
    h.record_advance_time();

    let fetch_bob_2 = recv_fetch(&mut h.req_rx).await.expect("Bob@2 retry fetch");
    assert_eq!(fetch_bob_2.ctx, "Bob");
    assert_eq!(fetch_bob_2.sent_at_secs, 2);
    assert!(!h.backend.saw_early_fetch());
    h.record_start_fetch(&fetch_bob_2);

    fetch_bob_2.reply(Ok(build_ok_response("Bob", 2)));
    bob_handle
        .await
        .expect("Bob join")
        .expect("Bob converges ok");
    wait_for_condition("Bob reaches Ready", || {
        h.provider.status() == ProviderStatus::Ready
    })
    .await
    .expect("Ready after Bob@2 200 OK");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Bob".to_owned(), 2)
    );
    h.record_complete_ok("Bob");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_init_superseded_then_429_catches_up_to_reconciling_under_retry_after",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_refresh_in_flight_set_context_pause_resume_drops_stale_200() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Ready(Alice,1) -> Pause -> Resume -> background refresh StartFetch (registry idle,
    // reconciliation=Idle) -> SetContext(Alice, pro) (Idle -> RunningDirty, Reconciling!)
    // -> Pause (RunningDirty settles to Stale!) -> Resume (stays Stale on RunningDirty!)
    // -> dropped stale Alice@1 200 OK (stays Stale) -> catch-up Alice@2 -> Ready(Alice, 2).
    h.provider.pause();
    yield_ticks(12).await;
    h.record_pause();

    h.provider.resume();
    let fetch_refresh = recv_fetch(&mut h.req_rx).await.expect("refresh fetch");
    h.record_resume();
    h.record_start_fetch(&fetch_refresh);

    let api_pro = Arc::clone(&h.api);
    let pro_handle = tasks::spawn(async move {
        api_pro
            .set_context(
                EvaluationContext::new()
                    .with_targeting_key("Alice")
                    .with("tier", "pro"),
            )
            .await
    })
    .expect("spawn Alice pro");
    wait_for_condition("SetContext during refresh emits Reconciling", || {
        h.provider.status() == ProviderStatus::Reconciling
    })
    .await
    .expect("Reconciling during refresh");
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    // Pause settles RunningDirty -> Stale and wakes pro_handle!
    h.provider.pause();
    pro_handle
        .await
        .expect("pro join")
        .expect("pro settles paused");
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    h.record_pause();

    // Resume while refresh is still in flight (RunningDirty): stays Stale, no extra fetch!
    h.provider.resume();
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    h.record_resume();

    // Dropped stale refresh 200 OK keeps Stale and launches catch-up Alice@2.
    fetch_refresh.reply(Ok(build_ok_response_with_refresh("Alice", 1, 2)));
    let fetch_2 = recv_fetch(&mut h.req_rx).await.expect("catch-up Alice@2");
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 1)
    );
    h.record_complete_ok("Alice");
    h.record_start_fetch(&fetch_2);

    fetch_2.reply(Ok(build_ok_response("Alice", 2)));
    wait_for_condition("Ready Alice@2", || {
        h.provider.status() == ProviderStatus::Ready
    })
    .await
    .expect("Ready Alice@2");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 2)
    );
    h.record_complete_ok("Alice");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_refresh_in_flight_set_context_pause_resume_drops_stale_200",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_retry_fetch_pause_set_context_resume_drops_stale_200() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Ready(Alice,1) -> SetContext(Alice, pro) -> 429 (Stale) -> AdvanceTime x2
    // -> retry StartFetch (registry idle, Running, Stale) -> Pause (stays Stale)
    // -> SetContext(Alice, enterprise) (Running -> RunningDirty, stays Stale)
    // -> Resume (stays Stale) -> dropped stale Alice@2 200 OK -> catch-up Alice@3 -> Ready.
    let api_pro = Arc::clone(&h.api);
    let pro_handle = tasks::spawn(async move {
        api_pro
            .set_context(
                EvaluationContext::new()
                    .with_targeting_key("Alice")
                    .with("tier", "pro"),
            )
            .await
    })
    .expect("spawn Alice pro");
    let fetch_1 = recv_fetch(&mut h.req_rx).await.expect("Alice pro fetch 1");
    h.record_set_context("Alice", h.provider.status(), None);
    h.record_start_fetch(&fetch_1);

    h.backend.set_server_rate_limit_until(2);
    fetch_1.reply(Ok(build_429_response(2)));
    assert!(pro_handle.await.expect("pro join").is_err());
    wait_for_condition("Stale after 429", || {
        h.provider.status() == ProviderStatus::Stale
    })
    .await
    .expect("Stale after 429");
    h.record_complete_429();

    tokio::time::advance(Duration::from_secs(1)).await;
    yield_ticks(12).await;
    h.record_advance_time();

    tokio::time::advance(Duration::from_secs(1)).await;
    h.record_advance_time();

    let fetch_2 = recv_fetch(&mut h.req_rx).await.expect("retry fetch");
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    h.record_start_fetch(&fetch_2);

    h.provider.pause();
    yield_ticks(12).await;
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    h.record_pause();

    // Registry is idle + paused while retry fetch is Running -> enters RunningDirty & settles Stale.
    h.api
        .set_context(
            EvaluationContext::new()
                .with_targeting_key("Alice")
                .with("tier", "enterprise"),
        )
        .await
        .expect("paused set_context during retry fetch");
    yield_ticks(12).await;
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    h.provider.resume();
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    h.record_resume();

    fetch_2.reply(Ok(build_ok_response("Alice", 2)));
    let fetch_3 = recv_fetch(&mut h.req_rx).await.expect("catch-up Alice@3");
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    h.record_complete_ok("Alice");
    h.record_start_fetch(&fetch_3);

    fetch_3.reply(Ok(build_ok_response("Alice", 3)));
    wait_for_condition("Ready Alice@3", || {
        h.provider.status() == ProviderStatus::Ready
    })
    .await
    .expect("Ready Alice@3");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 3)
    );
    h.record_complete_ok("Alice");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_retry_fetch_pause_set_context_resume_drops_stale_200",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_refresh_running_dirty_429_settles_stale_and_releases_waiters() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Astra P1a: background refresh -> SetContext(Alice, pro) (owner RunningDirty,
    // owner_epoch == target_epoch, no queued registry pass) -> refresh 429 settles Stale
    // and releases pro_handle with Err, immediately pinned by SetContext(Bob) entering
    // Reconciling under Retry-After before converging to Ready(Bob, 3) at t=2.
    h.provider.pause();
    yield_ticks(12).await;
    h.record_pause();

    h.provider.resume();
    let fetch_refresh = recv_fetch(&mut h.req_rx).await.expect("refresh fetch");
    h.record_resume();
    h.record_start_fetch(&fetch_refresh);

    let api_pro = Arc::clone(&h.api);
    let pro_handle = tasks::spawn(async move {
        api_pro
            .set_context(
                EvaluationContext::new()
                    .with_targeting_key("Alice")
                    .with("tier", "pro"),
            )
            .await
    })
    .expect("spawn Alice pro");
    wait_for_condition("Reconciling during refresh", || {
        h.provider.status() == ProviderStatus::Reconciling
    })
    .await
    .expect("Reconciling during refresh");
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    h.backend.set_server_rate_limit_until(2);
    fetch_refresh.reply(Ok(build_429_response(2)));
    assert!(
        pro_handle.await.expect("pro join").is_err(),
        "429 should release pro_handle with error"
    );
    wait_for_condition("Stale after RunningDirty 429", || {
        h.provider.status() == ProviderStatus::Stale
    })
    .await
    .expect("Stale after RunningDirty 429");
    h.record_complete_429();

    // Immediately issue SetContext(Bob): because RunningDirty 429 released waiters
    // (`registry_busy' = FALSE`), Bob runs immediately on the owner and transitions to
    // Reconciling with cleared snapshot under Retry-After (pinning Astra P1a in-trace!).
    let api_bob = Arc::clone(&h.api);
    let bob_handle =
        tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await }).expect("spawn Bob");
    wait_for_condition("Bob reaches Reconciling after RunningDirty 429", || {
        h.provider.status() == ProviderStatus::Reconciling
    })
    .await
    .expect("Bob Reconciling");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    assert!(h.req_rx.try_recv().is_err());
    h.record_set_context(
        "Bob",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    tokio::time::advance(Duration::from_secs(1)).await;
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    h.record_advance_time();

    tokio::time::advance(Duration::from_secs(1)).await;
    h.record_advance_time();

    let fetch_3 = recv_fetch(&mut h.req_rx).await.expect("Bob@3 retry");
    assert_eq!(fetch_3.ctx, "Bob");
    assert_eq!(fetch_3.sent_at_secs, 2);
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_start_fetch(&fetch_3);

    fetch_3.reply(Ok(build_ok_response("Bob", 3)));
    bob_handle.await.expect("Bob join").expect("Bob converges");
    assert_eq!(h.provider.status(), ProviderStatus::Ready);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Bob".to_owned(), 3)
    );
    h.record_complete_ok("Bob");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_refresh_running_dirty_429_settles_stale_and_releases_waiters",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_retry_after_queued_set_context_fetches_owner_context_first() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Astra P1b: background refresh hits 429 (registry idle) -> SetContext(Bob) (delivered
    // to owner under Retry-After, owner_ctx=Bob, registry_busy=true) -> queued SetContext(Alice)
    // -> AdvanceTime x2 -> owner fetches Bob (providers/client.rs:2916) -> dropped Bob 200 OK
    // -> catch-up fetches Alice -> Ready(Alice, 3).
    h.provider.pause();
    yield_ticks(12).await;
    h.record_pause();

    h.provider.resume();
    let fetch_refresh = recv_fetch(&mut h.req_rx).await.expect("refresh fetch");
    h.record_resume();
    h.record_start_fetch(&fetch_refresh);

    h.backend.set_server_rate_limit_until(2);
    fetch_refresh.reply(Ok(build_429_response(2)));
    wait_for_condition("Stale after refresh 429", || {
        h.provider.status() == ProviderStatus::Stale
    })
    .await
    .expect("Stale after refresh 429");
    h.record_complete_429();

    let api_bob = Arc::clone(&h.api);
    let bob_handle =
        tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await }).expect("spawn Bob");
    wait_for_condition("Bob sets Reconciling under Retry-After", || {
        h.provider.status() == ProviderStatus::Reconciling
    })
    .await
    .expect("Reconciling for Bob");
    assert!(h.req_rx.try_recv().is_err());
    h.record_set_context(
        "Bob",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    let api_alice = Arc::clone(&h.api);
    let alice_handle = tasks::spawn(async move { api_alice.set_context(user_ctx("Alice")).await })
        .expect("spawn queued Alice");
    yield_ticks(16).await;
    assert!(h.req_rx.try_recv().is_err());
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    tokio::time::advance(Duration::from_secs(1)).await;
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    h.record_advance_time();

    tokio::time::advance(Duration::from_secs(1)).await;
    h.record_advance_time();

    // At Retry-After expiry, owner fetches its applied context (Bob), NOT queued Alice!
    let fetch_bob = recv_fetch(&mut h.req_rx).await.expect("owner Bob fetch");
    assert_eq!(fetch_bob.ctx, "Bob");
    assert_eq!(fetch_bob.sent_at_secs, 2);
    h.record_start_fetch(&fetch_bob);

    fetch_bob.reply(Ok(build_ok_response("Bob", 2)));
    let fetch_alice = recv_fetch(&mut h.req_rx).await.expect("catch-up Alice@3");
    assert_eq!(fetch_alice.ctx, "Alice");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    h.record_complete_ok("Alice");
    h.record_start_fetch(&fetch_alice);

    fetch_alice.reply(Ok(build_ok_response("Alice", 3)));
    bob_handle.await.expect("Bob join").expect("Bob settles");
    alice_handle
        .await
        .expect("Alice join")
        .expect("Alice converges");
    assert_eq!(h.provider.status(), ProviderStatus::Ready);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 3)
    );
    h.record_complete_ok("Alice");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_retry_after_queued_set_context_fetches_owner_context_first",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_init_superseded_429_retry_then_queued_set_context_and_pause_stays_reconciling() {
    let mut h = ConformanceHarness::start_uninitialized(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("start uninitialized");

    // Fable B1: Init Alice@1 in flight -> SetContext(Bob) -> 429 (registry catch-up keeps
    // registry_busy=true) -> AdvanceTime x2 -> retry StartFetch(Bob@2) -> queued
    // SetContext(Alice) -> Pause (stays Reconciling!) -> Bob@2 200 OK settles NotReady.
    let api_init = Arc::clone(&h.api);
    let provider_init = Arc::clone(&h.provider);
    let init_handle =
        tasks::spawn(async move { api_init.set_provider_and_wait(provider_init).await })
            .expect("spawn init");
    let fetch_alice_1 = recv_fetch(&mut h.req_rx).await.expect("Alice@1 fetch");
    h.record_start_fetch(&fetch_alice_1);

    let api_bob = Arc::clone(&h.api);
    let bob_handle =
        tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await }).expect("spawn Bob");
    yield_ticks(16).await;
    h.record_set_context(
        "Bob",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    h.backend.set_server_rate_limit_until(2);
    fetch_alice_1.reply(Ok(build_429_response(2)));
    let _ = init_handle.await.expect("init join");
    wait_for_condition("Reconciling after superseded init 429", || {
        h.provider.status() == ProviderStatus::Reconciling
    })
    .await
    .expect("Reconciling");
    h.record_complete_429();

    tokio::time::advance(Duration::from_secs(1)).await;
    yield_ticks(12).await;
    h.record_advance_time();

    tokio::time::advance(Duration::from_secs(1)).await;
    h.record_advance_time();

    let fetch_bob_2 = recv_fetch(&mut h.req_rx).await.expect("Bob@2 retry");
    assert_eq!(fetch_bob_2.ctx, "Bob");
    h.record_start_fetch(&fetch_bob_2);

    let api_alice = Arc::clone(&h.api);
    let alice_handle = tasks::spawn(async move { api_alice.set_context(user_ctx("Alice")).await })
        .expect("spawn queued Alice");
    yield_ticks(16).await;
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    // Pause while Bob@2 is in flight and Alice@3 is queued: stays Reconciling!
    h.provider.pause();
    yield_ticks(12).await;
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_pause();

    fetch_bob_2.reply(Ok(build_ok_response("Bob", 2)));
    bob_handle.await.expect("Bob join").expect("Bob settles");
    alice_handle
        .await
        .expect("Alice join")
        .expect("Alice settles paused");
    assert_eq!(h.provider.status(), ProviderStatus::NotReady);
    h.record_complete_ok("Alice");

    h.provider.resume();
    let fetch_alice_3 = recv_fetch(&mut h.req_rx).await.expect("resumed Alice@3");
    h.record_resume();
    h.record_start_fetch(&fetch_alice_3);

    fetch_alice_3.reply(Ok(build_ok_response("Alice", 3)));
    wait_for_condition("Ready Alice@3", || {
        h.provider.status() == ProviderStatus::Ready
    })
    .await
    .expect("Ready Alice@3");
    h.record_complete_ok("Alice");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_init_superseded_429_retry_then_queued_set_context_and_pause_stays_reconciling",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_paused_queued_identity_switch_429_settles_not_ready() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Fable B2: Ready(Alice@1) -> SetContext(Alice, pro) (owner_has_snapshot=true) ->
    // StartFetch(Alice@2) -> queued SetContext(Bob) (clears published snapshot while
    // owner_has_snapshot stays true!) -> Pause (stays Reconciling) -> Alice@2 429
    // (owner emits Stale, then paused catch-up for Bob settles to NotReady!).
    let api_pro = Arc::clone(&h.api);
    let pro_handle = tasks::spawn(async move {
        api_pro
            .set_context(
                EvaluationContext::new()
                    .with_targeting_key("Alice")
                    .with("tier", "pro"),
            )
            .await
    })
    .expect("spawn Alice pro");
    let fetch_2 = recv_fetch(&mut h.req_rx).await.expect("Alice@2 fetch");
    h.record_set_context("Alice", h.provider.status(), None);
    h.record_start_fetch(&fetch_2);

    let api_bob = Arc::clone(&h.api);
    let bob_handle =
        tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await }).expect("spawn Bob");
    yield_ticks(16).await;
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    h.record_set_context(
        "Bob",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    h.provider.pause();
    yield_ticks(12).await;
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_pause();

    h.backend.set_server_rate_limit_until(2);
    fetch_2.reply(Ok(build_429_response(2)));
    pro_handle
        .await
        .expect("pro join")
        .expect("pro settles with paused catch-up");
    bob_handle
        .await
        .expect("Bob join")
        .expect("Bob settles paused");
    assert_eq!(h.provider.status(), ProviderStatus::NotReady);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    h.record_complete_429();

    h.provider.resume();
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_resume();

    tokio::time::advance(Duration::from_secs(1)).await;
    yield_ticks(12).await;
    h.record_advance_time();

    tokio::time::advance(Duration::from_secs(1)).await;
    h.record_advance_time();

    let fetch_bob_3 = recv_fetch(&mut h.req_rx).await.expect("Bob@3 retry");
    assert_eq!(fetch_bob_3.ctx, "Bob");
    h.record_start_fetch(&fetch_bob_3);

    fetch_bob_3.reply(Ok(build_ok_response("Bob", 3)));
    wait_for_condition("Ready Bob@3", || {
        h.provider.status() == ProviderStatus::Ready
    })
    .await
    .expect("Ready Bob@3");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Bob".to_owned(), 3)
    );
    h.record_complete_ok("Bob");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_paused_queued_identity_switch_429_settles_not_ready",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_refresh_running_dirty_plus_queued_identity_switch_fetches_both() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Fable B3 (identity switch): Ready(Alice@1) -> Pause -> Resume -> refresh StartFetch ->
    // SetContext(Bob) (owner RunningDirty for Bob@2) -> queued SetContext(Alice) (target Alice@3)
    // -> refresh 200 OK dropped -> owner fetches Bob@2 -> Bob@2 200 OK dropped ->
    // registry catches up Alice@3 -> Ready(Alice, 3).
    h.provider.pause();
    yield_ticks(12).await;
    h.record_pause();

    h.provider.resume();
    let fetch_refresh = recv_fetch(&mut h.req_rx).await.expect("refresh fetch");
    h.record_resume();
    h.record_start_fetch(&fetch_refresh);

    let api_bob = Arc::clone(&h.api);
    let bob_handle =
        tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await }).expect("spawn Bob");
    wait_for_condition("Reconciling for Bob during refresh", || {
        h.provider.status() == ProviderStatus::Reconciling
    })
    .await
    .expect("Reconciling for Bob");
    h.record_set_context(
        "Bob",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    let api_alice = Arc::clone(&h.api);
    let alice_handle = tasks::spawn(async move { api_alice.set_context(user_ctx("Alice")).await })
        .expect("spawn queued Alice");
    yield_ticks(16).await;
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    // Refresh completes -> owner advances RunningDirty to fetch Bob@2 (NOT Alice@3 yet!).
    fetch_refresh.reply(Ok(build_ok_response_with_refresh("Alice", 1, 2)));
    let fetch_bob = recv_fetch(&mut h.req_rx).await.expect("owner Bob@2 fetch");
    assert_eq!(fetch_bob.ctx, "Bob");
    h.record_complete_ok("Alice");
    h.record_start_fetch(&fetch_bob);

    // Bob@2 completes -> dropped (epoch 2 < target 3), registry catches up Alice@3!
    fetch_bob.reply(Ok(build_ok_response("Bob", 2)));
    let fetch_alice = recv_fetch(&mut h.req_rx).await.expect("catch-up Alice@3");
    assert_eq!(fetch_alice.ctx, "Alice");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    h.record_complete_ok("Alice");
    h.record_start_fetch(&fetch_alice);

    fetch_alice.reply(Ok(build_ok_response("Alice", 3)));
    bob_handle.await.expect("Bob join").expect("Bob settles");
    alice_handle
        .await
        .expect("Alice join")
        .expect("Alice converges");
    assert_eq!(h.provider.status(), ProviderStatus::Ready);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 3)
    );
    h.record_complete_ok("Alice");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_refresh_running_dirty_plus_queued_identity_switch_fetches_both",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_refresh_running_dirty_plus_queued_same_identity_fetches_both() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Fable B3 (same-identity variant): refresh StartFetch -> SetContext(Alice, pro)
    // (owner RunningDirty for Alice@2) -> queued SetContext(Alice, enterprise) (target Alice@3)
    // -> refresh 200 dropped -> Alice@2 fetched & dropped -> Alice@3 fetched -> Ready(Alice, 3).
    h.provider.pause();
    yield_ticks(12).await;
    h.record_pause();

    h.provider.resume();
    let fetch_refresh = recv_fetch(&mut h.req_rx).await.expect("refresh fetch");
    h.record_resume();
    h.record_start_fetch(&fetch_refresh);

    let api_pro = Arc::clone(&h.api);
    let pro_handle = tasks::spawn(async move {
        api_pro
            .set_context(
                EvaluationContext::new()
                    .with_targeting_key("Alice")
                    .with("tier", "pro"),
            )
            .await
    })
    .expect("spawn Alice pro");
    wait_for_condition("Reconciling for Alice pro", || {
        h.provider.status() == ProviderStatus::Reconciling
    })
    .await
    .expect("Reconciling");
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    let api_ent = Arc::clone(&h.api);
    let ent_handle = tasks::spawn(async move {
        api_ent
            .set_context(
                EvaluationContext::new()
                    .with_targeting_key("Alice")
                    .with("tier", "enterprise"),
            )
            .await
    })
    .expect("spawn queued Alice enterprise");
    yield_ticks(16).await;
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    assert_eq!(fetch_refresh.tier, None);
    fetch_refresh.reply(Ok(build_ok_response_with_refresh("Alice", 1, 2)));
    let fetch_2 = recv_fetch(&mut h.req_rx).await.expect("owner Alice@2");
    assert_eq!(fetch_2.ctx, "Alice");
    assert_eq!(fetch_2.tier.as_deref(), Some("pro"));
    h.record_complete_ok("Alice");
    h.record_start_fetch(&fetch_2);

    // Alice@2 completes -> dropped (epoch 2 < target 3), snapshot stays Alice@1!
    fetch_2.reply(Ok(build_ok_response("Alice", 2)));
    let fetch_3 = recv_fetch(&mut h.req_rx).await.expect("catch-up Alice@3");
    assert_eq!(fetch_3.ctx, "Alice");
    assert_eq!(fetch_3.tier.as_deref(), Some("enterprise"));
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 1)
    );
    h.record_complete_ok("Alice");
    h.record_start_fetch(&fetch_3);

    fetch_3.reply(Ok(build_ok_response("Alice", 3)));
    pro_handle.await.expect("pro join").expect("pro settles");
    ent_handle.await.expect("ent join").expect("ent converges");
    assert_eq!(h.provider.status(), ProviderStatus::Ready);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 3)
    );
    h.record_complete_ok("Alice");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_refresh_running_dirty_plus_queued_same_identity_fetches_both",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_refresh_running_dirty_pause_drains_waiter_then_paused_set_context_clears() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Fable Killer 1 (pins Pause settle setting `registry_busy' = FALSE`):
    // refresh in flight -> SetContext(Alice, pro) (RunningDirty, Reconciling) -> Pause
    // (settles Stale & drains waiter) -> paused SetContext(Bob) reaches owner immediately
    // and settles to NotReady with cleared snapshot!
    h.provider.pause();
    yield_ticks(12).await;
    h.record_pause();

    h.provider.resume();
    let fetch_refresh = recv_fetch(&mut h.req_rx).await.expect("refresh fetch");
    h.record_resume();
    h.record_start_fetch(&fetch_refresh);

    let api_pro = Arc::clone(&h.api);
    let pro_handle = tasks::spawn(async move {
        api_pro
            .set_context(
                EvaluationContext::new()
                    .with_targeting_key("Alice")
                    .with("tier", "pro"),
            )
            .await
    })
    .expect("spawn Alice pro");
    wait_for_condition("Reconciling during refresh", || {
        h.provider.status() == ProviderStatus::Reconciling
    })
    .await
    .expect("Reconciling");
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    h.provider.pause();
    pro_handle
        .await
        .expect("pro join")
        .expect("pro drained by pause");
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    h.record_pause();

    // Now registry is idle + paused -> SetContext(Bob) settles immediately to NotReady!
    h.api
        .set_context(user_ctx("Bob"))
        .await
        .expect("paused SetContext(Bob)");
    yield_ticks(12).await;
    assert_eq!(h.provider.status(), ProviderStatus::NotReady);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    h.record_set_context(
        "Bob",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    fetch_refresh.reply(Ok(build_ok_response_with_refresh("Alice", 1, 2)));
    yield_ticks(12).await;
    assert_eq!(h.provider.status(), ProviderStatus::NotReady);
    h.record_complete_ok("Bob");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_refresh_running_dirty_pause_drains_waiter_then_paused_set_context_clears",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_init_superseded_dropped_200_catchup_then_queued_set_context_and_pause_stays_reconciling()
 {
    let mut h = ConformanceHarness::start_uninitialized(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("start uninitialized");

    // Fable Killer 2 (pins CompleteFetchOk unpaused catch-up keeping `registry_busy' = TRUE`):
    // init Alice@1 in flight -> SetContext(Bob) -> dropped Alice@1 200 OK -> StartFetch(Bob@2)
    // -> queued SetContext(Alice) -> Pause (stays Reconciling!).
    let api_init = Arc::clone(&h.api);
    let provider_init = Arc::clone(&h.provider);
    let init_handle =
        tasks::spawn(async move { api_init.set_provider_and_wait(provider_init).await })
            .expect("spawn init");
    let fetch_alice_1 = recv_fetch(&mut h.req_rx).await.expect("Alice@1 fetch");
    h.record_start_fetch(&fetch_alice_1);

    let api_bob = Arc::clone(&h.api);
    let bob_handle =
        tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await }).expect("spawn Bob");
    yield_ticks(16).await;
    h.record_set_context(
        "Bob",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    fetch_alice_1.reply(Ok(build_ok_response("Alice", 1)));
    let fetch_bob_2 = recv_fetch(&mut h.req_rx).await.expect("catch-up Bob@2");
    assert_eq!(fetch_bob_2.ctx, "Bob");
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_complete_ok("Bob");
    h.record_start_fetch(&fetch_bob_2);

    let api_alice = Arc::clone(&h.api);
    let alice_handle = tasks::spawn(async move { api_alice.set_context(user_ctx("Alice")).await })
        .expect("spawn queued Alice");
    yield_ticks(16).await;
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    h.provider.pause();
    yield_ticks(12).await;
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_pause();

    fetch_bob_2.reply(Ok(build_ok_response("Bob", 2)));
    let _ = init_handle.await.expect("init join");
    bob_handle.await.expect("Bob join").expect("Bob settles");
    alice_handle
        .await
        .expect("Alice join")
        .expect("Alice settles paused");
    assert_eq!(h.provider.status(), ProviderStatus::NotReady);
    h.record_complete_ok("Alice");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_init_superseded_dropped_200_catchup_then_queued_set_context_and_pause_stays_reconciling",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_refresh_running_dirty_queued_identity_switch_pause_resume_fetches_queued_target() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Fable X1 (Pause delivers queued target in RunningDirty):
    // Ready(Alice@1) -> Pause -> Resume -> refresh StartFetch -> SetContext(Alice, pro)
    // (RunningDirty, Reconciling) -> queued SetContext(Bob) -> Pause (settles NotReady,
    // drains both setters, delivers Bob@3 to paused owner) -> Resume -> stale refresh 200 OK
    // -> owner fetches Bob@3 directly (NOT Alice@2!) -> Ready(Bob, 3).
    h.provider.pause();
    yield_ticks(12).await;
    h.record_pause();

    h.provider.resume();
    let fetch_refresh = recv_fetch(&mut h.req_rx).await.expect("refresh fetch");
    h.record_resume();
    h.record_start_fetch(&fetch_refresh);

    let api_pro = Arc::clone(&h.api);
    let pro_handle = tasks::spawn(async move {
        api_pro
            .set_context(
                EvaluationContext::new()
                    .with_targeting_key("Alice")
                    .with("tier", "pro"),
            )
            .await
    })
    .expect("spawn Alice pro");
    wait_for_condition("Reconciling for Alice pro", || {
        h.provider.status() == ProviderStatus::Reconciling
    })
    .await
    .expect("Reconciling");
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    let api_bob = Arc::clone(&h.api);
    let bob_handle =
        tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await }).expect("spawn Bob");
    yield_ticks(16).await;
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    h.record_set_context(
        "Bob",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    // Pause settles RunningDirty, drains pro_handle, and advances the registry driver
    // to deliver Bob@3 to the paused owner (`NotReady`).
    h.provider.pause();
    pro_handle
        .await
        .expect("pro join")
        .expect("pro drained by pause");
    bob_handle
        .await
        .expect("Bob join")
        .expect("Bob settled paused");
    assert_eq!(h.provider.status(), ProviderStatus::NotReady);
    h.record_pause();

    h.provider.resume();
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    assert_eq!(h.provider.status(), ProviderStatus::NotReady);
    h.record_resume();

    // Refresh completes -> owner fetches Bob@3 directly (NOT Alice@2!).
    fetch_refresh.reply(Ok(build_ok_response_with_refresh("Alice", 1, 2)));
    let fetch_bob = recv_fetch(&mut h.req_rx).await.expect("Bob@3 fetch");
    assert_eq!(fetch_bob.ctx, "Bob");
    assert_eq!(fetch_bob.tier, None);
    h.record_complete_ok("Bob");
    h.record_start_fetch(&fetch_bob);

    fetch_bob.reply(Ok(build_ok_response("Bob", 3)));
    wait_for_condition("Ready Bob@3", || {
        h.provider.status() == ProviderStatus::Ready
    })
    .await
    .expect("Ready Bob@3");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Bob".to_owned(), 3)
    );
    h.record_complete_ok("Bob");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_refresh_running_dirty_queued_identity_switch_pause_resume_fetches_queued_target",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_retry_after_queued_set_context_pause_resume_fetches_queued_target() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Astra P1 / Fable X2 (Pause delivers queued target in Pending under Retry-After):
    // background 429 -> SetContext(Bob) -> queued SetContext(Alice) -> Pause (settles NotReady,
    // drains both setters, delivers Alice@3 to paused owner) -> Resume -> AdvanceTime x2
    // -> owner fetches Alice@3 directly (NOT Bob@2!) -> Ready(Alice, 3).
    h.provider.pause();
    yield_ticks(12).await;
    h.record_pause();

    h.provider.resume();
    let fetch_refresh = recv_fetch(&mut h.req_rx).await.expect("refresh fetch");
    h.record_resume();
    h.record_start_fetch(&fetch_refresh);

    h.backend.set_server_rate_limit_until(2);
    fetch_refresh.reply(Ok(build_429_response(2)));
    wait_for_condition("Stale after refresh 429", || {
        h.provider.status() == ProviderStatus::Stale
    })
    .await
    .expect("Stale after refresh 429");
    h.record_complete_429();

    let api_bob = Arc::clone(&h.api);
    let bob_handle =
        tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await }).expect("spawn Bob");
    wait_for_condition("Bob sets Reconciling under Retry-After", || {
        h.provider.status() == ProviderStatus::Reconciling
    })
    .await
    .expect("Reconciling for Bob");
    assert!(h.req_rx.try_recv().is_err());
    h.record_set_context(
        "Bob",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    let api_alice = Arc::clone(&h.api);
    let alice_handle = tasks::spawn(async move { api_alice.set_context(user_ctx("Alice")).await })
        .expect("spawn queued Alice");
    yield_ticks(16).await;
    assert!(h.req_rx.try_recv().is_err());
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    // Pause settles Pending, drains Bob, and advances registry to deliver Alice@3!
    h.provider.pause();
    bob_handle
        .await
        .expect("Bob join")
        .expect("Bob drained by pause");
    alice_handle
        .await
        .expect("Alice join")
        .expect("Alice settled paused");
    assert_eq!(h.provider.status(), ProviderStatus::NotReady);
    h.record_pause();

    h.provider.resume();
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_resume();

    tokio::time::advance(Duration::from_secs(1)).await;
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    h.record_advance_time();

    tokio::time::advance(Duration::from_secs(1)).await;
    h.record_advance_time();

    // At Retry-After expiry, owner fetches Alice@3 directly (NOT Bob@2!).
    let fetch_alice = recv_fetch(&mut h.req_rx)
        .await
        .expect("owner Alice@3 fetch");
    assert_eq!(fetch_alice.ctx, "Alice");
    assert_eq!(fetch_alice.sent_at_secs, 2);
    h.record_start_fetch(&fetch_alice);

    fetch_alice.reply(Ok(build_ok_response("Alice", 3)));
    wait_for_condition("Ready Alice@3", || {
        h.provider.status() == ProviderStatus::Ready
    })
    .await
    .expect("Ready Alice@3");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 3)
    );
    h.record_complete_ok("Alice");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_retry_after_queued_set_context_pause_resume_fetches_queued_target",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_queued_identity_switch_429_catchup_clears_owner_has_snapshot_for_next_429() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Pins `owner_has_snapshot' = (published.snap_ctx # None)` in CompleteFetch429 catch-up:
    // Ready(Alice@1) -> SetContext(Alice, pro) (owner_has_snapshot=true) -> StartFetch(Alice@2)
    // -> queued SetContext(Bob) (clears published.snap_ctx) -> Alice@2 429 (catch-up delivers Bob
    // and updates owner_has_snapshot' = false, Reconciling under Retry-After) -> AdvanceTime x2
    // -> StartFetch(Bob@3) -> Bob@3 429 -> must settle to Error (NOT Stale!).
    let api_pro = Arc::clone(&h.api);
    let pro_handle = tasks::spawn(async move {
        api_pro
            .set_context(
                EvaluationContext::new()
                    .with_targeting_key("Alice")
                    .with("tier", "pro"),
            )
            .await
    })
    .expect("spawn Alice pro");
    let fetch_2 = recv_fetch(&mut h.req_rx).await.expect("Alice@2 fetch");
    h.record_set_context("Alice", h.provider.status(), None);
    h.record_start_fetch(&fetch_2);

    let api_bob = Arc::clone(&h.api);
    let bob_handle =
        tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await }).expect("spawn Bob");
    yield_ticks(16).await;
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    h.record_set_context(
        "Bob",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    h.backend.set_server_rate_limit_until(2);
    fetch_2.reply(Ok(build_429_response(2)));
    yield_ticks(16).await;
    assert!(h.req_rx.try_recv().is_err());
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_complete_429();

    tokio::time::advance(Duration::from_secs(1)).await;
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    h.record_advance_time();

    tokio::time::advance(Duration::from_secs(1)).await;
    h.record_advance_time();

    let fetch_bob_3 = recv_fetch(&mut h.req_rx).await.expect("Bob@3 retry");
    assert_eq!(fetch_bob_3.ctx, "Bob");
    assert_eq!(fetch_bob_3.sent_at_secs, 2);
    h.record_start_fetch(&fetch_bob_3);

    // Second 429 (t=2 -> Retry-After until t=4): because the first 429 catch-up cleared
    // `owner_has_snapshot` for Bob, this 429 MUST land in Error (NOT Stale)!
    h.backend.set_server_rate_limit_until(4);
    fetch_bob_3.reply(Ok(build_429_response(2)));
    assert!(pro_handle.await.expect("pro join").is_err());
    assert!(bob_handle.await.expect("Bob join").is_err());
    wait_for_condition("Error after Bob@3 429", || {
        h.provider.status() == ProviderStatus::Error
    })
    .await
    .expect("Error after Bob@3 429");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    h.record_complete_429();

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_queued_identity_switch_429_catchup_clears_owner_has_snapshot_for_next_429",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_pause_queued_delivery_clears_owner_has_snapshot_for_subsequent_429() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    // Pins `owner_has_snapshot' = (published.snap_ctx # None)` in Pause's queued-target
    // delivery branch (FlagshipComposite.tla): refresh RunningDirty (Alice, pro) + queued
    // SetContext(Bob) -> Pause (delivers Bob@3 and clears owner_has_snapshot) -> Resume ->
    // stale refresh 200 OK -> Bob@3 hits 429 and MUST settle to Error (NOT Stale!).
    h.provider.pause();
    yield_ticks(12).await;
    h.record_pause();

    h.provider.resume();
    let fetch_refresh = recv_fetch(&mut h.req_rx).await.expect("refresh fetch");
    h.record_resume();
    h.record_start_fetch(&fetch_refresh);

    let api_pro = Arc::clone(&h.api);
    let pro_handle = tasks::spawn(async move {
        api_pro
            .set_context(
                EvaluationContext::new()
                    .with_targeting_key("Alice")
                    .with("tier", "pro"),
            )
            .await
    })
    .expect("spawn Alice pro");
    wait_for_condition("Reconciling for Alice pro", || {
        h.provider.status() == ProviderStatus::Reconciling
    })
    .await
    .expect("Reconciling");
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    let api_bob = Arc::clone(&h.api);
    let bob_handle =
        tasks::spawn(async move { api_bob.set_context(user_ctx("Bob")).await }).expect("spawn Bob");
    yield_ticks(16).await;
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_set_context(
        "Bob",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    h.provider.pause();
    pro_handle
        .await
        .expect("pro join")
        .expect("pro drained by pause");
    bob_handle
        .await
        .expect("Bob join")
        .expect("Bob settled paused");
    assert_eq!(h.provider.status(), ProviderStatus::NotReady);
    h.record_pause();

    h.provider.resume();
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    h.record_resume();

    fetch_refresh.reply(Ok(build_ok_response_with_refresh("Alice", 1, 2)));
    let fetch_bob = recv_fetch(&mut h.req_rx).await.expect("Bob@3 fetch");
    assert_eq!(fetch_bob.ctx, "Bob");
    h.record_complete_ok("Bob");
    h.record_start_fetch(&fetch_bob);

    // Bob@3 hits 429: because Pause's queued delivery cleared `owner_has_snapshot`,
    // this 429 MUST land in Error (NOT Stale!).
    h.backend.set_server_rate_limit_until(2);
    fetch_bob.reply(Ok(build_429_response(2)));
    wait_for_condition("Error after Bob@3 429", || {
        h.provider.status() == ProviderStatus::Error
    })
    .await
    .expect("Error after Bob@3 429");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    h.record_complete_429();

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_pause_queued_delivery_clears_owner_has_snapshot_for_subsequent_429",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_pause_set_context_identity_and_same_identity() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 1)
    );

    h.provider.pause();
    yield_ticks(12).await;
    h.record_pause();

    // Identity change while paused: NotReady + cleared snapshot + NO fetch!
    h.api
        .set_context(user_ctx("Bob"))
        .await
        .expect("paused set_context(Bob)");
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    assert_eq!(h.provider.status(), ProviderStatus::NotReady);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    h.record_set_context(
        "Bob",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    // Same-identity SetContext while paused (with cleared snapshot): stays NotReady, NO fetch!
    let bob_pro = EvaluationContext::new()
        .with_targeting_key("Bob")
        .with("tier", "pro");
    h.api
        .set_context(bob_pro)
        .await
        .expect("paused same-identity set_context(Bob, pro)");
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    assert_eq!(h.provider.status(), ProviderStatus::NotReady);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    h.record_set_context(
        "Bob",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    // Resume triggers fetch for Bob (epoch 3) -> Ready(Bob, epoch=3).
    h.provider.resume();
    let fetch_bob = recv_fetch(&mut h.req_rx).await.expect("resumed Bob fetch");
    assert_eq!(fetch_bob.ctx, "Bob");
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_resume();
    h.record_start_fetch(&fetch_bob);

    fetch_bob.reply(Ok(build_ok_response("Bob", 3)));
    wait_for_condition("resumed Bob reaches Ready", || {
        h.provider.status() == ProviderStatus::Ready
    })
    .await
    .expect("Ready after resume");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Bob".to_owned(), 3)
    );
    h.record_complete_ok("Bob");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_pause_set_context_identity_and_same_identity",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_pause_same_identity_marks_stale_then_identity_switch_clears() {
    let mut h = ConformanceHarness::init_alice_ready(AuthFailurePolicy::ImmediateFatal)
        .await
        .expect("init Alice ready");

    h.provider.pause();
    yield_ticks(12).await;
    h.record_pause();

    // Same-identity SetContext while paused WITH live snapshot: marks Stale,
    // preserves Alice epoch-1 snapshot, NO fetch!
    let alice_pro = EvaluationContext::new()
        .with_targeting_key("Alice")
        .with("tier", "pro");
    h.api
        .set_context(alice_pro)
        .await
        .expect("paused same-identity set_context(Alice, pro)");
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    assert_eq!(h.provider.status(), ProviderStatus::Stale);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Alice".to_owned(), 1)
    );
    h.record_set_context(
        "Alice",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    // Identity switch while paused: clears snapshot to NotReady, NO fetch!
    h.api
        .set_context(user_ctx("Bob"))
        .await
        .expect("paused identity switch to Bob");
    yield_ticks(12).await;
    assert!(h.req_rx.try_recv().is_err());
    assert_eq!(h.provider.status(), ProviderStatus::NotReady);
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("None".to_owned(), 0)
    );
    h.record_set_context(
        "Bob",
        h.provider.status(),
        Some(&h.backend.in_flight_json()),
    );

    // Resume triggers fetch for Bob (epoch 3) -> Ready(Bob, epoch=3).
    h.provider.resume();
    let fetch_bob = recv_fetch(&mut h.req_rx).await.expect("resumed Bob fetch");
    assert_eq!(fetch_bob.ctx, "Bob");
    assert_eq!(h.provider.status(), ProviderStatus::Reconciling);
    h.record_resume();
    h.record_start_fetch(&fetch_bob);

    fetch_bob.reply(Ok(build_ok_response("Bob", 3)));
    wait_for_condition("resumed Bob reaches Ready", || {
        h.provider.status() == ProviderStatus::Ready
    })
    .await
    .expect("Ready after resume");
    assert_eq!(
        observed_published_snapshot(&h.client),
        ("Bob".to_owned(), 3)
    );
    h.record_complete_ok("Bob");

    h.api.shutdown().await;
    check_trace_conforms(
        "conform_pause_same_identity_marks_stale_then_identity_switch_clears",
        &h.entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_retry_after_persists_across_pause_resume_and_set_context() {
    let entries = record_retry_after_trace()
        .await
        .expect("record real 429 Retry-After trace");
    check_trace_conforms(
        "conform_retry_after_persists_across_pause_resume_and_set_context",
        &entries,
    )
    .expect("strict conformance check");
}

#[tokio::test(start_paused = true)]
async fn conform_immediate_fatal_stays_terminal_and_shuts_down() {
    let entries = record_fatal_trace()
        .await
        .expect("record real Fatal + Shutdown trace");
    check_trace_conforms(
        "conform_immediate_fatal_stays_terminal_and_shuts_down",
        &entries,
    )
    .expect("strict conformance check");
}

// ============================================================================
// Mutated-Real-Trace Negative Controls (Exact exit code + exact failing step!)
// ============================================================================

#[tokio::test(start_paused = true)]
async fn conform_mutated_real_trace_negative_controls_rejected() {
    // Negative Control A: Take REAL A->B->A trace (verified conforming first),
    // then mutate ONLY the stale epoch-1 `CompleteFetchOk` line to publish
    // `{ status: "Ready", epoch: 1, snap_ctx: "Alice" }`.
    let mut mutated_aba = record_a_to_b_to_a_trace()
        .await
        .expect("record real A->B->A trace");
    check_trace_conforms("baseline_real_a_to_b_to_a", &mutated_aba)
        .expect("unmutated A->B->A trace must conform");
    let stale_ok_idx = mutated_aba
        .iter()
        .position(|entry| {
            entry.get("action").and_then(JsonValue::as_str) == Some("CompleteFetchOk")
        })
        .expect("first CompleteFetchOk in A->B->A trace");
    if let Some(state) = mutated_aba[stale_ok_idx]
        .get_mut("state")
        .and_then(JsonValue::as_object_mut)
    {
        state.insert(
            "published".to_owned(),
            json!({ "status": "Ready", "epoch": 1, "snap_ctx": "Alice" }),
        );
    }
    check_trace_rejected_at(
        "mutated_a_to_b_to_a_stale_epoch_publish",
        &mutated_aba,
        20,
        stale_ok_idx,
    )
    .expect("mutated A->B->A stale-epoch publish must be rejected at the exact mutated step");

    // Negative Control B: Take REAL 429 Retry-After trace (verified conforming first),
    // then insert an early `StartFetch` right after `Resume` at `now: 0` (before the
    // 2s deadline expires), which is rejected by `StartFetch`'s `now >= sdk_rate_limit_until`
    // guard at that exact inserted step.
    let mut mutated_429 = record_retry_after_trace()
        .await
        .expect("record real 429 trace");
    check_trace_conforms("baseline_real_retry_after", &mutated_429)
        .expect("unmutated 429 trace must conform");
    let resume_idx = mutated_429
        .iter()
        .position(|entry| entry.get("action").and_then(JsonValue::as_str) == Some("Resume"))
        .expect("Resume step in 429 trace");
    let inserted_idx = resume_idx + 1;
    mutated_429.insert(
        inserted_idx,
        json!({
            "action": "StartFetch",
            "state": {
                "in_flight": { "ctx": "Bob", "sent_at": 0, "...": 0 },
                "now": 0,
                "server_rate_limit_until": 2,
                "server_saw_early_fetch": true
            }
        }),
    );
    check_trace_rejected_at(
        "mutated_early_retry_after_fetch",
        &mutated_429,
        20,
        inserted_idx,
    )
    .expect("injected early Retry-After fetch must be rejected at the exact inserted step");

    // Negative Control C: Take REAL Fatal trace (verified conforming first),
    // then mutate ONLY the post-fatal `SetContext("Alice")` line to recover
    // `published.status` to `"Ready"`.
    let mut mutated_fatal = record_fatal_trace().await.expect("record real Fatal trace");
    check_trace_conforms("baseline_real_fatal", &mutated_fatal)
        .expect("unmutated Fatal trace must conform");
    let fatal_idx = mutated_fatal
        .iter()
        .position(|entry| {
            entry.get("action").and_then(JsonValue::as_str) == Some("CompleteFetchFatal")
        })
        .expect("CompleteFetchFatal step in Fatal trace");
    let post_fatal_idx = fatal_idx + 1;
    if let Some(state) = mutated_fatal[post_fatal_idx]
        .get_mut("state")
        .and_then(JsonValue::as_object_mut)
    {
        state.insert(
            "published".to_owned(),
            json!({ "status": "Ready", "epoch": 3, "snap_ctx": "Alice" }),
        );
    }
    check_trace_rejected_at(
        "mutated_post_fatal_recovery",
        &mutated_fatal,
        20,
        post_fatal_idx,
    )
    .expect("mutated post-Fatal recovery must be rejected at the exact mutated step");
}
