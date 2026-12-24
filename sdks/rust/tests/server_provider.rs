//! Real-HTTP loopback fault-injection, caching, local polling, security, and
//! telemetry integration tests for Milestone 4 Core (`HttpTransport`,
//! `FlagshipServerProvider`, and `TelemetryHook`).

use std::collections::{BTreeMap, VecDeque};
use std::fmt::{self, Write as _};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cloudflare_flagship::hooks::{LoggingHook, TelemetryHook};
use cloudflare_flagship::openfeature::{
    ClientMetadata, ContextValue, EvaluationContext, EvaluationDetails, EvaluationError,
    EvaluationErrorCode, EvaluationReason, EventDetails, FlagMetadata, FlagType, Hook, HookContext,
    HookData, HookHints, ProviderEvent, ProviderMetadata, ProviderStatus, Timestamp, Value,
    context,
};
use cloudflare_flagship::proto::{
    AuthFailurePolicy, EventTicket, MAX_CONTEXT_ATTRIBUTES, MAX_CONTEXT_DEPTH,
    MAX_CONTEXT_PAYLOAD_BYTES, MAX_DEFINITIONS_BODY_BYTES, MAX_ERROR_BODY_BYTES,
    MAX_RESPONSE_BODY_BYTES, RetryPolicy, build_sse_connect_request,
};
use cloudflare_flagship::providers::{
    FlagshipServerConfig, FlagshipServerProvider, HeaderFactory, HttpTransport,
    HttpTransportConfig, ServerEvaluationMode, TransportError,
};
use cloudflare_flagship::runtime::clock::{Clock, ManualClock, SystemClock, sleep, timeout};
use cloudflare_flagship::runtime::tasks;
use http::header::{AUTHORIZATION, HeaderValue};
use http::{HeaderMap, Method, Request, StatusCode};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Metadata, Subscriber, span};
use url::Url;

const CANARY_TOKEN: &str = "CANARY_TOKEN_9f8a";
const CANARY_TARGETING_KEY: &str = "CANARY_TARGETING_KEY_4d1e";
const CANARY_ATTR_SECRET: &str = "CANARY_ATTR_SECRET_7a9c";
const CANARY_TICKET: &str = "CANARY_TICKET_7b2c0123456789abcdef012345678";
const VERSION_V1: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const VERSION_V2: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

// ============================================================================
// Minimal Loopback Raw TCP/HTTP Fault-Injection Mock Server
// ============================================================================

#[derive(Debug, Clone)]
struct CapturedRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

enum MockResponse {
    Http {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    Chunked {
        status: u16,
        headers: Vec<(String, String)>,
        chunks: Vec<Vec<u8>>,
        finish: bool,
    },
    Stall {
        release: oneshot::Receiver<()>,
    },
    StallMidBody {
        status: u16,
        headers: Vec<(String, String)>,
        content_length: usize,
        initial_body: Vec<u8>,
        release: oneshot::Receiver<()>,
    },
    Gated {
        gate: oneshot::Receiver<()>,
        inner: Box<Self>,
    },
    /// Accepts and records the request immediately, notifies waiters, then
    /// waits for `release` before writing the HTTP response.
    HoldResponse {
        release: oneshot::Receiver<()>,
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    /// Accepts and records the request immediately, sleeps for `delay`, then
    /// writes the HTTP response.
    DelayedHttp {
        delay: Duration,
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    ResetConnection,
}

impl MockResponse {
    fn json(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self::Http {
            status,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: body.into(),
        }
    }

    fn gated(self, gate: oneshot::Receiver<()>) -> Self {
        Self::Gated {
            gate,
            inner: Box::new(self),
        }
    }

    fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        match &mut self {
            Self::Http { headers, .. }
            | Self::Chunked { headers, .. }
            | Self::StallMidBody { headers, .. }
            | Self::HoldResponse { headers, .. }
            | Self::DelayedHttp { headers, .. } => {
                headers.push((name.into(), value.into()));
            }
            Self::Gated { inner, .. } => {
                let updated = std::mem::replace(inner.as_mut(), Self::ResetConnection)
                    .with_header(name, value);
                *inner.as_mut() = updated;
            }
            Self::Stall { .. } | Self::ResetConnection => {}
        }
        self
    }
}

struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    request_notify: Arc<Notify>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl MockServer {
    async fn start(responses: Vec<MockResponse>) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|err| format!("bind loopback listener: {err}"))?;
        let addr = listener
            .local_addr()
            .map_err(|err| format!("listener local addr: {err}"))?;
        let base_url = format!("http://{addr}");

        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let request_notify = Arc::new(Notify::new());
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        let requests_clone = Arc::clone(&requests);
        let notify_clone = Arc::clone(&request_notify);

        let _handle = tasks::spawn(async move {
            loop {
                // Pop the next scripted response upfront so `Gated` can hold
                // off `listener.accept()` (and `request_count()`) until released.
                let mut next = queue
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .pop_front()
                    .unwrap_or_else(|| MockResponse::json(500, b"{}".to_vec()));

                while let MockResponse::Gated { gate, inner } = next {
                    let proceed = tokio::select! {
                        biased;
                        _ = &mut shutdown_rx => false,
                        _ = gate => true,
                    };
                    if !proceed {
                        return;
                    }
                    next = *inner;
                }

                let accept_res = tokio::select! {
                    biased;
                    _ = &mut shutdown_rx => break,
                    res = listener.accept() => res,
                };
                let Ok((stream, _)) = accept_res else {
                    break;
                };

                let Some(captured) = read_http_request(&stream).await else {
                    queue
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push_front(next);
                    continue;
                };
                requests_clone
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(captured);

                if !write_mock_response(stream, next, &notify_clone, &mut shutdown_rx).await {
                    break;
                }
            }
        });

        Ok(Self {
            base_url,
            requests,
            request_notify,
            shutdown: Some(shutdown_tx),
        })
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }

    fn requests(&self) -> Vec<CapturedRequest> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn request_count(&self) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    async fn wait_for_requests(&self, count: usize) -> Result<(), &'static str> {
        let deadline = Duration::from_secs(5);
        timeout(deadline, async {
            loop {
                let notified = self.request_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.request_count() >= count {
                    return;
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| "timed out waiting for mock server requests")
    }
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

fn format_http_head(status: u16, framing_header: &str, headers: Vec<(String, String)>) -> String {
    let reason = StatusCode::from_u16(status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or("Status");
    let mut head =
        format!("HTTP/1.1 {status} {reason}\r\n{framing_header}\r\nConnection: close\r\n");
    for (k, v) in headers {
        let _ = write!(head, "{k}: {v}\r\n");
    }
    head.push_str("\r\n");
    head
}

async fn write_http_response(
    stream: &TcpStream,
    status: u16,
    headers: Vec<(String, String)>,
    body: &[u8],
) {
    let head = format_http_head(status, &format!("Content-Length: {}", body.len()), headers);
    let _ = tcp_write_all(stream, head.as_bytes()).await;
    let _ = tcp_write_all(stream, body).await;
}

async fn write_chunked_response(
    stream: &TcpStream,
    status: u16,
    headers: Vec<(String, String)>,
    chunks: Vec<Vec<u8>>,
    finish: bool,
) {
    let head = format_http_head(status, "Transfer-Encoding: chunked", headers);
    let _ = tcp_write_all(stream, head.as_bytes()).await;
    for chunk in chunks {
        let header = format!("{:x}\r\n", chunk.len());
        if tcp_write_all(stream, header.as_bytes()).await.is_err()
            || tcp_write_all(stream, &chunk).await.is_err()
            || tcp_write_all(stream, b"\r\n").await.is_err()
        {
            break;
        }
    }
    if finish {
        let _ = tcp_write_all(stream, b"0\r\n\r\n").await;
    }
}

async fn write_mock_response(
    stream: TcpStream,
    response: MockResponse,
    notify: &Notify,
    shutdown_rx: &mut oneshot::Receiver<()>,
) -> bool {
    match response {
        MockResponse::Http {
            status,
            headers,
            body,
        } => {
            write_http_response(&stream, status, headers, &body).await;
            notify.notify_waiters();
            true
        }
        MockResponse::Chunked {
            status,
            headers,
            chunks,
            finish,
        } => {
            write_chunked_response(&stream, status, headers, chunks, finish).await;
            notify.notify_waiters();
            true
        }
        MockResponse::Stall { release } => {
            notify.notify_waiters();
            let keep_going = tokio::select! {
                biased;
                _ = shutdown_rx => false,
                _ = release => true,
            };
            drop(stream);
            keep_going
        }
        MockResponse::StallMidBody {
            status,
            headers,
            content_length,
            initial_body,
            release,
        } => {
            let head = format_http_head(
                status,
                &format!("Content-Length: {content_length}"),
                headers,
            );
            let _ = tcp_write_all(&stream, head.as_bytes()).await;
            if !initial_body.is_empty() {
                let _ = tcp_write_all(&stream, &initial_body).await;
            }
            notify.notify_waiters();
            let keep_going = tokio::select! {
                biased;
                _ = shutdown_rx => false,
                _ = release => true,
            };
            drop(stream);
            keep_going
        }
        MockResponse::HoldResponse {
            release,
            status,
            headers,
            body,
        } => {
            notify.notify_waiters();
            let keep_going = tokio::select! {
                biased;
                _ = shutdown_rx => false,
                _ = release => true,
            };
            if keep_going {
                write_http_response(&stream, status, headers, &body).await;
            }
            keep_going
        }
        MockResponse::DelayedHttp {
            delay,
            status,
            headers,
            body,
        } => {
            notify.notify_waiters();
            let keep_going = tokio::select! {
                biased;
                _ = shutdown_rx => false,
                () = sleep(delay) => true,
            };
            if keep_going {
                write_http_response(&stream, status, headers, &body).await;
            }
            keep_going
        }
        MockResponse::ResetConnection | MockResponse::Gated { .. } => {
            drop(stream);
            notify.notify_waiters();
            true
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

async fn read_http_request(stream: &TcpStream) -> Option<CapturedRequest> {
    let mut raw = Vec::new();
    let mut buf = [0_u8; 4096];

    let headers_end = loop {
        let n = tcp_read(stream, &mut buf).await.ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(buf.get(..n)?);
        if let Some(pos) = find_bytes(&raw, b"\r\n\r\n") {
            break pos;
        }
    };

    let head_str = String::from_utf8_lossy(raw.get(..headers_end)?).into_owned();
    let mut lines = head_str.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();

    let mut headers = Vec::new();
    let mut content_length: usize = 0;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let trimmed_name = name.trim().to_owned();
            let trimmed_val = value.trim().to_owned();
            if trimmed_name.eq_ignore_ascii_case("content-length") {
                content_length = trimmed_val.parse().unwrap_or(0);
            }
            headers.push((trimmed_name, trimmed_val));
        }
    }

    let body_start = headers_end + 4;
    while raw.len() < body_start + content_length {
        let n = tcp_read(stream, &mut buf).await.ok()?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(buf.get(..n)?);
    }
    let body_end = (body_start + content_length).min(raw.len());
    let body = raw.get(body_start..body_end)?.to_vec();

    Some(CapturedRequest {
        method,
        target,
        headers,
        body,
    })
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn remote_builder(base_url: &str) -> cloudflare_flagship::providers::FlagshipServerConfigBuilder {
    FlagshipServerConfig::builder("acct-123", "app-456")
        .base_url(base_url)
        .allow_insecure_http(true)
        .retry_policy(RetryPolicy::new(0, Duration::ZERO, Duration::ZERO, 0.0))
        .request_timeout(Duration::from_secs(5))
}

fn definitions_payload(version: &str, dark_mode_default: bool, beta_rollout_pct: f64) -> Vec<u8> {
    let default_var = if dark_mode_default { "on" } else { "off" };
    serde_json::to_vec(&serde_json::json!({
        "metadata": { "version": version },
        "flags": {
            "dark-mode": {
                "key": "dark-mode",
                "enabled": true,
                "default_variation": default_var,
                "variations": { "on": true, "off": false },
                "metadata": { "owner": "ui", "contextId": "flag-ctx-dark" },
                "rules": [
                    {
                        "conditions": [
                            { "attribute": "plan", "operator": "equals", "value": "enterprise" }
                        ],
                        "serve_variation": "on"
                    }
                ]
            },
            "max-items": {
                "key": "max-items",
                "enabled": true,
                "default_variation": "ten",
                "variations": { "ten": 10 },
                "rules": []
            },
            "ratio": {
                "key": "ratio",
                "enabled": true,
                "default_variation": "half",
                "variations": { "half": 0.5 },
                "rules": []
            },
            "greeting": {
                "key": "greeting",
                "enabled": true,
                "default_variation": "hello",
                "variations": { "hello": "welcome" },
                "rules": []
            },
            "beta-rollout": {
                "key": "beta-rollout",
                "enabled": true,
                "default_variation": "off",
                "variations": { "on": true, "off": false },
                "rules": [
                    {
                        "conditions": [],
                        "serve_variation": "on",
                        "rollout": { "percentage": beta_rollout_pct, "attribute": "targetingKey" }
                    }
                ]
            }
        }
    }))
    .unwrap_or_default()
}

// ============================================================================
// 1. Remote Evaluation Tests (GET/POST, Header Precedence, Cache, Errors, Retry)
// ============================================================================

#[tokio::test]
async fn remote_get_and_post_paths_and_typed_resolution() {
    let server = MockServer::start(vec![
        MockResponse::json(
            200,
            br#"{"flagKey":"dark-mode","value":true,"variant":"on","reason":"TARGETING_MATCH","metadata":{"owner":"ui","tier":2}}"#,
        ),
        MockResponse::json(
            200,
            br#"{"flagKey":"config","value":{"nested":true,"limit":42},"variant":"v2","reason":"STATIC"}"#,
        ),
    ])
    .await
    .expect("start mock server");

    let provider = FlagshipServerProvider::new(
        remote_builder(server.base_url())
            .api_token("static-token")
            .build()
            .expect("config"),
    )
    .expect("provider");

    assert_eq!(provider.mode(), ServerEvaluationMode::Remote);
    assert_eq!(provider.status(), ProviderStatus::Ready);
    assert_eq!(provider.metadata().name(), "cloudflare-flagship-server");

    // Primitive-only context -> safe GET request.
    let get_ctx = context!(targeting_key: "user-42", "plan" => "pro", "seats" => 5);
    let bool_res = provider
        .resolve_bool("dark-mode", &get_ctx.as_view())
        .await
        .expect("bool resolve");
    assert!(bool_res.value);
    assert_eq!(bool_res.variant.as_deref(), Some("on"));
    assert_eq!(bool_res.reason, Some(EvaluationReason::TargetingMatch));
    assert_eq!(bool_res.flag_metadata.get_str("owner"), Some("ui"));
    assert_eq!(bool_res.flag_metadata.get_i64("tier"), Some(2));

    // Structured / coercion-sensitive context -> JSON POST request.
    let mut nested = BTreeMap::new();
    nested.insert("region".to_owned(), "eu".to_owned());
    let post_ctx = context!(
        targeting_key: "true", // boolean-looking string forces POST
        "profile" => nested,
    );
    let val_res = provider
        .resolve_value("config", &post_ctx.as_view())
        .await
        .expect("value resolve");
    assert_eq!(val_res.variant.as_deref(), Some("v2"));
    assert_eq!(val_res.reason, Some(EvaluationReason::Static));
    assert_eq!(val_res.value.get("limit").and_then(Value::as_i64), Some(42));

    let captured = server.requests();
    assert_eq!(captured.len(), 2);

    assert_eq!(captured[0].method, "GET");
    assert!(
        captured[0]
            .target
            .starts_with("/client/v4/accounts/acct-123/flagship/apps/app-456/evaluate?")
    );
    assert!(captured[0].target.contains("flagKey=dark-mode"));
    assert!(captured[0].target.contains("plan=pro"));
    assert!(captured[0].target.contains("targetingKey=user-42"));
    assert_eq!(
        captured[0].header("authorization"),
        Some("Bearer static-token")
    );

    assert_eq!(captured[1].method, "POST");
    assert_eq!(
        captured[1].target,
        "/client/v4/accounts/acct-123/flagship/apps/app-456/evaluate"
    );
    assert_eq!(captured[1].header("content-type"), Some("application/json"));
    let body_json: serde_json::Value =
        serde_json::from_slice(&captured[1].body).expect("valid POST json");
    assert_eq!(body_json["flagKey"], "config");
    assert_eq!(body_json["context"]["targetingKey"], "true");
    assert_eq!(body_json["context"]["profile"]["region"], "eu");

    // Sync evaluation is rejected in Remote mode.
    let sync_err = provider
        .resolve_bool_sync("dark-mode", &get_ctx.as_view())
        .expect_err("sync not supported in remote mode");
    assert_eq!(sync_err.code, EvaluationErrorCode::General);
}

#[tokio::test]
async fn remote_header_precedence_and_token_rotation_across_retries() {
    let server = MockServer::start(vec![
        MockResponse::json(503, br#"{"error":"temporary overload"}"#),
        MockResponse::json(
            200,
            br#"{"flagKey":"flag","value":"rotated-ok","variant":"v1","reason":"STATIC"}"#,
        ),
    ])
    .await
    .expect("start mock server");

    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_factory = Arc::clone(&attempts);
    let factory: HeaderFactory = Arc::new(move || {
        let n = attempts_factory.fetch_add(1, Ordering::SeqCst) + 1;
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer rotated-{n}")).expect("header val"),
        );
        headers.insert("x-custom", HeaderValue::from_static("from-factory"));
        Ok(headers)
    });

    let provider = FlagshipServerProvider::new(
        remote_builder(server.base_url())
            .api_token("base-token")
            .static_header("authorization", "Bearer static-override")
            .static_header("x-custom", "from-static")
            .static_header("x-static-only", "preserved")
            .header_factory(factory)
            .retry_policy(RetryPolicy::new(2, Duration::ZERO, Duration::ZERO, 0.0))
            .build()
            .expect("config"),
    )
    .expect("provider");

    let res = provider
        .resolve_string("flag", &EvaluationContext::new().as_view())
        .await
        .expect("retry succeeds");
    assert_eq!(res.value, "rotated-ok");

    let captured = server.requests();
    assert_eq!(captured.len(), 2);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(
        captured[0].header("authorization"),
        Some("Bearer rotated-1")
    );
    assert_eq!(
        captured[1].header("authorization"),
        Some("Bearer rotated-2")
    );
    assert_eq!(captured[0].header("x-custom"), Some("from-factory"));
    assert_eq!(captured[0].header("x-static-only"), Some("preserved"));
}

#[tokio::test]
async fn remote_lru_ttl_cache_hit_expiry_and_eviction_under_manual_clock() {
    let server = MockServer::start(vec![
        MockResponse::json(
            200,
            br#"{"flagKey":"f1","value":1,"variant":"v1","reason":"STATIC"}"#,
        ),
        MockResponse::json(
            200,
            br#"{"flagKey":"f2","value":2,"variant":"v2","reason":"STATIC"}"#,
        ),
        MockResponse::json(
            200,
            br#"{"flagKey":"f3","value":3,"variant":"v3","reason":"STATIC"}"#,
        ),
        // After LRU eviction of f2, requesting f2 hits server again:
        MockResponse::json(
            200,
            br#"{"flagKey":"f2","value":22,"variant":"v2b","reason":"STATIC"}"#,
        ),
        // After TTL expiry, requesting f1 hits server again:
        MockResponse::json(
            200,
            br#"{"flagKey":"f1","value":11,"variant":"v1b","reason":"STATIC"}"#,
        ),
    ])
    .await
    .expect("start mock server");

    let clock = Arc::new(ManualClock::at_epoch(1_700_000_000));
    let provider = FlagshipServerProvider::new(
        remote_builder(server.base_url())
            .clock(Arc::clone(&clock) as Arc<dyn Clock>)
            .cache_capacity(2)
            .cache_ttl(Duration::from_secs(10))
            .build()
            .expect("config"),
    )
    .expect("provider");

    let ctx = EvaluationContext::new();
    let view = ctx.as_view();

    // Populate f1 and f2 (capacity 2).
    let r1 = provider.resolve_int("f1", &view).await.expect("f1");
    assert_eq!(r1.value, 1);
    assert_eq!(r1.reason, Some(EvaluationReason::Static));

    let r2 = provider.resolve_int("f2", &view).await.expect("f2");
    assert_eq!(r2.value, 2);
    assert_eq!(server.request_count(), 2);

    // Advance 5s (< 10s TTL) and read f1 -> cache hit + promotes f1 to MRU (f2 becomes LRU).
    clock.advance(Duration::from_secs(5));
    let r1_cached = provider.resolve_int("f1", &view).await.expect("f1 cached");
    assert_eq!(r1_cached.value, 1);
    assert_eq!(r1_cached.reason, Some(EvaluationReason::Cached));
    assert_eq!(server.request_count(), 2);

    // Insert f3 -> evicts LRU entry (f2), keeping f1 and f3.
    let r3 = provider.resolve_int("f3", &view).await.expect("f3");
    assert_eq!(r3.value, 3);
    assert_eq!(server.request_count(), 3);

    // f1 is still cached! Reading it also promotes it ahead of f3.
    let r1_still_cached = provider
        .resolve_int("f1", &view)
        .await
        .expect("f1 still cached");
    assert_eq!(r1_still_cached.value, 1);
    assert_eq!(r1_still_cached.reason, Some(EvaluationReason::Cached));
    assert_eq!(server.request_count(), 3);

    // f2 was evicted -> fetches fresh value 22 from server.
    let r2_reloaded = provider.resolve_int("f2", &view).await.expect("f2 reload");
    assert_eq!(r2_reloaded.value, 22);
    assert_eq!(r2_reloaded.reason, Some(EvaluationReason::Static));
    assert_eq!(server.request_count(), 4);

    // Advance past 10s TTL -> everything expired, f1 fetches fresh 11.
    clock.advance(Duration::from_secs(15));
    let r1_expired = provider.resolve_int("f1", &view).await.expect("f1 expired");
    assert_eq!(r1_expired.value, 11);
    assert_eq!(r1_expired.reason, Some(EvaluationReason::Static));
    assert_eq!(server.request_count(), 5);
}

#[tokio::test]
async fn remote_type_mismatch_404_auth_no_retry_and_canary_redaction() {
    let server = MockServer::start(vec![
        // Type mismatch (server returns string for bool request)
        MockResponse::json(
            200,
            br#"{"flagKey":"str-flag","value":"not-a-bool","variant":"s","reason":"STATIC"}"#,
        ),
        // 404 FlagNotFound (must NOT retry)
        MockResponse::json(
            404,
            format!(r#"{{"error":"missing flag Bearer {CANARY_TOKEN}"}}"#).into_bytes(),
        ),
        // 401 Unauthorized (must NOT retry, must NEVER leak body)
        MockResponse::json(
            401,
            format!(r#"{{"error":"invalid token {CANARY_TOKEN}"}}"#).into_bytes(),
        ),
        // 403 Forbidden (must NOT retry, must NEVER leak body)
        MockResponse::json(
            403,
            format!(r#"{{"error":"forbidden secret {CANARY_TOKEN}"}}"#).into_bytes(),
        ),
    ])
    .await
    .expect("start mock server");

    let builder = remote_builder(server.base_url())
        .api_token(CANARY_TOKEN)
        .static_header("x-secret", CANARY_TOKEN)
        .retry_policy(RetryPolicy::new(3, Duration::ZERO, Duration::ZERO, 0.0));
    assert!(!format!("{builder:?}").contains(CANARY_TOKEN));

    let config = builder.build().expect("config");
    assert!(!format!("{config:?}").contains(CANARY_TOKEN));

    let provider = FlagshipServerProvider::new(config).expect("provider");
    assert!(!format!("{provider:?}").contains(CANARY_TOKEN));

    let empty_ctx = EvaluationContext::new();
    let view = empty_ctx.as_view();

    let mismatch = provider
        .resolve_bool("str-flag", &view)
        .await
        .expect_err("type mismatch");
    assert_eq!(mismatch.code, EvaluationErrorCode::TypeMismatch);

    let not_found = provider
        .resolve_bool("missing", &view)
        .await
        .expect_err("404");
    assert_eq!(not_found.code, EvaluationErrorCode::FlagNotFound);
    assert!(!format!("{not_found:?}").contains(CANARY_TOKEN));
    assert!(!not_found.to_string().contains(CANARY_TOKEN));

    let unauth = provider.resolve_bool("flag", &view).await.expect_err("401");
    assert_eq!(unauth.code, EvaluationErrorCode::General);
    assert!(!format!("{unauth:?}").contains(CANARY_TOKEN));
    assert!(!unauth.to_string().contains(CANARY_TOKEN));

    let forbidden = provider.resolve_bool("flag", &view).await.expect_err("403");
    assert_eq!(forbidden.code, EvaluationErrorCode::General);
    assert!(!format!("{forbidden:?}").contains(CANARY_TOKEN));
    assert!(!forbidden.to_string().contains(CANARY_TOKEN));

    // Exactly 4 total requests: zero retries on 404, 401, or 403.
    assert_eq!(server.request_count(), 4);
}

#[tokio::test]
async fn remote_429_honors_retry_after_header() {
    // 1_700_000_000 == Tue, 14 Nov 2023 22:13:20 GMT; +1s -> 22:13:21 GMT.
    let server = MockServer::start(vec![
        MockResponse::json(429, b"{}").with_header("Retry-After", "Tue, 14 Nov 2023 22:13:21 GMT"),
        MockResponse::json(
            200,
            br#"{"flagKey":"rate-flag","value":3.5,"variant":"v","reason":"STATIC"}"#,
        ),
    ])
    .await
    .expect("start mock server");

    let wall_clock = SystemClock::shared();
    let injected_clock = Arc::new(ManualClock::at_epoch(1_700_000_000));
    let provider = FlagshipServerProvider::new(
        remote_builder(server.base_url())
            .clock(Arc::clone(&injected_clock) as Arc<dyn Clock>)
            .retry_policy(RetryPolicy::new(
                2,
                Duration::from_millis(10),
                Duration::from_secs(10),
                0.0,
            ))
            .build()
            .expect("config"),
    )
    .expect("provider");

    let start = wall_clock.now();
    let res = provider
        .resolve_float("rate-flag", &EvaluationContext::new().as_view())
        .await
        .expect("recovered after 429");
    let elapsed = wall_clock.now().saturating_duration_since(start);

    assert!((res.value - 3.5).abs() < f64::EPSILON);
    assert_eq!(server.request_count(), 2);
    assert!(
        elapsed >= Duration::from_millis(900),
        "expected HTTP-date Retry-After delay of ~1s via injected clock, got {elapsed:?}"
    );
}

// ============================================================================
// 2. Transport Security & Fault Injection Tests
// ============================================================================

#[tokio::test]
async fn transport_never_follows_redirects_and_never_leaks_auth_header() {
    let redirect_target = MockServer::start(vec![MockResponse::json(
        200,
        br#"{"flagKey":"flag","value":true}"#,
    )])
    .await
    .expect("start redirect target");

    let origin = MockServer::start(vec![MockResponse::Http {
        status: 302,
        headers: vec![(
            "Location".to_owned(),
            format!("{}/steal", redirect_target.base_url()),
        )],
        body: Vec::new(),
    }])
    .await
    .expect("start origin server");

    let provider = FlagshipServerProvider::new(
        remote_builder(origin.base_url())
            .api_token(CANARY_TOKEN)
            .retry_policy(RetryPolicy::new(2, Duration::ZERO, Duration::ZERO, 0.0))
            .build()
            .expect("config"),
    )
    .expect("provider");

    let err = provider
        .resolve_bool("flag", &EvaluationContext::new().as_view())
        .await
        .expect_err("302 must not be followed");

    assert_eq!(err.code, EvaluationErrorCode::General);
    assert_eq!(origin.request_count(), 1);
    assert_eq!(
        redirect_target.request_count(),
        0,
        "redirect target must NEVER receive request or Authorization header"
    );
    assert!(!err.to_string().contains(CANARY_TOKEN));
}

#[tokio::test]
async fn transport_rejects_oversized_body_mid_stream_and_content_length() {
    // 1. Chunked response exceeding max_body_bytes mid-stream.
    let chunked_server = MockServer::start(vec![MockResponse::Chunked {
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        chunks: vec![vec![b'a'; 32], vec![b'b'; 32], vec![b'c'; 64]],
        finish: true,
    }])
    .await
    .expect("start chunked server");

    let transport = HttpTransport::new(
        HttpTransportConfig {
            max_body_bytes: 64,
            allow_insecure_http: true,
            retry_policy: RetryPolicy::new(0, Duration::ZERO, Duration::ZERO, 0.0),
            ..HttpTransportConfig::default()
        },
        SystemClock::shared(),
        None,
    )
    .expect("transport");

    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("{}/chunked", chunked_server.base_url()))
        .body(Vec::new())
        .expect("req");

    let err = transport
        .execute_buffered(req)
        .await
        .expect_err("oversized chunked body must fail");
    assert_eq!(
        err,
        TransportError::ResponseTooLarge {
            status: StatusCode::OK,
            limit: 64,
        }
    );
    assert!(!err.is_retryable());

    // 2. Fixed Content-Length response exceeding max_body_bytes via provider -> ParseError.
    let fixed_server = MockServer::start(vec![MockResponse::json(200, vec![b'x'; 256])])
        .await
        .expect("start fixed server");
    let provider = FlagshipServerProvider::new(
        remote_builder(fixed_server.base_url())
            .max_body_bytes(64)
            .retry_policy(RetryPolicy::new(2, Duration::ZERO, Duration::ZERO, 0.0))
            .build()
            .expect("config"),
    )
    .expect("provider");

    let eval_err = provider
        .resolve_bool("flag", &EvaluationContext::new().as_view())
        .await
        .expect_err("oversized response must fail with ParseError");
    assert_eq!(eval_err.code, EvaluationErrorCode::ParseError);
    // Non-retryable: must only attempt once.
    assert_eq!(fixed_server.request_count(), 1);
}

#[tokio::test]
async fn transport_retries_truncated_mid_chunk_tcp_reset_and_recovers() {
    let server = MockServer::start(vec![
        // Attempt 1: abrupt TCP reset before any response bytes.
        MockResponse::ResetConnection,
        // Attempt 2: sends partial chunk then resets TCP socket without terminating chunked stream.
        MockResponse::Chunked {
            status: 200,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            chunks: vec![b"{\"flagKey\":\"fl".to_vec()],
            finish: false,
        },
        // Attempt 3: succeeds cleanly.
        MockResponse::json(
            200,
            br#"{"flagKey":"flag","value":true,"variant":"on","reason":"STATIC"}"#,
        ),
    ])
    .await
    .expect("start mock server");

    let provider = FlagshipServerProvider::new(
        remote_builder(server.base_url())
            .retry_policy(RetryPolicy::new(2, Duration::ZERO, Duration::ZERO, 0.0))
            .build()
            .expect("config"),
    )
    .expect("provider");

    let res = provider
        .resolve_bool("flag", &EvaluationContext::new().as_view())
        .await
        .expect("should recover from TCP reset and truncated chunked response");
    assert!(res.value);
    assert_eq!(server.request_count(), 3);
}

#[tokio::test]
async fn transport_enforces_request_timeout_on_stalled_headers() {
    let (release_tx, release_rx) = oneshot::channel();
    let server = MockServer::start(vec![MockResponse::Stall {
        release: release_rx,
    }])
    .await
    .expect("start mock server");

    let transport = HttpTransport::new(
        HttpTransportConfig {
            request_timeout: Duration::from_millis(80),
            allow_insecure_http: true,
            retry_policy: RetryPolicy::new(0, Duration::ZERO, Duration::ZERO, 0.0),
            ..HttpTransportConfig::default()
        },
        SystemClock::shared(),
        None,
    )
    .expect("transport");

    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("{}/stalled", server.base_url()))
        .body(Vec::new())
        .expect("req");

    let err = transport
        .execute_buffered(req)
        .await
        .expect_err("stalled headers must time out");
    let _ = release_tx.send(());

    assert_eq!(
        err,
        TransportError::Timeout {
            duration: Duration::from_millis(80),
        }
    );
}

#[tokio::test]
async fn transport_and_config_reject_insecure_http_by_default() {
    // 1. Config builder rejects http:// unless allow_insecure_http(true).
    let cfg_err = FlagshipServerConfig::builder("acct-1", "app-1")
        .base_url("http://127.0.0.1:8080")
        .build()
        .expect_err("http:// must be rejected by default");
    assert!(cfg_err.message().contains("https"));

    // 2. HttpTransport also enforces scheme directly.
    let transport = HttpTransport::new(HttpTransportConfig::default(), SystemClock::shared(), None)
        .expect("transport");
    let req = Request::builder()
        .method(Method::GET)
        .uri("http://127.0.0.1:8080/evaluate")
        .body(Vec::new())
        .expect("req");
    let err = transport
        .execute_buffered(req)
        .await
        .expect_err("transport must reject http:// when allow_insecure_http=false");
    assert!(matches!(err, TransportError::InvalidRequest(_)));
}

#[tokio::test]
async fn transport_open_sse_stream_reads_chunks_and_strips_credentials() {
    let server = MockServer::start(vec![MockResponse::Chunked {
        status: 200,
        headers: vec![("Content-Type".to_owned(), "text/event-stream".to_owned())],
        chunks: vec![
            b": keepalive\n\n".to_vec(),
            b"data: {\"type\":\"refetchEvaluation\"}\n\n".to_vec(),
        ],
        finish: true,
    }])
    .await
    .expect("start mock server");

    let factory_calls = Arc::new(AtomicUsize::new(0));
    let factory_calls_clone = Arc::clone(&factory_calls);
    let factory: HeaderFactory = Arc::new(move || {
        factory_calls_clone.fetch_add(1, Ordering::SeqCst);
        let mut h = HeaderMap::new();
        h.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {CANARY_TOKEN}")).expect("hdr"),
        );
        Ok(h)
    });

    let transport = HttpTransport::new(
        HttpTransportConfig {
            allow_insecure_http: true,
            ..HttpTransportConfig::default()
        },
        SystemClock::shared(),
        Some(factory),
    )
    .expect("transport");

    let sse_url = Url::parse(&format!("{}/configuration-events", server.base_url())).expect("url");
    let ticket = EventTicket::new(CANARY_TICKET).expect("ticket");
    let sse_req = build_sse_connect_request(
        &sse_url,
        ticket,
        true,
        &[("Authorization".to_owned(), format!("Bearer {CANARY_TOKEN}"))],
    )
    .expect("sse req");
    assert!(!format!("{sse_req:?}").contains(CANARY_TICKET));

    let mut stream = transport
        .open_sse_stream(sse_req, Duration::from_secs(5))
        .await
        .expect("open sse stream");
    assert_eq!(stream.status(), StatusCode::OK);
    assert!(!format!("{stream:?}").contains(CANARY_TICKET));

    let mut received = Vec::new();
    while let Some(chunk) = stream.next_chunk().await.expect("chunk") {
        received.extend_from_slice(&chunk);
    }
    let text = String::from_utf8(received).expect("utf8");
    assert!(text.contains(": keepalive"));
    assert!(text.contains("refetchEvaluation"));

    // HeaderFactory MUST NOT be invoked for public ticket-authenticated SSE streams!
    assert_eq!(factory_calls.load(Ordering::SeqCst), 0);
    let captured = server.requests();
    assert_eq!(captured.len(), 1);
    assert!(captured[0].header("authorization").is_none());
    assert!(
        captured[0]
            .target
            .contains(&format!("?ticket={CANARY_TICKET}"))
    );

    // Connection refused on SSE stream must NEVER leak `?ticket=` into TransportError!
    let unused = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let dead_addr = unused.local_addr().expect("addr");
    drop(unused);

    let dead_url = Url::parse(&format!("http://{dead_addr}/configuration-events")).expect("url");
    let dead_req = build_sse_connect_request(
        &dead_url,
        EventTicket::new(CANARY_TICKET).expect("t"),
        true,
        &[],
    )
    .expect("req");
    let sse_err = transport
        .open_sse_stream(dead_req, Duration::from_secs(5))
        .await
        .expect_err("dead port fails");
    assert!(!sse_err.to_string().contains(CANARY_TICKET));
    assert!(!format!("{sse_err:?}").contains(CANARY_TICKET));
}

// ============================================================================
// 3. Local Evaluation + Polling State Machine + Drop/Shutdown Safety Tests
// ============================================================================

type ProviderEventLog =
    Arc<Mutex<Vec<(Option<ProviderStatus>, Option<ProviderEvent>, EventDetails)>>>;

async fn verify_local_typed_evaluations_zero_network(
    provider: &FlagshipServerProvider,
    server: &MockServer,
) {
    let empty_ctx = EvaluationContext::new();
    let ent_ctx = context!(targeting_key: "u-1", "plan" => "enterprise");

    let dm_default = provider.resolve_bool_sync("dark-mode", &empty_ctx.as_view());
    assert!(
        matches!(dm_default, Ok(ref d) if !d.value && d.reason == Some(EvaluationReason::Default) && d.flag_metadata.get_str("contextId") == Some("flag-ctx-dark"))
    );

    let dm_ent = provider.resolve_bool_sync("dark-mode", &ent_ctx.as_view());
    assert!(
        matches!(dm_ent, Ok(ref d) if d.value && d.reason == Some(EvaluationReason::TargetingMatch))
    );

    assert!(matches!(
        provider.resolve_int_sync("max-items", &empty_ctx.as_view()),
        Ok(ref d) if d.value == 10
    ));
    assert!(matches!(
        provider.resolve_float_sync("ratio", &empty_ctx.as_view()),
        Ok(ref d) if (d.value - 0.5).abs() < f64::EPSILON
    ));
    assert!(matches!(
        provider.resolve_string_sync("greeting", &empty_ctx.as_view()),
        Ok(ref d) if d.value == "welcome"
    ));
    assert!(matches!(
        provider.resolve_value_sync("beta-rollout", &ent_ctx.as_view()),
        Ok(ref d) if d.value == Value::Bool(true)
    ));
    // Async methods in Local mode delegate directly to sync with zero network I/O.
    assert!(matches!(
        provider.resolve_bool("dark-mode", &ent_ctx.as_view()).await,
        Ok(ref d) if d.value
    ));
    assert_eq!(server.request_count(), 1);
}

async fn wait_for_event_count(
    events: &ProviderEventLog,
    notify: &Notify,
    min_count: usize,
) -> Result<(), &'static str> {
    timeout(Duration::from_secs(5), async {
        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if events.lock().unwrap_or_else(PoisonError::into_inner).len() >= min_count {
                return;
            }
            notified.await;
        }
    })
    .await
    .map_err(|_| "timed out waiting for provider lifecycle events")
}

fn record_provider_events(
    provider: &FlagshipServerProvider,
) -> (
    ProviderEventLog,
    Arc<Notify>,
    cloudflare_flagship::providers::ServerEventSubscription,
) {
    let events: ProviderEventLog = Arc::new(Mutex::new(Vec::new()));
    let events_cb = Arc::clone(&events);
    let notify = Arc::new(Notify::new());
    let notify_cb = Arc::clone(&notify);
    let sub = provider.on_event(move |status, event, details| {
        events_cb
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((status, event, details));
        notify_cb.notify_waiters();
    });
    (events, notify, sub)
}

#[tokio::test]
async fn local_mode_evaluates_wait_free_handles_304_updates_stale_recovery_and_shutdown() {
    let (poll1_tx, poll1_rx) = oneshot::channel();
    let (stall_tx, stall_rx) = oneshot::channel();

    let server = MockServer::start(vec![
        MockResponse::json(200, definitions_payload(VERSION_V1, false, 100.0))
            .with_header("ETag", "\"v1\""),
        MockResponse::Http {
            status: 304,
            headers: vec![("ETag".to_owned(), "\"v1\"".to_owned())],
            body: Vec::new(),
        }
        .gated(poll1_rx),
        MockResponse::json(200, definitions_payload(VERSION_V2, true, 0.0))
            .with_header("ETag", "\"v2\""),
        MockResponse::json(503, br#"{"error":"upstream degraded"}"#),
        MockResponse::Http {
            status: 304,
            headers: vec![("ETag".to_owned(), "\"v2\"".to_owned())],
            body: Vec::new(),
        },
        MockResponse::Stall { release: stall_rx },
    ])
    .await
    .expect("start mock server");

    let provider = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(server.base_url())
            .allow_insecure_http(true)
            .api_token("local-secret")
            .with_local_evaluation(Duration::from_millis(20))
            .retry_policy(RetryPolicy::new(
                3,
                Duration::from_millis(15),
                Duration::from_millis(40),
                0.0,
            ))
            .build()
            .expect("config"),
    )
    .expect("provider");

    assert_eq!(provider.status(), ProviderStatus::NotReady);
    let pre_err = provider
        .resolve_bool_sync("dark-mode", &EvaluationContext::new().as_view())
        .expect_err("not ready before initialize");
    assert_eq!(pre_err.code, EvaluationErrorCode::ProviderNotReady);

    let (events, event_notify, _sub) = record_provider_events(&provider);

    provider.initialize().await.expect("initialize");
    assert_eq!(provider.status(), ProviderStatus::Ready);
    assert_eq!(provider.active_task_count(), 1);
    assert_eq!(provider.snapshot_version().as_deref(), Some(VERSION_V1));
    assert_eq!(server.request_count(), 1);

    verify_local_typed_evaluations_zero_network(&provider, &server).await;

    let _ = poll1_tx.send(());
    server.wait_for_requests(5).await.expect("wait 5 requests");
    wait_for_event_count(&events, &event_notify, 4)
        .await
        .expect("wait for lifecycle events");

    let observed_events: Vec<Option<ProviderEvent>> = events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(|(_, ev, _)| *ev)
        .collect();
    assert_eq!(
        observed_events,
        vec![
            Some(ProviderEvent::Ready),
            Some(ProviderEvent::ConfigurationChanged),
            Some(ProviderEvent::Stale),
            Some(ProviderEvent::Ready),
        ]
    );

    let empty_ctx = EvaluationContext::new();
    assert_eq!(provider.status(), ProviderStatus::Ready);
    assert_eq!(provider.snapshot_version().as_deref(), Some(VERSION_V2));
    assert!(
        provider
            .resolve_bool_sync("dark-mode", &empty_ctx.as_view())
            .expect("updated default")
            .value
    );
    let reqs = server.requests();
    assert_eq!(reqs[0].header("if-none-match"), None);
    assert_eq!(reqs[1].header("if-none-match"), Some("\"v1\""));
    assert_eq!(reqs[2].header("if-none-match"), Some("\"v1\""));
    assert_eq!(reqs[3].header("if-none-match"), Some("\"v2\""));
    assert_eq!(reqs[4].header("if-none-match"), Some("\"v2\""));

    provider.shutdown().await;
    let _ = stall_tx.send(());
    assert_eq!(provider.active_task_count(), 0);
    assert_eq!(provider.status(), ProviderStatus::NotReady);
    let after_err = provider
        .resolve_bool_sync("dark-mode", &empty_ctx.as_view())
        .expect_err("snapshot cleared after shutdown");
    assert_eq!(after_err.code, EvaluationErrorCode::ProviderNotReady);
}

#[tokio::test]
async fn local_mode_drop_without_shutdown_cancels_owner_task_with_zero_leaks() {
    let server = MockServer::start(vec![
        MockResponse::json(200, definitions_payload(VERSION_V1, true, 100.0))
            .with_header("ETag", "\"v1\""),
    ])
    .await
    .expect("start mock server");

    let provider = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(server.base_url())
            .allow_insecure_http(true)
            .with_local_evaluation(Duration::from_secs(60))
            .build()
            .expect("config"),
    )
    .expect("provider");

    provider.initialize().await.expect("initialize");
    let tracker = provider.task_tracker();
    assert_eq!(tracker.active_count(), 1);

    // Drop provider WITHOUT calling shutdown()!
    drop(provider);

    // Background polling task MUST cancel immediately and reach 0 active tasks.
    timeout(Duration::from_secs(2), tracker.wait())
        .await
        .expect("dropped provider must cancel owner task cleanly");
    assert_eq!(tracker.active_count(), 0);
    assert!(tracker.is_cancelled());
}

#[tokio::test]
async fn local_mode_fatal_auth_error_stops_owner_task_cleanly() {
    let server = MockServer::start(vec![MockResponse::json(
        401,
        format!(r#"{{"error":"bad token {CANARY_TOKEN}"}}"#).into_bytes(),
    )])
    .await
    .expect("start mock server");

    let provider = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(server.base_url())
            .allow_insecure_http(true)
            .api_token(CANARY_TOKEN)
            .with_local_evaluation(Duration::from_secs(30))
            .build()
            .expect("config"),
    )
    .expect("provider");

    let err = provider
        .initialize()
        .await
        .expect_err("401 must fail initialize");
    assert_eq!(err.code, EvaluationErrorCode::ProviderFatal);
    assert!(!err.to_string().contains(CANARY_TOKEN));
    assert_eq!(provider.status(), ProviderStatus::Fatal);

    // Owner task exits automatically on Fatal without leaking.
    let tracker = provider.task_tracker();
    timeout(Duration::from_secs(2), tracker.wait())
        .await
        .expect("fatal owner exits");
    assert_eq!(tracker.active_count(), 0);

    let eval_err = provider
        .resolve_bool_sync("dark-mode", &EvaluationContext::new().as_view())
        .expect_err("fatal provider evaluation error");
    assert_eq!(eval_err.code, EvaluationErrorCode::ProviderFatal);
}

// ============================================================================
// 4. TelemetryHook OTel Semantic Conventions & Privacy Canary Tests
// ============================================================================

#[derive(Debug, Clone)]
struct CapturedEvent {
    name: String,
    level: Level,
    fields: BTreeMap<String, String>,
}

struct FieldRecorder {
    fields: BTreeMap<String, String>,
}

impl Visit for FieldRecorder {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.fields
            .insert(field.name().to_owned(), format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.fields
            .insert(field.name().to_owned(), value.to_owned());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.fields
            .insert(field.name().to_owned(), value.to_string());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields
            .insert(field.name().to_owned(), value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields
            .insert(field.name().to_owned(), value.to_string());
    }
}

struct CapturingSubscriber {
    events: Arc<Mutex<Vec<CapturedEvent>>>,
    next_id: AtomicU64,
}

impl CapturingSubscriber {
    fn new(events: Arc<Mutex<Vec<CapturedEvent>>>) -> Self {
        Self {
            events,
            next_id: AtomicU64::new(1),
        }
    }
}

impl Subscriber for CapturingSubscriber {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        span::Id::from_u64(id)
    }

    fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}

    fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut recorder = FieldRecorder {
            fields: BTreeMap::new(),
        };
        event.record(&mut recorder);
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(CapturedEvent {
                name: event.metadata().name().to_owned(),
                level: *event.metadata().level(),
                fields: recorder.fields,
            });
    }

    fn enter(&self, _span: &span::Id) {}

    fn exit(&self, _span: &span::Id) {}
}

fn assert_no_telemetry_pii(events: &[CapturedEvent]) {
    let rendered = format!("{events:?}");
    assert!(
        !rendered.contains(CANARY_TARGETING_KEY),
        "caller targetingKey must NEVER appear in tracing output: {rendered}"
    );
    assert!(
        !rendered.contains(CANARY_ATTR_SECRET),
        "caller context attributes must NEVER appear in tracing output: {rendered}"
    );
    assert!(
        !rendered.contains("caller-supplied-context-id-must-not-appear"),
        "caller-supplied contextId attribute must NEVER leak into feature_flag.context.id"
    );
}

fn assert_field(event: &CapturedEvent, key: &str, expected: Option<&str>) {
    assert_eq!(
        event.fields.get(key).map(String::as_str),
        expected,
        "mismatch on tracing field '{key}'"
    );
}

#[test]
fn telemetry_hook_emits_otel_after_attributes_and_respects_privacy_canaries() {
    let _logging = LoggingHook::new();

    let captured = Arc::new(Mutex::new(Vec::new()));
    let subscriber = CapturingSubscriber::new(Arc::clone(&captured));

    let client_meta = ClientMetadata::new(Some(Arc::from("checkout")));
    let provider_meta = ProviderMetadata::new("cloudflare-flagship-server");
    let default_val = Value::Bool(false);
    let hook_data = HookData::new();
    let hints = HookHints::empty();

    let caller_ctx = context!(
        targeting_key: CANARY_TARGETING_KEY,
        "email" => CANARY_ATTR_SECRET,
        "contextId" => "caller-supplied-context-id-must-not-appear",
    );
    let hook_ctx = HookContext::new(
        "checkout-v2",
        FlagType::Boolean,
        &default_val,
        &client_meta,
        &provider_meta,
        caller_ctx.as_view(),
        &hook_data,
    );

    tracing::subscriber::with_default(subscriber, || {
        let hook = TelemetryHook::new();
        assert!(!hook.emits_value());

        let details_with_meta = EvaluationDetails {
            flag_key: "checkout-v2".to_owned(),
            value: Value::Bool(true),
            variant: Some(Arc::from("treatment")),
            reason: EvaluationReason::TargetingMatch,
            error_code: None,
            error_message: None,
            flag_metadata: FlagMetadata::empty()
                .with("contextId", "flag-configured-ctx-99")
                .with("setId", "app-checkout")
                .with("version", "v42"),
        };
        hook.after(&hook_ctx, &details_with_meta, &hints)
            .expect("after ok");

        let details_plain = EvaluationDetails {
            flag_key: "checkout-v2".to_owned(),
            value: Value::Bool(true),
            variant: Some(Arc::from("control")),
            reason: EvaluationReason::Static,
            error_code: None,
            error_message: None,
            flag_metadata: FlagMetadata::empty(),
        };
        hook.after(&hook_ctx, &details_plain, &hints)
            .expect("after ok");

        let hook_with_val = TelemetryHook::new().with_emit_value(true);
        assert!(hook_with_val.emits_value());
        hook_with_val
            .after(&hook_ctx, &details_with_meta, &hints)
            .expect("after ok");
    });

    let events = captured
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(events.len(), 3);

    // Event 0: after with contextId, setId, version, emit_value = false.
    assert_eq!(events[0].name, "feature_flag.evaluation");
    assert_eq!(events[0].level, Level::INFO);
    assert_field(&events[0], "feature_flag.key", Some("checkout-v2"));
    assert_field(
        &events[0],
        "feature_flag.provider.name",
        Some("cloudflare-flagship-server"),
    );
    assert_field(&events[0], "feature_flag.result.variant", Some("treatment"));
    assert_field(&events[0], "feature_flag.variant", None);
    assert_field(
        &events[0],
        "feature_flag.result.reason",
        Some("targeting_match"),
    );
    assert_field(
        &events[0],
        "feature_flag.context.id",
        Some("flag-configured-ctx-99"),
    );
    assert_field(&events[0], "feature_flag.set.id", Some("app-checkout"));
    assert_field(&events[0], "feature_flag.version", Some("v42"));
    assert_field(&events[0], "feature_flag.result.value", None);

    // Event 1: after without metadata -> optional metadata attributes absent, reason lowercase.
    assert_eq!(events[1].name, "feature_flag.evaluation");
    assert_eq!(events[1].level, Level::INFO);
    assert_field(&events[1], "feature_flag.result.reason", Some("static"));
    assert_field(&events[1], "feature_flag.context.id", None);
    assert_field(&events[1], "feature_flag.set.id", None);
    assert_field(&events[1], "feature_flag.version", None);

    // Event 2: emit_value = true formats feature_flag.result.value as clean JSON ("true").
    assert_eq!(events[2].name, "feature_flag.evaluation");
    assert_field(&events[2], "feature_flag.result.value", Some("true"));

    assert_no_telemetry_pii(&events);
}

#[test]
fn telemetry_hook_emits_otel_error_attributes_and_levels() {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let subscriber = CapturingSubscriber::new(Arc::clone(&captured));

    let client_meta = ClientMetadata::new(Some(Arc::from("checkout")));
    let provider_meta = ProviderMetadata::new("cloudflare-flagship-server");
    let default_val = Value::Bool(false);
    let hook_data = HookData::new();
    let hints = HookHints::empty();
    let caller_ctx = context!(
        targeting_key: CANARY_TARGETING_KEY,
        "email" => CANARY_ATTR_SECRET,
    );
    let hook_ctx = HookContext::new(
        "checkout-v2",
        FlagType::Boolean,
        &default_val,
        &client_meta,
        &provider_meta,
        caller_ctx.as_view(),
        &hook_data,
    );

    tracing::subscriber::with_default(subscriber, || {
        let hook = TelemetryHook::new();
        hook.error(
            &hook_ctx,
            &EvaluationError::with_message(
                EvaluationErrorCode::FlagNotFound,
                format!("raw {CANARY_TARGETING_KEY}"),
            ),
            &hints,
        );
        hook.error(
            &hook_ctx,
            &EvaluationError::parse_error(format!("bad {CANARY_ATTR_SECRET}")),
            &hints,
        );
    });

    let events = captured
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(events.len(), 2);

    assert_eq!(events[0].name, "feature_flag.evaluation");
    assert_eq!(events[0].level, Level::WARN);
    assert_eq!(
        events[0].fields.get("error.type").map(String::as_str),
        Some("flag_not_found")
    );
    assert!(
        !events[0]
            .fields
            .contains_key("feature_flag.result.error_code")
    );
    assert_eq!(
        events[0]
            .fields
            .get("feature_flag.result.reason")
            .map(String::as_str),
        Some("error")
    );

    assert_eq!(events[1].name, "feature_flag.evaluation");
    assert_eq!(events[1].level, Level::ERROR);
    assert_eq!(
        events[1].fields.get("error.type").map(String::as_str),
        Some("parse_error")
    );
    assert!(
        !events[1]
            .fields
            .contains_key("feature_flag.result.error_code")
    );

    assert_no_telemetry_pii(&events);
}

// ============================================================================
// 5. Milestone 4 Hardening & Regression Tests (MF1, SF4-SF9, Nits)
// ============================================================================

#[tokio::test]
async fn remote_429_retry_after_300_fails_fast_within_total_timeout() {
    let server = MockServer::start(vec![
        MockResponse::json(429, b"{}").with_header("Retry-After", "300"),
        MockResponse::json(
            200,
            br#"{"flagKey":"fast-fail","value":true,"variant":"on","reason":"STATIC"}"#,
        ),
    ])
    .await
    .expect("start mock server");

    let wall_clock = SystemClock::shared();
    let provider = FlagshipServerProvider::new(
        remote_builder(server.base_url())
            .request_timeout(Duration::from_millis(250))
            .total_timeout(Duration::from_millis(250))
            .retry_policy(RetryPolicy::new(
                3,
                Duration::from_millis(10),
                Duration::from_secs(300),
                0.0,
            ))
            .build()
            .expect("config"),
    )
    .expect("provider");

    let start = wall_clock.now();
    let err = provider
        .resolve_bool("fast-fail", &EvaluationContext::new().as_view())
        .await
        .expect_err("429 Retry-After: 300 must fail fast instead of sleeping 300s");
    let elapsed = wall_clock.now().saturating_duration_since(start);

    assert_eq!(err.code, EvaluationErrorCode::General);
    let msg = err.message.as_deref().unwrap_or("");
    assert!(
        msg.contains("429"),
        "expected HTTP 429 error to be preserved when Retry-After exceeds remaining budget, got {msg:?}"
    );
    assert!(
        !msg.to_ascii_lowercase().contains("timed out"),
        "429 Retry-After fast-fail must not surface a misleading timeout error, got {msg:?}"
    );
    assert_eq!(
        server.request_count(),
        1,
        "must not sleep 300s or retry when Retry-After >= remaining total_timeout"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "expected fail-fast within total_timeout, took {elapsed:?}"
    );
}

#[tokio::test]
async fn transport_enforces_request_timeout_on_mid_body_stall() {
    let (release_tx, release_rx) = oneshot::channel();
    let server = MockServer::start(vec![MockResponse::StallMidBody {
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        content_length: 256,
        initial_body: b"{\"flagKey\":\"partial".to_vec(),
        release: release_rx,
    }])
    .await
    .expect("start mock server");

    let transport = HttpTransport::new(
        HttpTransportConfig {
            request_timeout: Duration::from_millis(80),
            allow_insecure_http: true,
            retry_policy: RetryPolicy::new(0, Duration::ZERO, Duration::ZERO, 0.0),
            ..HttpTransportConfig::default()
        },
        SystemClock::shared(),
        None,
    )
    .expect("transport");

    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("{}/mid-body-stall", server.base_url()))
        .body(Vec::new())
        .expect("req");

    let err = transport
        .execute_buffered(req)
        .await
        .expect_err("mid-body stall must hit request_timeout");
    let _ = release_tx.send(());

    assert_eq!(
        err,
        TransportError::Timeout {
            duration: Duration::from_millis(80),
        }
    );
}

#[tokio::test]
async fn transport_truncates_oversized_error_bodies_to_max_error_body_bytes() {
    let oversized_err_body = vec![b'E'; MAX_ERROR_BODY_BYTES + 16_384];
    let server = MockServer::start(vec![
        MockResponse::Http {
            status: 500,
            headers: vec![("Content-Type".to_owned(), "text/plain".to_owned())],
            body: oversized_err_body.clone(),
        },
        MockResponse::Http {
            status: 404,
            headers: vec![("Content-Type".to_owned(), "text/plain".to_owned())],
            body: oversized_err_body,
        },
    ])
    .await
    .expect("start mock server");

    let transport = HttpTransport::new(
        HttpTransportConfig {
            allow_insecure_http: true,
            retry_policy: RetryPolicy::new(0, Duration::ZERO, Duration::ZERO, 0.0),
            ..HttpTransportConfig::default()
        },
        SystemClock::shared(),
        None,
    )
    .expect("transport");

    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("{}/big-500", server.base_url()))
        .body(Vec::new())
        .expect("req");
    let resp = transport
        .execute_buffered(req)
        .await
        .expect("oversized 5xx error body should truncate rather than fail with ResponseTooLarge");
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(resp.body().len(), MAX_ERROR_BODY_BYTES);

    // Oversized 404 body through provider still maps cleanly to FlagNotFound (not ParseError).
    let provider =
        FlagshipServerProvider::new(remote_builder(server.base_url()).build().expect("config"))
            .expect("provider");
    let err = provider
        .resolve_bool("missing", &EvaluationContext::new().as_view())
        .await
        .expect_err("404 must fail with FlagNotFound");
    assert_eq!(err.code, EvaluationErrorCode::FlagNotFound);
}

#[tokio::test]
async fn remote_cache_separates_contexts_and_skips_disabled_responses() {
    let server = MockServer::start(vec![
        MockResponse::json(
            200,
            br#"{"flagKey":"feature","value":true,"variant":"on","reason":"TARGETING_MATCH"}"#,
        ),
        MockResponse::json(
            200,
            br#"{"flagKey":"feature","value":false,"variant":"off","reason":"DEFAULT"}"#,
        ),
        MockResponse::json(
            200,
            br#"{"flagKey":"feature","value":false,"variant":"vip-off","reason":"TARGETING_MATCH"}"#,
        ),
        MockResponse::json(
            200,
            br#"{"flagKey":"paused","value":false,"variant":"off","reason":"DISABLED"}"#,
        ),
        MockResponse::json(
            200,
            br#"{"flagKey":"paused","value":true,"variant":"on","reason":"STATIC"}"#,
        ),
    ])
    .await
    .expect("start mock server");

    let provider = FlagshipServerProvider::new(
        remote_builder(server.base_url())
            .cache_capacity(16)
            .cache_ttl(Duration::from_secs(60))
            .build()
            .expect("config"),
    )
    .expect("provider");

    let user_a = context!(targeting_key: "user-a");
    let user_b = context!(targeting_key: "user-b");
    let user_a_vip = context!(targeting_key: "user-a", "tier" => "vip");

    let ra = provider
        .resolve_bool("feature", &user_a.as_view())
        .await
        .expect("user-a");
    assert!(ra.value);
    assert_eq!(server.request_count(), 1);

    // Different targeting key must NOT reuse user-a's cached entry.
    let rb = provider
        .resolve_bool("feature", &user_b.as_view())
        .await
        .expect("user-b");
    assert!(!rb.value);
    assert_eq!(server.request_count(), 2);

    // Same targeting key with different attribute must NOT reuse user-a's cached entry.
    let ra_vip = provider
        .resolve_bool("feature", &user_a_vip.as_view())
        .await
        .expect("user-a vip");
    assert!(!ra_vip.value);
    assert_eq!(ra_vip.variant.as_deref(), Some("vip-off"));
    assert_eq!(server.request_count(), 3);

    // Re-evaluating user-a hits the cache without touching the server.
    let ra_cached = provider
        .resolve_bool("feature", &user_a.as_view())
        .await
        .expect("user-a cached");
    assert!(ra_cached.value);
    assert_eq!(ra_cached.reason, Some(EvaluationReason::Cached));
    assert_eq!(server.request_count(), 3);

    // DISABLED responses must NEVER be cached.
    let disabled_1 = provider
        .resolve_bool("paused", &user_a.as_view())
        .await
        .expect("disabled response");
    assert!(!disabled_1.value);
    assert_eq!(disabled_1.reason, Some(EvaluationReason::Disabled));
    assert_eq!(server.request_count(), 4);

    let disabled_2 = provider
        .resolve_bool("paused", &user_a.as_view())
        .await
        .expect("re-fetched after disabled");
    assert!(disabled_2.value);
    assert_eq!(disabled_2.reason, Some(EvaluationReason::Static));
    assert_eq!(server.request_count(), 5);
}

#[tokio::test]
async fn concurrent_initialize_and_shutdown_and_post_shutdown_semantics() {
    // 1. Concurrent Local initialize() + shutdown() while initial fetch is stalled.
    let (stall_tx, stall_rx) = oneshot::channel();
    let local_server = MockServer::start(vec![MockResponse::Stall { release: stall_rx }])
        .await
        .expect("start local server");

    let local_provider = Arc::new(
        FlagshipServerProvider::new(
            FlagshipServerConfig::builder("acct-123", "app-456")
                .base_url(local_server.base_url())
                .allow_insecure_http(true)
                .with_local_evaluation(Duration::from_secs(30))
                .build()
                .expect("config"),
        )
        .expect("provider"),
    );

    let init_provider = Arc::clone(&local_provider);
    let init_handle =
        tasks::spawn(async move { init_provider.initialize().await }).expect("spawn init task");
    local_server
        .wait_for_requests(1)
        .await
        .expect("initial fetch in flight");

    local_provider.shutdown().await;
    let _ = stall_tx.send(());

    let init_res = init_handle.await.expect("init task joined");
    assert!(init_res.is_err(), "cancelled initialize() must return Err");
    assert_eq!(local_provider.active_task_count(), 0);
    assert_eq!(local_provider.status(), ProviderStatus::NotReady);

    // initialize() after shutdown() in Local mode returns Err.
    let post_local_init = local_provider
        .initialize()
        .await
        .expect_err("local initialize after shutdown must fail");
    assert_eq!(post_local_init.code, EvaluationErrorCode::General);

    // 2. Remote mode shutdown(): initialize() fails and remote evaluation returns ProviderNotReady.
    let remote_server = MockServer::start(vec![MockResponse::json(
        200,
        br#"{"flagKey":"f","value":true,"variant":"on","reason":"STATIC"}"#,
    )])
    .await
    .expect("start remote server");

    let remote_provider = FlagshipServerProvider::new(
        remote_builder(remote_server.base_url())
            .build()
            .expect("config"),
    )
    .expect("provider");

    remote_provider.shutdown().await;
    let post_remote_init = remote_provider
        .initialize()
        .await
        .expect_err("remote initialize after shutdown must fail");
    assert_eq!(post_remote_init.code, EvaluationErrorCode::General);

    let post_remote_eval = remote_provider
        .resolve_bool("f", &EvaluationContext::new().as_view())
        .await
        .expect_err("remote eval after shutdown must fail");
    assert_eq!(post_remote_eval.code, EvaluationErrorCode::ProviderNotReady);
    assert_eq!(remote_server.request_count(), 0);
}

#[tokio::test]
async fn local_initialize_clears_init_watch_on_transient_failure_and_recovers() {
    let (retry_tx, retry_rx) = oneshot::channel();
    let (stall_tx, stall_rx) = oneshot::channel();
    let server = MockServer::start(vec![
        MockResponse::json(503, br#"{"error":"temporary outage"}"#),
        MockResponse::json(200, definitions_payload(VERSION_V1, true, 100.0))
            .with_header("ETag", "\"v1\"")
            .gated(retry_rx),
        MockResponse::Stall { release: stall_rx },
    ])
    .await
    .expect("start mock server");

    let provider = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(server.base_url())
            .allow_insecure_http(true)
            .with_local_evaluation(Duration::from_millis(25))
            .retry_policy(RetryPolicy::new(
                3,
                Duration::from_millis(15),
                Duration::from_millis(30),
                0.0,
            ))
            .build()
            .expect("config"),
    )
    .expect("provider");

    let events: ProviderEventLog = Arc::new(Mutex::new(Vec::new()));
    let events_cb = Arc::clone(&events);
    let notify = Arc::new(Notify::new());
    let notify_cb = Arc::clone(&notify);
    let _sub = provider.on_event(move |status, event, details| {
        events_cb
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((status, event, details));
        notify_cb.notify_waiters();
    });

    // First initialize() observes the initial 503 error; owner task stays alive retrying.
    let err1 = provider
        .initialize()
        .await
        .expect_err("initial 503 fails initialize");
    assert_eq!(err1.code, EvaluationErrorCode::General);
    assert_eq!(provider.status(), ProviderStatus::Error);
    assert_eq!(provider.active_task_count(), 1);

    // Second initialize() while still retrying MUST NOT replay stale init_watch General error;
    // it hits the live `owner_running` branch and returns ProviderNotReady.
    let err2 = provider
        .initialize()
        .await
        .expect_err("second initialize while retrying reports ProviderNotReady");
    assert_eq!(err2.code, EvaluationErrorCode::ProviderNotReady);

    // Release the retry 200 OK -> provider transitions to Ready and initialize() returns Ok(()).
    let _ = retry_tx.send(());
    wait_for_event_count(&events, &notify, 2)
        .await
        .expect("wait for Error + Ready events");
    assert_eq!(provider.status(), ProviderStatus::Ready);
    provider
        .initialize()
        .await
        .expect("initialize reflects live recovery");
    assert_eq!(provider.snapshot_version().as_deref(), Some(VERSION_V1));

    provider.shutdown().await;
    let _ = stall_tx.send(());
}

#[tokio::test]
async fn local_definitions_initial_304_emits_error_and_404_maps_to_general() {
    // 1. Initial 304 without prior snapshot emits Error status/event and later recovers on 200.
    let (recover_tx, recover_rx) = oneshot::channel();
    let (stall_tx, stall_rx) = oneshot::channel();
    let server_304 = MockServer::start(vec![
        MockResponse::Http {
            status: 304,
            headers: Vec::new(),
            body: Vec::new(),
        },
        MockResponse::json(200, definitions_payload(VERSION_V1, true, 100.0))
            .with_header("ETag", "\"v1\"")
            .gated(recover_rx),
        MockResponse::Stall { release: stall_rx },
    ])
    .await
    .expect("start 304 server");

    let provider_304 = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(server_304.base_url())
            .allow_insecure_http(true)
            .with_local_evaluation(Duration::from_millis(25))
            .retry_policy(RetryPolicy::new(
                2,
                Duration::from_millis(15),
                Duration::from_millis(30),
                0.0,
            ))
            .build()
            .expect("config"),
    )
    .expect("provider");

    let events: ProviderEventLog = Arc::new(Mutex::new(Vec::new()));
    let events_cb = Arc::clone(&events);
    let notify = Arc::new(Notify::new());
    let notify_cb = Arc::clone(&notify);
    let _sub = provider_304.on_event(move |status, event, details| {
        events_cb
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((status, event, details));
        notify_cb.notify_waiters();
    });

    let err_304 = provider_304
        .initialize()
        .await
        .expect_err("initial 304 without snapshot must fail");
    assert_eq!(err_304.code, EvaluationErrorCode::ParseError);
    assert_eq!(provider_304.status(), ProviderStatus::Error);

    // Release the gated recovery 200 OK only after verifying Error status.
    let _ = recover_tx.send(());

    wait_for_event_count(&events, &notify, 2)
        .await
        .expect("wait for Error then Ready");
    let observed: Vec<Option<ProviderEvent>> = events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(|(_, ev, _)| *ev)
        .collect();
    assert_eq!(
        observed,
        vec![Some(ProviderEvent::Error), Some(ProviderEvent::Ready)]
    );
    provider_304.shutdown().await;
    let _ = stall_tx.send(());

    // 2. /definitions 404 (missing app) maps to General, NOT FlagNotFound (SF8).
    let (stall404_tx, stall404_rx) = oneshot::channel();
    let server_404 = MockServer::start(vec![
        MockResponse::json(404, br#"{"error":"app not found"}"#),
        MockResponse::Stall {
            release: stall404_rx,
        },
    ])
    .await
    .expect("start 404 server");
    let provider_404 = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(server_404.base_url())
            .allow_insecure_http(true)
            .with_local_evaluation(Duration::from_secs(30))
            .build()
            .expect("config"),
    )
    .expect("provider");

    let err_404 = provider_404
        .initialize()
        .await
        .expect_err("/definitions 404 fails initialize");
    assert_eq!(err_404.code, EvaluationErrorCode::General);
    provider_404.shutdown().await;
    let _ = stall404_tx.send(());
}

fn parity_definitions_payload() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "metadata": { "version": VERSION_V1 },
        "flags": {
            "rich-rule": {
                "key": "rich-rule",
                "enabled": true,
                "default_variation": "off",
                "variations": { "on": true, "off": false },
                "rules": [
                    {
                        "conditions": [
                            { "attribute": "user.profile.region", "operator": "equals", "value": "eu" },
                            { "attribute": "tags.0", "operator": "equals", "value": "beta" },
                            { "attribute": "tags.length", "operator": "equals", "value": 2 },
                            { "attribute": "signupAt", "operator": "starts_with", "value": "2024-06-15T12:30:00" }
                        ],
                        "serve_variation": "on"
                    }
                ]
            }
        }
    }))
    .unwrap_or_default()
}

fn invalid_parity_contexts() -> [EvaluationContext; 4] {
    let nan_ctx = EvaluationContext::new().with("score", f64::NAN);
    let inf_ctx = EvaluationContext::new().with("score", f64::INFINITY);

    let mut too_many_ctx = EvaluationContext::new();
    for i in 0..=MAX_CONTEXT_ATTRIBUTES {
        too_many_ctx.insert(format!("k{i}"), i64::try_from(i).unwrap_or(0));
    }

    let mut deep_val = ContextValue::from("leaf");
    for _ in 0..MAX_CONTEXT_DEPTH {
        let mut map = BTreeMap::new();
        map.insert("n".to_owned(), deep_val);
        deep_val = ContextValue::Object(map);
    }
    let deep_ctx = EvaluationContext::new().with("root", deep_val);

    [nan_ctx, inf_ctx, too_many_ctx, deep_ctx]
}

#[tokio::test]
async fn local_and_remote_parity_structured_types_timestamps_and_invalid_context_rejection() {
    let local_server = MockServer::start(vec![
        MockResponse::json(200, parity_definitions_payload()).with_header("ETag", "\"v1\""),
    ])
    .await
    .expect("start local server");
    let remote_server = MockServer::start(vec![MockResponse::json(
        200,
        br#"{"flagKey":"rich-rule","value":true,"variant":"on","reason":"TARGETING_MATCH"}"#,
    )])
    .await
    .expect("start remote server");

    let local_provider = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(local_server.base_url())
            .allow_insecure_http(true)
            .with_local_evaluation(Duration::from_secs(60))
            .build()
            .expect("local cfg"),
    )
    .expect("local provider");
    local_provider.initialize().await.expect("local init");

    let remote_provider = FlagshipServerProvider::new(
        remote_builder(remote_server.base_url())
            .build()
            .expect("remote cfg"),
    )
    .expect("remote provider");

    let mut profile = BTreeMap::new();
    profile.insert("region".to_owned(), ContextValue::from("eu"));
    let mut user = BTreeMap::new();
    user.insert("profile".to_owned(), ContextValue::Object(profile));
    let signup_ts = Timestamp::from_unix_seconds(1_718_454_600);

    let rich_ctx = EvaluationContext::new()
        .with_targeting_key("user-eu-1")
        .with("user", ContextValue::Object(user))
        .with(
            "tags",
            ContextValue::Array(vec![ContextValue::from("beta"), ContextValue::from("pro")]),
        )
        .with("deletedAt", ContextValue::Null)
        .with("signupAt", ContextValue::DateTime(signup_ts));

    let local_res = local_provider
        .resolve_bool_sync("rich-rule", &rich_ctx.as_view())
        .expect("local rich evaluation");
    let remote_res = remote_provider
        .resolve_bool("rich-rule", &rich_ctx.as_view())
        .await
        .expect("remote rich evaluation");

    assert!(local_res.value);
    assert_eq!(local_res.reason, Some(EvaluationReason::TargetingMatch));
    assert_eq!(local_res.value, remote_res.value);
    assert_eq!(local_res.reason, remote_res.reason);

    let captured_remote = remote_server.requests();
    assert_eq!(captured_remote.len(), 1);
    assert_eq!(captured_remote[0].method, "POST");
    let body: serde_json::Value =
        serde_json::from_slice(&captured_remote[0].body).expect("valid POST json");
    assert_eq!(body["context"]["user"]["profile"]["region"], "eu");
    assert_eq!(body["context"]["tags"][0], "beta");
    assert!(body["context"]["deletedAt"].is_null());
    assert_eq!(body["context"]["signupAt"], "2024-06-15T12:30:00.000Z");

    for invalid_ctx in invalid_parity_contexts() {
        let local_err = local_provider
            .resolve_bool_sync("rich-rule", &invalid_ctx.as_view())
            .expect_err("local must reject invalid context");
        assert_eq!(local_err.code, EvaluationErrorCode::InvalidContext);

        let remote_err = remote_provider
            .resolve_bool("rich-rule", &invalid_ctx.as_view())
            .await
            .expect_err("remote must reject invalid context");
        assert_eq!(remote_err.code, EvaluationErrorCode::InvalidContext);
    }
    assert_eq!(remote_server.request_count(), 1);

    local_provider.shutdown().await;
}

#[tokio::test]
async fn config_and_transport_enforce_max_body_ceiling_proxy_default_and_non_retryable_factory() {
    // 1. max_body_bytes == 0 or > mode ceiling rejected consistently.
    assert!(
        FlagshipServerConfig::builder("acct-1", "app-1")
            .max_body_bytes(0)
            .build()
            .is_err()
    );
    assert!(
        FlagshipServerConfig::builder("acct-1", "app-1")
            .max_body_bytes(MAX_RESPONSE_BODY_BYTES + 1)
            .build()
            .is_err()
    );
    assert!(
        FlagshipServerConfig::builder("acct-1", "app-1")
            .mode(ServerEvaluationMode::Local)
            .max_body_bytes(MAX_DEFINITIONS_BODY_BYTES)
            .build()
            .is_ok()
    );
    assert!(
        FlagshipServerConfig::builder("acct-1", "app-1")
            .mode(ServerEvaluationMode::Local)
            .max_body_bytes(MAX_DEFINITIONS_BODY_BYTES + 1)
            .build()
            .is_err()
    );
    assert!(
        HttpTransport::new(
            HttpTransportConfig {
                max_body_bytes: MAX_DEFINITIONS_BODY_BYTES + 1,
                ..HttpTransportConfig::default()
            },
            SystemClock::shared(),
            None,
        )
        .is_err()
    );

    // 2. Proxy disabled by default, opt-in supported on both transport and config,
    //    and default total_timeout covers max_retries + 1 attempts plus worst-case backoff.
    let cfg = FlagshipServerConfig::builder("acct-1", "app-1")
        .build()
        .expect("default cfg");
    assert!(!cfg.allow_env_proxy());
    let default_policy = cfg.retry_policy();
    let mut expected_total = cfg
        .request_timeout()
        .saturating_mul(default_policy.max_retries.saturating_add(1));
    for attempt in 0..default_policy.max_retries {
        if let Some(delay) = default_policy.next_delay(attempt, None, 1.0) {
            expected_total = expected_total.saturating_add(delay);
        }
    }
    assert_eq!(cfg.total_timeout(), expected_total);
    assert!(cfg.total_timeout() > cfg.request_timeout());

    let explicit_total_cfg = FlagshipServerConfig::builder("acct-1", "app-1")
        .total_timeout(Duration::from_secs(3))
        .build()
        .expect("explicit total_timeout cfg");
    assert_eq!(explicit_total_cfg.total_timeout(), Duration::from_secs(3));

    let no_retry_cfg = FlagshipServerConfig::builder("acct-1", "app-1")
        .retry_policy(RetryPolicy::new(0, Duration::ZERO, Duration::ZERO, 0.0))
        .build()
        .expect("no-retry cfg");
    assert_eq!(no_retry_cfg.total_timeout(), no_retry_cfg.request_timeout());

    let transport = HttpTransport::new(HttpTransportConfig::default(), SystemClock::shared(), None)
        .expect("default transport");
    assert!(!transport.allows_env_proxy());
    assert_eq!(transport.total_timeout(), expected_total);
    let opt_in = transport.with_env_proxy(true).expect("enable env proxy");
    assert!(opt_in.allows_env_proxy());

    // 3. HeaderFactory errors are non-retryable and fail fast after 1 call.
    let server = MockServer::start(vec![MockResponse::json(
        200,
        br#"{"flagKey":"f","value":true,"variant":"on","reason":"STATIC"}"#,
    )])
    .await
    .expect("start mock server");

    let factory_calls = Arc::new(AtomicUsize::new(0));
    let factory_calls_cb = Arc::clone(&factory_calls);
    let broken_factory: HeaderFactory = Arc::new(move || {
        factory_calls_cb.fetch_add(1, Ordering::SeqCst);
        Err(format!("token provider error {CANARY_TOKEN}"))
    });

    let provider = FlagshipServerProvider::new(
        remote_builder(server.base_url())
            .header_factory(broken_factory)
            .retry_policy(RetryPolicy::new(3, Duration::ZERO, Duration::ZERO, 0.0))
            .build()
            .expect("config"),
    )
    .expect("provider");

    let err = provider
        .resolve_bool("f", &EvaluationContext::new().as_view())
        .await
        .expect_err("broken HeaderFactory must fail");
    assert_eq!(err.code, EvaluationErrorCode::General);
    assert_eq!(
        factory_calls.load(Ordering::SeqCst),
        1,
        "broken HeaderFactory must NOT burn retries"
    );
    assert_eq!(server.request_count(), 0);
}

// ============================================================================
// 6. Astra 6.3 Milestone 4 Regression & Edge-Case Coverage Tests
// ============================================================================

#[tokio::test]
async fn local_fatal_auth_after_ready_blocks_evaluation_and_prevents_reinitialize() {
    let (poll_401_tx, poll_401_rx) = oneshot::channel();
    let server = MockServer::start(vec![
        MockResponse::json(200, definitions_payload(VERSION_V1, true, 100.0))
            .with_header("ETag", "\"v1\""),
        MockResponse::json(401, br#"{"error":"token revoked"}"#).gated(poll_401_rx),
    ])
    .await
    .expect("start mock server");

    let provider = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(server.base_url())
            .allow_insecure_http(true)
            .api_token("revoked-token")
            .with_local_evaluation(Duration::from_millis(20))
            .auth_failure_policy(AuthFailurePolicy::ImmediateFatal)
            .build()
            .expect("config"),
    )
    .expect("provider");

    let (events, event_notify, _sub) = record_provider_events(&provider);

    provider.initialize().await.expect("initial 200 succeeds");
    assert_eq!(provider.status(), ProviderStatus::Ready);
    let empty_ctx = EvaluationContext::new();
    assert!(
        provider
            .resolve_bool_sync("dark-mode", &empty_ctx.as_view())
            .expect("cached local flag resolves before fatal")
            .value
    );

    // Trigger 401 on the background poll -> enters Fatal and exits owner task.
    let _ = poll_401_tx.send(());
    wait_for_event_count(&events, &event_notify, 2)
        .await
        .expect("wait for Ready + Fatal Error events");

    let tracker = provider.task_tracker();
    timeout(Duration::from_secs(2), tracker.wait())
        .await
        .expect("fatal owner exits cleanly");
    assert_eq!(provider.status(), ProviderStatus::Fatal);
    assert_eq!(provider.active_task_count(), 0);
    assert_eq!(server.request_count(), 2);

    // Fatal state MUST block local evaluation instead of serving the old snapshot.
    let eval_err = provider
        .resolve_bool_sync("dark-mode", &empty_ctx.as_view())
        .expect_err("Fatal provider must not serve cached snapshot");
    assert_eq!(eval_err.code, EvaluationErrorCode::ProviderFatal);

    // Subsequent initialize() MUST return ProviderFatal without spawning a new owner or request.
    let reinit_err = provider
        .initialize()
        .await
        .expect_err("initialize() on Fatal provider must return ProviderFatal");
    assert_eq!(reinit_err.code, EvaluationErrorCode::ProviderFatal);
    assert_eq!(provider.active_task_count(), 0);
    assert_eq!(
        server.request_count(),
        2,
        "Fatal provider must spawn 0 new requests on reinitialize"
    );
}

#[tokio::test]
async fn local_and_remote_enforce_32kib_js_json_byte_budget() {
    let local_server = MockServer::start(vec![
        MockResponse::json(200, definitions_payload(VERSION_V1, true, 100.0))
            .with_header("ETag", "\"v1\""),
    ])
    .await
    .expect("start local server");
    let remote_server = MockServer::start(vec![MockResponse::json(
        200,
        br#"{"flagKey":"dark-mode","value":true,"variant":"on","reason":"STATIC"}"#,
    )])
    .await
    .expect("start remote server");

    let local_provider = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(local_server.base_url())
            .allow_insecure_http(true)
            .with_local_evaluation(Duration::from_secs(60))
            .build()
            .expect("local cfg"),
    )
    .expect("local provider");
    local_provider.initialize().await.expect("local init");

    let remote_provider = FlagshipServerProvider::new(
        remote_builder(remote_server.base_url())
            .build()
            .expect("remote cfg"),
    )
    .expect("remote provider");

    // Overhead of `{"a":"","b":""}` is exactly 15 bytes.
    // 15 + 16_377 + 16_376 = 32_768 == MAX_CONTEXT_PAYLOAD_BYTES (succeeds in both modes).
    assert_eq!(15 + 16_377 + 16_376, MAX_CONTEXT_PAYLOAD_BYTES);
    let exact_limit_ctx = EvaluationContext::new()
        .with("a", "x".repeat(16_377))
        .with("b", "y".repeat(16_376));

    let local_ok = local_provider
        .resolve_bool_sync("dark-mode", &exact_limit_ctx.as_view())
        .expect("exact 32 KiB context succeeds locally");
    assert!(local_ok.value);

    let remote_ok = remote_provider
        .resolve_bool("dark-mode", &exact_limit_ctx.as_view())
        .await
        .expect("exact 32 KiB context succeeds remotely");
    assert!(remote_ok.value);
    assert_eq!(remote_server.request_count(), 1);

    // 1 byte over 32 KiB (32_769 bytes) and two 16_384-char attributes (32_783 bytes)
    // MUST both be rejected as InvalidContext in BOTH local and remote modes.
    let one_byte_over_ctx = EvaluationContext::new()
        .with("a", "x".repeat(16_377))
        .with("b", "y".repeat(16_377));
    let two_16k_ctx = EvaluationContext::new()
        .with("a", "x".repeat(16_384))
        .with("b", "y".repeat(16_384));

    for oversized in [&one_byte_over_ctx, &two_16k_ctx] {
        let local_err = local_provider
            .resolve_bool_sync("dark-mode", &oversized.as_view())
            .expect_err("oversized 32 KiB context must fail locally");
        assert_eq!(local_err.code, EvaluationErrorCode::InvalidContext);

        let remote_err = remote_provider
            .resolve_bool("dark-mode", &oversized.as_view())
            .await
            .expect_err("oversized 32 KiB context must fail remotely");
        assert_eq!(remote_err.code, EvaluationErrorCode::InvalidContext);
    }
    assert_eq!(
        remote_server.request_count(),
        1,
        "oversized contexts must fail locally before sending HTTP requests"
    );

    local_provider.shutdown().await;
}

#[tokio::test]
async fn remote_falls_back_to_post_when_encoded_get_url_exceeds_limit() {
    let server = MockServer::start(vec![
        MockResponse::json(
            200,
            br#"{"flagKey":"dark-mode","value":true,"variant":"on","reason":"STATIC"}"#,
        ),
        MockResponse::json(
            200,
            br#"{"flagKey":"dark-mode","value":false,"variant":"off","reason":"STATIC"}"#,
        ),
    ])
    .await
    .expect("start mock server");

    let provider =
        FlagshipServerProvider::new(remote_builder(server.base_url()).build().expect("config"))
            .expect("provider");

    // Valid primitive context well under 32 KiB JSON (~9 KiB UTF-8), but
    // percent-encodes to > 21 KiB in a GET query string (exceeding Cloudflare's 16 KiB limit).
    let long_unicode = "é ".repeat(3_000);
    let large_primitive_ctx = context!(
        targeting_key: "user-url-limit",
        "bio" => long_unicode.clone(),
    );

    let res = provider
        .resolve_bool("dark-mode", &large_primitive_ctx.as_view())
        .await
        .expect("large primitive context falls back to POST");
    assert!(res.value);

    // Small primitive context still uses GET.
    let small_ctx = context!(targeting_key: "user-small", "plan" => "pro");
    let small_res = provider
        .resolve_bool("dark-mode", &small_ctx.as_view())
        .await
        .expect("small primitive context uses GET");
    assert!(!small_res.value);

    let captured = server.requests();
    assert_eq!(captured.len(), 2);
    assert_eq!(
        captured[0].method, "POST",
        "primitive context exceeding encoded GET URL threshold must fall back to POST"
    );
    assert_eq!(
        captured[0].target,
        "/client/v4/accounts/acct-123/flagship/apps/app-456/evaluate"
    );
    let body: serde_json::Value =
        serde_json::from_slice(&captured[0].body).expect("POST JSON body");
    assert_eq!(body["flagKey"], "dark-mode");
    assert_eq!(body["context"]["targetingKey"], "user-url-limit");
    assert_eq!(body["context"]["bio"], long_unicode);

    assert_eq!(captured[1].method, "GET");
}

fn targeting_key_precedence_definitions_payload() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "metadata": { "version": VERSION_V1 },
        "flags": {
            "dotted-tk": {
                "key": "dotted-tk",
                "enabled": true,
                "default_variation": "off",
                "variations": { "on": true, "off": false },
                "rules": [
                    {
                        "conditions": [
                            { "attribute": "targetingKey.region", "operator": "equals", "value": "eu" }
                        ],
                        "serve_variation": "on"
                    }
                ]
            },
            "exact-tk": {
                "key": "exact-tk",
                "enabled": true,
                "default_variation": "off",
                "variations": { "on": true, "off": false },
                "rules": [
                    {
                        "conditions": [
                            { "attribute": "targetingKey", "operator": "equals", "value": "user-1" }
                        ],
                        "serve_variation": "on"
                    }
                ]
            },
            "literal-dotted-tk": {
                "key": "literal-dotted-tk",
                "enabled": true,
                "default_variation": "off",
                "variations": { "on": true, "off": false },
                "rules": [
                    {
                        "conditions": [
                            { "attribute": "targetingKey.region", "operator": "equals", "value": "us" }
                        ],
                        "serve_variation": "on"
                    }
                ]
            }
        }
    }))
    .unwrap_or_default()
}

#[tokio::test]
async fn local_and_remote_dedicated_targeting_key_precedence_on_dotted_paths() {
    let local_server = MockServer::start(vec![
        MockResponse::json(200, targeting_key_precedence_definitions_payload())
            .with_header("ETag", "\"v1\""),
    ])
    .await
    .expect("start local server");
    let remote_server = MockServer::start(vec![
        MockResponse::json(
            200,
            br#"{"flagKey":"dotted-tk","value":false,"variant":"off","reason":"DEFAULT"}"#,
        ),
        MockResponse::json(
            200,
            br#"{"flagKey":"exact-tk","value":true,"variant":"on","reason":"TARGETING_MATCH"}"#,
        ),
    ])
    .await
    .expect("start remote server");

    let local_provider = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(local_server.base_url())
            .allow_insecure_http(true)
            .with_local_evaluation(Duration::from_secs(60))
            .build()
            .expect("local cfg"),
    )
    .expect("local provider");
    local_provider.initialize().await.expect("local init");

    let remote_provider = FlagshipServerProvider::new(
        remote_builder(remote_server.base_url())
            .build()
            .expect("remote cfg"),
    )
    .expect("remote provider");

    let mut shadowed_obj = BTreeMap::new();
    shadowed_obj.insert("region".to_owned(), ContextValue::from("eu"));
    let ctx = EvaluationContext::new()
        .with_targeting_key("user-1")
        .with("targetingKey", ContextValue::Object(shadowed_obj.clone()));

    // Dedicated targeting_key="user-1" shadows the custom `"targetingKey"` object:
    // `targetingKey.region == "eu"` MUST evaluate to DEFAULT (no match) in BOTH modes,
    // while exact `targetingKey == "user-1"` MUST match!
    let local_dotted = local_provider
        .resolve_bool_sync("dotted-tk", &ctx.as_view())
        .expect("local dotted-tk");
    let remote_dotted = remote_provider
        .resolve_bool("dotted-tk", &ctx.as_view())
        .await
        .expect("remote dotted-tk");
    assert!(!local_dotted.value);
    assert_eq!(local_dotted.reason, Some(EvaluationReason::Default));
    assert_eq!(local_dotted.value, remote_dotted.value);
    assert_eq!(local_dotted.reason, remote_dotted.reason);

    let local_exact = local_provider
        .resolve_bool_sync("exact-tk", &ctx.as_view())
        .expect("local exact-tk");
    let remote_exact = remote_provider
        .resolve_bool("exact-tk", &ctx.as_view())
        .await
        .expect("remote exact-tk");
    assert!(local_exact.value);
    assert_eq!(local_exact.reason, Some(EvaluationReason::TargetingMatch));
    assert_eq!(local_exact.value, remote_exact.value);
    assert_eq!(local_exact.reason, remote_exact.reason);

    // Confirm remote normalization dropped the shadowed custom object (sent GET with targetingKey=user-1).
    let remote_reqs = remote_server.requests();
    assert_eq!(remote_reqs.len(), 2);
    assert_eq!(remote_reqs[0].method, "GET");
    assert!(remote_reqs[0].target.contains("targetingKey=user-1"));

    // Exact literal dotted key `"targetingKey.region"` STILL takes precedence when present.
    let ctx_with_literal = EvaluationContext::new()
        .with_targeting_key("user-1")
        .with("targetingKey", ContextValue::Object(shadowed_obj))
        .with("targetingKey.region", "us");
    let local_literal = local_provider
        .resolve_bool_sync("literal-dotted-tk", &ctx_with_literal.as_view())
        .expect("local literal dotted key");
    assert!(local_literal.value);
    assert_eq!(local_literal.reason, Some(EvaluationReason::TargetingMatch));

    let local_dotted_still_default = local_provider
        .resolve_bool_sync("dotted-tk", &ctx_with_literal.as_view())
        .expect("local dotted-tk with literal us");
    assert!(!local_dotted_still_default.value);
    assert_eq!(
        local_dotted_still_default.reason,
        Some(EvaluationReason::Default)
    );

    local_provider.shutdown().await;
}

#[tokio::test]
async fn transport_recomputes_deadline_after_builder_and_header_factory_advance_clock() {
    let server = MockServer::start(vec![MockResponse::json(200, b"{}")])
        .await
        .expect("start mock server");

    // 1. Request builder advances ManualClock past total_timeout -> 0 HTTP requests, Timeout.
    let clock_builder = Arc::new(ManualClock::at_epoch(1_700_000_000));
    let transport_builder = HttpTransport::new(
        HttpTransportConfig {
            request_timeout: Duration::from_secs(5),
            allow_insecure_http: true,
            retry_policy: RetryPolicy::new(2, Duration::ZERO, Duration::ZERO, 0.0),
            ..HttpTransportConfig::default()
        },
        Arc::clone(&clock_builder) as Arc<dyn Clock>,
        None,
    )
    .expect("transport")
    .with_total_timeout(Duration::from_millis(500))
    .expect("total timeout");

    let clock_in_builder = Arc::clone(&clock_builder);
    let url = format!("{}/never-called", server.base_url());
    let err1 = transport_builder
        .execute_with_retry(
            move || {
                clock_in_builder.advance(Duration::from_millis(600));
                Request::builder()
                    .method(Method::GET)
                    .uri(&url)
                    .body(Vec::new())
                    .map_err(|_| TransportError::InvalidRequest("bad req".to_owned()))
            },
            None,
        )
        .await
        .expect_err("slow builder exceeding total_timeout must time out before HTTP send");
    assert_eq!(
        err1,
        TransportError::Timeout {
            duration: Duration::from_millis(500),
        }
    );
    assert_eq!(server.request_count(), 0);

    // 2. HeaderFactory advances ManualClock past total_timeout -> 0 HTTP requests, Timeout.
    let clock_factory = Arc::new(ManualClock::at_epoch(1_700_000_000));
    let clock_in_factory = Arc::clone(&clock_factory);
    let slow_factory: HeaderFactory = Arc::new(move || {
        clock_in_factory.advance(Duration::from_millis(750));
        Ok(HeaderMap::new())
    });

    let transport_factory = HttpTransport::new(
        HttpTransportConfig {
            request_timeout: Duration::from_secs(5),
            allow_insecure_http: true,
            retry_policy: RetryPolicy::new(2, Duration::ZERO, Duration::ZERO, 0.0),
            ..HttpTransportConfig::default()
        },
        Arc::clone(&clock_factory) as Arc<dyn Clock>,
        Some(slow_factory),
    )
    .expect("transport")
    .with_total_timeout(Duration::from_millis(500))
    .expect("total timeout");

    let url2 = format!("{}/never-called-2", server.base_url());
    let err2 = transport_factory
        .execute_with_retry(
            move || {
                Request::builder()
                    .method(Method::GET)
                    .uri(&url2)
                    .body(Vec::new())
                    .map_err(|_| TransportError::InvalidRequest("bad req".to_owned()))
            },
            None,
        )
        .await
        .expect_err("slow HeaderFactory exceeding total_timeout must time out before HTTP send");
    assert_eq!(
        err2,
        TransportError::Timeout {
            duration: Duration::from_millis(500),
        }
    );
    assert_eq!(server.request_count(), 0);
}

#[tokio::test]
async fn remote_concurrent_shutdown_with_inflight_response_never_serves_cached() {
    let (release_tx, release_rx) = oneshot::channel();
    let server = MockServer::start(vec![MockResponse::HoldResponse {
        release: release_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: br#"{"flagKey":"f","value":true,"variant":"on","reason":"STATIC"}"#.to_vec(),
    }])
    .await
    .expect("start mock server");

    let provider = Arc::new(
        FlagshipServerProvider::new(
            remote_builder(server.base_url())
                .cache_capacity(16)
                .cache_ttl(Duration::from_secs(60))
                .build()
                .expect("config"),
        )
        .expect("provider"),
    );

    let eval_provider = Arc::clone(&provider);
    let eval_handle = tasks::spawn(async move {
        eval_provider
            .resolve_bool("f", &EvaluationContext::new().as_view())
            .await
    })
    .expect("spawn eval");

    server
        .wait_for_requests(1)
        .await
        .expect("request in flight");

    // Release response concurrently with shutdown().
    let _ = release_tx.send(());
    provider.shutdown().await;
    let _ = eval_handle.await.expect("eval task joined");

    // After shutdown, provider must report ProviderNotReady and never serve a cached entry.
    let after = provider
        .resolve_bool("f", &EvaluationContext::new().as_view())
        .await
        .expect_err("post-shutdown eval must fail");
    assert_eq!(after.code, EvaluationErrorCode::ProviderNotReady);
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn local_last_error_clears_on_successful_304_or_200_with_stale_after_failures_gt_1() {
    let (fail1_tx, fail1_rx) = oneshot::channel();
    let (ok304_tx, ok304_rx) = oneshot::channel();
    let (fail2_tx, fail2_rx) = oneshot::channel();
    let (ok200_tx, ok200_rx) = oneshot::channel();
    let (stall_tx, stall_rx) = oneshot::channel();

    let server = MockServer::start(vec![
        MockResponse::json(200, definitions_payload(VERSION_V1, false, 0.0))
            .with_header("ETag", "\"v1\""),
        MockResponse::json(503, br#"{"error":"transient-1"}"#).gated(fail1_rx),
        MockResponse::Http {
            status: 304,
            headers: vec![("ETag".to_owned(), "\"v1\"".to_owned())],
            body: Vec::new(),
        }
        .gated(ok304_rx),
        MockResponse::json(503, br#"{"error":"transient-2"}"#).gated(fail2_rx),
        MockResponse::json(200, definitions_payload(VERSION_V2, true, 100.0))
            .with_header("ETag", "\"v2\"")
            .gated(ok200_rx),
        MockResponse::Stall { release: stall_rx },
    ])
    .await
    .expect("start mock server");

    let provider = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(server.base_url())
            .allow_insecure_http(true)
            .with_local_evaluation(Duration::from_millis(15))
            .stale_after_failures(3)
            .retry_policy(RetryPolicy::new(
                3,
                Duration::from_millis(15),
                Duration::from_millis(30),
                0.0,
            ))
            .build()
            .expect("config"),
    )
    .expect("provider");

    let (events, event_notify, _sub) = record_provider_events(&provider);

    provider.initialize().await.expect("initial 200");
    assert_eq!(provider.status(), ProviderStatus::Ready);
    assert_eq!(provider.last_error(), None);

    // 1st failure (< stale_after_failures=3): stays Ready, sets last_error().
    let _ = fail1_tx.send(());
    server.wait_for_requests(2).await.expect("req 2");
    timeout(Duration::from_secs(2), async {
        while provider.last_error().is_none() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("last_error populated after 503");
    assert_eq!(provider.status(), ProviderStatus::Ready);

    // Next 304 succeeds without a Ready transition: MUST clear last_error() back to None!
    let _ = ok304_tx.send(());
    server.wait_for_requests(3).await.expect("req 3");
    timeout(Duration::from_secs(2), async {
        while provider.last_error().is_some() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("304 poll must clear last_error() even without Ready transition");
    assert_eq!(provider.status(), ProviderStatus::Ready);

    // 2nd failure sets last_error(), then 200 OK (v2) clears last_error() back to None!
    let _ = fail2_tx.send(());
    server.wait_for_requests(4).await.expect("req 4");
    timeout(Duration::from_secs(2), async {
        while provider.last_error().is_none() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("last_error populated after second 503");

    let _ = ok200_tx.send(());
    wait_for_event_count(&events, &event_notify, 2)
        .await
        .expect("wait for Ready + ConfigurationChanged");
    assert_eq!(provider.last_error(), None);
    assert_eq!(provider.snapshot_version().as_deref(), Some(VERSION_V2));

    provider.shutdown().await;
    let _ = stall_tx.send(());
}

#[tokio::test]
async fn remote_preserves_recognized_openfeature_error_codes() {
    let cases = [
        (400_u16, "TYPE_MISMATCH", EvaluationErrorCode::TypeMismatch),
        (
            400_u16,
            "TARGETING_KEY_MISSING",
            EvaluationErrorCode::TargetingKeyMissing,
        ),
        (
            503_u16,
            "PROVIDER_NOT_READY",
            EvaluationErrorCode::ProviderNotReady,
        ),
        (
            500_u16,
            "PROVIDER_FATAL",
            EvaluationErrorCode::ProviderFatal,
        ),
        (
            400_u16,
            "INVALID_CONTEXT",
            EvaluationErrorCode::InvalidContext,
        ),
        (500_u16, "PARSE_ERROR", EvaluationErrorCode::ParseError),
        (404_u16, "FLAG_NOT_FOUND", EvaluationErrorCode::FlagNotFound),
    ];

    let responses: Vec<MockResponse> = cases
        .iter()
        .map(|(status, code, _)| {
            MockResponse::json(
                *status,
                format!(r#"{{"errorCode":"{code}","errorDetails":"server reported {code}"}}"#)
                    .into_bytes(),
            )
        })
        .collect();

    let server = MockServer::start(responses)
        .await
        .expect("start mock server");
    let provider =
        FlagshipServerProvider::new(remote_builder(server.base_url()).build().expect("config"))
            .expect("provider");

    let ctx = EvaluationContext::new();
    for (_, wire_code, expected_code) in cases {
        let err = provider
            .resolve_bool("flag", &ctx.as_view())
            .await
            .expect_err("error response must fail");
        assert_eq!(
            err.code, expected_code,
            "expected wire errorCode {wire_code} to map to {expected_code:?}"
        );
    }
    assert_eq!(server.request_count(), cases.len());
}

#[tokio::test]
async fn local_simultaneous_initialize_waiters_share_single_fetch_and_succeed_together() {
    let (release_tx, release_rx) = oneshot::channel();
    let server = MockServer::start(vec![MockResponse::HoldResponse {
        release: release_rx,
        status: 200,
        headers: vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("ETag".to_owned(), "\"v1\"".to_owned()),
        ],
        body: definitions_payload(VERSION_V1, true, 100.0),
    }])
    .await
    .expect("start mock server");

    let provider = Arc::new(
        FlagshipServerProvider::new(
            FlagshipServerConfig::builder("acct-123", "app-456")
                .base_url(server.base_url())
                .allow_insecure_http(true)
                .with_local_evaluation(Duration::from_secs(60))
                .build()
                .expect("config"),
        )
        .expect("provider"),
    );

    let p1 = Arc::clone(&provider);
    let p2 = Arc::clone(&provider);
    let p3 = Arc::clone(&provider);
    let h1 = tasks::spawn(async move { p1.initialize().await }).expect("spawn init 1");
    let h2 = tasks::spawn(async move { p2.initialize().await }).expect("spawn init 2");
    let h3 = tasks::spawn(async move { p3.initialize().await }).expect("spawn init 3");

    server
        .wait_for_requests(1)
        .await
        .expect("single /definitions fetch in flight");
    // Give concurrent waiters a moment to subscribe to the shared init_watch.
    sleep(Duration::from_millis(20)).await;
    assert_eq!(
        server.request_count(),
        1,
        "simultaneous initialize() calls must share one /definitions fetch"
    );

    let _ = release_tx.send(());

    h1.await.expect("join 1").expect("init 1 ok");
    h2.await.expect("join 2").expect("init 2 ok");
    h3.await.expect("join 3").expect("init 3 ok");

    assert_eq!(server.request_count(), 1);
    assert_eq!(provider.active_task_count(), 1);
    assert_eq!(provider.status(), ProviderStatus::Ready);

    provider.shutdown().await;
}

#[tokio::test]
async fn transport_cancels_immediately_during_retry_backoff() {
    let server = MockServer::start(vec![
        MockResponse::json(503, br#"{"error":"overloaded"}"#),
        MockResponse::json(200, b"{}"),
    ])
    .await
    .expect("start mock server");

    let transport = HttpTransport::new(
        HttpTransportConfig {
            request_timeout: Duration::from_secs(5),
            allow_insecure_http: true,
            retry_policy: RetryPolicy::new(
                3,
                Duration::from_secs(30),
                Duration::from_secs(30),
                0.0,
            ),
            ..HttpTransportConfig::default()
        },
        SystemClock::shared(),
        None,
    )
    .expect("transport")
    .with_total_timeout(Duration::from_secs(60))
    .expect("total timeout");

    let cancel = CancellationToken::new();
    let cancel_for_req = cancel.clone();
    let url = format!("{}/backoff-cancel", server.base_url());
    let wall_clock = SystemClock::shared();
    let start = wall_clock.now();

    let req_handle = tasks::spawn(async move {
        transport
            .execute_with_retry(
                move || {
                    Request::builder()
                        .method(Method::GET)
                        .uri(&url)
                        .body(Vec::new())
                        .map_err(|_| TransportError::InvalidRequest("bad req".to_owned()))
                },
                Some(&cancel_for_req),
            )
            .await
    })
    .expect("spawn request");

    server
        .wait_for_requests(1)
        .await
        .expect("first 503 attempt completed");
    // Give the retry loop a moment to enter the 30s backoff sleep, then cancel.
    sleep(Duration::from_millis(25)).await;
    cancel.cancel();

    let err = req_handle
        .await
        .expect("join")
        .expect_err("cancelled backoff must return Cancelled");
    let elapsed = wall_clock.now().saturating_duration_since(start);

    assert_eq!(err, TransportError::Cancelled);
    assert_eq!(server.request_count(), 1);
    assert!(
        elapsed < Duration::from_secs(2),
        "expected immediate exit on backoff cancellation, took {elapsed:?}"
    );
}

#[tokio::test]
async fn transport_enforces_cumulative_deadline_across_multiple_slow_attempts() {
    let (stall_tx, stall_rx) = oneshot::channel();
    let server = MockServer::start(vec![
        // Attempt 1 consumes ~60% (180ms) of the 300ms total_timeout before returning 503.
        MockResponse::DelayedHttp {
            delay: Duration::from_millis(180),
            status: 503,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: br#"{"error":"slow overload"}"#.to_vec(),
        },
        // Attempt 2 stalls and must be clamped to the remaining ~40% (~120ms) budget.
        MockResponse::Stall { release: stall_rx },
    ])
    .await
    .expect("start mock server");

    let transport = HttpTransport::new(
        HttpTransportConfig {
            request_timeout: Duration::from_millis(300),
            allow_insecure_http: true,
            retry_policy: RetryPolicy::new(1, Duration::ZERO, Duration::ZERO, 0.0),
            ..HttpTransportConfig::default()
        },
        SystemClock::shared(),
        None,
    )
    .expect("transport")
    .with_total_timeout(Duration::from_millis(300))
    .expect("total timeout");

    let wall_clock = SystemClock::shared();
    let start = wall_clock.now();
    let url = format!("{}/cumulative-deadline", server.base_url());
    let err = transport
        .execute_with_retry(
            move || {
                Request::builder()
                    .method(Method::GET)
                    .uri(&url)
                    .body(Vec::new())
                    .map_err(|_| TransportError::InvalidRequest("bad req".to_owned()))
            },
            None,
        )
        .await
        .expect_err("cumulative deadline must clamp attempt 2");
    let elapsed = wall_clock.now().saturating_duration_since(start);
    let _ = stall_tx.send(());

    assert_eq!(server.request_count(), 2);
    match err {
        TransportError::Timeout { duration } => {
            assert!(
                duration < Duration::from_millis(200),
                "expected attempt 2 timeout to be clamped to ~40% (~120ms) of total_timeout, got {duration:?}"
            );
        }
        other => panic!("expected TransportError::Timeout, got {other:?}"),
    }
    assert!(
        elapsed >= Duration::from_millis(260) && elapsed < Duration::from_millis(500),
        "expected total elapsed time clamped near 300ms total_timeout (not 2x 300ms), got {elapsed:?}"
    );
}

#[tokio::test]
async fn openfeature_dynamic_client_fast_path_matches_details_in_local_and_leaves_remote_async_unchanged()
 {
    use cloudflare_flagship::openfeature::OpenFeature;

    // 1. Local mode: fast value-only path matches full details path on hits, defaults,
    //    type mismatches, missing flags, and invalid contexts.
    let local_server = MockServer::start(vec![
        MockResponse::json(200, definitions_payload(VERSION_V1, false, 100.0))
            .with_header("ETag", "\"v1\""),
    ])
    .await
    .expect("start local mock server");

    let local_provider = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(local_server.base_url())
            .allow_insecure_http(true)
            .with_local_evaluation(Duration::from_secs(60))
            .build()
            .expect("local config"),
    )
    .expect("local provider");

    let api = OpenFeature::new();
    api.set_provider_and_wait(local_provider)
        .await
        .expect("local init");
    api.set_context(context!("plan" => "free"));

    let client = api.client();
    let ent_ctx = context!(targeting_key: "u-1", "plan" => "enterprise");
    let free_ctx = EvaluationContext::new();
    let invalid_ctx = EvaluationContext::new().with("bad", f64::NAN);

    // Value-only fast path vs details path parity.
    assert_eq!(
        client.bool_value("dark-mode", false, &ent_ctx),
        client.bool_details("dark-mode", false, &ent_ctx).value
    );
    assert!(client.bool_value("dark-mode", false, &ent_ctx));
    assert!(!client.bool_value("dark-mode", true, &free_ctx));
    assert_eq!(client.int_value("max-items", 0, &ent_ctx), 10);
    assert!((client.float_value("ratio", 0.0, &ent_ctx) - 0.5).abs() < f64::EPSILON);

    // Missing flag, type mismatch, and invalid context all fall back to caller's default.
    assert!(client.bool_value("missing-flag", true, &ent_ctx));
    assert_eq!(client.int_value("dark-mode", 77, &ent_ctx), 77);
    assert!((client.float_value("greeting", 9.5, &ent_ctx) - 9.5).abs() < f64::EPSILON);
    assert!(!client.bool_value("dark-mode", false, &invalid_ctx));
    assert!(client.bool_value("dark-mode", true, &invalid_ctx));
    assert_eq!(
        client
            .bool_details("dark-mode", false, &invalid_ctx)
            .error_code,
        Some(EvaluationErrorCode::InvalidContext)
    );

    api.shutdown().await;

    // 2. Remote mode: async path works unchanged; sync value-only returns caller default.
    let remote_server = MockServer::start(vec![MockResponse::json(
        200,
        br#"{"flagKey":"dark-mode","value":true,"variant":"on","reason":"STATIC"}"#,
    )])
    .await
    .expect("start remote mock server");

    let remote_provider = FlagshipServerProvider::new(
        remote_builder(remote_server.base_url())
            .build()
            .expect("remote config"),
    )
    .expect("remote provider");

    let remote_api = OpenFeature::new();
    remote_api.set_provider(remote_provider);
    let remote_client = remote_api.client();

    assert!(
        remote_client
            .bool_value_async("dark-mode", false, &ent_ctx)
            .await
    );
    assert!(!remote_client.bool_value("dark-mode", false, &ent_ctx));
    assert_eq!(remote_server.request_count(), 1);
    remote_api.shutdown().await;
}

#[test]
fn server_config_validates_auth_failure_policy_and_exposes_getter() {
    let default_cfg = FlagshipServerConfig::builder("acct-123", "app-456")
        .build()
        .expect("default config");
    assert_eq!(
        default_cfg.auth_failure_policy(),
        AuthFailurePolicy::default()
    );
    assert!(format!("{default_cfg:?}").contains("auth_failure_policy"));

    let custom_policy = AuthFailurePolicy::grace(5, Duration::from_secs(60));
    let custom_cfg = FlagshipServerConfig::builder("acct-123", "app-456")
        .auth_failure_policy(custom_policy)
        .build()
        .expect("custom auth policy config");
    assert_eq!(custom_cfg.auth_failure_policy(), custom_policy);

    let zero_err = FlagshipServerConfig::builder("acct-123", "app-456")
        .auth_failure_policy(AuthFailurePolicy::grace(0, Duration::from_secs(30)))
        .build()
        .expect_err("min_consecutive_failures == 0 must be rejected");
    assert!(
        zero_err.to_string().contains("min_consecutive_failures"),
        "unexpected error message: {zero_err}"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn transport_header_factory_retries_once_on_401_while_static_token_does_not() {
    // 1. Dynamic HeaderFactory on execute_buffered (local /definitions): 401 -> 1 jittered retry -> 200.
    let buf_server = MockServer::start(vec![
        MockResponse::json(401, br#"{"error":"expired"}"#),
        MockResponse::json(200, definitions_payload(VERSION_V1, true, 100.0)),
    ])
    .await
    .expect("start buffered mock server");

    let buf_calls = Arc::new(AtomicUsize::new(0));
    let buf_calls_cb = Arc::clone(&buf_calls);
    let buf_factory: HeaderFactory = Arc::new(move || {
        let n = buf_calls_cb.fetch_add(1, Ordering::SeqCst);
        let tok = if n == 0 {
            "Bearer expired-1"
        } else {
            "Bearer fresh-2"
        };
        let mut map = HeaderMap::new();
        map.insert(
            AUTHORIZATION,
            HeaderValue::from_str(tok).expect("valid header"),
        );
        Ok(map)
    });
    let local_provider = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(buf_server.base_url())
            .allow_insecure_http(true)
            .header_factory(buf_factory)
            .with_local_evaluation(Duration::from_secs(60))
            .build()
            .expect("local config"),
    )
    .expect("local provider");
    local_provider
        .initialize()
        .await
        .expect("HeaderFactory single 401 retry must recover during initial /definitions load");
    assert_eq!(local_provider.status(), ProviderStatus::Ready);
    assert_eq!(buf_calls.load(Ordering::SeqCst), 2);
    let buf_reqs = buf_server.requests();
    assert_eq!(buf_reqs.len(), 2);
    assert_eq!(
        buf_reqs[0].header("authorization"),
        Some("Bearer expired-1")
    );
    assert_eq!(buf_reqs[1].header("authorization"), Some("Bearer fresh-2"));
    local_provider.shutdown().await;

    // 2. Dynamic HeaderFactory on execute_with_retry (remote /evaluate): 401 -> 1 retry -> 200.
    let remote_server = MockServer::start(vec![
        MockResponse::json(401, br#"{"error":"expired"}"#),
        MockResponse::json(
            200,
            br#"{"flagKey":"dark-mode","value":true,"variant":"on","reason":"STATIC"}"#,
        ),
    ])
    .await
    .expect("start remote mock server");

    let remote_calls = Arc::new(AtomicUsize::new(0));
    let remote_calls_cb = Arc::clone(&remote_calls);
    let remote_factory: HeaderFactory = Arc::new(move || {
        let n = remote_calls_cb.fetch_add(1, Ordering::SeqCst);
        let tok = if n == 0 {
            "Bearer stale-remote"
        } else {
            "Bearer rotated-remote"
        };
        let mut map = HeaderMap::new();
        map.insert(
            AUTHORIZATION,
            HeaderValue::from_str(tok).expect("valid header"),
        );
        Ok(map)
    });
    let remote_provider = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(remote_server.base_url())
            .allow_insecure_http(true)
            .header_factory(remote_factory)
            .build()
            .expect("remote config"),
    )
    .expect("remote provider");
    let ctx = EvaluationContext::new();
    let res = remote_provider
        .resolve_bool("dark-mode", &ctx.as_view())
        .await
        .expect("remote HeaderFactory 401 retry must succeed");
    assert!(res.value);
    assert_eq!(remote_calls.load(Ordering::SeqCst), 2);
    assert_eq!(remote_server.request_count(), 2);

    // 3. Persistent 401 with HeaderFactory retries at most ONCE (2 total HTTP requests).
    let persist_server = MockServer::start(vec![
        MockResponse::json(401, br#"{"error":"still bad 1"}"#),
        MockResponse::json(401, br#"{"error":"still bad 2"}"#),
    ])
    .await
    .expect("start persistent 401 server");
    let persist_factory: HeaderFactory = Arc::new(|| {
        let mut map = HeaderMap::new();
        map.insert(AUTHORIZATION, HeaderValue::from_static("Bearer always-bad"));
        Ok(map)
    });
    let persist_provider = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(persist_server.base_url())
            .allow_insecure_http(true)
            .header_factory(persist_factory)
            .build()
            .expect("persist config"),
    )
    .expect("persist provider");
    let persist_err = persist_provider
        .resolve_bool("dark-mode", &ctx.as_view())
        .await
        .expect_err("persistent 401 must fail after 1 retry");
    assert_eq!(persist_err.code, EvaluationErrorCode::General);
    assert_eq!(persist_server.request_count(), 2);

    // 4. Static api_token (no HeaderFactory) performs ZERO retries on 401.
    let static_server = MockServer::start(vec![MockResponse::json(401, br#"{"error":"bad"}"#)])
        .await
        .expect("start static 401 server");
    let static_provider = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(static_server.base_url())
            .allow_insecure_http(true)
            .api_token("static-token")
            .with_local_evaluation(Duration::from_secs(60))
            .build()
            .expect("static config"),
    )
    .expect("static provider");
    let static_err = static_provider
        .initialize()
        .await
        .expect_err("static token 401 must fail immediately without retry");
    assert_eq!(static_err.code, EvaluationErrorCode::ProviderFatal);
    assert_eq!(static_server.request_count(), 1);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn local_server_auth_grace_recovers_on_rotation_and_escalates_when_exhausted() {
    let clock = Arc::new(ManualClock::at_epoch(1_700_000_000));
    let (p1_tx, p1_rx) = oneshot::channel();
    let (p503_tx, p503_rx) = oneshot::channel();
    let (p2_tx, p2_rx) = oneshot::channel();
    let (ok_tx, ok_rx) = oneshot::channel();
    let (f1_tx, f1_rx) = oneshot::channel();
    let (f2_tx, f2_rx) = oneshot::channel();
    let (f3_tx, f3_rx) = oneshot::channel();

    let hold_json = |release, status, body: Vec<u8>, etag: Option<&str>| {
        let mut headers = vec![("Content-Type".to_owned(), "application/json".to_owned())];
        if let Some(tag) = etag {
            headers.push(("ETag".to_owned(), tag.to_owned()));
        }
        MockResponse::HoldResponse {
            release,
            status,
            headers,
            body,
        }
    };

    let server = MockServer::start(vec![
        MockResponse::json(200, definitions_payload(VERSION_V1, true, 100.0))
            .with_header("ETag", "\"v1\""),
        // Streak 1: 401, neutral 503, 401, then recovery 200 -> resets streak.
        hold_json(p1_rx, 401, br#"{"error":"rotating 1"}"#.to_vec(), None),
        hold_json(p503_rx, 503, br#"{"error":"transient"}"#.to_vec(), None),
        hold_json(p2_rx, 401, br#"{"error":"rotating 2"}"#.to_vec(), None),
        hold_json(
            ok_rx,
            200,
            definitions_payload(VERSION_V2, false, 0.0),
            Some("\"v2\""),
        ),
        // Streak 2: 3x 401 spanning >= 60s on ManualClock -> escalates to Fatal!
        hold_json(f1_rx, 401, br#"{"error":"revoked 1"}"#.to_vec(), None),
        hold_json(f2_rx, 401, br#"{"error":"revoked 2"}"#.to_vec(), None),
        hold_json(f3_rx, 401, br#"{"error":"revoked 3"}"#.to_vec(), None),
    ])
    .await
    .expect("start mock server");

    let provider = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(server.base_url())
            .allow_insecure_http(true)
            .api_token("rotating-token")
            .with_local_evaluation(Duration::from_millis(15))
            .retry_policy(RetryPolicy::new(
                10,
                Duration::from_millis(10),
                Duration::from_millis(20),
                0.0,
            ))
            .auth_failure_policy(AuthFailurePolicy::grace(3, Duration::from_secs(60)))
            .clock(Arc::clone(&clock) as Arc<dyn Clock>)
            .build()
            .expect("config"),
    )
    .expect("provider");

    let empty_ctx = EvaluationContext::new();
    provider.initialize().await.expect("initial 200");
    assert!(
        provider
            .resolve_bool_sync("dark-mode", &empty_ctx.as_view())
            .expect("v1 cached")
            .value
    );

    // 401 #1 arrives -> release; waiting for req #3 proves 401 #1 was processed at t=0.
    server.wait_for_requests(2).await.expect("poll 401 #1");
    let _ = p1_tx.send(());
    server
        .wait_for_requests(3)
        .await
        .expect("poll 503 in flight");
    assert_eq!(provider.status(), ProviderStatus::Stale);
    assert!(
        provider
            .resolve_bool_sync("dark-mode", &empty_ctx.as_view())
            .expect("cached snapshot serves during auth grace")
            .value
    );

    // Interleaved 503 at t=30s is strictly neutral.
    clock.advance(Duration::from_secs(30));
    let _ = p503_tx.send(());
    server
        .wait_for_requests(4)
        .await
        .expect("poll 401 #2 in flight");

    // 401 #2 at t=70s -> count=2 < 3 -> STILL Stale!
    clock.advance(Duration::from_secs(40));
    let _ = p2_tx.send(());
    server
        .wait_for_requests(5)
        .await
        .expect("recovery 200 in flight");
    assert_eq!(provider.status(), ProviderStatus::Stale);

    // 200 OK recovers to Ready and resets the auth grace streak!
    let _ = ok_tx.send(());
    server
        .wait_for_requests(6)
        .await
        .expect("fatal 401 #1 in flight");
    assert_eq!(provider.status(), ProviderStatus::Ready);
    assert!(
        !provider
            .resolve_bool_sync("dark-mode", &empty_ctx.as_view())
            .expect("v2 cached")
            .value
    );

    // Streak 2: 3 consecutive 401s spanning 60s -> escalates to Fatal!
    let _ = f1_tx.send(());
    server
        .wait_for_requests(7)
        .await
        .expect("fatal 401 #2 in flight");
    assert_eq!(provider.status(), ProviderStatus::Stale);

    clock.advance(Duration::from_secs(30));
    let _ = f2_tx.send(());
    server
        .wait_for_requests(8)
        .await
        .expect("fatal 401 #3 in flight");
    assert_eq!(provider.status(), ProviderStatus::Stale);

    clock.advance(Duration::from_secs(30));
    let _ = f3_tx.send(());
    let tracker = provider.task_tracker();
    timeout(Duration::from_secs(2), tracker.wait())
        .await
        .expect("fatal owner exits cleanly");
    assert_eq!(provider.status(), ProviderStatus::Fatal);
    assert_eq!(provider.active_task_count(), 0);
    let err = provider
        .resolve_bool_sync("dark-mode", &empty_ctx.as_view())
        .expect_err("fatal provider blocks local reads");
    assert_eq!(err.code, EvaluationErrorCode::ProviderFatal);
}

#[tokio::test]
async fn local_server_header_factory_error_retries_with_fast_backoff_and_recovers() {
    let (stall_tx, stall_rx) = oneshot::channel();
    let server = MockServer::start(vec![
        MockResponse::json(200, definitions_payload(VERSION_V1, false, 0.0))
            .with_header("ETag", "\"v1\""),
        MockResponse::json(200, definitions_payload(VERSION_V2, true, 100.0))
            .with_header("ETag", "\"v2\""),
        MockResponse::Stall { release: stall_rx },
    ])
    .await
    .expect("start mock server");

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&calls);
    let flaky_factory: HeaderFactory = Arc::new(move || {
        let n = calls_cb.fetch_add(1, Ordering::SeqCst);
        if n == 1 {
            Err("temporary credential provider hiccup".to_owned())
        } else {
            let mut map = HeaderMap::new();
            map.insert(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer valid-token"),
            );
            Ok(map)
        }
    });

    let provider = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(server.base_url())
            .allow_insecure_http(true)
            .header_factory(flaky_factory)
            .with_local_evaluation(Duration::from_millis(25))
            .retry_policy(RetryPolicy::new(
                5,
                Duration::from_millis(15),
                Duration::from_millis(30),
                0.0,
            ))
            .build()
            .expect("config"),
    )
    .expect("provider");

    let (events, event_notify, _sub) = record_provider_events(&provider);
    let empty_ctx = EvaluationContext::new();
    provider.initialize().await.expect("initial 200");
    assert!(
        !provider
            .resolve_bool_sync("dark-mode", &empty_ctx.as_view())
            .expect("v1")
            .value
    );

    // Events: Ready (v1) -> Stale (HeaderFactory err) -> Ready + ConfigurationChanged (v2).
    wait_for_event_count(&events, &event_notify, 4)
        .await
        .expect("HeaderFactory hiccup must retry rapidly and load v2");
    assert_eq!(provider.status(), ProviderStatus::Ready);
    assert!(
        provider
            .resolve_bool_sync("dark-mode", &empty_ctx.as_view())
            .expect("v2")
            .value
    );
    assert!(calls.load(Ordering::SeqCst) >= 3);
    provider.shutdown().await;
    let _ = stall_tx.send(());
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn sf5_transport_401_retry_preserves_401_on_header_factory_error_and_enforces_total_timeout()
{
    // 1. execute_buffered enforces `total_timeout` consistently even WITHOUT `header_factory`.
    let (stall_tx, stall_rx) = oneshot::channel();
    let stall_server = MockServer::start(vec![MockResponse::Stall { release: stall_rx }])
        .await
        .expect("start stall server");
    let no_factory_transport = HttpTransport::new(
        HttpTransportConfig {
            request_timeout: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(2),
            allow_insecure_http: true,
            ..HttpTransportConfig::default()
        },
        Arc::new(SystemClock),
        None,
    )
    .expect("build transport")
    .with_total_timeout(Duration::from_millis(60))
    .expect("set total_timeout");

    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("{}/slow", stall_server.base_url()))
        .body(Vec::new())
        .expect("build req");
    let err = timeout(
        Duration::from_secs(1),
        no_factory_transport.execute_buffered(req),
    )
    .await
    .expect("execute_buffered must bound attempt by total_timeout without header_factory")
    .expect_err("stalled request must time out");
    assert!(
        matches!(err, TransportError::Timeout { .. }),
        "expected Timeout, got {err:?}"
    );
    let _ = stall_tx.send(());

    // 2. execute_buffered: if HeaderFactory errors on 401 retry, return original 401 response
    //    (NOT Err(HeaderFactory)), so initial /definitions load remains Fatal!
    let buf_server = MockServer::start(vec![MockResponse::json(401, br#"{"error":"expired"}"#)])
        .await
        .expect("start 401 server");
    let buf_calls = Arc::new(AtomicUsize::new(0));
    let buf_calls_cb = Arc::clone(&buf_calls);
    let failing_retry_factory: HeaderFactory = Arc::new(move || {
        let n = buf_calls_cb.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            let mut map = HeaderMap::new();
            map.insert(AUTHORIZATION, HeaderValue::from_static("Bearer initial"));
            Ok(map)
        } else {
            Err("token refresh service unreachable".to_owned())
        }
    });
    let local_provider = FlagshipServerProvider::new(
        FlagshipServerConfig::builder("acct-123", "app-456")
            .base_url(buf_server.base_url())
            .allow_insecure_http(true)
            .header_factory(failing_retry_factory)
            .with_local_evaluation(Duration::from_secs(60))
            .build()
            .expect("local config"),
    )
    .expect("local provider");
    let init_err = local_provider
        .initialize()
        .await
        .expect_err("init 401 followed by HeaderFactory error must fail as ProviderFatal");
    assert_eq!(
        init_err.code,
        EvaluationErrorCode::ProviderFatal,
        "401 retry HeaderFactory failure must preserve original 401 as ProviderFatal on init"
    );
    assert_eq!(local_provider.status(), ProviderStatus::Fatal);
    assert_eq!(buf_calls.load(Ordering::SeqCst), 2);
    assert_eq!(buf_server.request_count(), 1);
    local_provider.shutdown().await;

    // 3. execute_with_retry: if HeaderFactory errors on 401 retry, return original 401 response!
    let retry_server = MockServer::start(vec![MockResponse::json(401, br#"{"error":"denied"}"#)])
        .await
        .expect("start retry 401 server");
    let retry_calls = Arc::new(AtomicUsize::new(0));
    let retry_calls_cb = Arc::clone(&retry_calls);
    let retry_factory: HeaderFactory = Arc::new(move || {
        let n = retry_calls_cb.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            let mut map = HeaderMap::new();
            map.insert(AUTHORIZATION, HeaderValue::from_static("Bearer initial"));
            Ok(map)
        } else {
            Err("token refresh service down".to_owned())
        }
    });
    let retry_transport = HttpTransport::new(
        HttpTransportConfig {
            request_timeout: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(2),
            allow_insecure_http: true,
            ..HttpTransportConfig::default()
        },
        Arc::new(SystemClock),
        Some(retry_factory),
    )
    .expect("build retry transport");
    let retry_url = format!("{}/eval", retry_server.base_url());
    let resp = retry_transport
        .execute_with_retry(
            || {
                Request::builder()
                    .method(Method::POST)
                    .uri(&retry_url)
                    .body(b"{}".to_vec())
                    .map_err(|e| TransportError::InvalidRequest(e.to_string()))
            },
            None,
        )
        .await
        .expect("execute_with_retry must return original 401 when retry HeaderFactory fails");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(retry_calls.load(Ordering::SeqCst), 2);
    assert_eq!(retry_server.request_count(), 1);

    // 4. execute_buffered recomputes remaining_budget AFTER HeaderFactory runs on 401 retry.
    let slow_hf_server =
        MockServer::start(vec![MockResponse::json(401, br#"{"error":"expired"}"#)])
            .await
            .expect("start slow-hf 401 server");
    let manual_clock = Arc::new(ManualClock::default());
    let clock_cb = Arc::clone(&manual_clock);
    let slow_hf_calls = Arc::new(AtomicUsize::new(0));
    let slow_hf_calls_cb = Arc::clone(&slow_hf_calls);
    let slow_factory: HeaderFactory = Arc::new(move || {
        let n = slow_hf_calls_cb.fetch_add(1, Ordering::SeqCst);
        if n == 1 {
            // Simulate a slow HeaderFactory exhausting the remaining total_timeout budget.
            clock_cb.advance(Duration::from_secs(10));
        }
        let mut map = HeaderMap::new();
        map.insert(AUTHORIZATION, HeaderValue::from_static("Bearer tok"));
        Ok(map)
    });
    let budgeted_transport = HttpTransport::new(
        HttpTransportConfig {
            request_timeout: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(2),
            allow_insecure_http: true,
            ..HttpTransportConfig::default()
        },
        Arc::clone(&manual_clock) as Arc<dyn Clock>,
        Some(slow_factory),
    )
    .expect("build budgeted transport")
    .with_total_timeout(Duration::from_secs(2))
    .expect("set total_timeout");
    let req2 = Request::builder()
        .method(Method::GET)
        .uri(format!("{}/defs", slow_hf_server.base_url()))
        .body(Vec::new())
        .expect("build req2");
    let resp2 = budgeted_transport
        .execute_buffered(req2)
        .await
        .expect("exhausted budget after HeaderFactory on 401 retry must return original 401");
    assert_eq!(resp2.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(slow_hf_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        slow_hf_server.request_count(),
        1,
        "must not issue a second HTTP request after HeaderFactory exhausted total_timeout"
    );
}

#[tokio::test]
async fn remote_explicit_null_value_404_explicit_error_code_and_whitespace_flag_key() {
    use cloudflare_flagship::openfeature::OpenFeature;

    let server = MockServer::start(vec![
        // 1. Explicit JSON `null` value with STATIC reason -> valid Value::Null.
        MockResponse::json(
            200,
            br#"{"flagKey":"nullable-flag","value":null,"variant":"empty","reason":"STATIC"}"#,
        ),
        // 2. Explicit JSON `null` value evaluated as bool -> TypeMismatch (NOT ParseError).
        MockResponse::json(
            200,
            br#"{"flagKey":"nullable-bool","value":null,"variant":"empty","reason":"STATIC"}"#,
        ),
        // 3. Absent `"value"` with STATIC reason -> ParseError.
        MockResponse::json(200, br#"{"flagKey":"missing-val","reason":"STATIC"}"#),
        // 4. HTTP 404 with explicit `{"errorCode":"GENERAL"}` -> General (NOT FlagNotFound).
        MockResponse::json(404, br#"{"errorCode":"GENERAL","error":"App not found"}"#),
        // 5. HTTP 404 with no `errorCode` -> FlagNotFound.
        MockResponse::json(404, br#"{"error":"Flag not found"}"#),
    ])
    .await
    .expect("start remote mock server");

    let provider = FlagshipServerProvider::new(
        remote_builder(server.base_url())
            .build()
            .expect("remote config"),
    )
    .expect("remote provider");

    let api = OpenFeature::new();
    api.set_provider(provider);
    let client = api.client();
    let empty = EvaluationContext::new();

    // 1. Typed Option<String> deserializes explicit JSON null to Some(None) with reason STATIC.
    let obj_details = client
        .object_details_async::<Option<String>>(
            "nullable-flag",
            Some("fallback".to_owned()),
            &empty,
        )
        .await;
    assert_eq!(obj_details.value, None);
    assert_eq!(obj_details.reason, EvaluationReason::Static);
    assert_eq!(obj_details.variant.as_deref(), Some("empty"));
    assert_eq!(obj_details.error_code, None);

    // 2. Explicit JSON null evaluated as bool produces TypeMismatch.
    let bool_details = client
        .bool_details_async("nullable-bool", true, &empty)
        .await;
    assert!(bool_details.value);
    assert_eq!(
        bool_details.error_code,
        Some(EvaluationErrorCode::TypeMismatch)
    );

    // 3. Absent `"value"` on STATIC produces ParseError.
    let missing_details = client
        .bool_details_async("missing-val", false, &empty)
        .await;
    assert_eq!(
        missing_details.error_code,
        Some(EvaluationErrorCode::ParseError)
    );

    // 4. 404 + explicit `errorCode: "GENERAL"` -> General.
    let err_404_general = client
        .bool_details_async("app-missing", false, &empty)
        .await;
    assert_eq!(
        err_404_general.error_code,
        Some(EvaluationErrorCode::General)
    );

    // 5. 404 + absent `errorCode` -> FlagNotFound.
    let err_404_flag = client
        .bool_details_async("flag-missing", false, &empty)
        .await;
    assert_eq!(
        err_404_flag.error_code,
        Some(EvaluationErrorCode::FlagNotFound)
    );

    // 6. Whitespace-padded flag key `" f "` is rejected without rewriting to `"f"`.
    let ws_err = client.bool_details_async(" f ", false, &empty).await;
    assert_eq!(ws_err.error_code, Some(EvaluationErrorCode::General));
    assert_eq!(server.request_count(), 5);

    api.shutdown().await;
}

#[tokio::test]
async fn remote_default_total_timeout_retries_timed_out_attempt_and_recovers() {
    let (stall_tx, stall_rx) = oneshot::channel();
    let server = MockServer::start(vec![
        MockResponse::Stall { release: stall_rx },
        MockResponse::json(
            200,
            br#"{"flagKey":"timeout-retry","value":true,"variant":"on","reason":"STATIC"}"#,
        ),
    ])
    .await
    .expect("start mock server");

    // Deliberately omit `.total_timeout(...)` and keep default `RetryPolicy` so
    // the SDK's computed default total_timeout governs retries after attempt 1 times out.
    let cfg = FlagshipServerConfig::builder("acct-123", "app-456")
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .request_timeout(Duration::from_millis(100))
        .build()
        .expect("config");
    assert!(
        cfg.total_timeout() > cfg.request_timeout(),
        "default total_timeout must exceed request_timeout when retries are enabled"
    );

    let provider = FlagshipServerProvider::new(cfg).expect("provider");
    let ctx = EvaluationContext::new();
    let view = ctx.as_view();
    let resolve_fut = provider.resolve_bool("timeout-retry", &view);
    let release_after_timeout = async {
        // Release the stalled first connection after attempt 1's 100ms request_timeout
        // has expired (during retry backoff) so MockServer's sequential loop accepts attempt 2.
        server
            .wait_for_requests(1)
            .await
            .expect("wait for first request");
        cloudflare_flagship::runtime::clock::sleep(Duration::from_millis(160)).await;
        let _ = stall_tx.send(());
    };
    let (res, ()) = tokio::join!(resolve_fut, release_after_timeout);
    let details = res.expect("timed-out first attempt must be retried and succeed on attempt 2");

    assert!(details.value);
    assert_eq!(details.variant.as_deref(), Some("on"));
    assert_eq!(details.reason, Some(EvaluationReason::Static));
    assert_eq!(
        server.request_count(),
        2,
        "expected initial timed-out attempt plus successful retry"
    );
}

#[tokio::test]
async fn remote_rejects_mismatched_flag_key_without_caching_and_subsequent_request_hits_network() {
    let server = MockServer::start(vec![
        // 1) Proxy erroneously returns flag_b when asked for flag_a.
        MockResponse::json(
            200,
            br#"{"flagKey":"flag_b","value":true,"variant":"b-on","reason":"TARGETING_MATCH"}"#,
        ),
        // 2) Subsequent request for flag_a returns the matching flag_a response.
        MockResponse::json(
            200,
            br#"{"flagKey":"flag_a","value":false,"variant":"a-off","reason":"STATIC"}"#,
        ),
    ])
    .await
    .expect("start mock server");

    let provider = FlagshipServerProvider::new(
        remote_builder(server.base_url())
            .cache_capacity(64)
            .cache_ttl(Duration::from_secs(60))
            .build()
            .expect("config"),
    )
    .expect("provider");

    let ctx = EvaluationContext::new();
    let err = provider
        .resolve_bool("flag_a", &ctx.as_view())
        .await
        .expect_err("mismatched flagKey must be rejected");
    assert_eq!(err.code, EvaluationErrorCode::ParseError);
    assert_eq!(server.request_count(), 1);

    // Mismatched response must NOT have been cached under flag_a; next request hits network.
    let details = provider
        .resolve_bool("flag_a", &ctx.as_view())
        .await
        .expect("subsequent request for flag_a must hit network and succeed");
    assert!(!details.value);
    assert_eq!(details.variant.as_deref(), Some("a-off"));
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn server_provider_cannot_be_shared_across_independent_registries_and_surviving_registry_stays_healthy()
 {
    use cloudflare_flagship::openfeature::{NoOpProvider, OpenFeature};

    let server = MockServer::start(vec![
        MockResponse::json(
            200,
            br#"{"flagKey":"f","value":true,"variant":"on","reason":"STATIC"}"#,
        ),
        MockResponse::json(
            200,
            br#"{"flagKey":"f","value":true,"variant":"on","reason":"STATIC"}"#,
        ),
    ])
    .await
    .expect("start mock server");

    let provider = Arc::new(
        FlagshipServerProvider::new(remote_builder(server.base_url()).build().expect("config"))
            .expect("provider"),
    );

    let api1 = OpenFeature::new();
    let api2 = OpenFeature::new();

    // Sharing across multiple domains within the SAME registry is permitted.
    api1.set_provider_and_wait(Arc::clone(&provider))
        .await
        .expect("bind default in api1");
    api1.set_domain_provider_and_wait("billing", Arc::clone(&provider))
        .await
        .expect("bind domain in same api1");

    // Binding the same provider to a second independent registry MUST fail.
    let err = api2
        .set_provider_and_wait(Arc::clone(&provider))
        .await
        .expect_err("second independent registry must not bind already-owned server provider");
    assert_eq!(err.code, EvaluationErrorCode::InvalidContext);

    // Replacing one domain in api1 must NOT release registry ownership while default still holds it.
    api1.set_domain_provider_and_wait("billing", NoOpProvider::new())
        .await
        .expect("unbind billing domain");
    let err_still_bound = api2
        .set_provider_and_wait(Arc::clone(&provider))
        .await
        .expect_err("server provider still bound in api1 default slot must remain owned");
    assert_eq!(err_still_bound.code, EvaluationErrorCode::InvalidContext);

    // Shutting down api2 must NOT break api1's healthy provider.
    api2.shutdown().await;
    let client1 = api1.client();
    let details = client1
        .bool_details_async("f", false, &EvaluationContext::new())
        .await;
    assert!(details.value);
    assert_eq!(details.error_code, None);

    api1.shutdown().await;
}

#[tokio::test]
async fn shut_down_remote_provider_is_rejected_by_set_provider_and_wait() {
    use cloudflare_flagship::openfeature::OpenFeature;

    let server = MockServer::start(Vec::new())
        .await
        .expect("start mock server");
    let provider = Arc::new(
        FlagshipServerProvider::new(remote_builder(server.base_url()).build().expect("config"))
            .expect("provider"),
    );
    provider.shutdown().await;

    let api = OpenFeature::new();
    let err = api
        .set_provider_and_wait(Arc::clone(&provider))
        .await
        .expect_err("shut-down remote provider must not register as Ready");
    assert_eq!(err.code, EvaluationErrorCode::General);
    api.shutdown().await;
}

#[tokio::test]
async fn retry_preparation_deadline_exhaustion_preserves_http_429_and_5xx_response() {
    use http::header::{HeaderMap, HeaderValue};
    use std::sync::atomic::AtomicUsize;

    for (status, body) in [
        (
            429_u16,
            br#"{"errorCode":"GENERAL","errorDetails":"rate limited"}"#.as_slice(),
        ),
        (
            503_u16,
            br#"{"errorCode":"GENERAL","errorDetails":"backend unavailable"}"#.as_slice(),
        ),
    ] {
        let server = MockServer::start(vec![MockResponse::json(status, body)])
            .await
            .expect("start mock server");

        let clock = Arc::new(ManualClock::at_epoch(1_700_000_000));
        let clock_in_factory = Arc::clone(&clock);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let slow_factory: HeaderFactory = Arc::new(move || {
            let n = calls_cb.fetch_add(1, Ordering::SeqCst);
            if n >= 1 {
                // On retry preparation (attempt 2), advance clock past total_timeout.
                clock_in_factory.advance(Duration::from_millis(500));
            }
            let mut headers = HeaderMap::new();
            headers.insert("x-attempt", HeaderValue::from_static("ok"));
            Ok(headers)
        });

        let transport = HttpTransport::new(
            HttpTransportConfig {
                request_timeout: Duration::from_secs(5),
                allow_insecure_http: true,
                retry_policy: RetryPolicy::new(
                    2,
                    Duration::from_millis(5),
                    Duration::from_millis(5),
                    0.0,
                ),
                ..HttpTransportConfig::default()
            },
            Arc::clone(&clock) as Arc<dyn Clock>,
            Some(slow_factory),
        )
        .expect("transport")
        .with_total_timeout(Duration::from_millis(200))
        .expect("total timeout");

        let url = format!("{}/retry-prep-status-{status}", server.base_url());
        let resp = transport
            .execute_with_retry(
                move || {
                    http::Request::builder()
                        .method(http::Method::GET)
                        .uri(url.as_str())
                        .body(Vec::new())
                        .map_err(|e| TransportError::InvalidRequest(e.to_string()))
                },
                None,
            )
            .await
            .expect("slow retry preparation must preserve real HTTP 429/5xx response");
        assert_eq!(resp.status().as_u16(), status);
        assert_eq!(resp.body().as_slice(), body);
        assert_eq!(
            server.request_count(),
            1,
            "second attempt must not be sent after retry preparation exhausts total_timeout"
        );
    }
}
