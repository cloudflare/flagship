#![forbid(unsafe_code)]
//! Behavioral parity matrix tests across the Flagship HTTP wire contract and SDKs.
//!
//! Verifies cross-SDK and HTTP contract invariants:
//!
//! 1. `DISABLED` flags always return caller code defaults (before type-checking)
//!    across Server Local, Server Remote, Client OFREP, typed `object_details<T>`,
//!    zero-hook fast paths, and hooks (`after`/`finally` run, `error` does not),
//!    and are never cached in Server Remote.
//! 2. `PROVIDER_CONFIGURATION_CHANGED` / `flags_changed` parity for Client OFREP
//!    (gated on actual flag diff, not solely version/ETag) and Server Local polling
//!    (populated from `ValidatedSnapshot::diff_flag_keys`).
//! 3. Empty `targetingKey: ""` preservation across layers, normalization,
//!    shadowing, and local evaluation (including split rollout bucketing).
//! 4. `Timestamp` ECMAScript `Date.prototype.toISOString()` parity (`.sssZ`,
//!    truncation to ms, extended `±YYYYYY` years) across normalization,
//!    zero-alloc validation, and local evaluation.
//! 5. Context schema parity (strings > 16 KiB, arrays > 1,000 items,
//!    nested empty/long keys allowed; top-level key 1..=256 UTF-16 enforced).
//! 6. `InMemoryProvider::resolve_float` and `resolve_float_fast` widening `Value::Int`.
//! 7. HTTP retry policy parity (`425` / `501` / all `5xx` retryable, while `5xx`
//!    with `"errorCode": "PARSE_ERROR"` stays non-retryable).
//! 8. 32 MiB response body allowance for `/definitions` and OFREP bulk responses
//!    while keeping `/evaluate` at 1 MiB.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cloudflare_flagship::openfeature::{
    ContextValue, ContextView, EvaluationContext, EvaluationDetails, EvaluationError,
    EvaluationErrorCode, EvaluationReason, EventDetails, Hook, HookContext, HookHints,
    InMemoryFlag, InMemoryProvider, OpenFeature, ProviderEvent, StaticOpenFeature, Timestamp,
    Value, context,
};
use cloudflare_flagship::proto::context::validate_context_view;
use cloudflare_flagship::proto::{
    ClientStreamEffect, ClientStreamEvent, ClientStreamState, CodecError, ConfigVersion, Etag,
    MAX_DEFINITIONS_BODY_BYTES, MAX_RESPONSE_BODY_BYTES, PollingEffect, PollingEvent,
    PollingFetchOutcome, PollingState, RetryPolicy, is_retryable_status, normalize_context,
    normalize_context_view, parse_definitions_response, parse_evaluate_response,
    parse_ofrep_bulk_response,
};
use cloudflare_flagship::providers::{
    FlagshipClientConfig, FlagshipClientProvider, FlagshipServerConfig, FlagshipServerProvider,
    HttpTransport, HttpTransportConfig, ServerEvaluationMode,
};
use cloudflare_flagship::runtime::clock::{SystemClock, sleep, timeout};
use cloudflare_flagship::runtime::tasks;
use http::{Method, Request, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

const VERSION_V1: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const VERSION_V2: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const VERSION_V3: &str = "3333333333333333333333333333333333333333333333333333333333333333";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FeaturePayload {
    tier: String,
    limit: u32,
}

#[derive(Debug, Default)]
struct HookRecorder {
    before_calls: AtomicUsize,
    after_calls: AtomicUsize,
    error_calls: AtomicUsize,
    finally_calls: AtomicUsize,
    last_reason: Mutex<Option<EvaluationReason>>,
}

impl HookRecorder {
    fn counts(&self) -> (usize, usize, usize, usize) {
        (
            self.before_calls.load(Ordering::SeqCst),
            self.after_calls.load(Ordering::SeqCst),
            self.error_calls.load(Ordering::SeqCst),
            self.finally_calls.load(Ordering::SeqCst),
        )
    }
}

impl Hook for HookRecorder {
    fn before(
        &self,
        _ctx: &HookContext<'_>,
        _hints: &HookHints,
    ) -> Result<Option<EvaluationContext>, EvaluationError> {
        self.before_calls.fetch_add(1, Ordering::SeqCst);
        Ok(None)
    }

    fn after(
        &self,
        _ctx: &HookContext<'_>,
        details: &EvaluationDetails<Value>,
        _hints: &HookHints,
    ) -> Result<(), EvaluationError> {
        self.after_calls.fetch_add(1, Ordering::SeqCst);
        *self
            .last_reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(details.reason.clone());
        Ok(())
    }

    fn error(&self, _ctx: &HookContext<'_>, _err: &EvaluationError, _hints: &HookHints) {
        self.error_calls.fetch_add(1, Ordering::SeqCst);
    }

    fn finally(
        &self,
        _ctx: &HookContext<'_>,
        _details: &EvaluationDetails<Value>,
        _hints: &HookHints,
    ) {
        self.finally_calls.fetch_add(1, Ordering::SeqCst);
    }
}

struct MockReply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl MockReply {
    fn json(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body,
        }
    }

    fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

struct MockServer {
    base_url: String,
    replies: Arc<Mutex<VecDeque<MockReply>>>,
    requests: Arc<AtomicUsize>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

async fn tcp_read(stream: &TcpStream, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        stream.readable().await?;
        match stream.try_read(buf) {
            Ok(n) => return Ok(n),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => return Err(err),
        }
    }
}

async fn tcp_write_all(stream: &TcpStream, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        stream.writable().await?;
        match stream.try_write(data) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "write zero byte to loopback stream",
                ));
            }
            Ok(n) => {
                data = data.get(n..).unwrap_or_default();
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

impl MockServer {
    async fn start(replies: Vec<MockReply>) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let base_url = format!("http://{addr}");
        let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
        let requests = Arc::new(AtomicUsize::new(0));
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        let q = Arc::clone(&queue);
        let req_count = Arc::clone(&requests);
        let handle = tasks::spawn(async move {
            loop {
                let accept = tokio::select! {
                    biased;
                    _ = &mut shutdown_rx => break,
                    res = listener.accept() => res,
                };
                let Ok((stream, _)) = accept else {
                    break;
                };
                let mut buf = vec![0_u8; 64 * 1024];
                let mut total = 0_usize;
                let mut header_end = None;
                let mut content_length = 0_usize;
                while total < buf.len() {
                    let Some(slice) = buf.get_mut(total..) else {
                        break;
                    };
                    match tcp_read(&stream, slice).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            total += n;
                            if header_end.is_none()
                                && let Some(pos) = buf
                                    .get(..total)
                                    .and_then(|b| b.windows(4).position(|w| w == b"\r\n\r\n"))
                            {
                                header_end = Some(pos + 4);
                                let head_str =
                                    String::from_utf8_lossy(buf.get(..pos).unwrap_or_default());
                                for line in head_str.lines() {
                                    if let Some((k, v)) = line.split_once(':')
                                        && k.trim().eq_ignore_ascii_case("content-length")
                                    {
                                        content_length = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                            if let Some(end) = header_end
                                && total >= end + content_length
                            {
                                break;
                            }
                        }
                    }
                }

                req_count.fetch_add(1, Ordering::SeqCst);
                let reply = {
                    let mut guard = q.lock().unwrap_or_else(PoisonError::into_inner);
                    guard.pop_front().unwrap_or_else(|| MockReply {
                        status: 304,
                        headers: Vec::new(),
                        body: Vec::new(),
                    })
                };

                let reason = StatusCode::from_u16(reply.status)
                    .ok()
                    .and_then(|s| s.canonical_reason())
                    .unwrap_or("OK");
                let mut head = format!("HTTP/1.1 {} {reason}\r\n", reply.status);
                for (k, v) in &reply.headers {
                    head.push_str(k);
                    head.push_str(": ");
                    head.push_str(v);
                    head.push_str("\r\n");
                }
                let _ = write!(
                    head,
                    "Content-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.body.len()
                );
                let _ = tcp_write_all(&stream, head.as_bytes()).await;
                let _ = tcp_write_all(&stream, &reply.body).await;
            }
        })
        .map_err(std::io::Error::other)?;

        Ok(Self {
            base_url,
            replies: queue,
            requests,
            shutdown_tx: Some(shutdown_tx),
            handle: Some(handle),
        })
    }

    fn enqueue(&self, reply: MockReply) {
        self.replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(reply);
    }

    fn request_count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = timeout(Duration::from_secs(5), handle).await;
        }
    }
}

async fn wait_for(predicate: impl Fn() -> bool) {
    let deadline = Duration::from_secs(5);
    let mut elapsed = Duration::ZERO;
    while elapsed < deadline {
        if predicate() {
            return;
        }
        sleep(Duration::from_millis(10)).await;
        elapsed += Duration::from_millis(10);
    }
    assert!(predicate(), "timed out waiting for condition");
}

// ============================================================================
// 1. DISABLED flags always return caller code defaults across all surfaces
// ============================================================================

#[tokio::test]
async fn disabled_flag_returns_caller_default_server_local_and_runs_after_hooks() {
    let defs = serde_json::to_vec(&json!({
        "metadata": { "version": VERSION_V1 },
        "flags": {
            "disabled-bool": {
                "key": "disabled-bool",
                "enabled": false,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "metadata": { "owner": "local-team" },
                "rules": []
            },
            "disabled-mismatched": {
                "key": "disabled-mismatched",
                "enabled": false,
                "default_variation": "str-var",
                "variations": { "str-var": "not-a-bool-or-int" },
                "metadata": { "owner": "mismatch-team", "tier": 2 },
                "rules": []
            }
        }
    }))
    .expect("json");

    let server = MockServer::start(vec![MockReply::json(200, defs)])
        .await
        .expect("mock server");
    let config = FlagshipServerConfig::builder("0123456789abcdef0123456789abcdef", "app-1")
        .base_url(&server.base_url)
        .allow_insecure_http(true)
        .api_token("tok")
        .with_local_evaluation(Duration::from_secs(3600))
        .build()
        .expect("config");
    let provider = FlagshipServerProvider::new(config).expect("provider");

    let api = OpenFeature::new();
    api.set_provider_and_wait(provider).await.expect("ready");
    let client = api.client();
    let ctx = EvaluationContext::new().with_targeting_key("user-1");

    // Zero-hook fast paths return caller default (including across mismatched variation type).
    assert!(client.bool_value("disabled-bool", true, &ctx));
    assert!(client.bool_value("disabled-mismatched", true, &ctx));
    assert_eq!(client.int_value("disabled-mismatched", 42, &ctx), 42);
    assert!((client.float_value("disabled-mismatched", 6.25, &ctx) - 6.25).abs() < f64::EPSILON);

    // Attach hook recorder and test details + typed object_details<T>.
    let recorder = Arc::new(HookRecorder::default());
    api.add_hook(Arc::clone(&recorder) as Arc<dyn Hook>);

    let b = client.bool_details("disabled-bool", true, &ctx);
    assert!(b.value);
    assert_eq!(b.reason, EvaluationReason::Disabled);
    assert_eq!(b.variant, None);
    assert_eq!(b.error_code, None);
    assert_eq!(b.flag_metadata.get_str("owner"), Some("local-team"));

    // Mismatched underlying variation type is intercepted BEFORE type checking.
    let i = client.int_details("disabled-mismatched", 99, &ctx);
    assert_eq!(i.value, 99);
    assert_eq!(i.reason, EvaluationReason::Disabled);
    assert_eq!(i.variant, None);
    assert_eq!(i.error_code, None);
    assert_eq!(i.flag_metadata.get_str("owner"), Some("mismatch-team"));
    assert_eq!(i.flag_metadata.get_i64("tier"), Some(2));

    let f = client.float_details("disabled-mismatched", 1.5, &ctx);
    assert!((f.value - 1.5).abs() < f64::EPSILON);
    assert_eq!(f.reason, EvaluationReason::Disabled);
    assert_eq!(f.variant, None);
    assert_eq!(f.error_code, None);

    let default_obj = FeaturePayload {
        tier: "free".to_owned(),
        limit: 10,
    };
    let obj = client.object_details("disabled-mismatched", default_obj.clone(), &ctx);
    assert_eq!(obj.value, default_obj);
    assert_eq!(obj.reason, EvaluationReason::Disabled);
    assert_eq!(obj.variant, None);
    assert_eq!(obj.error_code, None);
    assert_eq!(obj.flag_metadata.get_str("owner"), Some("mismatch-team"));

    // Hooks: 4 calls -> before=4, after=4, error=0, finally=4.
    assert_eq!(recorder.counts(), (4, 4, 0, 4));

    api.shutdown().await;
    server.shutdown().await;
}

fn remote_disabled_mock_replies() -> Vec<MockReply> {
    vec![
        MockReply::json(
            200,
            serde_json::to_vec(&json!({
                "flagKey": "d-mismatch",
                "value": "string-not-bool",
                "variant": "off",
                "reason": "DISABLED",
                "metadata": { "owner": "remote-a" }
            }))
            .unwrap_or_default(),
        ),
        MockReply::json(
            200,
            serde_json::to_vec(&json!({
                "flagKey": "d-noval",
                "reason": "DISABLED",
                "metadata": { "owner": "remote-b" }
            }))
            .unwrap_or_default(),
        ),
        MockReply::json(
            200,
            serde_json::to_vec(&json!({
                "flagKey": "d-obj",
                "value": 123,
                "variant": "v1",
                "reason": "DISABLED",
                "metadata": { "owner": "remote-c" }
            }))
            .unwrap_or_default(),
        ),
        MockReply::json(
            200,
            serde_json::to_vec(&json!({
                "flagKey": "d-cache",
                "value": false,
                "variant": "off",
                "reason": "DISABLED"
            }))
            .unwrap_or_default(),
        ),
        MockReply::json(
            200,
            serde_json::to_vec(&json!({
                "flagKey": "d-cache",
                "value": false,
                "variant": "off",
                "reason": "STATIC"
            }))
            .unwrap_or_default(),
        ),
    ]
}

#[tokio::test]
async fn disabled_flag_returns_caller_default_server_remote_skips_cache_and_runs_after_hooks() {
    let server = MockServer::start(remote_disabled_mock_replies())
        .await
        .expect("mock server");

    let config = FlagshipServerConfig::builder("0123456789abcdef0123456789abcdef", "app-remote")
        .base_url(&server.base_url)
        .allow_insecure_http(true)
        .api_token("tok")
        .cache_ttl(Duration::from_secs(60))
        .build()
        .expect("config");
    let provider = FlagshipServerProvider::new(config).expect("provider");

    let api = OpenFeature::new();
    let recorder = Arc::new(HookRecorder::default());
    api.add_hook(Arc::clone(&recorder) as Arc<dyn Hook>);
    api.set_provider_and_wait(provider).await.expect("ready");
    let client = api.client();
    let ctx = EvaluationContext::new().with_targeting_key("user-r");

    let b = client.bool_details_async("d-mismatch", true, &ctx).await;
    assert!(b.value);
    assert_eq!(b.reason, EvaluationReason::Disabled);
    assert_eq!(b.variant, None);
    assert_eq!(b.error_code, None);
    assert_eq!(b.flag_metadata.get_str("owner"), Some("remote-a"));

    let i = client.int_details_async("d-noval", 77, &ctx).await;
    assert_eq!(i.value, 77);
    assert_eq!(i.reason, EvaluationReason::Disabled);
    assert_eq!(i.variant, None);
    assert_eq!(i.error_code, None);
    assert_eq!(i.flag_metadata.get_str("owner"), Some("remote-b"));

    let default_obj = FeaturePayload {
        tier: "starter".to_owned(),
        limit: 5,
    };
    let obj = client
        .object_details_async("d-obj", default_obj.clone(), &ctx)
        .await;
    assert_eq!(obj.value, default_obj);
    assert_eq!(obj.reason, EvaluationReason::Disabled);
    assert_eq!(obj.variant, None);
    assert_eq!(obj.error_code, None);
    assert_eq!(obj.flag_metadata.get_str("owner"), Some("remote-c"));

    // Verify DISABLED is never inserted into the remote cache.
    let first = client.bool_details_async("d-cache", true, &ctx).await;
    assert!(first.value);
    assert_eq!(first.reason, EvaluationReason::Disabled);
    assert_eq!(first.variant, None);

    let second = client.bool_details_async("d-cache", true, &ctx).await;
    assert!(!second.value);
    assert_eq!(second.reason, EvaluationReason::Static);
    assert_eq!(second.variant.as_deref(), Some("off"));
    assert_eq!(server.request_count(), 5);

    // All 5 calls succeeded without error hooks.
    assert_eq!(recorder.counts(), (5, 5, 0, 5));

    api.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn disabled_flag_returns_caller_default_client_ofrep_fast_path_and_hooks() {
    let bulk_body = serde_json::to_vec(&json!({
        "metadata": { "version": VERSION_V1 },
        "flags": [
            {
                "key": "d-typed",
                "value": "wrong-type-string",
                "variant": "off",
                "reason": "DISABLED",
                "metadata": { "owner": "client-a" }
            },
            {
                "key": "d-noval",
                "reason": "DISABLED",
                "metadata": { "owner": "client-b" }
            }
        ]
    }))
    .expect("json");

    let server = MockServer::start(vec![MockReply::json(200, bulk_body)])
        .await
        .expect("mock server");
    let config = FlagshipClientConfig::builder("0123456789abcdef0123456789abcdef", "app-client")
        .base_url(&server.base_url)
        .allow_insecure_http(true)
        .api_token("tok")
        .enable_sse(false)
        .poll_interval(Some(Duration::from_secs(3600)))
        .build()
        .expect("config");
    let provider = FlagshipClientProvider::new(config).expect("provider");

    let api = StaticOpenFeature::new();
    api.set_provider_and_wait(provider).await.expect("ready");
    let client = api.client();

    // Zero-hook fast paths return caller defaults (even when server sent a mismatched value).
    assert!(client.bool_value("d-typed", true));
    assert_eq!(client.int_value("d-typed", 55), 55);
    assert!((client.float_value("d-typed", 2.75) - 2.75).abs() < f64::EPSILON);

    // Attach hook recorder and check details + typed object_details<T>.
    let recorder = Arc::new(HookRecorder::default());
    api.add_hook(Arc::clone(&recorder) as Arc<dyn Hook>);

    let b = client.bool_details("d-typed", true);
    assert!(b.value);
    assert_eq!(b.reason, EvaluationReason::Disabled);
    assert_eq!(b.variant, None);
    assert_eq!(b.error_code, None);
    assert_eq!(b.flag_metadata.get_str("owner"), Some("client-a"));

    let s = client.string_details("d-noval", "caller-default");
    assert_eq!(s.value, "caller-default");
    assert_eq!(s.reason, EvaluationReason::Disabled);
    assert_eq!(s.variant, None);
    assert_eq!(s.error_code, None);
    assert_eq!(s.flag_metadata.get_str("owner"), Some("client-b"));

    let default_obj = FeaturePayload {
        tier: "pro".to_owned(),
        limit: 50,
    };
    let obj = client.object_details("d-typed", default_obj.clone());
    assert_eq!(obj.value, default_obj);
    assert_eq!(obj.reason, EvaluationReason::Disabled);
    assert_eq!(obj.variant, None);
    assert_eq!(obj.error_code, None);
    assert_eq!(obj.flag_metadata.get_str("owner"), Some("client-a"));

    assert_eq!(recorder.counts(), (3, 3, 0, 3));

    api.shutdown().await;
    server.shutdown().await;
}

// ============================================================================
// 2. PROVIDER_CONFIGURATION_CHANGED & flags_changed parity
// ============================================================================

#[test]
fn client_stream_state_gates_configuration_changed_on_flags_changed_not_version() {
    let retry = RetryPolicy::new(3, Duration::from_secs(1), Duration::from_secs(10), 0.0);
    let v1 = ConfigVersion::new(VERSION_V1).expect("v1");
    let v2 = ConfigVersion::new(VERSION_V2).expect("v2");

    let state = ClientStreamState::new(retry, retry);
    let (state, _) = state.transition(ClientStreamEvent::Start);
    let g1 = state.generation();
    let (state, _) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g1,
        context_rev: 0,
        version: Some(v1.clone()),
        etag: Some(Etag::new("\"e1\"").expect("e1")),
        flags_changed: true,
        ticket: None,
        stream_url: None,
    });

    // Poll 2: version & ETag changed, but flags_changed == false -> NO ConfigurationChanged!
    let (state, _) = state.transition(ClientStreamEvent::PollTimerFired);
    let g2 = state.generation();
    let (state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g2,
        context_rev: 0,
        version: Some(v2.clone()),
        etag: Some(Etag::new("\"e2\"").expect("e2")),
        flags_changed: false,
        ticket: None,
        stream_url: None,
    });
    assert!(
        !fx.iter().any(|e| matches!(
            e,
            ClientStreamEffect::EmitStatus {
                event: ProviderEvent::ConfigurationChanged,
                ..
            }
        )),
        "version change without flag diff must NOT emit ConfigurationChanged"
    );

    // Poll 3: version unchanged (v2 == v2), but flags_changed == true -> MUST emit ConfigurationChanged!
    let (state, _) = state.transition(ClientStreamEvent::PollTimerFired);
    let g3 = state.generation();
    let (_state, fx) = state.transition(ClientStreamEvent::BulkFetchSucceeded {
        generation: g3,
        context_rev: 0,
        version: Some(v2),
        etag: Some(Etag::new("\"e2\"").expect("e2")),
        flags_changed: true,
        ticket: None,
        stream_url: None,
    });
    assert!(
        fx.iter().any(|e| matches!(
            e,
            ClientStreamEffect::EmitStatus {
                event: ProviderEvent::ConfigurationChanged,
                fatal: false,
            }
        )),
        "flag diff MUST emit ConfigurationChanged even when version/ETag did not change"
    );
}

#[tokio::test]
async fn client_ofrep_emits_configuration_changed_only_on_actual_flag_diff() {
    let bulk_1 = serde_json::to_vec(&json!({
        "metadata": { "version": VERSION_V1 },
        "flags": [
            { "key": "f1", "value": true, "variant": "on", "reason": "STATIC" },
            { "key": "f2", "value": 1, "variant": "v1", "reason": "STATIC" }
        ]
    }))
    .expect("json");
    let bulk_2_same_flags_new_ver = serde_json::to_vec(&json!({
        "metadata": { "version": VERSION_V2 },
        "flags": [
            { "key": "f1", "value": true, "variant": "on", "reason": "STATIC" },
            { "key": "f2", "value": 1, "variant": "v1", "reason": "STATIC" }
        ]
    }))
    .expect("json");
    let bulk_3_changed_flags = serde_json::to_vec(&json!({
        "metadata": { "version": VERSION_V3 },
        "flags": [
            { "key": "f1", "value": false, "variant": "off", "reason": "STATIC" },
            { "key": "f3", "value": "added", "variant": "v1", "reason": "STATIC" }
        ]
    }))
    .expect("json");

    let client_server = MockServer::start(vec![
        MockReply::json(200, bulk_1).with_header("ETag", "\"c1\""),
        MockReply::json(200, bulk_2_same_flags_new_ver).with_header("ETag", "\"c2\""),
        MockReply::json(200, bulk_3_changed_flags).with_header("ETag", "\"c3\""),
    ])
    .await
    .expect("mock server");

    let client_cfg = FlagshipClientConfig::builder("0123456789abcdef0123456789abcdef", "app-c")
        .base_url(&client_server.base_url)
        .allow_insecure_http(true)
        .api_token("tok")
        .enable_sse(false)
        .poll_interval(Some(Duration::from_millis(30)))
        .build()
        .expect("cfg");
    let client_provider = FlagshipClientProvider::new(client_cfg).expect("provider");
    let client_api = StaticOpenFeature::new();
    let client_changes: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let cc = Arc::clone(&client_changes);
    let _sub = client_api.on(
        ProviderEvent::ConfigurationChanged,
        move |details: &EventDetails| {
            cc.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(details.flags_changed.clone());
        },
    );
    client_api
        .set_provider_and_wait(client_provider)
        .await
        .expect("client ready");

    wait_for(|| client_server.request_count() >= 3).await;
    sleep(Duration::from_millis(40)).await;
    {
        let recorded = client_changes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert_eq!(
            recorded.len(),
            1,
            "identical-flag poll with new version must not emit ConfigurationChanged; got {recorded:?}"
        );
        assert_eq!(
            recorded[0],
            vec!["f1".to_owned(), "f2".to_owned(), "f3".to_owned()]
        );
    }
    client_api.shutdown().await;
    client_server.shutdown().await;
}

#[test]
fn polling_state_gates_configuration_changed_on_flags_changed_not_version() {
    let retry = RetryPolicy::new(3, Duration::from_secs(1), Duration::from_secs(10), 0.0);
    let v1 = ConfigVersion::new(VERSION_V1).expect("v1");
    let v2 = ConfigVersion::new(VERSION_V2).expect("v2");

    let state = PollingState::new(Duration::from_secs(30), retry);
    let (state, _) = state.transition(PollingEvent::Start);
    let g1 = state.generation();
    let (state, _) = state.transition(PollingEvent::FetchSucceeded {
        generation: g1,
        response: PollingFetchOutcome::Updated {
            etag: Some(Etag::new("\"e1\"").expect("e1")),
            version: Some(v1),
            flags_changed: true,
        },
    });

    // Poll 2: version & ETag changed, but flags_changed == false -> NO ConfigurationChanged!
    let (state, _) = state.transition(PollingEvent::TimerFired);
    let g2 = state.generation();
    let (state, fx) = state.transition(PollingEvent::FetchSucceeded {
        generation: g2,
        response: PollingFetchOutcome::Updated {
            etag: Some(Etag::new("\"e2\"").expect("e2")),
            version: Some(v2.clone()),
            flags_changed: false,
        },
    });
    assert!(
        !fx.iter().any(|e| matches!(
            e,
            PollingEffect::EmitStatus {
                event: ProviderEvent::ConfigurationChanged,
                ..
            }
        )),
        "Server Local version change without flag diff must NOT emit ConfigurationChanged"
    );

    // Poll 3: version & ETag unchanged, but flags_changed == true -> MUST emit ConfigurationChanged!
    let (state, _) = state.transition(PollingEvent::TimerFired);
    let g3 = state.generation();
    let (_state, fx) = state.transition(PollingEvent::FetchSucceeded {
        generation: g3,
        response: PollingFetchOutcome::Updated {
            etag: Some(Etag::new("\"e2\"").expect("e2")),
            version: Some(v2),
            flags_changed: true,
        },
    });
    assert!(
        fx.iter().any(|e| matches!(
            e,
            PollingEffect::EmitStatus {
                event: ProviderEvent::ConfigurationChanged,
                fatal: false,
            }
        )),
        "Server Local flag diff MUST emit ConfigurationChanged even when version/ETag did not change"
    );
}

fn server_local_polling_mock_replies() -> Vec<MockReply> {
    let defs_1 = serde_json::to_vec(&json!({
        "metadata": { "version": VERSION_V1 },
        "flags": {
            "f1": {
                "key": "f1", "enabled": true, "default_variation": "on",
                "variations": { "on": true, "off": false }, "rules": []
            },
            "f2": {
                "key": "f2", "enabled": true, "default_variation": "v1",
                "variations": { "v1": 1 }, "rules": []
            },
            "f3": {
                "key": "f3", "enabled": true, "default_variation": "keep",
                "variations": { "keep": "same" }, "rules": []
            }
        }
    }))
    .unwrap_or_default();
    // Poll 2: new version & ETag, identical compiled flags (with reordered variation keys).
    let defs_2_same_flags_new_ver = format!(
        r#"{{
            "metadata": {{ "version": "{VERSION_V2}" }},
            "flags": {{
                "f1": {{
                    "key": "f1", "enabled": true, "default_variation": "on",
                    "variations": {{ "off": false, "on": true }}, "rules": []
                }},
                "f2": {{
                    "key": "f2", "enabled": true, "default_variation": "v1",
                    "variations": {{ "v1": 1 }}, "rules": []
                }},
                "f3": {{
                    "key": "f3", "enabled": true, "default_variation": "keep",
                    "variations": {{ "keep": "same" }}, "rules": []
                }}
            }}
        }}"#
    )
    .into_bytes();
    // Poll 3: version v3 with actual flag changes (f1 changed, f2 removed, f4 added).
    let defs_3_changed_flags = serde_json::to_vec(&json!({
        "metadata": { "version": VERSION_V3 },
        "flags": {
            "f1": {
                "key": "f1", "enabled": true, "default_variation": "off",
                "variations": { "on": true, "off": false }, "rules": []
            },
            "f3": {
                "key": "f3", "enabled": true, "default_variation": "keep",
                "variations": { "keep": "same" }, "rules": []
            },
            "f4": {
                "key": "f4", "enabled": true, "default_variation": "new",
                "variations": { "new": true }, "rules": []
            }
        }
    }))
    .unwrap_or_default();
    // Poll 4: same version v3 & ETag "s3", but f4 changed -> MUST still emit ConfigurationChanged!
    let defs_4_same_ver_changed_flag = serde_json::to_vec(&json!({
        "metadata": { "version": VERSION_V3 },
        "flags": {
            "f1": {
                "key": "f1", "enabled": true, "default_variation": "off",
                "variations": { "on": true, "off": false }, "rules": []
            },
            "f3": {
                "key": "f3", "enabled": true, "default_variation": "keep",
                "variations": { "keep": "same" }, "rules": []
            },
            "f4": {
                "key": "f4", "enabled": true, "default_variation": "new",
                "variations": { "new": false }, "rules": []
            }
        }
    }))
    .unwrap_or_default();

    vec![
        MockReply::json(200, defs_1).with_header("ETag", "\"s1\""),
        MockReply::json(200, defs_2_same_flags_new_ver).with_header("ETag", "\"s2\""),
        MockReply::json(200, defs_3_changed_flags).with_header("ETag", "\"s3\""),
        MockReply::json(200, defs_4_same_ver_changed_flag).with_header("ETag", "\"s3\""),
    ]
}

#[tokio::test]
async fn server_local_polling_populates_flags_changed() {
    let srv = MockServer::start(server_local_polling_mock_replies())
        .await
        .expect("mock server");

    let srv_cfg = FlagshipServerConfig::builder("0123456789abcdef0123456789abcdef", "app-s")
        .base_url(&srv.base_url)
        .allow_insecure_http(true)
        .api_token("tok")
        .with_local_evaluation(Duration::from_millis(30))
        .build()
        .expect("cfg");
    let srv_provider = FlagshipServerProvider::new(srv_cfg).expect("provider");
    let srv_api = OpenFeature::new();
    let srv_changes: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let sc = Arc::clone(&srv_changes);
    let _sub2 = srv_api.on(
        ProviderEvent::ConfigurationChanged,
        move |details: &EventDetails| {
            sc.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(details.flags_changed.clone());
        },
    );
    srv_api
        .set_provider_and_wait(srv_provider)
        .await
        .expect("server ready");

    wait_for(|| srv.request_count() >= 4).await;
    wait_for(|| {
        srv_changes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
            >= 2
    })
    .await;
    sleep(Duration::from_millis(40)).await;
    {
        let recorded = srv_changes.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(
            recorded.len(),
            2,
            "v1->v2 with identical flags must NOT emit ConfigurationChanged; got {recorded:?}"
        );
        assert_eq!(
            recorded[0],
            vec!["f1".to_owned(), "f2".to_owned(), "f4".to_owned()]
        );
        assert_eq!(recorded[1], vec!["f4".to_owned()]);
    }
    srv_api.shutdown().await;
    srv.shutdown().await;
}

// ============================================================================
// 3. Empty `targetingKey: ""` preservation
// ============================================================================

#[tokio::test]
async fn empty_targeting_key_preserved_shadows_lower_layers_and_evaluates_locally() {
    let empty_tk = EvaluationContext::new().with_targeting_key("");
    let normalized = normalize_context(&empty_tk).expect("normalize");
    assert_eq!(
        normalized.values().get("targetingKey"),
        Some(&serde_json::Value::String(String::new()))
    );

    // Dedicated `Some("")` shadows lower layer's `targetingKey` AND custom `"targetingKey"` field.
    let global = EvaluationContext::new()
        .with_targeting_key("global-user")
        .with("targetingKey", "custom-user");
    let view = ContextView::from_layers(Some(&global), None, None, Some(&empty_tk), None);
    assert!(validate_context_view(view).is_ok());
    let merged = normalize_context_view(view).expect("merged");
    assert_eq!(
        merged.values().get("targetingKey"),
        Some(&serde_json::Value::String(String::new()))
    );

    // Local evaluation matches `targetingKey equals ""` and hashes `""` deterministically
    // in split rollouts (never treating `""` as absent / random).
    let account = "0123456789abcdef0123456789abcdef";
    let seed = cloudflare_flagship::eval::rollout_seed(account, "empty-tk-rollout");
    let bucket = cloudflare_flagship::eval::rollout_bucket("", seed);
    let pct_above = (bucket + 0.01).min(99.99);
    let pct_at = bucket.max(0.01);

    let defs = serde_json::to_vec(&json!({
        "metadata": { "version": VERSION_V1 },
        "flags": {
            "empty-tk-eq": {
                "key": "empty-tk-eq",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": [{
                    "conditions": [{
                        "attribute": "targetingKey",
                        "operator": "equals",
                        "value": ""
                    }],
                    "serve_variation": "on"
                }]
            },
            "empty-tk-rollout": {
                "key": "empty-tk-rollout",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": [{
                    "conditions": [],
                    "rollout": { "percentage": pct_above, "attribute": "targetingKey" },
                    "serve_variation": "on"
                }]
            },
            "empty-tk-rollout-miss": {
                "key": "empty-tk-rollout-miss",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": [{
                    "conditions": [],
                    "rollout": { "percentage": pct_at, "attribute": "targetingKey" },
                    "serve_variation": "on"
                }]
            }
        }
    }))
    .expect("json");

    let srv = MockServer::start(vec![MockReply::json(200, defs)])
        .await
        .expect("mock server");
    let cfg = FlagshipServerConfig::builder(account, "app-tk")
        .base_url(&srv.base_url)
        .allow_insecure_http(true)
        .api_token("tok")
        .with_local_evaluation(Duration::from_secs(3600))
        .build()
        .expect("cfg");
    let provider = FlagshipServerProvider::new(cfg).expect("provider");
    let api = OpenFeature::new();
    api.set_context(global);
    api.set_provider_and_wait(provider).await.expect("ready");
    let client = api.client();

    let eq_res = client.bool_details("empty-tk-eq", false, &empty_tk);
    assert!(eq_res.value);
    assert_eq!(eq_res.reason, EvaluationReason::TargetingMatch);

    for _ in 0..20 {
        let split_res = client.bool_details("empty-tk-rollout", false, &empty_tk);
        assert!(split_res.value);
        assert_eq!(split_res.reason, EvaluationReason::Split);
    }

    // Confirm a rule seeded on a different flag key with percentage <= its exact bucket misses deterministically.
    let miss_seed = cloudflare_flagship::eval::rollout_seed(account, "empty-tk-rollout-miss");
    let miss_bucket = cloudflare_flagship::eval::rollout_bucket("", miss_seed);
    let miss_expected = miss_bucket < pct_at;
    for _ in 0..20 {
        let res = client.bool_details("empty-tk-rollout-miss", false, &empty_tk);
        assert_eq!(res.value, miss_expected);
    }

    api.shutdown().await;
    srv.shutdown().await;
}

// ============================================================================
// 4. Timestamp JS `toISOString()` + extended year parity
// ============================================================================

#[tokio::test]
async fn timestamp_js_iso_string_and_extended_year_parity() {
    let epoch = Timestamp::UNIX_EPOCH;
    assert_eq!(epoch.to_js_iso_string(), "1970-01-01T00:00:00.000Z");

    let sub_ms = Timestamp::new(1_700_000_000, 456_999_999).expect("ts");
    assert_eq!(sub_ms.to_js_iso_string(), "2023-11-14T22:13:20.456Z");

    let neg_year = Timestamp::parse_rfc3339("-0001-12-31T23:59:59Z").expect("neg");
    assert_eq!(neg_year.to_js_iso_string(), "-000001-12-31T23:59:59.000Z");

    let ext_year = Timestamp::parse_rfc3339("+10000-01-01T00:00:00.042900Z").expect("ext");
    assert_eq!(ext_year.to_js_iso_string(), "+010000-01-01T00:00:00.042Z");

    let ctx = EvaluationContext::new()
        .with("epoch", ContextValue::DateTime(epoch))
        .with("subMs", ContextValue::DateTime(sub_ms))
        .with("negYear", ContextValue::DateTime(neg_year))
        .with("extYear", ContextValue::DateTime(ext_year));

    assert!(validate_context_view(ctx.as_view()).is_ok());
    let norm = normalize_context(&ctx).expect("normalize");
    assert_eq!(norm.values()["epoch"], "1970-01-01T00:00:00.000Z");
    assert_eq!(norm.values()["subMs"], "2023-11-14T22:13:20.456Z");
    assert_eq!(norm.values()["negYear"], "-000001-12-31T23:59:59.000Z");
    assert_eq!(norm.values()["extYear"], "+010000-01-01T00:00:00.042Z");

    let defs = serde_json::to_vec(&json!({
        "metadata": { "version": VERSION_V1 },
        "flags": {
            "ts-match": {
                "key": "ts-match",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": [{
                    "conditions": [
                        { "attribute": "epoch", "operator": "equals", "value": "1970-01-01T00:00:00.000Z" },
                        { "attribute": "extYear", "operator": "equals", "value": "+010000-01-01T00:00:00.042Z" },
                        { "attribute": "subMs", "operator": "greater_than", "value": "2023-01-01T00:00:00.000Z" }
                    ],
                    "serve_variation": "on"
                }]
            }
        }
    }))
    .expect("json");

    let srv = MockServer::start(vec![MockReply::json(200, defs)])
        .await
        .expect("mock server");
    let cfg = FlagshipServerConfig::builder("0123456789abcdef0123456789abcdef", "app-ts")
        .base_url(&srv.base_url)
        .allow_insecure_http(true)
        .api_token("tok")
        .with_local_evaluation(Duration::from_secs(3600))
        .build()
        .expect("cfg");
    let provider = FlagshipServerProvider::new(cfg).expect("provider");
    let api = OpenFeature::new();
    api.set_provider_and_wait(provider).await.expect("ready");
    let client = api.client();

    assert!(client.bool_value("ts-match", false, &ctx));

    // Boundary JS Date timestamps (±8.64e15 ms) succeed in normalization, view validation,
    // and local evaluation.
    let min_js_ts = Timestamp::new(-8_640_000_000_000, 0).expect("min js date");
    let max_js_ts = Timestamp::new(8_640_000_000_000, 0).expect("max js date");
    let max_js_sub_ms = Timestamp::new(8_640_000_000_000, 999_999).expect("max js sub-ms");
    let boundary_ctx = EvaluationContext::new()
        .with("minJs", ContextValue::DateTime(min_js_ts))
        .with("maxJs", ContextValue::DateTime(max_js_ts))
        .with("maxJsSubMs", ContextValue::DateTime(max_js_sub_ms));
    assert!(normalize_context(&boundary_ctx).is_ok());
    assert!(validate_context_view(boundary_ctx.as_view()).is_ok());
    let boundary_details = client.bool_details("ts-match", false, &boundary_ctx);
    assert_eq!(boundary_details.error_code, None);

    // Out-of-range timestamps (year 300,000, -300,000, and ±1 ms past ±8.64e15 ms) are
    // rejected with InvalidContext across normalize_context, validate_context_view, and
    // local evaluation (matching JS `Invalid Date` rejection).
    let out_of_range = [
        Timestamp::parse_rfc3339("+300000-01-01T00:00:00Z").expect("year +300000"),
        Timestamp::parse_rfc3339("-300000-01-01T00:00:00Z").expect("year -300000"),
        Timestamp::new(-8_640_000_000_001, 999_000_000).expect("-8.64e15 - 1 ms"),
        Timestamp::new(8_640_000_000_000, 1_000_000).expect("+8.64e15 + 1 ms"),
    ];
    for bad_ts in out_of_range {
        let bad_ctx = EvaluationContext::new().with("when", ContextValue::DateTime(bad_ts));
        assert!(
            normalize_context(&bad_ctx).is_err(),
            "normalize_context must reject out-of-range timestamp {bad_ts:?}"
        );
        assert!(
            validate_context_view(bad_ctx.as_view()).is_err(),
            "validate_context_view must reject out-of-range timestamp {bad_ts:?}"
        );
        let details = client.bool_details("ts-match", false, &bad_ctx);
        assert_eq!(
            details.error_code,
            Some(EvaluationErrorCode::InvalidContext),
            "local evaluation must return InvalidContext for out-of-range timestamp {bad_ts:?}"
        );
    }

    api.shutdown().await;
    srv.shutdown().await;
}

// ============================================================================
// 5. Context validation parity
// ============================================================================

#[test]
fn context_validation_matches_data_plane_schemas() {
    // 20,000-char string (exceeds old 16 KiB cap, fits under 32 KiB payload cap).
    let long_str_ctx = EvaluationContext::new().with("bio", "a".repeat(20_000));
    assert!(normalize_context(&long_str_ctx).is_ok());
    assert!(validate_context_view(long_str_ctx.as_view()).is_ok());

    // 1,500-element array (exceeds old 1,000 cap, fits under 5,000 nodes & 32 KiB payload cap).
    let large_arr_ctx = EvaluationContext::new().with(
        "nums",
        ContextValue::Array(vec![ContextValue::Int(1); 1_500]),
    );
    assert!(normalize_context(&large_arr_ctx).is_ok());
    assert!(validate_context_view(large_arr_ctx.as_view()).is_ok());

    // Nested empty key and nested 300-char key are allowed.
    let mut nested = BTreeMap::new();
    nested.insert(String::new(), ContextValue::Int(1));
    nested.insert("k".repeat(300), ContextValue::Bool(true));
    let nested_ctx = EvaluationContext::new().with("a", ContextValue::Object(nested));
    assert!(normalize_context(&nested_ctx).is_ok());
    assert!(validate_context_view(nested_ctx.as_view()).is_ok());

    // Top-level empty key and >256 UTF-16 key are still rejected.
    let empty_top = EvaluationContext::new().with("", 1_i64);
    assert!(normalize_context(&empty_top).is_err());
    assert!(validate_context_view(empty_top.as_view()).is_err());

    let long_top = EvaluationContext::new().with("k".repeat(257), 1_i64);
    assert!(normalize_context(&long_top).is_err());
    assert!(validate_context_view(long_top.as_view()).is_err());
}

// ============================================================================
// 6. InMemoryProvider::resolve_float widens Value::Int
// ============================================================================

#[tokio::test]
async fn in_memory_provider_resolve_float_widens_int_on_details_and_fast_paths() {
    let api = OpenFeature::new();
    api.set_provider(InMemoryProvider::new([(
        "int-as-float",
        InMemoryFlag::static_value("v-int", 42_i64),
    )]));
    let client = api.client();
    let ctx = context!(targeting_key: "u1");

    // Zero-hook fast path.
    assert!((client.float_value("int-as-float", 0.0, &ctx) - 42.0).abs() < f64::EPSILON);

    // Sync details path.
    let sync_details = client.float_details("int-as-float", 0.0, &ctx);
    assert!((sync_details.value - 42.0).abs() < f64::EPSILON);
    assert_eq!(sync_details.reason, EvaluationReason::Static);
    assert_eq!(sync_details.variant.as_deref(), Some("v-int"));
    assert_eq!(sync_details.error_code, None);

    // Async path.
    let async_val = client.float_value_async("int-as-float", 0.0, &ctx).await;
    assert!((async_val - 42.0).abs() < f64::EPSILON);

    api.shutdown().await;
}

// ============================================================================
// 7. HTTP retry policy parity (425 / 501 / 5xx retryable; 5xx PARSE_ERROR not)
// ============================================================================

#[tokio::test]
async fn retry_policy_retries_425_and_501_but_not_500_parse_error() {
    for code in [408_u16, 425, 429, 500, 501, 502, 503, 504, 599] {
        assert!(
            is_retryable_status(StatusCode::from_u16(code).expect("status")),
            "status {code} must be retryable"
        );
    }
    for code in [400_u16, 401, 403, 404, 422] {
        assert!(
            !is_retryable_status(StatusCode::from_u16(code).expect("status")),
            "status {code} must not be retryable"
        );
    }

    let server = MockServer::start(vec![
        MockReply::json(425, b"{}".to_vec()),
        MockReply::json(200, b"{\"ok\":true}".to_vec()),
        MockReply::json(501, b"{}".to_vec()),
        MockReply::json(200, b"{\"ok\":true}".to_vec()),
        MockReply::json(
            500,
            br#"{"errorCode":"PARSE_ERROR","errorDetails":"invalid rule"}"#.to_vec(),
        ),
        MockReply::json(200, b"{\"should_not_be_reached\":true}".to_vec()),
    ])
    .await
    .expect("mock server");

    let transport = HttpTransport::new(
        HttpTransportConfig {
            request_timeout: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(5),
            retry_policy: RetryPolicy::new(
                2,
                Duration::from_millis(5),
                Duration::from_millis(20),
                0.0,
            ),
            allow_insecure_http: true,
            ..HttpTransportConfig::default()
        },
        SystemClock::shared(),
        None,
    )
    .expect("transport");

    let url = format!("{}/test", server.base_url);
    let build_req = || {
        Request::builder()
            .method(Method::GET)
            .uri(&url)
            .body(Vec::new())
            .map_err(|e| {
                cloudflare_flagship::providers::TransportError::InvalidRequest(e.to_string())
            })
    };

    let r1 = transport
        .execute_with_retry(build_req, None)
        .await
        .expect("425 retries to 200");
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(server.request_count(), 2);

    let r2 = transport
        .execute_with_retry(build_req, None)
        .await
        .expect("501 retries to 200");
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(server.request_count(), 4);

    let r3 = transport
        .execute_with_retry(build_req, None)
        .await
        .expect("500 PARSE_ERROR returned immediately without retry");
    assert_eq!(r3.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        server.request_count(),
        5,
        "500 PARSE_ERROR must NOT be retried"
    );

    server.shutdown().await;
}

// ============================================================================
// 8. 32 MiB definitions / OFREP bulk cap vs 1 MiB /evaluate cap
// ============================================================================

#[tokio::test]
async fn definitions_and_ofrep_bulk_accept_over_1mib_up_to_32mib_while_evaluate_caps_at_1mib() {
    // Codec-level checks with a 1.5 MiB body.
    let over_1mib = MAX_RESPONSE_BODY_BYTES + 512 * 1024;

    let mut defs_body = br#"{"flags":{"big":{"key":"big","enabled":true,"default_variation":"on","variations":{"on":true},"rules":[]}}}"#.to_vec();
    defs_body.resize(over_1mib, b' ');
    let defs_resp = Response::builder()
        .status(StatusCode::OK)
        .body(defs_body.clone())
        .expect("resp");
    assert!(parse_definitions_response(&defs_resp, 1_700_000_000).is_ok());

    let mut bulk_body =
        br#"{"flags":[{"key":"big","value":true,"variant":"on","reason":"STATIC"}]}"#.to_vec();
    bulk_body.resize(over_1mib, b' ');
    let bulk_resp = Response::builder()
        .status(StatusCode::OK)
        .body(bulk_body)
        .expect("resp");
    assert!(parse_ofrep_bulk_response(&bulk_resp, 1_700_000_000).is_ok());

    let mut eval_body =
        br#"{"flagKey":"big","value":true,"variant":"on","reason":"STATIC"}"#.to_vec();
    eval_body.resize(over_1mib, b' ');
    let eval_resp = Response::builder()
        .status(StatusCode::OK)
        .body(eval_body)
        .expect("resp");
    assert_eq!(
        parse_evaluate_response(&eval_resp, 1_700_000_000).unwrap_err(),
        CodecError::ResponseTooLarge {
            status: StatusCode::OK,
            limit: MAX_RESPONSE_BODY_BYTES,
        }
    );

    // Config mode ceilings: Remote caps at 1 MiB; Local and Client accept up to 32 MiB.
    assert!(
        FlagshipServerConfig::builder("acct", "app")
            .max_body_bytes(MAX_RESPONSE_BODY_BYTES)
            .build()
            .is_ok()
    );
    assert!(
        FlagshipServerConfig::builder("acct", "app")
            .max_body_bytes(MAX_RESPONSE_BODY_BYTES + 1)
            .build()
            .is_err()
    );
    assert!(
        FlagshipServerConfig::builder("acct", "app")
            .mode(ServerEvaluationMode::Local)
            .max_body_bytes(MAX_DEFINITIONS_BODY_BYTES)
            .build()
            .is_ok()
    );
    assert!(
        FlagshipServerConfig::builder("acct", "app")
            .mode(ServerEvaluationMode::Local)
            .max_body_bytes(MAX_DEFINITIONS_BODY_BYTES + 1)
            .build()
            .is_err()
    );
    assert!(
        FlagshipClientConfig::builder("acct", "app")
            .max_body_bytes(MAX_DEFINITIONS_BODY_BYTES)
            .build()
            .is_ok()
    );
    assert!(
        FlagshipClientConfig::builder("acct", "app")
            .max_body_bytes(MAX_DEFINITIONS_BODY_BYTES + 1)
            .build()
            .is_err()
    );

    // Real HTTP loopback load of a >1 MiB `/definitions` payload with default Local config.
    let srv = MockServer::start(vec![MockReply::json(200, defs_body)])
        .await
        .expect("mock server");
    let cfg = FlagshipServerConfig::builder("0123456789abcdef0123456789abcdef", "app-big")
        .base_url(&srv.base_url)
        .allow_insecure_http(true)
        .api_token("tok")
        .with_local_evaluation(Duration::from_secs(3600))
        .build()
        .expect("cfg");
    let provider = FlagshipServerProvider::new(cfg).expect("provider");
    let api = OpenFeature::new();
    api.set_provider_and_wait(provider)
        .await
        .expect("1.5 MiB definitions should load cleanly");
    assert!(
        api.client()
            .bool_value("big", false, &EvaluationContext::new())
    );

    // Keep unused enqueue helper exercised cleanly.
    srv.enqueue(MockReply::json(304, Vec::new()));
    api.shutdown().await;
    srv.shutdown().await;
}

#[tokio::test]
async fn p2_1_local_mode_silently_filters_unsupported_metadata_matching_remote() {
    let definitions_body = serde_json::to_vec(&json!({
        "metadata": { "version": VERSION_V1 },
        "flags": {
            "enabled-mixed": {
                "key": "enabled-mixed",
                "enabled": true,
                "default_variation": "on",
                "variations": { "on": true },
                "metadata": {
                    "owner": "platform",
                    "tier": 2,
                    "nested": { "ignored": true },
                    "arr": [1, 2],
                    "nil": null
                },
                "rules": []
            },
            "disabled-nested": {
                "key": "disabled-nested",
                "enabled": false,
                "default_variation": "off",
                "variations": { "off": "server-off" },
                "metadata": {
                    "owner": "ops",
                    "nested": { "bad": true },
                    "arr": ["x"]
                },
                "rules": []
            }
        }
    }))
    .expect("encode definitions");

    let local_srv = MockServer::start(vec![
        MockReply::json(200, definitions_body).with_header("ETag", "\"v1\""),
    ])
    .await
    .expect("start local server");

    let local_cfg = FlagshipServerConfig::builder("acct-p21", "app-p21")
        .base_url(&local_srv.base_url)
        .allow_insecure_http(true)
        .api_token("tok")
        .with_local_evaluation(Duration::from_secs(3600))
        .build()
        .expect("local cfg");
    let local_provider = FlagshipServerProvider::new(local_cfg).expect("local provider");
    let local_api = OpenFeature::new();
    local_api
        .set_provider_and_wait(local_provider)
        .await
        .expect("local init");

    let client = local_api.client();
    let empty = EvaluationContext::new();
    let enabled = client.bool_details("enabled-mixed", false, &empty);
    assert!(enabled.value);
    assert_eq!(enabled.error_code, None);
    assert_eq!(enabled.reason, EvaluationReason::Static);
    assert_eq!(enabled.flag_metadata.get_str("owner"), Some("platform"));
    assert_eq!(enabled.flag_metadata.get_i64("tier"), Some(2));
    assert_eq!(enabled.flag_metadata.len(), 2);

    // Disabled flag with nested metadata returns caller default + filtered valid metadata.
    let disabled = client.bool_details("disabled-nested", true, &empty);
    assert!(disabled.value);
    assert_eq!(disabled.error_code, None);
    assert_eq!(disabled.reason, EvaluationReason::Disabled);
    assert_eq!(disabled.variant, None);
    assert_eq!(disabled.flag_metadata.get_str("owner"), Some("ops"));
    assert_eq!(disabled.flag_metadata.len(), 1);

    local_api.shutdown().await;
    local_srv.shutdown().await;
}

#[test]
fn p2_2_remote_evaluate_distinguishes_explicit_null_value_from_absent_value() {
    let explicit_null = Response::builder()
        .status(StatusCode::OK)
        .body(br#"{"flagKey":"f","value":null,"variant":"nil","reason":"STATIC"}"#.to_vec())
        .expect("resp");
    let parsed = parse_evaluate_response(&explicit_null, 1_700_000_000)
        .expect("explicit JSON null value must succeed");
    assert_eq!(parsed.value, Some(Value::Null));
    assert_eq!(parsed.variant.as_deref(), Some("nil"));
    assert_eq!(parsed.reason, "STATIC");

    let absent_value = Response::builder()
        .status(StatusCode::OK)
        .body(br#"{"flagKey":"f","reason":"STATIC"}"#.to_vec())
        .expect("resp");
    let err = parse_evaluate_response(&absent_value, 1_700_000_000)
        .expect_err("absent value on non-DISABLED response must fail with ParseError");
    assert!(matches!(err, CodecError::ParseError { .. }));

    let disabled_absent = Response::builder()
        .status(StatusCode::OK)
        .body(br#"{"flagKey":"f","reason":"DISABLED"}"#.to_vec())
        .expect("resp");
    let disabled_parsed = parse_evaluate_response(&disabled_absent, 1_700_000_000)
        .expect("absent value on DISABLED response remains valid");
    assert_eq!(disabled_parsed.value, None);
    assert_eq!(disabled_parsed.reason, "DISABLED");
}

#[tokio::test]
async fn p2_3_object_details_after_hook_failure_on_disabled_flag_clears_metadata_consistently() {
    struct FailingAfterHook {
        finally_meta_empty: Arc<std::sync::atomic::AtomicBool>,
        finally_called: Arc<AtomicUsize>,
    }

    impl Hook for FailingAfterHook {
        fn after(
            &self,
            _ctx: &HookContext<'_>,
            details: &EvaluationDetails<Value>,
            _hints: &HookHints,
        ) -> Result<(), EvaluationError> {
            assert_eq!(details.reason, EvaluationReason::Disabled);
            assert_eq!(details.flag_metadata.get_str("owner"), Some("ops"));
            Err(EvaluationError::general(
                "after hook rejected disabled flag",
            ))
        }

        fn finally(
            &self,
            _ctx: &HookContext<'_>,
            details: &EvaluationDetails<Value>,
            _hints: &HookHints,
        ) {
            self.finally_called.fetch_add(1, Ordering::SeqCst);
            self.finally_meta_empty
                .store(details.flag_metadata.is_empty(), Ordering::SeqCst);
        }
    }

    let definitions_body = serde_json::to_vec(&json!({
        "metadata": { "version": VERSION_V1 },
        "flags": {
            "disabled-obj": {
                "key": "disabled-obj",
                "enabled": false,
                "default_variation": "off",
                "variations": { "off": { "tier": "server", "limit": 99 } },
                "metadata": { "owner": "ops", "tier": 3 },
                "rules": []
            }
        }
    }))
    .expect("encode definitions");

    let srv = MockServer::start(vec![
        MockReply::json(200, definitions_body).with_header("ETag", "\"v1\""),
    ])
    .await
    .expect("start mock server");

    let cfg = FlagshipServerConfig::builder("acct-p23", "app-p23")
        .base_url(&srv.base_url)
        .allow_insecure_http(true)
        .api_token("tok")
        .with_local_evaluation(Duration::from_secs(3600))
        .build()
        .expect("cfg");
    let provider = FlagshipServerProvider::new(cfg).expect("provider");
    let api = OpenFeature::new();
    api.set_provider_and_wait(provider)
        .await
        .expect("init provider");

    let finally_meta_empty = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let finally_called = Arc::new(AtomicUsize::new(0));
    let client = api.client();
    client.add_hook(Arc::new(FailingAfterHook {
        finally_meta_empty: Arc::clone(&finally_meta_empty),
        finally_called: Arc::clone(&finally_called),
    }));

    let fallback = FeaturePayload {
        tier: "default".to_owned(),
        limit: 1,
    };
    let details =
        client.object_details("disabled-obj", fallback.clone(), &EvaluationContext::new());
    assert_eq!(details.value, fallback);
    assert_eq!(details.reason, EvaluationReason::Error);
    assert_eq!(details.error_code, Some(EvaluationErrorCode::General));
    assert_eq!(details.variant, None);
    assert!(
        details.flag_metadata.is_empty(),
        "caller must receive empty flag_metadata when after hook fails on disabled object flag"
    );
    assert_eq!(finally_called.load(Ordering::SeqCst), 1);
    assert!(
        finally_meta_empty.load(Ordering::SeqCst),
        "finally hook must also receive empty flag_metadata"
    );

    api.shutdown().await;
    srv.shutdown().await;
}

#[tokio::test]
async fn p2_4_mixed_targeting_key_precedence_across_layers_and_local_eval() {
    let global = EvaluationContext::new().with_targeting_key("alice");
    let inv_empty = EvaluationContext::new().with("targetingKey", "");
    let view = ContextView::from_layers(Some(&global), None, None, Some(&inv_empty), None);

    assert_eq!(view.targeting_key(), Some(""));
    assert!(validate_context_view(view).is_ok());
    let norm = normalize_context_view(view).expect("normalize view");
    assert_eq!(norm.targeting_key(), Some(""));
    assert_eq!(norm.values().get("targetingKey"), Some(&json!("")));

    // Higher-priority non-string custom `"targetingKey": 123` overrides global dedicated `"alice"`.
    let inv_int = EvaluationContext::new().with("targetingKey", 123_i64);
    let int_view = ContextView::from_layers(Some(&global), None, None, Some(&inv_int), None);
    assert_eq!(int_view.targeting_key(), None);
    assert!(validate_context_view(int_view).is_ok());
    let norm_int = normalize_context_view(int_view).expect("normalize int view");
    assert_eq!(norm_int.values().get("targetingKey"), Some(&json!(123)));

    // Higher-priority invalid custom `"targetingKey": NaN` MUST fail validation even when global has dedicated `"alice"`.
    let inv_nan = EvaluationContext::new().with("targetingKey", f64::NAN);
    let nan_view = ContextView::from_layers(Some(&global), None, None, Some(&inv_nan), None);
    assert!(validate_context_view(nan_view).is_err());
    assert!(normalize_context_view(nan_view).is_err());

    // End-to-end Local mode evaluation with global dedicated `"alice"` + invocation `.with("targetingKey", "")`.
    let defs = serde_json::to_vec(&json!({
        "metadata": { "version": VERSION_V1 },
        "flags": {
            "tk-match": {
                "key": "tk-match",
                "enabled": true,
                "default_variation": "other",
                "variations": { "other": "other", "alice": "alice", "empty": "empty", "num": "num", "eu": "eu" },
                "rules": [
                    {
                        "conditions": [{ "attribute": "targetingKey", "operator": "equals", "value": "" }],
                        "serve_variation": "empty"
                    },
                    {
                        "conditions": [{ "attribute": "targetingKey", "operator": "equals", "value": "123" }],
                        "serve_variation": "num"
                    },
                    {
                        "conditions": [{ "attribute": "targetingKey.region", "operator": "equals", "value": "eu" }],
                        "serve_variation": "eu"
                    },
                    {
                        "conditions": [{ "attribute": "targetingKey", "operator": "equals", "value": "alice" }],
                        "serve_variation": "alice"
                    }
                ]
            }
        }
    }))
    .expect("encode defs");

    let srv = MockServer::start(vec![
        MockReply::json(200, defs).with_header("ETag", "\"v1\""),
    ])
    .await
    .expect("start srv");
    let cfg = FlagshipServerConfig::builder("acct-p24", "app-p24")
        .base_url(&srv.base_url)
        .allow_insecure_http(true)
        .api_token("tok")
        .with_local_evaluation(Duration::from_secs(3600))
        .build()
        .expect("cfg");
    let provider = FlagshipServerProvider::new(cfg).expect("provider");
    let api = OpenFeature::new();
    api.set_provider_and_wait(provider).await.expect("init");
    api.set_context(global);
    let client = api.client();

    assert_eq!(
        client.string_value("tk-match", "fallback", &inv_empty),
        "empty"
    );
    assert_eq!(client.string_value("tk-match", "fallback", &inv_int), "num");

    let mut tk_obj = BTreeMap::new();
    tk_obj.insert("region".to_owned(), ContextValue::String("eu".to_owned()));
    let inv_obj = EvaluationContext::new().with("targetingKey", ContextValue::Object(tk_obj));
    assert_eq!(client.string_value("tk-match", "fallback", &inv_obj), "eu");

    api.shutdown().await;
    srv.shutdown().await;
}

#[tokio::test]
async fn p2_5_remote_404_preserves_explicit_error_code_and_rejects_whitespace_flag_key() {
    let srv = MockServer::start(vec![
        MockReply::json(
            404,
            br#"{"errorCode":"GENERAL","error":"App not found"}"#.to_vec(),
        ),
        MockReply::json(404, br#"{"error":"Missing flag"}"#.to_vec()),
    ])
    .await
    .expect("start srv");

    let cfg = FlagshipServerConfig::builder("acct-p25", "app-p25")
        .base_url(&srv.base_url)
        .allow_insecure_http(true)
        .api_token("tok")
        .build()
        .expect("cfg");
    let provider = FlagshipServerProvider::new(cfg).expect("provider");
    let api = OpenFeature::new();
    api.set_provider(provider);
    let client = api.client();

    // 404 with explicit `{"errorCode": "GENERAL"}` honors General instead of overriding to FlagNotFound.
    let explicit = client
        .bool_details_async("my-flag", false, &EvaluationContext::new())
        .await;
    assert_eq!(explicit.error_code, Some(EvaluationErrorCode::General));

    // 404 without explicit `errorCode` defaults to FlagNotFound.
    let implicit = client
        .bool_details_async("my-flag", false, &EvaluationContext::new())
        .await;
    assert_eq!(implicit.error_code, Some(EvaluationErrorCode::FlagNotFound));

    // Leading/trailing whitespace in flag_key is rejected rather than silently rewritten to `"f"`.
    let ws = client
        .bool_details_async(" f ", false, &EvaluationContext::new())
        .await;
    assert_eq!(ws.error_code, Some(EvaluationErrorCode::General));
    assert_eq!(
        srv.requests.load(Ordering::SeqCst),
        2,
        "whitespace-padded flag_key must be rejected client-side without issuing a trimmed GET"
    );

    api.shutdown().await;
    srv.shutdown().await;
}
