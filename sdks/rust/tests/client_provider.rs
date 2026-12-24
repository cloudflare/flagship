//! Real-HTTP loopback OFREP bulk + SSE streaming, fault-injection, pause/resume,
//! OpenFeature static-context reconciliation, task-leak, security redaction, and
//! ergonomic facade integration tests for Milestone 5.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cloudflare_flagship::hooks::TelemetryHook;
use cloudflare_flagship::openfeature::{
    EvaluationContext, EvaluationError, EvaluationErrorCode, EvaluationReason, InMemoryFlag,
    InMemoryProvider, NoOpProvider, OpenFeature, ProviderEvent, ProviderStatus, StaticOpenFeature,
    Value,
};
use cloudflare_flagship::proto::{
    AuthFailurePolicy, ConfigVersion, MAX_DEFINITIONS_BODY_BYTES, RetryPolicy,
};
use cloudflare_flagship::providers::{
    CLIENT_PROVIDER_NAME, FlagshipClientConfig, FlagshipClientProvider, FlagshipServerConfig,
    HeaderFactory, ReconcileSnapshotPolicy, ServerEvaluationMode,
};
use cloudflare_flagship::runtime::clock::{Clock, ManualClock, sleep, timeout};
use cloudflare_flagship::runtime::tasks;
use cloudflare_flagship::{FlagshipClient, FlagshipStaticClient};
use http::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc, oneshot};

const CANARY_TOKEN: &str = "CANARY_TOKEN_M5_9f8a7c6b";
const CANARY_TICKET: &str = "CANARY_TICKET_M5_7b2c0123456789abcdef012345";
const VERSION_V1: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const VERSION_V2: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const VERSION_V3: &str = "3333333333333333333333333333333333333333333333333333333333333333";
const VERSION_V4: &str = "4444444444444444444444444444444444444444444444444444444444444444";

/// Builds a valid 43-character base64url SSE ticket matching Flagship's `ticketSchema`.
fn make_ticket(prefix: &str) -> String {
    let mut s = prefix.to_owned();
    while s.len() < 43 {
        s.push('a');
    }
    s.truncate(43);
    s
}

// ============================================================================
// Concurrent Loopback HTTP + Live SSE Fault-Injection Mock Server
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

    fn body_str(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

enum SsePush {
    Raw(Vec<u8>),
    Reset,
}

struct LiveSseHandle {
    tx: mpsc::UnboundedSender<SsePush>,
    closed: Arc<Notify>,
    closed_flag: Arc<AtomicUsize>,
}

impl LiveSseHandle {
    fn send_raw(&self, data: impl AsRef<[u8]>) -> Result<(), String> {
        self.tx
            .send(SsePush::Raw(data.as_ref().to_vec()))
            .map_err(|_| "SSE mock handle already closed".to_owned())
    }

    fn send_keepalive(&self) -> Result<(), String> {
        self.send_raw(b": keepalive\n\n")
    }

    fn send_refetch(&self, version: &str) -> Result<(), String> {
        let payload = format!("event: refetchEvaluation\ndata: {{\"version\":\"{version}\"}}\n\n");
        self.send_raw(payload.as_bytes())
    }

    fn send_deleted(&self) -> Result<(), String> {
        self.send_raw(b"event: deleted\ndata: {}\n\n")
    }

    fn reset(&self) {
        let _ = self.tx.send(SsePush::Reset);
    }

    async fn wait_closed(&self) -> Result<(), &'static str> {
        timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.closed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.closed_flag.load(Ordering::Acquire) > 0 {
                    return;
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| "timed out waiting for SSE client disconnect")
    }
}

enum MockReply {
    Http {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    GatedHttp {
        gate: oneshot::Receiver<()>,
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    SseLive {
        handle_tx: oneshot::Sender<LiveSseHandle>,
    },
    /// Sends a non-2xx HTTP status with chunked transfer encoding and holds the
    /// connection open until the client drops it (simulating a never-ending
    /// error body).
    StalledNon2xx {
        status: u16,
        headers: Vec<(String, String)>,
        closed_tx: Option<oneshot::Sender<()>>,
    },
}

impl MockReply {
    fn json(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self::Http {
            status,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: body.into(),
        }
    }

    fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        match &mut self {
            Self::Http { headers, .. }
            | Self::GatedHttp { headers, .. }
            | Self::StalledNon2xx { headers, .. } => {
                headers.push((name.into(), value.into()));
            }
            Self::SseLive { .. } => {}
        }
        self
    }

    fn sse_live() -> (Self, oneshot::Receiver<LiveSseHandle>) {
        let (tx, rx) = oneshot::channel();
        (Self::SseLive { handle_tx: tx }, rx)
    }
}

struct MockQueues {
    bulk: VecDeque<MockReply>,
    sse: VecDeque<MockReply>,
    other: VecDeque<MockReply>,
}

struct LoopbackServer {
    base_url: String,
    queues: Arc<Mutex<MockQueues>>,
    bulk_requests: Arc<Mutex<Vec<CapturedRequest>>>,
    sse_requests: Arc<Mutex<Vec<CapturedRequest>>>,
    other_requests: Arc<Mutex<Vec<CapturedRequest>>>,
    notify: Arc<Notify>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl LoopbackServer {
    async fn start() -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|err| format!("bind loopback listener: {err}"))?;
        let addr = listener
            .local_addr()
            .map_err(|err| format!("listener local addr: {err}"))?;
        let base_url = format!("http://{addr}");

        let queues = Arc::new(Mutex::new(MockQueues {
            bulk: VecDeque::new(),
            sse: VecDeque::new(),
            other: VecDeque::new(),
        }));
        let bulk_requests = Arc::new(Mutex::new(Vec::new()));
        let sse_requests = Arc::new(Mutex::new(Vec::new()));
        let other_requests = Arc::new(Mutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        let q = Arc::clone(&queues);
        let br = Arc::clone(&bulk_requests);
        let sr = Arc::clone(&sse_requests);
        let or = Arc::clone(&other_requests);
        let n = Arc::clone(&notify);

        let _accept_task = tasks::spawn(async move {
            loop {
                let accept_res = tokio::select! {
                    biased;
                    _ = &mut shutdown_rx => break,
                    res = listener.accept() => res,
                };
                let Ok((stream, _)) = accept_res else {
                    break;
                };

                let q_conn = Arc::clone(&q);
                let br_conn = Arc::clone(&br);
                let sr_conn = Arc::clone(&sr);
                let or_conn = Arc::clone(&or);
                let n_conn = Arc::clone(&n);

                let _conn_task = tasks::spawn(async move {
                    handle_connection(stream, q_conn, br_conn, sr_conn, or_conn, n_conn).await;
                });
            }
        });

        Ok(Self {
            base_url,
            queues,
            bulk_requests,
            sse_requests,
            other_requests,
            notify,
            shutdown: Some(shutdown_tx),
        })
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }

    fn sse_url(&self) -> String {
        format!("{}/configuration-events", self.base_url)
    }

    fn enqueue_bulk(&self, reply: MockReply) {
        self.queues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bulk
            .push_back(reply);
    }

    fn enqueue_sse(&self, reply: MockReply) {
        self.queues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sse
            .push_back(reply);
    }

    fn enqueue_other(&self, reply: MockReply) {
        self.queues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .other
            .push_back(reply);
    }

    fn bulk_requests(&self) -> Vec<CapturedRequest> {
        self.bulk_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn sse_requests(&self) -> Vec<CapturedRequest> {
        self.sse_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn other_requests(&self) -> Vec<CapturedRequest> {
        self.other_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    async fn wait_for_bulk_requests(&self, count: usize) -> Result<(), &'static str> {
        timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.bulk_requests().len() >= count {
                    return;
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| "timed out waiting for OFREP bulk requests")
    }

    async fn wait_for_sse_requests(&self, count: usize) -> Result<(), &'static str> {
        timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.sse_requests().len() >= count {
                    return;
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| "timed out waiting for SSE requests")
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

async fn handle_connection(
    stream: TcpStream,
    queues: Arc<Mutex<MockQueues>>,
    bulk_requests: Arc<Mutex<Vec<CapturedRequest>>>,
    sse_requests: Arc<Mutex<Vec<CapturedRequest>>>,
    other_requests: Arc<Mutex<Vec<CapturedRequest>>>,
    notify: Arc<Notify>,
) {
    let Some(captured) = read_http_request(&stream).await else {
        return;
    };

    let reply = if captured.target.contains("/ofrep/v1/evaluate/flags") {
        bulk_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(captured);
        let r = queues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bulk
            .pop_front()
            .unwrap_or_else(|| MockReply::json(500, b"{\"error\":\"no bulk reply\"}".to_vec()));
        notify.notify_waiters();
        r
    } else if captured.target.contains("/configuration-events") {
        sse_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(captured);
        let r = queues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sse
            .pop_front()
            .unwrap_or_else(|| MockReply::json(500, b"{\"error\":\"no sse reply\"}".to_vec()));
        notify.notify_waiters();
        r
    } else {
        other_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(captured);
        let r = queues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .other
            .pop_front()
            .unwrap_or_else(|| MockReply::json(500, b"{\"error\":\"no other reply\"}".to_vec()));
        notify.notify_waiters();
        r
    };

    write_mock_reply(stream, reply).await;
}

async fn write_mock_reply(stream: TcpStream, reply: MockReply) {
    match reply {
        MockReply::Http {
            status,
            headers,
            body,
        } => {
            write_http_response(&stream, status, &headers, &body).await;
        }
        MockReply::GatedHttp {
            gate,
            status,
            headers,
            body,
        } => {
            let _ = gate.await;
            write_http_response(&stream, status, &headers, &body).await;
        }
        MockReply::SseLive { handle_tx } => {
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            if tcp_write_all(&stream, head.as_bytes()).await.is_err() {
                return;
            }
            let (tx, mut rx) = mpsc::unbounded_channel();
            let closed = Arc::new(Notify::new());
            let closed_flag = Arc::new(AtomicUsize::new(0));
            let _ = handle_tx.send(LiveSseHandle {
                tx,
                closed: Arc::clone(&closed),
                closed_flag: Arc::clone(&closed_flag),
            });

            let mut read_buf = [0u8; 64];
            loop {
                tokio::select! {
                    maybe_cmd = rx.recv() => {
                        match maybe_cmd {
                            Some(SsePush::Raw(bytes)) => {
                                let frame = format!("{:x}\r\n", bytes.len());
                                if tcp_write_all(&stream, frame.as_bytes()).await.is_err()
                                    || tcp_write_all(&stream, &bytes).await.is_err()
                                    || tcp_write_all(&stream, b"\r\n").await.is_err()
                                {
                                    break;
                                }
                            }
                            None => {
                                let _ = tcp_write_all(&stream, b"0\r\n\r\n").await;
                                break;
                            }
                            Some(SsePush::Reset) => {
                                // Drop stream without terminating chunked trailer to
                                // simulate an abrupt mid-stream network disconnect.
                                break;
                            }
                        }
                    }
                    read_res = tcp_read(&stream, &mut read_buf) => {
                        match read_res {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                    }
                }
            }
            closed_flag.store(1, Ordering::Release);
            closed.notify_waiters();
            drop(stream);
        }
        MockReply::StalledNon2xx {
            status,
            headers,
            closed_tx,
        } => {
            let reason = StatusCode::from_u16(status)
                .ok()
                .and_then(|s| s.canonical_reason())
                .unwrap_or("Status");
            let mut head = format!(
                "HTTP/1.1 {status} {reason}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n"
            );
            for (name, value) in &headers {
                let _ = write!(head, "{name}: {value}\r\n");
            }
            head.push_str("\r\n");
            if tcp_write_all(&stream, head.as_bytes()).await.is_ok() {
                // Send one chunk then wait until the client closes the socket
                // without ever writing the `0\r\n\r\n` terminator.
                let _ = tcp_write_all(&stream, b"5\r\nhello\r\n").await;
                let mut read_buf = [0u8; 64];
                loop {
                    match tcp_read(&stream, &mut read_buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            }
            if let Some(tx) = closed_tx {
                let _ = tx.send(());
            }
            drop(stream);
        }
    }
}

async fn write_http_response(
    stream: &TcpStream,
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) {
    let reason = StatusCode::from_u16(status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or("Status");
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    head.push_str("\r\n");
    let _ = tcp_write_all(stream, head.as_bytes()).await;
    if !body.is_empty() {
        let _ = tcp_write_all(stream, body).await;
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

async fn read_http_request(stream: &TcpStream) -> Option<CapturedRequest> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 4096];

    let header_end = loop {
        let n = tcp_read(stream, &mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(tmp.get(..n)?);
        if let Some(pos) = find_bytes(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    };

    let header_text = String::from_utf8_lossy(buf.get(..header_end)?);
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, val)) = line.split_once(':') {
            let trimmed = val.trim().to_owned();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = trimmed.parse::<usize>().unwrap_or(0);
            }
            headers.push((name.trim().to_owned(), trimmed));
        }
    }

    let mut body = buf.get(header_end..)?.to_vec();
    while body.len() < content_length {
        let n = tcp_read(stream, &mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(tmp.get(..n)?);
    }
    body.truncate(content_length);

    Some(CapturedRequest {
        method,
        target,
        headers,
        body,
    })
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ============================================================================
// Payload & Test Helpers
// ============================================================================

fn context(key: &str) -> EvaluationContext {
    EvaluationContext::new().with_targeting_key(key)
}

fn fast_retry() -> RetryPolicy {
    RetryPolicy {
        base_delay: Duration::from_millis(15),
        max_delay: Duration::from_millis(40),
        max_retries: 4,
        jitter_factor: 0.0,
    }
}

fn bulk_payload_json(
    version: &str,
    flags_json: &str,
    sse: Option<(&str, &str, Option<u64>)>,
) -> Vec<u8> {
    let event_streams_field = match sse {
        Some((url, ticket, inactivity_sec)) => {
            let inactivity = inactivity_sec
                .map_or_else(String::new, |sec| format!(",\"inactivityDelaySec\":{sec}"));
            format!(
                ",\"eventStreams\":[{{\"type\":\"sse\",\"url\":\"{url}?ticket={ticket}\"{inactivity}}}]"
            )
        }
        None => String::new(),
    };
    format!(
        "{{\"flags\":[{flags_json}],\"metadata\":{{\"version\":\"{version}\"}}{event_streams_field}}}"
    )
    .into_bytes()
}

fn simple_bool_flag(key: &str, val: bool, variant: &str) -> String {
    format!(
        "{{\"key\":\"{key}\",\"value\":{val},\"variant\":\"{variant}\",\"reason\":\"TARGETING_MATCH\"}}"
    )
}

#[derive(Debug, Clone)]
struct RecordedEvent {
    status: Option<ProviderStatus>,
    event: Option<ProviderEvent>,
    observed_bool: Option<bool>,
}

async fn wait_until<F>(desc: &'static str, mut predicate: F) -> Result<(), &'static str>
where
    F: FnMut() -> bool,
{
    timeout(Duration::from_secs(5), async {
        loop {
            if predicate() {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| desc)
}

// ============================================================================
// 1. Initial Bulk Evaluation, Wait-Free Reads, and Snapshot-Before-Ready Order
// ============================================================================

fn assert_typed_wait_free_reads(
    provider: &FlagshipClientProvider,
) -> Result<(), Box<dyn std::error::Error>> {
    let bool_res = provider.resolve_bool_sync("bool-flag")?;
    assert!(bool_res.value);
    assert_eq!(bool_res.variant.as_deref(), Some("on"));
    assert_eq!(bool_res.reason, Some(EvaluationReason::TargetingMatch));
    assert_eq!(bool_res.flag_metadata.get_str("owner"), Some("platform"));
    assert_eq!(bool_res.flag_metadata.get_i64("tier"), Some(2));

    let int_res = provider.resolve_int_sync("int-flag")?;
    assert_eq!(int_res.value, 42);
    assert_eq!(int_res.reason, Some(EvaluationReason::Static));

    let float_res = provider.resolve_float_sync("float-flag")?;
    assert!((float_res.value - 3.25).abs() < f64::EPSILON);
    assert_eq!(float_res.reason, Some(EvaluationReason::Split));

    let str_res = provider.resolve_string_sync("str-flag")?;
    assert_eq!(str_res.value, "hello");
    assert_eq!(str_res.reason, Some(EvaluationReason::Default));

    let val_res = provider.resolve_value_sync("obj-flag")?;
    assert!(matches!(val_res.value, Value::Object(_)));

    let mismatch = provider
        .resolve_int_sync("str-flag")
        .err()
        .ok_or("expected type mismatch")?;
    assert_eq!(mismatch.code, EvaluationErrorCode::TypeMismatch);

    let broken = provider
        .resolve_bool_sync("broken-flag")
        .err()
        .ok_or("expected per-flag error")?;
    assert_eq!(broken.code, EvaluationErrorCode::FlagNotFound);

    let missing = provider
        .resolve_bool_sync("does-not-exist")
        .err()
        .ok_or("expected FlagNotFound")?;
    assert_eq!(missing.code, EvaluationErrorCode::FlagNotFound);

    Ok(())
}

#[tokio::test]
async fn client_initial_bulk_wait_free_evals_and_ready_event()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let flags = [
        "{\"key\":\"bool-flag\",\"value\":true,\"variant\":\"on\",\"reason\":\"TARGETING_MATCH\",\"metadata\":{\"owner\":\"platform\",\"tier\":2,\"ratio\":0.5,\"canary\":true}}",
        "{\"key\":\"int-flag\",\"value\":42,\"variant\":\"forty-two\",\"reason\":\"STATIC\"}",
        "{\"key\":\"float-flag\",\"value\":3.25,\"variant\":\"pi-ish\",\"reason\":\"SPLIT\"}",
        "{\"key\":\"str-flag\",\"value\":\"hello\",\"variant\":\"greeting\",\"reason\":\"DEFAULT\"}",
        "{\"key\":\"obj-flag\",\"value\":{\"theme\":\"dark\",\"max\":5},\"variant\":\"dark\",\"reason\":\"TARGETING_MATCH\"}",
        "{\"key\":\"disabled-flag\",\"reason\":\"DISABLED\"}",
        "{\"key\":\"broken-flag\",\"reason\":\"ERROR\",\"errorCode\":\"FLAG_NOT_FOUND\",\"errorDetails\":\"not found on server\"}",
    ]
    .join(",");

    server.enqueue_bulk(
        MockReply::json(200, bulk_payload_json(VERSION_V1, &flags, None))
            .with_header("ETag", "\"etag-v1\""),
    );

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;

    let provider = Arc::new(FlagshipClientProvider::new(config)?);
    assert_eq!(provider.metadata().name(), CLIENT_PROVIDER_NAME);
    assert_eq!(provider.status(), ProviderStatus::NotReady);

    let pre_err = provider
        .resolve_bool_sync("bool-flag")
        .err()
        .ok_or("expected ProviderNotReady before init")?;
    assert_eq!(pre_err.code, EvaluationErrorCode::ProviderNotReady);

    let events: Arc<Mutex<Vec<RecordedEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let events_cb = Arc::clone(&events);
    let provider_cb = Arc::clone(&provider);
    let _sub = provider.on_event(move |status, event, _details| {
        let observed_bool = provider_cb
            .resolve_bool_sync("bool-flag")
            .ok()
            .map(|d| d.value);
        events_cb
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedEvent {
                status,
                event,
                observed_bool,
            });
    });

    let init_ctx = context("user-42").with("plan", "enterprise");
    provider.initialize(&init_ctx).await?;

    let reqs = server.bulk_requests();
    assert_eq!(reqs.len(), 1);
    let req = reqs.first().ok_or("missing bulk request")?;
    assert_eq!(req.method, "POST");
    assert!(
        req.target
            .contains("/client/v4/accounts/acct-1/flagship/apps/app-1/ofrep/v1/evaluate/flags")
    );
    assert_eq!(
        req.header("authorization"),
        Some(format!("Bearer {CANARY_TOKEN}").as_str())
    );
    assert!(req.header("flagship-event-stream").is_none());
    let body = req.body_str();
    assert!(body.contains("\"targetingKey\":\"user-42\""));
    assert!(body.contains("\"plan\":\"enterprise\""));

    let recorded = events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let ready = recorded
        .iter()
        .find(|e| e.event == Some(ProviderEvent::Ready))
        .ok_or("expected Ready event")?;
    assert_eq!(ready.status, Some(ProviderStatus::Ready));
    assert_eq!(ready.observed_bool, Some(true));

    assert_eq!(provider.status(), ProviderStatus::Ready);
    assert_eq!(
        provider
            .snapshot_version()
            .as_ref()
            .map(ConfigVersion::as_str),
        Some(VERSION_V1)
    );
    assert_typed_wait_free_reads(&provider)?;

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    assert_eq!(provider.status(), ProviderStatus::NotReady);
    Ok(())
}

// ============================================================================
// 2. SSE Keepalive Activity Reset + refetchEvaluation ?flagConfigEtag= Refresh
// ============================================================================

type ConfigChangedLog = Arc<Mutex<Vec<(Option<bool>, Option<String>)>>>;

fn subscribe_config_changed(
    provider: &Arc<FlagshipClientProvider>,
    flag_key: &'static str,
) -> (
    ConfigChangedLog,
    cloudflare_flagship::providers::ClientEventSubscription,
) {
    let log: ConfigChangedLog = Arc::new(Mutex::new(Vec::new()));
    let log_cb = Arc::clone(&log);
    let provider_cb = Arc::clone(provider);
    let sub = provider.on_event(move |_status, event, details| {
        if event == Some(ProviderEvent::ConfigurationChanged) {
            let val = provider_cb
                .resolve_bool_sync(flag_key)
                .ok()
                .map(|d| d.value);
            let ver = details
                .event_metadata
                .get("version")
                .and_then(Value::as_str)
                .map(str::to_owned);
            log_cb
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((val, ver));
        }
    });
    (log, sub)
}

#[tokio::test]
async fn client_sse_keepalive_and_refetch_hint_updates_snapshot()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("feature-x", false, "v1"),
            Some((&sse_url, CANARY_TICKET, None)),
        ),
    ));
    let (sse_reply, sse_rx) = MockReply::sse_live();
    server.enqueue_sse(sse_reply);

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("feature-x", true, "v2"),
            Some((&sse_url, CANARY_TICKET, None)),
        ),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .sse_inactivity_timeout_fallback(Duration::from_millis(200))
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;

    let provider = Arc::new(FlagshipClientProvider::new(config)?);
    let (config_changed_seen, _sub) = subscribe_config_changed(&provider, "feature-x");

    provider.initialize(&context("u1")).await?;
    assert!(!provider.resolve_bool_sync("feature-x")?.value);

    let initial_bulk = server
        .bulk_requests()
        .first()
        .cloned()
        .ok_or("missing initial bulk")?;
    assert_eq!(initial_bulk.header("flagship-event-stream"), Some("sse"));

    let sse = timeout(Duration::from_secs(5), sse_rx)
        .await
        .map_err(|_| "SSE connect timed out")??;
    let sse_reqs = server.sse_requests();
    assert_eq!(sse_reqs.len(), 1);
    let sse_req = sse_reqs.first().ok_or("missing sse req")?;
    assert!(sse_req.target.contains(&format!("ticket={CANARY_TICKET}")));
    assert!(sse_req.header("authorization").is_none());

    // 4 keepalives spaced 75ms apart cross 300ms > 200ms inactivity deadline,
    // proving `saw_activity` resets the inactivity timeout without disconnecting.
    for _ in 0..4 {
        sleep(Duration::from_millis(75)).await;
        sse.send_keepalive()?;
    }
    assert_eq!(server.sse_requests().len(), 1);

    sse.send_refetch(VERSION_V2)?;
    server.wait_for_bulk_requests(2).await?;

    wait_until("ConfigurationChanged with V2 snapshot", || {
        !config_changed_seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    })
    .await?;

    let bulk_reqs = server.bulk_requests();
    let hinted = bulk_reqs.get(1).ok_or("missing hinted bulk request")?;
    assert!(
        hinted
            .target
            .contains(&format!("flagConfigEtag={VERSION_V2}"))
    );

    let cc = config_changed_seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(cc.first(), Some(&(Some(true), Some(VERSION_V2.to_owned()))));
    assert!(provider.resolve_bool_sync("feature-x")?.value);
    assert_eq!(
        provider
            .snapshot_version()
            .as_ref()
            .map(ConfigVersion::as_str),
        Some(VERSION_V2)
    );

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

// ============================================================================
// 3. Rapid Coalesced Hints & A -> B -> A Rollback Handling
// ============================================================================

#[tokio::test]
async fn client_rapid_coalesced_hints_and_rollback_a_b_a() -> Result<(), Box<dyn std::error::Error>>
{
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();

    // 1) Initial V1 (feature = false).
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("flag-roll", false, "v1"),
            Some((&sse_url, CANARY_TICKET, None)),
        ),
    ));
    let (sse_reply, sse_rx) = MockReply::sse_live();
    server.enqueue_sse(sse_reply);

    // 2) First hinted fetch (V2) is gated so rapid hints arrive while in flight.
    let (gate_tx, gate_rx) = oneshot::channel();
    server.enqueue_bulk(MockReply::GatedHttp {
        gate: gate_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(VERSION_V2, &simple_bool_flag("flag-roll", true, "v2"), None),
    });

    // 3) Single coalesced follow-up fetch must target rollback V1 (A -> B -> A),
    // skipping intermediate superseded V3 and V4!
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("flag-roll", false, "v1-rollback"),
            None,
        ),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .sse_retry_policy(RetryPolicy {
            base_delay: Duration::from_secs(60),
            max_delay: Duration::from_secs(60),
            max_retries: 4,
            jitter_factor: 0.0,
        })
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    provider.initialize(&context("u1")).await?;
    let sse = timeout(Duration::from_secs(5), sse_rx)
        .await
        .map_err(|_| "SSE connect timed out")??;

    // Trigger V2 fetch and wait until it arrives at the server (held by gate).
    sse.send_refetch(VERSION_V2)?;
    server.wait_for_bulk_requests(2).await?;

    // Fire V3, V4, and then rollback to V1 while V2 is still in flight, then
    // cleanly close SSE so `SseDisconnected` arrives strictly after all three
    // hints on the owner's FIFO internal channel (deterministic ingestion barrier).
    sse.send_refetch(VERSION_V3)?;
    sse.send_refetch(VERSION_V4)?;
    sse.send_refetch(VERSION_V1)?;
    drop(sse);
    wait_until("hints V3/V4/V1 ingested before releasing V2 gate", || {
        provider.last_error().is_some()
    })
    .await?;

    // Single-flight invariant: still only 2 bulk requests total while V2 is held.
    assert_eq!(server.bulk_requests().len(), 2);

    // Release V2 -> owner should coalesce V3/V4/V1 into ONE fetch targeting V1!
    let _ = gate_tx.send(());
    server.wait_for_bulk_requests(3).await?;

    wait_until("rollback to V1 published", || {
        provider
            .resolve_bool_sync("flag-roll")
            .ok()
            .and_then(|d| d.variant)
            .as_deref()
            == Some("v1-rollback")
    })
    .await?;

    assert!(!provider.resolve_bool_sync("flag-roll")?.value);
    assert_eq!(
        provider
            .snapshot_version()
            .as_ref()
            .map(ConfigVersion::as_str),
        Some(VERSION_V1)
    );

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);

    let bulk_reqs = server.bulk_requests();
    assert_eq!(
        bulk_reqs.len(),
        3,
        "intermediate V3 and V4 hints must coalesce into a single rollback V1 fetch"
    );
    let rollback_req = bulk_reqs.get(2).ok_or("missing rollback request")?;
    assert!(
        rollback_req
            .target
            .contains(&format!("flagConfigEtag={VERSION_V1}")),
        "expected rollback flagConfigEtag={VERSION_V1}, got {}",
        rollback_req.target
    );
    Ok(())
}

// ============================================================================
// 4. Fault Injection: TCP Reset, SSE 401, SSE 403 Rollback/Recovery, 429, Fatal
// ============================================================================

#[tokio::test]
async fn client_fault_injection_tcp_reset_and_sse_401_re_mints_ticket()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let t1 = make_ticket("ticket-1-");
    let t2 = make_ticket("ticket-2-");
    let t3 = make_ticket("ticket-3-");

    // 1) Initial bulk -> ticket-1 -> SSE-1 opens then gets hard TCP reset.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &t1, None)),
        ),
    ));
    let (sse1_reply, sse1_rx) = MockReply::sse_live();
    server.enqueue_sse(sse1_reply);

    // 2) Reconnect bulk -> ticket-2 -> SSE-2 rejects ticket with 401 Unauthorized.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &t2, None)),
        ),
    ));
    server.enqueue_sse(MockReply::json(
        401,
        b"{\"error\":\"ticket expired\"}".to_vec(),
    ));

    // 3) Re-mint bulk -> ticket-3 -> SSE-3 succeeds and delivers V2 hint.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &t3, None)),
        ),
    ));
    let (sse3_reply, sse3_rx) = MockReply::sse_live();
    server.enqueue_sse(sse3_reply);

    // 4) Hinted V2 refresh.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V2, &simple_bool_flag("f", true, "v2"), None),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .sse_retry_policy(fast_retry())
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    provider.initialize(&context("u1")).await?;

    let sse1 = timeout(Duration::from_secs(5), sse1_rx)
        .await
        .map_err(|_| "SSE #1 connect timed out")??;
    sse1.reset();

    // After TCP reset -> bulk #2 -> SSE #2 (401) -> bulk #3 -> SSE #3 (connected).
    let sse3 = timeout(Duration::from_secs(5), sse3_rx)
        .await
        .map_err(|_| "SSE #3 connect timed out")??;
    assert_eq!(server.sse_requests().len(), 3);
    assert!(
        server
            .sse_requests()
            .get(2)
            .is_some_and(|r| r.target.contains(&t3))
    );

    sse3.send_refetch(VERSION_V2)?;
    wait_until("V2 flag delivered after recovery", || {
        provider.resolve_bool_sync("f").is_ok_and(|d| d.value)
    })
    .await?;

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_fault_injection_sse_403_falls_back_to_polling_and_recovers()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let t_disabled = make_ticket("ticket-disabled-");
    let t_reenabled = make_ticket("ticket-reenabled-");

    // 1) Initial bulk advertises SSE, but SSE returns 403 (notifications disabled).
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &t_disabled, None)),
        ),
    ));
    server.enqueue_sse(MockReply::json(
        403,
        b"{\"error\":\"notifications disabled\"}".to_vec(),
    ));

    // 2) Fallback poll fires and server re-enables notifications with a fresh ticket.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &t_reenabled, None)),
        ),
    ));
    let (sse2_reply, sse2_rx) = MockReply::sse_live();
    server.enqueue_sse(sse2_reply);

    // 3) Live refetch over re-enabled SSE delivers V2.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V2, &simple_bool_flag("f", true, "v2"), None),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(Some(Duration::from_millis(60)))
        .retry_policy(fast_retry())
        .sse_retry_policy(fast_retry())
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    provider.initialize(&context("u1")).await?;

    // Wait for SSE #1 (403) and ensure provider did NOT enter Fatal.
    server.wait_for_sse_requests(1).await?;
    sleep(Duration::from_millis(20)).await;
    assert_ne!(provider.status(), ProviderStatus::Fatal);
    assert!(!provider.resolve_bool_sync("f")?.value);

    // Polling timer triggers bulk #2 -> SSE #2 reconnects cleanly.
    let sse2 = timeout(Duration::from_secs(5), sse2_rx)
        .await
        .map_err(|_| "SSE #2 reconnect after 403 timed out")??;
    sse2.send_refetch(VERSION_V2)?;

    wait_until("V2 delivered after SSE re-enabled", || {
        provider.resolve_bool_sync("f").is_ok_and(|d| d.value)
    })
    .await?;

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_fault_injection_fatal_401_stops_retries() -> Result<(), Box<dyn std::error::Error>>
{
    let server = LoopbackServer::start().await?;
    server.enqueue_bulk(MockReply::json(
        401,
        b"{\"errorCode\":\"GENERAL\",\"errorDetails\":\"invalid token\"}".to_vec(),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(Some(Duration::from_millis(30)))
        .retry_policy(fast_retry())
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    let err = provider
        .initialize(&context("u1"))
        .await
        .err()
        .ok_or("expected 401 init error")?;
    assert_eq!(err.code, EvaluationErrorCode::ProviderFatal);
    assert_eq!(provider.status(), ProviderStatus::Fatal);
    wait_until("owner exits to 0 tasks on Fatal before shutdown", || {
        provider.active_task_count() == 0
    })
    .await?;

    let read_err = provider
        .resolve_bool_sync("f")
        .err()
        .ok_or("expected ProviderFatal on sync read after 401")?;
    assert_eq!(read_err.code, EvaluationErrorCode::ProviderFatal);

    let reinit_err = provider
        .initialize(&context("u1"))
        .await
        .err()
        .ok_or("expected ProviderFatal on initialize after 401")?;
    assert_eq!(reinit_err.code, EvaluationErrorCode::ProviderFatal);
    assert_eq!(provider.active_task_count(), 0);

    sleep(Duration::from_millis(80)).await;
    assert_eq!(
        server.bulk_requests().len(),
        1,
        "Fatal 401 must not retry or poll"
    );
    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_fault_injection_429_stale_recovery_and_sse_deleted_fatal()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, CANARY_TICKET, None)),
        ),
    ));
    let (sse_reply, sse_rx) = MockReply::sse_live();
    server.enqueue_sse(sse_reply);

    server.enqueue_bulk(
        MockReply::json(429, b"{\"errorDetails\":\"rate limited\"}".to_vec())
            .with_header("Retry-After", "0"),
    );

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V2, &simple_bool_flag("f", true, "v2"), None),
    ));

    server.enqueue_bulk(MockReply::json(
        403,
        b"{\"errorDetails\":\"app deleted\"}".to_vec(),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .auth_failure_policy(AuthFailurePolicy::ImmediateFatal)
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    let observed_events = Arc::new(Mutex::new(Vec::<(
        Option<ProviderStatus>,
        Option<ProviderEvent>,
    )>::new()));
    let ev_cb = Arc::clone(&observed_events);
    let _sub = provider.on_event(move |status, event, _details| {
        ev_cb
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((status, event));
    });

    provider.initialize(&context("u1")).await?;
    let sse = timeout(Duration::from_secs(5), sse_rx)
        .await
        .map_err(|_| "SSE connect timed out")??;

    sse.send_refetch(VERSION_V2)?;
    wait_until("V2 recovered after 429", || {
        provider.resolve_bool_sync("f").is_ok_and(|d| d.value)
    })
    .await?;

    let history = observed_events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(
        history
            .iter()
            .any(|(s, e)| *s == Some(ProviderStatus::Stale) && *e == Some(ProviderEvent::Stale)),
        "expected Stale event on 429; got {history:?}"
    );
    assert_eq!(provider.status(), ProviderStatus::Ready);

    sse.send_deleted()?;
    wait_until("Fatal status after SSE deleted", || {
        provider.status() == ProviderStatus::Fatal
    })
    .await?;
    sse.wait_closed().await?;

    // MF1: Fatal clears snapshot, blocks reads with ProviderFatal, and exits
    // the owner to 0 active tasks BEFORE shutdown() is ever called.
    wait_until("owner exits to 0 tasks on SSE deleted Fatal", || {
        provider.active_task_count() == 0
    })
    .await?;
    assert!(provider.snapshot_version().is_none());
    let deleted_read_err = provider
        .resolve_bool_sync("f")
        .err()
        .ok_or("expected ProviderFatal on sync read after SSE deleted")?;
    assert_eq!(deleted_read_err.code, EvaluationErrorCode::ProviderFatal);
    let deleted_init_err = provider
        .initialize(&context("u1"))
        .await
        .err()
        .ok_or("expected ProviderFatal on initialize after SSE deleted")?;
    assert_eq!(deleted_init_err.code, EvaluationErrorCode::ProviderFatal);
    assert_eq!(provider.active_task_count(), 0);

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

// ============================================================================
// 5. SSE Inactivity Timeout, No-Redirect Security, and Secret/Ticket Redaction
// ============================================================================

#[tokio::test]
async fn client_sse_inactivity_timeout_reconnects() -> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let t_s1 = make_ticket("ticket-silent-1-");
    let t_s2 = make_ticket("ticket-silent-2-");

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &t_s1, None)),
        ),
    ));
    let (sse1_reply, sse1_rx) = MockReply::sse_live();
    server.enqueue_sse(sse1_reply);

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &t_s2, None)),
        ),
    ));
    let (sse2_reply, sse2_rx) = MockReply::sse_live();
    server.enqueue_sse(sse2_reply);

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .sse_inactivity_timeout_fallback(Duration::from_millis(120))
        .poll_interval(None)
        .retry_policy(fast_retry())
        .sse_retry_policy(fast_retry())
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    provider.initialize(&context("u1")).await?;

    let _sse1 = timeout(Duration::from_secs(5), sse1_rx)
        .await
        .map_err(|_| "SSE #1 connect timed out")??;
    let _sse2 = timeout(Duration::from_secs(5), sse2_rx)
        .await
        .map_err(|_| "SSE #2 reconnect after inactivity timeout failed")??;
    assert_eq!(server.sse_requests().len(), 2);

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_no_redirect_and_token_redaction_canary() -> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let redirect_target = format!("{}/redirected-leak", server.base_url());
    server.enqueue_bulk(
        MockReply::json(302, b"{}".to_vec()).with_header("Location", redirect_target),
    );

    let builder = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(fast_retry());
    assert!(!format!("{builder:?}").contains(CANARY_TOKEN));

    let config = builder.build()?;
    assert!(!format!("{config:?}").contains(CANARY_TOKEN));

    let provider = FlagshipClientProvider::new(config)?;
    let err_messages = Arc::new(Mutex::new(Vec::<String>::new()));
    let em_cb = Arc::clone(&err_messages);
    let _sub = provider.on_event(move |_s, _e, details| {
        if let Some(m) = details.message {
            em_cb.lock().unwrap_or_else(PoisonError::into_inner).push(m);
        }
    });

    let init_err = provider
        .initialize(&context("u1"))
        .await
        .err()
        .ok_or("expected redirect failure")?;
    assert_eq!(server.bulk_requests().len(), 1);
    assert!(
        server.other_requests().is_empty(),
        "HTTP 302 redirect must never be followed"
    );

    assert!(!format!("{provider:?}").contains(CANARY_TOKEN));
    assert!(!init_err.to_string().contains(CANARY_TOKEN));
    assert!(
        !provider
            .last_error()
            .unwrap_or_default()
            .contains(CANARY_TOKEN)
    );
    for msg in err_messages
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
    {
        assert!(!msg.contains(CANARY_TOKEN));
    }

    provider.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn client_sse_ticket_redaction_canary() -> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", true, "on"),
            Some((&sse_url, CANARY_TICKET, None)),
        ),
    ));
    server.enqueue_sse(MockReply::json(401, b"{}".to_vec()));
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "on"), None),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .sse_retry_policy(RetryPolicy {
            base_delay: Duration::from_secs(60),
            max_delay: Duration::from_secs(60),
            max_retries: 4,
            jitter_factor: 0.0,
        })
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    provider.initialize(&context("u1")).await?;
    server.wait_for_sse_requests(1).await?;
    wait_until("SSE 401 error recorded", || provider.last_error().is_some()).await?;

    let last_err = provider
        .last_error()
        .ok_or("expected non-empty last_error")?;
    let dbg = format!("{provider:?}");
    assert!(!last_err.contains(CANARY_TICKET));
    assert!(!dbg.contains(CANARY_TICKET));

    provider.shutdown().await;
    Ok(())
}

// ============================================================================
// 6. Pause / Resume Lifecycle
// ============================================================================

#[tokio::test]
async fn client_pause_and_resume_lifecycle() -> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();

    // 1) Initial V1 + SSE #1.
    let tp1 = make_ticket("ticket-p1-");
    let tp2 = make_ticket("ticket-p2-");
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &tp1, None)),
        ),
    ));
    let (sse1_reply, sse1_rx) = MockReply::sse_live();
    server.enqueue_sse(sse1_reply);

    // 2) Resume bulk V2 + SSE #2.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("f", true, "v2"),
            Some((&sse_url, &tp2, None)),
        ),
    ));
    let (sse2_reply, sse2_rx) = MockReply::sse_live();
    server.enqueue_sse(sse2_reply);

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(Some(Duration::from_millis(40)))
        .retry_policy(fast_retry())
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    provider.initialize(&context("u1")).await?;
    let sse1 = timeout(Duration::from_secs(5), sse1_rx)
        .await
        .map_err(|_| "SSE #1 connect timed out")??;

    // Pause cleanly disconnects SSE and halts background activity while keeping Ready & cached values.
    provider.pause();
    sse1.wait_closed().await?;
    sleep(Duration::from_millis(120)).await;

    assert_eq!(provider.status(), ProviderStatus::Ready);
    assert!(!provider.resolve_bool_sync("f")?.value);
    assert_eq!(
        server.bulk_requests().len(),
        1,
        "no polls or refreshes may fire while paused"
    );
    assert_eq!(server.sse_requests().len(), 1);

    // Resume fetches fresh snapshot V2 and reconnects SSE #2.
    provider.resume();
    let _sse2 = timeout(Duration::from_secs(5), sse2_rx)
        .await
        .map_err(|_| "SSE #2 reconnect on resume timed out")??;
    wait_until("V2 snapshot after resume", || {
        provider.resolve_bool_sync("f").is_ok_and(|d| d.value)
    })
    .await?;
    assert_eq!(server.bulk_requests().len(), 2);
    assert_eq!(server.sse_requests().len(), 2);

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

// ============================================================================
// 7. StaticOpenFeature Reconciliation, Shutdown (0 Tasks), & Drop Safety
// ============================================================================

#[tokio::test]
async fn client_static_openfeature_reconciliation_and_shutdown()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();

    let ta = make_ticket("ticket-a-");
    let tb = make_ticket("ticket-b-");
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &format!(
                "{},{}",
                simple_bool_flag("beta", false, "off"),
                "{\"key\":\"disabled-flag\",\"reason\":\"DISABLED\"}"
            ),
            Some((&sse_url, &ta, None)),
        ),
    ));
    let (sse1_reply, sse1_rx) = MockReply::sse_live();
    server.enqueue_sse(sse1_reply);

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("beta", true, "on"),
            Some((&sse_url, &tb, None)),
        ),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;

    let provider = Arc::new(FlagshipClientProvider::new(config)?);
    let api = StaticOpenFeature::new();

    let events = Arc::new(Mutex::new(Vec::<(String, ProviderEvent)>::new()));
    let ev_reconciling = Arc::clone(&events);
    let ev_ctx_changed = Arc::clone(&events);
    let ev_ready = Arc::clone(&events);
    let _s1 = api.on(ProviderEvent::Ready, move |d| {
        ev_ready
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((d.provider_name.to_string(), ProviderEvent::Ready));
    });
    let _s2 = api.on(ProviderEvent::Reconciling, move |d| {
        ev_reconciling
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((d.provider_name.to_string(), ProviderEvent::Reconciling));
    });
    let _s3 = api.on(ProviderEvent::ContextChanged, move |d| {
        ev_ctx_changed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((d.provider_name.to_string(), ProviderEvent::ContextChanged));
    });

    api.set_context(context("user-A")).await?;
    api.set_provider_and_wait(Arc::clone(&provider)).await?;
    let sse1 = timeout(Duration::from_secs(5), sse1_rx)
        .await
        .map_err(|_| "SSE connect timed out")??;

    let client = api.client();
    assert!(!client.bool_value("beta", true));
    let disabled = client.bool_details("disabled-flag", true);
    assert!(disabled.value);
    assert_eq!(disabled.reason, EvaluationReason::Disabled);

    api.set_context(context("user-B").with("tier", "pro"))
        .await?;
    assert!(client.bool_value("beta", false));
    assert_eq!(api.provider_status(), ProviderStatus::Ready);

    let bulk_reqs = server.bulk_requests();
    assert_eq!(bulk_reqs.len(), 2);
    let ctx_req = bulk_reqs.get(1).ok_or("missing context-change bulk req")?;
    let body = ctx_req.body_str();
    assert!(body.contains("\"targetingKey\":\"user-B\""));
    assert!(body.contains("\"tier\":\"pro\""));

    let client_evs: Vec<ProviderEvent> = events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|(name, _)| name == CLIENT_PROVIDER_NAME)
        .map(|(_, ev)| *ev)
        .collect();
    assert_eq!(
        client_evs,
        vec![
            ProviderEvent::Ready,
            ProviderEvent::Reconciling,
            ProviderEvent::ContextChanged,
        ]
    );

    api.shutdown().await;
    sse1.wait_closed().await?;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_drop_without_shutdown_cancels_tasks_and_sse()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let t_drop = make_ticket("ticket-drop-");
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", true, "on"),
            Some((&sse_url, &t_drop, None)),
        ),
    ));
    let (sse_reply, sse_rx) = MockReply::sse_live();
    server.enqueue_sse(sse_reply);

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(Some(Duration::from_millis(50)))
        .retry_policy(fast_retry())
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    provider.initialize(&context("u-drop")).await?;
    let sse = timeout(Duration::from_secs(5), sse_rx)
        .await
        .map_err(|_| "SSE connect timed out")??;
    assert!(provider.active_task_count() > 0);

    drop(provider);

    sse.wait_closed().await?;
    assert_eq!(server.bulk_requests().len(), 1);
    Ok(())
}

// ============================================================================
// 8. End-to-End Ergonomic FlagshipClient & FlagshipStaticClient + TelemetryHook
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct UiTheme {
    theme: String,
    columns: u32,
}

#[tokio::test]
async fn flagship_client_facade_server_local_and_remote_with_telemetry()
-> Result<(), Box<dyn std::error::Error>> {
    // Server Local mode via FlagshipClient + TelemetryHook.
    {
        let server = LoopbackServer::start().await?;
        let definitions_body = serde_json::json!({
            "metadata": { "version": VERSION_V1 },
            "flags": {
                "dark-mode": {
                    "key": "dark-mode",
                    "enabled": true,
                    "default_variation": "off",
                    "variations": { "on": true, "off": false },
                    "rules": [
                        {
                            "conditions": [
                                { "attribute": "plan", "operator": "equals", "value": "pro" }
                            ],
                            "serve_variation": "on"
                        }
                    ]
                },
                "ui-theme": {
                    "key": "ui-theme",
                    "enabled": true,
                    "default_variation": "light",
                    "variations": {
                        "light": { "theme": "light", "columns": 2 }
                    },
                    "rules": []
                }
            }
        });
        server.enqueue_other(
            MockReply::json(200, definitions_body.to_string().into_bytes())
                .with_header("ETag", "\"def-v1\""),
        );

        let cfg = FlagshipServerConfig::builder("acct-1", "app-1")
            .api_token(CANARY_TOKEN)
            .base_url(server.base_url())
            .allow_insecure_http(true)
            .mode(ServerEvaluationMode::Local)
            .poll_interval(Duration::from_secs(60))
            .build()?;

        let client = FlagshipClient::new_server(cfg).await?;
        client.add_hook(Arc::new(TelemetryHook::new()));

        let pro_ctx = context("u-pro").with("plan", "pro");
        let free_ctx = context("u-free").with("plan", "free");

        assert!(client.bool_value("dark-mode", false, &pro_ctx));
        assert!(!client.bool_value("dark-mode", true, &free_ctx));

        let theme = client.object_value(
            "ui-theme",
            UiTheme {
                theme: "fallback".to_owned(),
                columns: 1,
            },
            &pro_ctx,
        );
        assert_eq!(
            theme,
            UiTheme {
                theme: "light".to_owned(),
                columns: 2
            }
        );

        client.shutdown().await;
    }

    // Server Remote mode via FlagshipClient (async /evaluate) + TelemetryHook.
    {
        let server = LoopbackServer::start().await?;
        let eval_resp = serde_json::json!({
            "flagKey": "remote-flag",
            "value": "variant-a",
            "variant": "a",
            "reason": "TARGETING_MATCH"
        });
        server.enqueue_other(MockReply::json(200, eval_resp.to_string().into_bytes()));

        let cfg = FlagshipServerConfig::builder("acct-1", "app-1")
            .api_token(CANARY_TOKEN)
            .base_url(server.base_url())
            .allow_insecure_http(true)
            .mode(ServerEvaluationMode::Remote)
            .build()?;

        let client = FlagshipClient::new_server(cfg).await?;
        client.add_hook(Arc::new(TelemetryHook::new()));

        let details = client
            .string_details_async("remote-flag", "default", &context("u-remote"))
            .await;
        assert_eq!(details.value, "variant-a");
        assert_eq!(details.variant.as_deref(), Some("a"));
        assert_eq!(details.reason, EvaluationReason::TargetingMatch);
        assert_eq!(server.other_requests().len(), 1);

        client.shutdown().await;
    }

    Ok(())
}

#[tokio::test]
async fn flagship_static_client_facade_with_telemetry() -> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let flags_u1 = format!(
        "{},{}",
        simple_bool_flag("new-nav", true, "enabled"),
        "{\"key\":\"ui-theme\",\"value\":{\"theme\":\"midnight\",\"columns\":3},\"variant\":\"midnight\",\"reason\":\"TARGETING_MATCH\"}"
    );
    let t_facade = make_ticket("ticket-facade-");
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &flags_u1, Some((&sse_url, &t_facade, None))),
    ));
    let (sse_reply, sse_rx) = MockReply::sse_live();
    server.enqueue_sse(sse_reply);

    let flags_u2 = simple_bool_flag("new-nav", false, "disabled");
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &flags_u2, None),
    ));

    let cfg = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;

    let static_client: FlagshipStaticClient =
        FlagshipClient::new_client(cfg, context("u-1")).await?;
    static_client.add_hook(Arc::new(TelemetryHook::new()));

    let sse = timeout(Duration::from_secs(5), sse_rx)
        .await
        .map_err(|_| "SSE connect timed out")??;

    assert!(static_client.bool_value("new-nav", false));
    let theme = static_client.object_value(
        "ui-theme",
        UiTheme {
            theme: "default".to_owned(),
            columns: 1,
        },
    );
    assert_eq!(
        theme,
        UiTheme {
            theme: "midnight".to_owned(),
            columns: 3
        }
    );

    static_client
        .set_context(EvaluationContext::new().with_targeting_key("u-2"))
        .await?;
    assert!(!static_client.bool_value("new-nav", true));

    static_client.shutdown().await;
    sse.wait_closed().await?;
    if let Some(p) = static_client.client_provider() {
        assert_eq!(p.active_task_count(), 0);
    }

    Ok(())
}

// ============================================================================
// 9. Opus 5.5 Milestone 5 Regression Suite (M1, S1–S7)
// ============================================================================

#[tokio::test]
async fn static_openfeature_set_context_503_recovers_via_background_retry_to_ready()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;

    // 1) Initial context user-A -> beta = false.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("beta", false, "off"), None),
    ));
    // 2) set_context(user-B) hits 503 -> returns Err and StaticOpenFeature enters Error.
    server.enqueue_bulk(MockReply::json(
        503,
        b"{\"errorDetails\":\"temporarily unavailable\"}".to_vec(),
    ));
    // 3) Background retry succeeds -> beta = true and StaticOpenFeature returns to Ready.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("beta", true, "on"), None),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;

    let provider = Arc::new(FlagshipClientProvider::new(config)?);
    let api = StaticOpenFeature::new();

    let ready_count = Arc::new(AtomicUsize::new(0));
    let ready_cb = Arc::clone(&ready_count);
    let _ready_sub = api.on(ProviderEvent::Ready, move |d| {
        if d.provider_name.as_ref() == CLIENT_PROVIDER_NAME {
            ready_cb.fetch_add(1, Ordering::SeqCst);
        }
    });

    api.set_context(context("user-A")).await?;
    api.set_provider_and_wait(Arc::clone(&provider)).await?;
    let client = api.client();
    assert_eq!(api.provider_status(), ProviderStatus::Ready);
    assert!(!client.bool_value("beta", true));
    let initial_ready = ready_count.load(Ordering::SeqCst);
    assert!(initial_ready >= 1);

    // Context change fails with 503 -> StaticOpenFeature enters Error.
    let err = api
        .set_context(context("user-B"))
        .await
        .err()
        .ok_or("expected 503 error from set_context")?;
    assert_eq!(err.code, EvaluationErrorCode::General);
    assert_eq!(api.provider_status(), ProviderStatus::Error);

    // Background retry recovers -> StaticOpenFeature must transition back to Ready
    // and serve the updated flag value for user-B.
    wait_until(
        "StaticOpenFeature recovered to Ready after 503 retry",
        || api.provider_status() == ProviderStatus::Ready && client.bool_value("beta", false),
    )
    .await?;
    assert!(
        ready_count.load(Ordering::SeqCst) > initial_ready,
        "PROVIDER_READY must fire on background recovery"
    );

    api.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

fn client_config_no_poll(
    base_url: &str,
    enable_sse: bool,
) -> Result<FlagshipClientConfig, cloudflare_flagship::providers::ClientConfigError> {
    FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(base_url)
        .allow_insecure_http(true)
        .enable_sse(enable_sse)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()
}

fn enqueue_bulk_with_sse(
    server: &LoopbackServer,
    flag_val: bool,
    variant: &str,
    ticket_prefix: &str,
) -> oneshot::Receiver<LiveSseHandle> {
    let sse_url = server.sse_url();
    let ticket = make_ticket(ticket_prefix);
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", flag_val, variant),
            Some((&sse_url, &ticket, None)),
        ),
    ));
    let (sse_reply, sse_rx) = MockReply::sse_live();
    server.enqueue_sse(sse_reply);
    sse_rx
}

#[tokio::test]
async fn client_pause_during_in_flight_context_change_running_dirty_does_not_hang()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse1_rx = enqueue_bulk_with_sse(&server, false, "v-u0", "ticket-rd-1-");

    let (gate_tx, gate_rx) = oneshot::channel();
    server.enqueue_bulk(MockReply::GatedHttp {
        gate: gate_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(VERSION_V1, &simple_bool_flag("f", false, "v-u1"), None),
    });
    let sse2_rx = enqueue_bulk_with_sse(&server, true, "v-u2", "ticket-rd-2-");

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .reconcile_snapshot_policy(ReconcileSnapshotPolicy::AlwaysKeep)
        .build()?;
    let provider = Arc::new(FlagshipClientProvider::new(config)?);
    let stale_msgs = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let stale_cb = Arc::clone(&stale_msgs);
    let cc_flags = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let cc_cb = Arc::clone(&cc_flags);
    let _sub = provider.on_event(move |_status, event, details| match event {
        Some(ProviderEvent::Stale) => stale_cb
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(details.message),
        Some(ProviderEvent::ConfigurationChanged) => cc_cb
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(details.flags_changed),
        _ => {}
    });

    provider.initialize(&context("u0")).await?;
    let sse1 = timeout(Duration::from_secs(5), sse1_rx)
        .await
        .map_err(|_| "SSE #1 connect timed out")??;

    let provider_bg = Arc::clone(&provider);
    let u1_task = tasks::spawn(async move {
        provider_bg
            .on_context_changed(&context("u0"), &context("u1"))
            .await
    })?;
    server.wait_for_bulk_requests(2).await?;

    provider.pause();
    sse1.wait_closed().await?;
    provider
        .on_context_changed(&context("u1"), &context("u2"))
        .await?;

    let _ = gate_tx.send(());
    timeout(Duration::from_secs(5), u1_task)
        .await
        .map_err(|_| "in-flight on_context_changed waiter hung after pause + RunningDirty")???;

    assert_eq!(provider.status(), ProviderStatus::Stale);
    assert_eq!(server.bulk_requests().len(), 2);
    assert!(
        stale_msgs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|m| m.as_deref() == Some("context change deferred while paused")),
        "expected Stale event with deferred-while-paused message"
    );

    provider.resume();
    let _sse2 = timeout(Duration::from_secs(5), sse2_rx)
        .await
        .map_err(|_| "SSE #2 connect on resume timed out")??;
    wait_until("resumed u2 snapshot ready", || {
        provider.status() == ProviderStatus::Ready
            && provider
                .resolve_bool_sync("f")
                .is_ok_and(|d| d.value && d.variant.as_deref() == Some("v-u2"))
    })
    .await?;

    assert!(
        cc_flags
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|keys| keys == &vec!["f".to_owned()]),
        "expected ConfigurationChanged with updated flags on resume"
    );

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_pause_then_context_change_marks_stale_and_resume_reconciles()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let t1 = make_ticket("ticket-ps-1-");
    let t2 = make_ticket("ticket-ps-2-");

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v-a"),
            Some((&sse_url, &t1, None)),
        ),
    ));
    let (sse1_reply, sse1_rx) = MockReply::sse_live();
    server.enqueue_sse(sse1_reply);

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", true, "v-b"),
            Some((&sse_url, &t2, None)),
        ),
    ));
    let (sse2_reply, sse2_rx) = MockReply::sse_live();
    server.enqueue_sse(sse2_reply);

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .reconcile_snapshot_policy(ReconcileSnapshotPolicy::AlwaysKeep)
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    let events = Arc::new(Mutex::new(Vec::<(
        Option<ProviderStatus>,
        Option<ProviderEvent>,
        Option<String>,
        Vec<String>,
    )>::new()));
    let ev_cb = Arc::clone(&events);
    let _sub = provider.on_event(move |status, event, details| {
        ev_cb.lock().unwrap_or_else(PoisonError::into_inner).push((
            status,
            event,
            details.message,
            details.flags_changed,
        ));
    });

    provider.initialize(&context("u-a")).await?;
    let sse1 = timeout(Duration::from_secs(5), sse1_rx)
        .await
        .map_err(|_| "SSE #1 connect timed out")??;

    provider.pause();
    sse1.wait_closed().await?;
    assert_eq!(provider.status(), ProviderStatus::Ready);

    // Context change while paused settles immediately and transitions to Stale.
    provider
        .on_context_changed(&context("u-a"), &context("u-b"))
        .await?;
    assert_eq!(provider.status(), ProviderStatus::Stale);
    assert_eq!(server.bulk_requests().len(), 1);
    assert!(!provider.resolve_bool_sync("f")?.value);

    // Resume reconciles u-b and returns to Ready with updated flags.
    provider.resume();
    let _sse2 = timeout(Duration::from_secs(5), sse2_rx)
        .await
        .map_err(|_| "SSE #2 connect timed out")??;
    wait_until("resume reconciled deferred context", || {
        provider.status() == ProviderStatus::Ready
            && provider.resolve_bool_sync("f").is_ok_and(|d| d.value)
    })
    .await?;

    let log = events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(log.iter().any(|(s, e, msg, _)| {
        *s == Some(ProviderStatus::Stale)
            && *e == Some(ProviderEvent::Stale)
            && msg.as_deref() == Some("context change deferred while paused")
    }));
    assert!(log.iter().any(|(_, e, _, keys)| {
        *e == Some(ProviderEvent::ConfigurationChanged) && keys == &vec!["f".to_owned()]
    }));

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_panicking_on_event_callback_does_not_kill_owner_or_sse()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let tk = make_ticket("ticket-panic-");

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &tk, None)),
        ),
    ));
    let (sse_reply, sse_rx) = MockReply::sse_live();
    server.enqueue_sse(sse_reply);

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V2, &simple_bool_flag("f", true, "v2"), None),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    #[allow(clippy::panic)]
    let _panicking_sub = provider.on_event(|_status, _event, _details| {
        panic!("intentional test panic inside user on_event listener");
    });

    let healthy_events = Arc::new(Mutex::new(Vec::<Option<ProviderEvent>>::new()));
    let healthy_cb = Arc::clone(&healthy_events);
    let _healthy_sub = provider.on_event(move |_status, event, _details| {
        healthy_cb
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    });

    provider.initialize(&context("u1")).await?;
    let sse = timeout(Duration::from_secs(5), sse_rx)
        .await
        .map_err(|_| "SSE connect timed out after panicking callback")??;

    // Owner task and SSE must still be alive and handle subsequent refetch hints!
    sse.send_refetch(VERSION_V2)?;
    wait_until("V2 flag updated despite panicking callback", || {
        provider.resolve_bool_sync("f").is_ok_and(|d| d.value)
    })
    .await?;

    let observed = healthy_events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(observed.contains(&Some(ProviderEvent::Ready)));
    assert!(observed.contains(&Some(ProviderEvent::ConfigurationChanged)));

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_disable_sse_polling_sends_if_none_match_and_honors_304()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;

    // 1) Initial 200 OK with ETag.
    server.enqueue_bulk(
        MockReply::json(
            200,
            bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "v1"), None),
        )
        .with_header("ETag", "\"etag-poll-1\""),
    );
    // 2) Second poll receives If-None-Match and answers 304 Not Modified.
    server.enqueue_bulk(
        MockReply::Http {
            status: 304,
            headers: Vec::new(),
            body: Vec::new(),
        }
        .with_header("ETag", "\"etag-poll-1\""),
    );
    // 3) Third poll returns updated 200 OK V2.
    server.enqueue_bulk(
        MockReply::json(
            200,
            bulk_payload_json(VERSION_V2, &simple_bool_flag("f", false, "v2"), None),
        )
        .with_header("ETag", "\"etag-poll-2\""),
    );

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(Some(Duration::from_millis(30)))
        .retry_policy(fast_retry())
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    provider.initialize(&context("u1")).await?;
    assert!(provider.resolve_bool_sync("f")?.value);

    // Wait for poll #2 (304) and poll #3 (200 V2).
    wait_until("poll #3 updated snapshot to V2", || {
        provider.resolve_bool_sync("f").is_ok_and(|d| !d.value)
    })
    .await?;

    assert_eq!(provider.status(), ProviderStatus::Ready);
    assert!(server.sse_requests().is_empty());

    let bulk_reqs = server.bulk_requests();
    assert!(bulk_reqs.len() >= 3);
    let r0 = bulk_reqs.first().ok_or("missing req 0")?;
    let r1 = bulk_reqs.get(1).ok_or("missing req 1")?;
    let r2 = bulk_reqs.get(2).ok_or("missing req 2")?;
    assert!(r0.header("flagship-event-stream").is_none());
    assert!(r0.header("if-none-match").is_none());
    assert!(r1.header("flagship-event-stream").is_none());
    assert_eq!(r1.header("if-none-match"), Some("\"etag-poll-1\""));
    assert_eq!(r2.header("if-none-match"), Some("\"etag-poll-1\""));

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_configuration_changed_reports_exact_flags_changed_diff()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let tk = make_ticket("ticket-diff-");

    let v1_flags = [
        simple_bool_flag("unchanged", true, "on"),
        simple_bool_flag("changed", false, "off"),
        "{\"key\":\"removed\",\"value\":\"bye\",\"variant\":\"v1\",\"reason\":\"STATIC\"}"
            .to_owned(),
        "{\"key\":\"errored\",\"reason\":\"ERROR\",\"errorCode\":\"GENERAL\",\"errorDetails\":\"broken\"}"
            .to_owned(),
    ]
    .join(",");
    let v2_flags = [
        simple_bool_flag("unchanged", true, "on"),
        simple_bool_flag("changed", true, "on"),
        "{\"key\":\"added\",\"value\":99,\"variant\":\"n99\",\"reason\":\"STATIC\"}".to_owned(),
        simple_bool_flag("errored", true, "fixed"),
    ]
    .join(",");

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &v1_flags, Some((&sse_url, &tk, None))),
    ));
    let (sse_reply, sse_rx) = MockReply::sse_live();
    server.enqueue_sse(sse_reply);
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V2, &v2_flags, None),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    let changed_lists = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let cl_cb = Arc::clone(&changed_lists);
    let _sub = provider.on_event(move |_status, event, details| {
        if event == Some(ProviderEvent::ConfigurationChanged) {
            cl_cb
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(details.flags_changed);
        }
    });

    provider.initialize(&context("u1")).await?;
    let sse = timeout(Duration::from_secs(5), sse_rx)
        .await
        .map_err(|_| "SSE connect timed out")??;
    sse.send_refetch(VERSION_V2)?;

    wait_until("ConfigurationChanged received", || {
        !changed_lists
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    })
    .await?;

    let diffs = changed_lists
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(
        diffs.first(),
        Some(&vec![
            "added".to_owned(),
            "changed".to_owned(),
            "errored".to_owned(),
            "removed".to_owned(),
        ])
    );

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_sse_429_retry_after_and_503_backoff_recover()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let t1 = make_ticket("ticket-429-");
    let t2 = make_ticket("ticket-503-");
    let t3 = make_ticket("ticket-ok-");

    // 1) Initial bulk -> SSE #1 gets 429 Retry-After: 0.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &t1, None)),
        ),
    ));
    server.enqueue_sse(
        MockReply::json(429, b"{\"error\":\"rate limited\"}".to_vec())
            .with_header("Retry-After", "0"),
    );

    // 2) Reconnect bulk -> SSE #2 gets 503 Service Unavailable.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &t2, None)),
        ),
    ));
    server.enqueue_sse(MockReply::json(
        503,
        b"{\"error\":\"unavailable\"}".to_vec(),
    ));

    // 3) Reconnect bulk -> SSE #3 connects live and delivers V2.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &t3, None)),
        ),
    ));
    let (sse3_reply, sse3_rx) = MockReply::sse_live();
    server.enqueue_sse(sse3_reply);

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V2, &simple_bool_flag("f", true, "v2"), None),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .sse_retry_policy(fast_retry())
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    provider.initialize(&context("u1")).await?;

    let sse3 = timeout(Duration::from_secs(5), sse3_rx)
        .await
        .map_err(|_| "SSE #3 recovery after 429 and 503 timed out")??;
    assert_eq!(server.sse_requests().len(), 3);
    assert_ne!(provider.status(), ProviderStatus::Fatal);

    sse3.send_refetch(VERSION_V2)?;
    wait_until("V2 delivered after 429/503 SSE recovery", || {
        provider.resolve_bool_sync("f").is_ok_and(|d| d.value)
    })
    .await?;

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_sse_non_2xx_with_never_ending_body_does_not_hang()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let t1 = make_ticket("ticket-stall-1-");
    let t2 = make_ticket("ticket-stall-2-");

    // 1) Initial bulk -> SSE #1 returns 503 with a never-ending chunked body.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &t1, None)),
        ),
    ));
    let (stalled_closed_tx, stalled_closed_rx) = oneshot::channel();
    server.enqueue_sse(MockReply::StalledNon2xx {
        status: 503,
        headers: vec![("Retry-After".to_owned(), "0".to_owned())],
        closed_tx: Some(stalled_closed_tx),
    });

    // 2) Provider must drop the stalled 503 stream immediately and reconnect SSE #2.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &t2, None)),
        ),
    ));
    let (sse2_reply, sse2_rx) = MockReply::sse_live();
    server.enqueue_sse(sse2_reply);

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .sse_retry_policy(fast_retry())
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    provider.initialize(&context("u1")).await?;

    timeout(Duration::from_secs(5), stalled_closed_rx)
        .await
        .map_err(|_| "client hung reading non-2xx SSE body instead of closing immediately")??;
    let _sse2 = timeout(Duration::from_secs(5), sse2_rx)
        .await
        .map_err(|_| "SSE #2 reconnect after stalled 503 timed out")??;
    assert_eq!(server.sse_requests().len(), 2);

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_sse_mid_chunk_decode_error_still_dispatches_prior_valid_frame()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let t1 = make_ticket("ticket-mid-1-");
    let t2 = make_ticket("ticket-mid-2-");

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &t1, None)),
        ),
    ));
    let (sse1_reply, sse1_rx) = MockReply::sse_live();
    server.enqueue_sse(sse1_reply);

    // 2) Hinted V2 refresh triggered by the valid frame preceding the corrupt bytes.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V2, &simple_bool_flag("f", true, "v2"), None),
    ));
    // 3) Reconnect bulk fetch after SSE decode-error backoff mints a fresh ticket for SSE #2.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("f", true, "v2"),
            Some((&sse_url, &t2, None)),
        ),
    ));
    let (sse2_reply, sse2_rx) = MockReply::sse_live();
    server.enqueue_sse(sse2_reply);

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .sse_retry_policy(fast_retry())
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    provider.initialize(&context("u1")).await?;
    let sse1 = timeout(Duration::from_secs(5), sse1_rx)
        .await
        .map_err(|_| "SSE #1 connect timed out")??;

    // Single chunk: valid refetchEvaluation(V2) immediately followed by invalid UTF-8 bytes.
    let mut mixed_chunk =
        format!("event: refetchEvaluation\ndata: {{\"version\":\"{VERSION_V2}\"}}\n\n")
            .into_bytes();
    mixed_chunk.extend_from_slice(&[0xFF, 0xFE, b'\n', b'\n']);
    sse1.send_raw(mixed_chunk)?;

    // Earlier valid frame MUST still trigger the V2 refresh!
    wait_until("V2 fetched from valid frame prior to decode error", || {
        provider.resolve_bool_sync("f").is_ok_and(|d| d.value)
    })
    .await?;
    sse1.wait_closed().await?;

    // And SSE reconnects cleanly afterwards.
    let _sse2 = timeout(Duration::from_secs(5), sse2_rx)
        .await
        .map_err(|_| "SSE #2 reconnect after mid-chunk decode error timed out")??;

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_oversized_bulk_response_rejected_with_parse_error()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let huge_padding = "x".repeat(2048);
    let oversized_body = format!(
        "{{\"flags\":[{{\"key\":\"big\",\"value\":\"{huge_padding}\",\"variant\":\"v\",\"reason\":\"STATIC\"}}],\"metadata\":{{\"version\":\"{VERSION_V1}\"}}}}"
    );
    server.enqueue_bulk(MockReply::json(200, oversized_body.into_bytes()));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .max_body_bytes(256)
        .retry_policy(fast_retry())
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    let err = provider
        .initialize(&context("u1"))
        .await
        .err()
        .ok_or("expected oversized response body to fail")?;
    assert_eq!(err.code, EvaluationErrorCode::ParseError);
    assert!(provider.resolve_bool_sync("big").is_err());

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_dropped_initialize_and_context_changed_futures_complete_cleanly()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let (init_gate_tx, init_gate_rx) = oneshot::channel();
    server.enqueue_bulk(MockReply::GatedHttp {
        gate: init_gate_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(VERSION_V1, &simple_bool_flag("f", false, "v1"), None),
    });
    let (ctx_gate_tx, ctx_gate_rx) = oneshot::channel();
    server.enqueue_bulk(MockReply::GatedHttp {
        gate: ctx_gate_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "v2"), None),
    });

    let provider = Arc::new(FlagshipClientProvider::new(client_config_no_poll(
        server.base_url(),
        false,
    )?)?);

    // Start initialize, wait for request to reach server, then drop the future.
    let p_init = Arc::clone(&provider);
    let init_handle = tasks::spawn(async move { p_init.initialize(&context("u1")).await })?;
    server.wait_for_bulk_requests(1).await?;
    init_handle.abort();
    let _ = init_handle.await;

    let _ = init_gate_tx.send(());
    wait_until("background init completes after dropped future", || {
        provider.status() == ProviderStatus::Ready
    })
    .await?;
    provider.initialize(&context("u1")).await?;

    // Start on_context_changed, wait for request, then drop the future.
    let p_ctx = Arc::clone(&provider);
    let ctx_handle = tasks::spawn(async move {
        p_ctx
            .on_context_changed(&context("u1"), &context("u2"))
            .await
    })?;
    server.wait_for_bulk_requests(2).await?;
    ctx_handle.abort();
    let _ = ctx_handle.await;

    let _ = ctx_gate_tx.send(());
    wait_until("background context reconcile completes after drop", || {
        provider.status() == ProviderStatus::Ready
            && provider.resolve_bool_sync("f").is_ok_and(|d| d.value)
    })
    .await?;

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_shutdown_during_pending_initialize_does_not_hang()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let (_never_tx, never_rx) = oneshot::channel();
    server.enqueue_bulk(MockReply::GatedHttp {
        gate: never_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "v1"), None),
    });

    let provider = Arc::new(FlagshipClientProvider::new(client_config_no_poll(
        server.base_url(),
        false,
    )?)?);

    let p_init = Arc::clone(&provider);
    let init_handle = tasks::spawn(async move { p_init.initialize(&context("u1")).await })?;
    server.wait_for_bulk_requests(1).await?;

    provider.shutdown().await;
    let init_res = timeout(Duration::from_secs(5), init_handle)
        .await
        .map_err(|_| "initialize hung during shutdown")??;
    let err = init_res
        .err()
        .ok_or("expected shutdown-interrupted initialize error")?;
    assert_eq!(err.code, EvaluationErrorCode::ProviderNotReady);
    assert_eq!(provider.active_task_count(), 0);

    // Subsequent initialize after permanent shutdown returns error.
    let post_sd_err = provider
        .initialize(&context("u1"))
        .await
        .err()
        .ok_or("expected error initializing shut-down provider")?;
    assert_eq!(post_sd_err.code, EvaluationErrorCode::General);
    Ok(())
}

#[tokio::test]
async fn client_reinitialize_after_initial_failure_reflects_live_state()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    server.enqueue_bulk(MockReply::json(
        503,
        b"{\"errorDetails\":\"transient outage\"}".to_vec(),
    ));
    server.enqueue_bulk(MockReply::json(
        401,
        b"{\"errorDetails\":\"token revoked\"}".to_vec(),
    ));

    let provider = FlagshipClientProvider::new(client_config_no_poll(server.base_url(), false)?)?;

    let first_err = provider
        .initialize(&context("u1"))
        .await
        .err()
        .ok_or("expected initial 503 error")?;
    assert_eq!(first_err.code, EvaluationErrorCode::General);

    wait_until("background retry hits fatal 401", || {
        provider.status() == ProviderStatus::Fatal
    })
    .await?;

    let second_err = provider
        .initialize(&context("u1"))
        .await
        .err()
        .ok_or("expected live ProviderFatal error on second initialize")?;
    assert_eq!(second_err.code, EvaluationErrorCode::ProviderFatal);

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn static_client_paused_set_context_preserves_stale_and_resume_reconciles()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let t1 = make_ticket("ticket-sf1-1-");
    let t2 = make_ticket("ticket-sf1-2-");

    // 1) Initial context A -> f = false.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "ctx-a"),
            Some((&sse_url, &t1, None)),
        ),
    ));
    let (sse1_reply, sse1_rx) = MockReply::sse_live();
    server.enqueue_sse(sse1_reply);

    // 2) Deferred reconciliation after resume -> f = true.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", true, "ctx-b"),
            Some((&sse_url, &t2, None)),
        ),
    ));
    let (sse2_reply, sse2_rx) = MockReply::sse_live();
    server.enqueue_sse(sse2_reply);

    let cfg = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .reconcile_snapshot_policy(ReconcileSnapshotPolicy::AlwaysKeep)
        .build()?;

    let static_client: FlagshipStaticClient =
        FlagshipClient::new_client(cfg, context("ctx-a")).await?;
    let sse1 = timeout(Duration::from_secs(5), sse1_rx)
        .await
        .map_err(|_| "SSE #1 connect timed out")??;

    assert_eq!(static_client.provider_status(), ProviderStatus::Ready);
    assert!(!static_client.bool_value("f", true));

    // Pause and verify SSE disconnects while status stays Ready.
    static_client.pause();
    sse1.wait_closed().await?;
    assert_eq!(static_client.provider_status(), ProviderStatus::Ready);

    // Paused set_context must settle immediately and preserve `Stale` on the
    // StaticOpenFeature registry (and provider) with zero race on multi-thread.
    static_client.set_context(context("ctx-b")).await?;
    assert_eq!(static_client.provider_status(), ProviderStatus::Stale);
    if let Some(p) = static_client.client_provider() {
        assert_eq!(p.status(), ProviderStatus::Stale);
    }
    assert_eq!(server.bulk_requests().len(), 1);
    assert!(!static_client.bool_value("f", true));

    // A second paused set_context while already Stale must also remain Stale.
    static_client.set_context(context("ctx-b-2")).await?;
    assert_eq!(static_client.provider_status(), ProviderStatus::Stale);
    assert_eq!(server.bulk_requests().len(), 1);

    // Resuming reconciles the latest deferred context and restores Ready with
    // updated flag values.
    static_client.resume();
    let _sse2 = timeout(Duration::from_secs(5), sse2_rx)
        .await
        .map_err(|_| "SSE #2 connect on resume timed out")??;
    wait_until("StaticClient resumed to Ready with updated flags", || {
        static_client.provider_status() == ProviderStatus::Ready
            && static_client.bool_value("f", false)
    })
    .await?;

    let bulk_reqs = server.bulk_requests();
    assert_eq!(bulk_reqs.len(), 2);
    let resume_req = bulk_reqs.get(1).ok_or("missing resumed bulk request")?;
    let resume_body: serde_json::Value = serde_json::from_slice(&resume_req.body)?;
    assert_eq!(
        resume_body
            .get("context")
            .and_then(|c| c.get("targetingKey"))
            .and_then(serde_json::Value::as_str),
        Some("ctx-b-2")
    );

    static_client.shutdown().await;
    if let Some(p) = static_client.client_provider() {
        assert_eq!(p.active_task_count(), 0);
    }
    Ok(())
}

// ============================================================================
// 10. Astra 6.3 Milestone 5 Regression Suite (MF1–MF4, S1, S3, S4, Nit)
// ============================================================================

fn assert_all_sync_reads_fatal(
    provider: &FlagshipClientProvider,
) -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        provider
            .resolve_bool_sync("b")
            .err()
            .ok_or("expected Fatal bool")?
            .code,
        EvaluationErrorCode::ProviderFatal
    );
    assert_eq!(
        provider
            .resolve_int_sync("i")
            .err()
            .ok_or("expected Fatal int")?
            .code,
        EvaluationErrorCode::ProviderFatal
    );
    assert_eq!(
        provider
            .resolve_float_sync("fl")
            .err()
            .ok_or("expected Fatal float")?
            .code,
        EvaluationErrorCode::ProviderFatal
    );
    assert_eq!(
        provider
            .resolve_string_sync("s")
            .err()
            .ok_or("expected Fatal string")?
            .code,
        EvaluationErrorCode::ProviderFatal
    );
    assert_eq!(
        provider
            .resolve_value_sync("b")
            .err()
            .ok_or("expected Fatal value")?
            .code,
        EvaluationErrorCode::ProviderFatal
    );
    Ok(())
}

#[tokio::test]
async fn client_fatal_after_ready_clears_snapshot_blocks_fast_paths_and_exits_owner()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let initial_flags = [
        simple_bool_flag("b", true, "on"),
        "{\"key\":\"i\",\"value\":42,\"variant\":\"v42\",\"reason\":\"STATIC\"}".to_owned(),
        "{\"key\":\"fl\",\"value\":2.5,\"variant\":\"v25\",\"reason\":\"STATIC\"}".to_owned(),
        "{\"key\":\"s\",\"value\":\"hello\",\"variant\":\"vs\",\"reason\":\"STATIC\"}".to_owned(),
    ]
    .join(",");

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &initial_flags, None),
    ));
    server.enqueue_bulk(MockReply::json(
        401,
        b"{\"errorDetails\":\"token revoked\"}".to_vec(),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .auth_failure_policy(AuthFailurePolicy::ImmediateFatal)
        .build()?;
    let provider = Arc::new(FlagshipClientProvider::new(config)?);
    let api = StaticOpenFeature::new();
    api.set_context(context("u1")).await?;
    api.set_provider_and_wait(Arc::clone(&provider)).await?;
    let client = api.client();

    // Verify both sync reads and StaticClient fast paths return live snapshot values.
    assert!(provider.resolve_bool_sync("b")?.value);
    assert!(client.bool_value("b", false));
    assert_eq!(client.int_value("i", 99), 42);
    assert!((client.float_value("fl", 9.5) - 2.5).abs() < f64::EPSILON);
    assert_eq!(client.string_value("s", "fallback"), "hello");
    assert!(provider.active_task_count() > 0);

    // Transition Ready -> Fatal via bulk 401 on context change.
    let ctx_err = api
        .set_context(context("u2"))
        .await
        .err()
        .ok_or("expected 401 ProviderFatal on context change")?;
    assert_eq!(ctx_err.code, EvaluationErrorCode::ProviderFatal);
    assert_eq!(provider.status(), ProviderStatus::Fatal);
    assert_eq!(api.provider_status(), ProviderStatus::Fatal);

    // Owner and child tasks must exit to 0 active tasks BEFORE shutdown() is called.
    wait_until("Fatal owner exits to 0 tasks before shutdown", || {
        provider.active_task_count() == 0
    })
    .await?;
    assert!(provider.snapshot_version().is_none());

    // All direct sync reads must return ProviderFatal (never old cached values).
    assert_all_sync_reads_fatal(&provider)?;

    // StaticClient fast-path getters must return defaults (never cached values)
    // and details must report ProviderFatal.
    assert!(!client.bool_value("b", false));
    assert_eq!(client.int_value("i", 99), 99);
    assert!((client.float_value("fl", 9.5) - 9.5).abs() < f64::EPSILON);
    assert_eq!(client.string_value("s", "fallback"), "fallback");
    let details = client.bool_details("b", false);
    assert!(!details.value);
    assert_eq!(details.error_code, Some(EvaluationErrorCode::ProviderFatal));

    // Re-initializing or reconciling a Fatal provider returns ProviderFatal
    // immediately without spawning a new owner task.
    let init_err = provider
        .initialize(&context("u1"))
        .await
        .err()
        .ok_or("expected ProviderFatal on initialize")?;
    assert_eq!(init_err.code, EvaluationErrorCode::ProviderFatal);
    assert_eq!(provider.active_task_count(), 0);

    let rec_err = provider
        .on_context_changed(&context("u1"), &context("u3"))
        .await
        .err()
        .ok_or("expected ProviderFatal on on_context_changed")?;
    assert_eq!(rec_err.code, EvaluationErrorCode::ProviderFatal);
    assert_eq!(provider.active_task_count(), 0);

    api.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn static_openfeature_background_ready_recovery_not_overwritten_by_earlier_503_in_batch()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;

    // 1) Initial context user-A -> beta = false.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("beta", false, "off"), None),
    ));
    // 2) set_context(user-B) hits 503 on FlagshipClientProvider.
    server.enqueue_bulk(MockReply::json(
        503,
        b"{\"errorDetails\":\"temporarily unavailable\"}".to_vec(),
    ));
    // 3) Background retry succeeds while the second domain provider is still blocked.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("beta", true, "on"), None),
    ));

    let flagship_provider = Arc::new(FlagshipClientProvider::new(client_config_no_poll(
        server.base_url(),
        false,
    )?)?);

    let entered_tx = Arc::new(Mutex::new(None::<oneshot::Sender<()>>));
    let release_rx = Arc::new(Mutex::new(None::<oneshot::Receiver<()>>));
    let (e_tx, e_rx) = oneshot::channel();
    let (r_tx, r_rx) = oneshot::channel();
    *entered_tx.lock().unwrap_or_else(PoisonError::into_inner) = Some(e_tx);
    *release_rx.lock().unwrap_or_else(PoisonError::into_inner) = Some(r_rx);

    let entered_cb = Arc::clone(&entered_tx);
    let release_cb = Arc::clone(&release_rx);
    let slow_provider = Arc::new(
        InMemoryProvider::new([("slow-flag", InMemoryFlag::bool_flag(true))])
            .with_name("slow-domain")
            .with_on_context_changed(move |_old, _new| {
                let entered = entered_cb
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                let release = release_cb
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                async move {
                    if let Some(tx) = entered {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release {
                        let _ = rx.await;
                    }
                    Ok(())
                }
            }),
    );

    let api = StaticOpenFeature::new();
    api.set_context(context("user-A")).await?;
    api.set_provider_and_wait(Arc::clone(&flagship_provider))
        .await?;
    api.set_domain_provider_and_wait("slow", Arc::clone(&slow_provider))
        .await?;

    let client = api.client();
    assert_eq!(api.provider_status(), ProviderStatus::Ready);
    assert!(!client.bool_value("beta", true));

    let errors_after_recovery = Arc::new(AtomicUsize::new(0));
    let track_errors = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let err_count_cb = Arc::clone(&errors_after_recovery);
    let track_cb = Arc::clone(&track_errors);
    let _err_sub = api.on(ProviderEvent::Error, move |details| {
        if details.domain.is_none() && track_cb.load(Ordering::Acquire) {
            err_count_cb.fetch_add(1, Ordering::SeqCst);
        }
    });

    // Launch global set_context(user-B): default FlagshipClientProvider fails 503 first,
    // then "slow" domain blocks reconciliation on `r_rx`.
    let api_bg = api.clone();
    let reconcile_task = tasks::spawn(async move { api_bg.set_context(context("user-B")).await })?;

    timeout(Duration::from_secs(5), e_rx)
        .await
        .map_err(|_| "slow provider never entered on_context_changed")??;

    // While "slow" is still blocked, Flagship's background retry must succeed (200)
    // and transition default status back to Ready with beta = true.
    wait_until("Flagship background retry recovered to Ready", || {
        api.provider_status() == ProviderStatus::Ready && client.bool_value("beta", false)
    })
    .await?;

    // Start watching for spurious Error events, then release the slow provider.
    track_errors.store(true, Ordering::Release);
    let _ = r_tx.send(());
    let _reconcile_outcome = timeout(Duration::from_secs(5), reconcile_task)
        .await
        .map_err(|_| "set_context timed out after releasing slow provider")??;

    // Earlier 503 MUST NOT overwrite the newer background Ready recovery!
    assert_eq!(api.provider_status(), ProviderStatus::Ready);
    assert_eq!(api.domain_provider_status("slow"), ProviderStatus::Ready);
    assert!(client.bool_value("beta", false));
    assert_eq!(
        errors_after_recovery.load(Ordering::SeqCst),
        0,
        "stale 503 result must not emit Error after live Ready recovery"
    );

    api.shutdown().await;
    assert_eq!(flagship_provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_provider_rejected_on_dynamic_facade_and_shared_static_domains()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;

    // 1) Dynamic FlagshipClient & OpenFeature must reject FlagshipClientProvider
    //    without initializing it or silently ignoring invocation contexts.
    let dynamic_probe = Arc::new(FlagshipClientProvider::new(client_config_no_poll(
        server.base_url(),
        false,
    )?)?);

    let facade_err = FlagshipClient::from_provider(Arc::clone(&dynamic_probe))
        .await
        .err()
        .ok_or("expected FlagshipClient::from_provider to reject FlagshipClientProvider")?;
    assert_eq!(facade_err.code, EvaluationErrorCode::InvalidContext);

    let dyn_api = OpenFeature::new();
    let set_err = dyn_api
        .set_provider_and_wait(Arc::clone(&dynamic_probe))
        .await
        .err()
        .ok_or("expected OpenFeature::set_provider_and_wait to reject FlagshipClientProvider")?;
    assert_eq!(set_err.code, EvaluationErrorCode::InvalidContext);

    let set_dom_err = dyn_api
        .set_domain_provider_and_wait("billing", Arc::clone(&dynamic_probe))
        .await
        .err()
        .ok_or(
            "expected OpenFeature::set_domain_provider_and_wait to reject FlagshipClientProvider",
        )?;
    assert_eq!(set_dom_err.code, EvaluationErrorCode::InvalidContext);

    // Sync set_provider must also refuse to bind it.
    dyn_api.set_provider(Arc::clone(&dynamic_probe));
    assert_eq!(dyn_api.provider_metadata().name(), "No-op Provider");
    assert!(server.bulk_requests().is_empty());
    assert_eq!(dynamic_probe.active_task_count(), 0);
    dyn_api.shutdown().await;

    // 2) StaticOpenFeature must prevent a single FlagshipClientProvider instance
    //    from serving distinct contexts across multiple domains.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("feature", false, "default-u"),
            None,
        ),
    ));
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("feature", false, "billing-init"),
            None,
        ),
    ));
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("feature", true, "billing-u"),
            None,
        ),
    ));

    let provider_default = Arc::new(FlagshipClientProvider::new(client_config_no_poll(
        server.base_url(),
        false,
    )?)?);
    let static_api = StaticOpenFeature::new();
    static_api.set_context(context("user-default")).await?;
    static_api
        .set_provider_and_wait(Arc::clone(&provider_default))
        .await?;
    assert!(!static_api.client().bool_value("feature", true));

    // Reusing the exact same FlagshipClientProvider instance on a second domain fails.
    let shared_err = static_api
        .set_domain_provider_and_wait("billing", Arc::clone(&provider_default))
        .await
        .err()
        .ok_or("expected InvalidContext when sharing FlagshipClientProvider across domains")?;
    assert_eq!(shared_err.code, EvaluationErrorCode::InvalidContext);

    // Setting a distinct domain context while "billing" still inherits the default
    // FlagshipClientProvider also fails so its single snapshot cannot mismatch.
    let inherited_ctx_err = static_api
        .set_domain_context("billing", context("user-billing"))
        .await
        .err()
        .ok_or("expected InvalidContext for domain context on inherited FlagshipClientProvider")?;
    assert_eq!(inherited_ctx_err.code, EvaluationErrorCode::InvalidContext);
    assert!(!static_api.client().bool_value("feature", true));

    // Constructing a dedicated FlagshipClientProvider per domain works cleanly with
    // distinct targeting keys and independent evaluated snapshots.
    let provider_billing = Arc::new(FlagshipClientProvider::new(client_config_no_poll(
        server.base_url(),
        false,
    )?)?);
    static_api
        .set_domain_provider_and_wait("billing", Arc::clone(&provider_billing))
        .await?;
    static_api
        .set_domain_context("billing", context("user-billing"))
        .await?;

    assert!(!static_api.client().bool_value("feature", true));
    assert!(
        static_api
            .named_client("billing")
            .bool_value("feature", false)
    );

    static_api.shutdown().await;
    assert_eq!(provider_default.active_task_count(), 0);
    assert_eq!(provider_billing.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_panicking_header_factory_returns_error_without_hanging()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;

    // 1) HeaderFactory panics during initialize() -> bounded timeout returns clean error.
    let init_panic_factory: HeaderFactory = Arc::new(|| {
        #[allow(clippy::panic)]
        {
            panic!("intentional test panic inside HeaderFactory during initialize");
        }
    });
    let cfg_init = FlagshipClientConfig::builder("acct-1", "app-1")
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .header_factory(init_panic_factory)
        .build()?;
    let provider_init = FlagshipClientProvider::new(cfg_init)?;
    let init_res = timeout(
        Duration::from_secs(5),
        provider_init.initialize(&context("u1")),
    )
    .await
    .map_err(|_| "initialize hung when HeaderFactory panicked")?;
    let init_err = init_res
        .err()
        .ok_or("expected error from panicking HeaderFactory during initialize")?;
    assert_eq!(init_err.code, EvaluationErrorCode::General);
    provider_init.shutdown().await;
    assert_eq!(provider_init.active_task_count(), 0);

    // 2) HeaderFactory succeeds during initialize(), then panics during post-ready
    //    on_context_changed() -> bounded timeout returns clean error without hanging.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "on"), None),
    ));
    let call_count = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&call_count);
    let second_panic_factory: HeaderFactory = Arc::new(move || {
        let n = calls_cb.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            let mut headers = http::HeaderMap::new();
            headers.insert(
                http::header::HeaderName::from_static("x-custom-auth"),
                http::header::HeaderValue::from_static("ok"),
            );
            Ok(headers)
        } else {
            #[allow(clippy::panic)]
            {
                panic!("intentional test panic inside HeaderFactory during on_context_changed");
            }
        }
    });
    let cfg_ctx = FlagshipClientConfig::builder("acct-1", "app-1")
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .header_factory(second_panic_factory)
        .build()?;
    let provider_ctx = FlagshipClientProvider::new(cfg_ctx)?;
    provider_ctx.initialize(&context("u1")).await?;
    assert!(provider_ctx.resolve_bool_sync("f")?.value);

    let ctx_res = timeout(
        Duration::from_secs(5),
        provider_ctx.on_context_changed(&context("u1"), &context("u2")),
    )
    .await
    .map_err(|_| "on_context_changed hung when HeaderFactory panicked")?;
    let ctx_err = ctx_res
        .err()
        .ok_or("expected error from panicking HeaderFactory during on_context_changed")?;
    assert_eq!(ctx_err.code, EvaluationErrorCode::General);

    provider_ctx.shutdown().await;
    assert_eq!(provider_ctx.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_pre_init_pause_defers_sse_until_resume() -> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let t1 = make_ticket("ticket-pre-1-");
    let t2 = make_ticket("ticket-pre-2-");

    // 1) Initial bulk advertises an SSE ticket, but provider is pre-paused so SSE
    //    must NOT connect yet.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &t1, None)),
        ),
    ));

    // 2) After resume(), provider fetches a fresh bulk snapshot + connects SSE.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("f", true, "v2"),
            Some((&sse_url, &t2, None)),
        ),
    ));
    let (sse_reply, sse_rx) = MockReply::sse_live();
    server.enqueue_sse(sse_reply);

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(Some(Duration::from_millis(50)))
        .retry_policy(fast_retry())
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    provider.pause();
    provider.initialize(&context("u1")).await?;
    assert_eq!(provider.status(), ProviderStatus::Ready);
    assert!(!provider.resolve_bool_sync("f")?.value);

    // Confirm neither SSE nor fallback polling runs while pre-init pause is active.
    sleep(Duration::from_millis(120)).await;
    assert!(
        server.sse_requests().is_empty(),
        "SSE must not connect while pre-init paused"
    );
    assert_eq!(
        server.bulk_requests().len(),
        1,
        "fallback poll must not fire while pre-init paused"
    );

    // Resuming must fetch fresh state and connect SSE cleanly.
    provider.resume();
    let _sse = timeout(Duration::from_secs(5), sse_rx)
        .await
        .map_err(|_| "SSE did not connect after resume")??;
    wait_until("V2 snapshot loaded on resume", || {
        provider.resolve_bool_sync("f").is_ok_and(|d| d.value)
    })
    .await?;
    assert_eq!(server.sse_requests().len(), 1);
    assert_eq!(server.bulk_requests().len(), 2);

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_poll_timer_cancelled_during_retry_after_backoff()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;

    // 1) Initial 200 OK arms 200ms poll timer (SSE disabled).
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", false, "v1"), None),
    ));
    // 2) Context change gets 429 with Retry-After: 5 -> MUST cancel the 200ms poll timer.
    server.enqueue_bulk(
        MockReply::json(429, b"{\"errorDetails\":\"rate limited\"}".to_vec())
            .with_header("Retry-After", "5"),
    );
    // 3) Retry after 5s succeeds with u2 snapshot.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V2, &simple_bool_flag("f", true, "v2"), None),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(Some(Duration::from_millis(200)))
        .retry_policy(fast_retry())
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    provider.initialize(&context("u1")).await?;
    assert_eq!(server.bulk_requests().len(), 1);

    // Context change receives 429 Retry-After: 5; on_context_changed returns Err
    // strictly after ScheduleRetryTimer cancels the earlier 200ms poll timer.
    let err = provider
        .on_context_changed(&context("u1"), &context("u2"))
        .await
        .err()
        .ok_or("expected 429 error on context change")?;
    assert_eq!(err.code, EvaluationErrorCode::General);
    assert_eq!(server.bulk_requests().len(), 2);

    // Pause Tokio clock and advance well past the 200ms poll interval (2s < 5s Retry-After).
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(2)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        server.bulk_requests().len(),
        2,
        "earlier 200ms poll timer must be cancelled and not fire during 5s Retry-After backoff"
    );

    // Advance past the 5s Retry-After deadline and resume real time for the TCP retry.
    tokio::time::advance(Duration::from_secs(4)).await;
    tokio::time::resume();

    server.wait_for_bulk_requests(3).await?;
    wait_until("retry recovered after 5s Retry-After", || {
        provider.status() == ProviderStatus::Ready
            && provider.resolve_bool_sync("f").is_ok_and(|d| d.value)
    })
    .await?;

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_sse_server_advertised_inactivity_delay_sec_overrides_fallback()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let t1 = make_ticket("ticket-inact-1-");
    let t2 = make_ticket("ticket-inact-2-");

    // Server advertises 10s inactivityDelaySec while client fallback is 300s.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &t1, Some(10))),
        ),
    ));
    let (sse1_reply, sse1_rx) = MockReply::sse_live();
    server.enqueue_sse(sse1_reply);

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &t2, Some(10))),
        ),
    ));
    let (sse2_reply, sse2_rx) = MockReply::sse_live();
    server.enqueue_sse(sse2_reply);

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .sse_inactivity_timeout_fallback(Duration::from_secs(300))
        .poll_interval(None)
        .retry_policy(fast_retry())
        .sse_retry_policy(fast_retry())
        .build()?;

    let provider = FlagshipClientProvider::new(config)?;
    provider.initialize(&context("u1")).await?;

    let sse1 = timeout(Duration::from_secs(5), sse1_rx)
        .await
        .map_err(|_| "SSE #1 connect timed out")??;
    // Send one keepalive and wait briefly so read_sse_stream is parked inside
    // its 10s inactivity timeout before pausing the Tokio clock.
    sse1.send_keepalive()?;
    sleep(Duration::from_millis(25)).await;
    assert_eq!(server.sse_requests().len(), 1);

    tokio::time::pause();
    // 8s < 10s server-advertised inactivityDelaySec -> must still be connected.
    tokio::time::advance(Duration::from_secs(8)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        server.sse_requests().len(),
        1,
        "SSE must not time out before server-advertised 10s inactivityDelaySec"
    );

    // Advancing another 3s crosses 10s (far below the 300s fallback) -> triggers reconnect.
    tokio::time::advance(Duration::from_secs(3)).await;
    tokio::time::resume();

    let _sse2 = timeout(Duration::from_secs(5), sse2_rx)
        .await
        .map_err(|_| "SSE #2 reconnect after server inactivityDelaySec timed out")??;
    assert_eq!(server.sse_requests().len(), 2);

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_nonzero_retry_after_waits_full_delay_before_retrying()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", false, "v1"), None),
    ));
    server.enqueue_bulk(
        MockReply::json(429, b"{\"errorDetails\":\"rate limited\"}".to_vec())
            .with_header("Retry-After", "5"),
    );
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V2, &simple_bool_flag("f", true, "v2"), None),
    ));

    let provider = FlagshipClientProvider::new(client_config_no_poll(server.base_url(), false)?)?;
    provider.initialize(&context("u1")).await?;

    let err = provider
        .on_context_changed(&context("u1"), &context("u2"))
        .await
        .err()
        .ok_or("expected 429 error on context change")?;
    assert_eq!(err.code, EvaluationErrorCode::General);
    assert_eq!(server.bulk_requests().len(), 2);

    // Pause clock and verify retry does NOT fire at 4s (< 5s Retry-After).
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(4)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        server.bulk_requests().len(),
        2,
        "retry must not fire before nonzero Retry-After (5s) elapses"
    );

    // Cross 5s Retry-After and resume real time so retry executes and recovers.
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::time::resume();

    server.wait_for_bulk_requests(3).await?;
    wait_until("recovered after nonzero Retry-After", || {
        provider.status() == ProviderStatus::Ready
            && provider.resolve_bool_sync("f").is_ok_and(|d| d.value)
    })
    .await?;

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[test]
fn client_config_rejects_zero_and_oversized_max_body_bytes() {
    let zero = FlagshipClientConfig::builder("acct-1", "app-1")
        .max_body_bytes(0)
        .build();
    assert!(zero.is_err(), "max_body_bytes(0) must be rejected");

    let oversized = FlagshipClientConfig::builder("acct-1", "app-1")
        .max_body_bytes(MAX_DEFINITIONS_BODY_BYTES + 1)
        .build();
    assert!(
        oversized.is_err(),
        "max_body_bytes above MAX_DEFINITIONS_BODY_BYTES must be rejected"
    );

    let exact_max = FlagshipClientConfig::builder("acct-1", "app-1")
        .max_body_bytes(MAX_DEFINITIONS_BODY_BYTES)
        .build();
    assert!(
        exact_max.is_ok(),
        "exact MAX_DEFINITIONS_BODY_BYTES must pass"
    );
}

#[tokio::test]
async fn client_provider_rejected_across_separate_static_registries_and_released_on_cleanup()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "on"), None),
    ));
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "on"), None),
    ));

    let provider_a = Arc::new(FlagshipClientProvider::new(client_config_no_poll(
        server.base_url(),
        false,
    )?)?);
    let api_a = StaticOpenFeature::new();
    let api_b = StaticOpenFeature::new();

    api_a.set_context(context("user-a")).await?;
    api_a.set_provider_and_wait(Arc::clone(&provider_a)).await?;
    assert!(api_a.client().bool_value("f", false));

    // Re-binding the exact same provider to the exact same slot in registry A succeeds
    // and keeps registry A's exclusive ownership token intact.
    api_a.set_provider_and_wait(Arc::clone(&provider_a)).await?;

    // Attempting to bind the same provider instance to a second registry B must fail
    // with InvalidContext for default, domain, and sync registration paths.
    let default_err = api_b
        .set_provider_and_wait(Arc::clone(&provider_a))
        .await
        .err()
        .ok_or("expected InvalidContext when sharing FlagshipClientProvider across registries")?;
    assert_eq!(default_err.code, EvaluationErrorCode::InvalidContext);

    let domain_err = api_b
        .set_domain_provider_and_wait("billing", Arc::clone(&provider_a))
        .await
        .err()
        .ok_or(
            "expected InvalidContext when sharing FlagshipClientProvider across registry domain",
        )?;
    assert_eq!(domain_err.code, EvaluationErrorCode::InvalidContext);

    api_b.set_provider(Arc::clone(&provider_a));
    assert_eq!(api_b.provider_metadata().name(), "No-op Provider");
    assert!(api_a.client().bool_value("f", false));

    // Replacing provider_a in registry A releases its binding token and shuts it down cleanly.
    api_a.set_provider_and_wait(NoOpProvider::new()).await?;
    assert_eq!(provider_a.active_task_count(), 0);

    // Binding token is released: registry B no longer fails with InvalidContext
    // ("already bound"), and instead observes the provider's permanent shutdown state.
    let post_replace_err = api_b
        .set_provider_and_wait(Arc::clone(&provider_a))
        .await
        .err()
        .ok_or("expected shut-down provider to fail initialization on registry B")?;
    assert_eq!(post_replace_err.code, EvaluationErrorCode::General);
    api_b.set_provider_and_wait(NoOpProvider::new()).await?;

    // Verify shutdown() also releases the binding token cleanly.
    let provider_b = Arc::new(FlagshipClientProvider::new(client_config_no_poll(
        server.base_url(),
        false,
    )?)?);
    api_a.set_provider_and_wait(Arc::clone(&provider_b)).await?;
    let cross_err = api_b
        .set_provider_and_wait(Arc::clone(&provider_b))
        .await
        .err()
        .ok_or("expected InvalidContext for provider_b on registry B")?;
    assert_eq!(cross_err.code, EvaluationErrorCode::InvalidContext);

    api_a.shutdown().await;
    assert_eq!(provider_b.active_task_count(), 0);
    let post_shutdown_err = api_b
        .set_provider_and_wait(Arc::clone(&provider_b))
        .await
        .err()
        .ok_or("expected shut-down provider_b to fail initialization after registry A shutdown")?;
    assert_eq!(post_shutdown_err.code, EvaluationErrorCode::General);

    api_b.shutdown().await;
    assert_eq!(provider_a.active_task_count(), 0);
    assert_eq!(provider_b.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_default_provider_rejected_while_unbound_domain_context_reconciliation_pending()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "on"), None),
    ));

    let entered_tx = Arc::new(Mutex::new(None::<oneshot::Sender<()>>));
    let release_rx = Arc::new(Mutex::new(None::<oneshot::Receiver<()>>));
    let (e_tx, e_rx) = oneshot::channel();
    let (r_tx, r_rx) = oneshot::channel();
    *entered_tx.lock().unwrap_or_else(PoisonError::into_inner) = Some(e_tx);
    *release_rx.lock().unwrap_or_else(PoisonError::into_inner) = Some(r_rx);

    let entered_cb = Arc::clone(&entered_tx);
    let release_cb = Arc::clone(&release_rx);
    let slow_provider = Arc::new(
        InMemoryProvider::new([("slow-flag", InMemoryFlag::bool_flag(true))])
            .with_name("slow-domain")
            .with_on_context_changed(move |_old, _new| {
                let entered = entered_cb
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                let release = release_cb
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                async move {
                    if let Some(tx) = entered {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release {
                        let _ = rx.await;
                    }
                    Ok(())
                }
            }),
    );

    let api = StaticOpenFeature::new();
    api.set_domain_provider_and_wait("slow", Arc::clone(&slow_provider))
        .await?;

    // Block reconciliation mid-flight on the "slow" domain provider.
    let api_bg = api.clone();
    let slow_task =
        tasks::spawn(async move { api_bg.set_domain_context("slow", context("slow-u1")).await })?;
    timeout(Duration::from_secs(5), e_rx)
        .await
        .map_err(|_| "slow domain provider never entered on_context_changed")??;

    // Queue `set_domain_context("billing", B)` for an UNBOUND domain while
    // reconciliation is blocked. Polling it once synchronously enqueues the
    // pending domain override into `ReconcileState::RunningDirty` before it is
    // committed to `snapshot.domain_contexts`.
    let mut billing_fut = Box::pin(api.set_domain_context("billing", context("billing-B")));
    std::future::poll_fn(|cx| {
        assert!(
            billing_fut.as_mut().poll(cx).is_pending(),
            "set_domain_context must wait while reconciliation is blocked"
        );
        std::task::Poll::Ready(())
    })
    .await;
    assert!(
        api.domain_context("billing").is_none(),
        "billing context must still be pending (uncommitted) during blocked reconciliation"
    );

    // Concurrently installing a default FlagshipClientProvider MUST be rejected
    // with InvalidContext because unbound domain "billing" has a pending context.
    let default_provider = Arc::new(FlagshipClientProvider::new(client_config_no_poll(
        server.base_url(),
        false,
    )?)?);
    let err = api
        .set_provider_and_wait(Arc::clone(&default_provider))
        .await
        .err()
        .ok_or(
            "expected InvalidContext when installing default FlagshipClientProvider with pending \
             unbound domain context",
        )?;
    assert_eq!(err.code, EvaluationErrorCode::InvalidContext);
    assert_eq!(api.provider_metadata().name(), "No-op Provider");
    assert!(server.bulk_requests().is_empty());
    assert_eq!(default_provider.active_task_count(), 0);

    // Release the slow reconciliation and confirm both domain updates commit cleanly.
    let _ = r_tx.send(());
    timeout(Duration::from_secs(5), slow_task)
        .await
        .map_err(|_| "slow domain reconciliation timed out")???;
    timeout(Duration::from_secs(5), billing_fut)
        .await
        .map_err(|_| "pending billing domain context timed out")??;
    assert_eq!(api.domain_context("billing"), Some(context("billing-B")));

    // Because `default_provider` was rejected cleanly without claiming a binding
    // token, removing the conflicting unbound domain context lets it bind cleanly.
    api.remove_domain_context("billing").await?;
    api.set_provider_and_wait(Arc::clone(&default_provider))
        .await?;
    assert!(api.client().bool_value("f", false));

    api.shutdown().await;
    assert_eq!(default_provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_provider_drop_and_rebind_to_second_registry_rejected_without_serving_stale_user_flags()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;

    // Part 1: Drop StaticOpenFeature A without shutdown() -> registry B must reject
    // rebinding the still-live provider and never serve user-a's flags.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "user-a-on"), None),
    ));

    let provider = Arc::new(FlagshipClientProvider::new(client_config_no_poll(
        server.base_url(),
        false,
    )?)?);
    let api_a = StaticOpenFeature::new();
    api_a.set_context(context("user-a")).await?;
    api_a.set_provider_and_wait(Arc::clone(&provider)).await?;
    assert!(api_a.client().bool_value("f", false));

    // Drop registry A WITHOUT calling shutdown(): provider stays live with user-a's snapshot.
    drop(api_a);
    assert!(provider.active_task_count() > 0);
    assert!(provider.resolve_bool_sync("f")?.value);

    let api_b = StaticOpenFeature::new();
    api_b.set_context(context("user-b")).await?;

    let rebind_err = api_b
        .set_provider_and_wait(Arc::clone(&provider))
        .await
        .err()
        .ok_or("expected InvalidContext when rebinding provider from dropped registry A")?;
    assert_eq!(rebind_err.code, EvaluationErrorCode::InvalidContext);

    let domain_err = api_b
        .set_domain_provider_and_wait("billing", Arc::clone(&provider))
        .await
        .err()
        .ok_or("expected InvalidContext for domain rebind from dropped registry A")?;
    assert_eq!(domain_err.code, EvaluationErrorCode::InvalidContext);

    api_b.set_provider(Arc::clone(&provider));
    assert_eq!(api_b.provider_metadata().name(), "No-op Provider");
    assert!(
        !api_b.client().bool_value("f", false),
        "registry B must never serve user-a's cached flags"
    );

    api_b.shutdown().await;
    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);

    // Part 2: Pre-initialized standalone FlagshipClientProvider cannot be bound to
    // a new StaticOpenFeature registry, and direct initialize() with a different
    // context reconciles to the new context's flags instead of silently returning Ok.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", true, "standalone-a"),
            None,
        ),
    ));
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "standalone-b"),
            None,
        ),
    ));

    let standalone = Arc::new(FlagshipClientProvider::new(client_config_no_poll(
        server.base_url(),
        false,
    )?)?);
    standalone.initialize(&context("user-a")).await?;
    assert!(standalone.resolve_bool_sync("f")?.value);

    // Same-context initialize() is idempotent and issues no extra bulk request.
    let reqs_before_same = server.bulk_requests().len();
    standalone.initialize(&context("user-a")).await?;
    assert_eq!(server.bulk_requests().len(), reqs_before_same);

    // Binding the already-initialized standalone provider to StaticOpenFeature B fails.
    let api_b2 = StaticOpenFeature::new();
    api_b2.set_context(context("user-b")).await?;
    let standalone_err = api_b2
        .set_provider_and_wait(Arc::clone(&standalone))
        .await
        .err()
        .ok_or("expected InvalidContext when binding pre-initialized standalone provider")?;
    assert_eq!(standalone_err.code, EvaluationErrorCode::InvalidContext);

    api_b2.set_provider(Arc::clone(&standalone));
    assert_eq!(api_b2.provider_metadata().name(), "No-op Provider");
    assert!(!api_b2.client().bool_value("f", false));

    // Direct initialize() with user-b reconciles the provider to user-b's flags.
    standalone.initialize(&context("user-b")).await?;
    let reconciled = standalone.resolve_bool_sync("f")?;
    assert!(!reconciled.value);
    assert_eq!(reconciled.variant.as_deref(), Some("standalone-b"));
    let last_req = server
        .bulk_requests()
        .last()
        .cloned()
        .ok_or("missing reconciled bulk request")?;
    assert!(last_req.body_str().contains("\"targetingKey\":\"user-b\""));

    api_b2.shutdown().await;
    standalone.shutdown().await;
    assert_eq!(standalone.active_task_count(), 0);
    Ok(())
}

#[test]
fn client_config_validates_auth_and_reconcile_policies_and_exposes_getters() {
    let default_cfg = FlagshipClientConfig::builder("acct-1", "app-1")
        .build()
        .expect("default client config");
    assert_eq!(
        default_cfg.auth_failure_policy(),
        AuthFailurePolicy::default()
    );
    assert_eq!(
        default_cfg.reconcile_snapshot_policy(),
        &ReconcileSnapshotPolicy::clear_on_identity_change()
    );
    let dbg = format!("{default_cfg:?}");
    assert!(dbg.contains("auth_failure_policy"));
    assert!(dbg.contains("reconcile_snapshot_policy"));

    let custom_cfg = FlagshipClientConfig::builder("acct-1", "app-1")
        .auth_failure_policy(AuthFailurePolicy::NeverFatal)
        .identity_keys(["tenant_id", "org_id"])
        .build()
        .expect("custom client config");
    assert_eq!(
        custom_cfg.auth_failure_policy(),
        AuthFailurePolicy::NeverFatal
    );
    assert_eq!(
        custom_cfg.reconcile_snapshot_policy(),
        &ReconcileSnapshotPolicy::clear_on_identity_keys(["tenant_id", "org_id"])
    );

    let zero_err = FlagshipClientConfig::builder("acct-1", "app-1")
        .auth_failure_policy(AuthFailurePolicy::grace(0, Duration::from_secs(60)))
        .build()
        .expect_err("min_consecutive_failures == 0 must be rejected");
    assert!(zero_err.to_string().contains("min_consecutive_failures"));
}

#[tokio::test]
async fn client_auth_grace_disconnects_sse_downgrades_waiter_error_and_recovers_without_polling()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let t1 = make_ticket("ticket-ag-1-");
    let t2 = make_ticket("ticket-ag-2-");

    // 1) Initial 200 with SSE ticket #1.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &t1, None)),
        ),
    ));
    let (sse1_reply, sse1_rx) = MockReply::sse_live();
    server.enqueue_sse(sse1_reply);

    // 2) Same-identity context change returns 401 (keeps snapshot, enters auth grace,
    //    disconnects SSE #1, arms RetryTimer despite poll_interval(None)).
    server.enqueue_bulk(MockReply::json(
        401,
        b"{\"errorDetails\":\"token rotating\"}".to_vec(),
    ));
    // 3) Background retry succeeds with 200 and SSE ticket #2!
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("f", true, "v2"),
            Some((&sse_url, &t2, None)),
        ),
    ));
    let (sse2_reply, sse2_rx) = MockReply::sse_live();
    server.enqueue_sse(sse2_reply);

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(RetryPolicy::new(
            5,
            Duration::from_millis(60),
            Duration::from_millis(120),
            0.0,
        ))
        .auth_failure_policy(AuthFailurePolicy::grace(3, Duration::from_secs(60)))
        .build()?;
    let provider = Arc::new(FlagshipClientProvider::new(config)?);

    let api = StaticOpenFeature::new();
    api.set_context(context("u1")).await?;
    api.set_provider_and_wait(Arc::clone(&provider)).await?;
    let sse1 = timeout(Duration::from_secs(5), sse1_rx)
        .await
        .map_err(|_| "SSE #1 connect timed out")??;

    // Trigger post-init 401 via set_context (same identity so snapshot is kept).
    let ctx_err = api
        .set_context(context("u1").with("tier", "pro"))
        .await
        .err()
        .ok_or("expected non-fatal auth-grace error from set_context")?;
    // OpenFeature §1.7.5 guard: MUST NOT return ProviderFatal during grace!
    assert_eq!(ctx_err.code, EvaluationErrorCode::General);
    assert_ne!(provider.status(), ProviderStatus::Fatal);
    assert_ne!(api.provider_status(), ProviderStatus::Fatal);

    // Hardening fix #1: SSE #1 MUST be disconnected immediately on auth-grace entry!
    sse1.wait_closed().await?;

    // Hardening fix #3: Even with poll_interval(None), RetryTimer fires and recovers
    // to Ready with SSE #2 connected!
    let _sse2 = timeout(Duration::from_secs(5), sse2_rx)
        .await
        .map_err(|_| "SSE #2 reconnect on auth-grace recovery timed out")??;
    wait_until("client recovered from auth grace to Ready", || {
        provider.status() == ProviderStatus::Ready
            && api.provider_status() == ProviderStatus::Ready
            && api.client().bool_value("f", false)
    })
    .await?;

    api.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_auth_grace_pause_freezes_elapsed_and_exhaustion_escalates_fatal()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let clock = Arc::new(ManualClock::at_epoch(1_700_000_000));

    // Initial 200 OK.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "v1"), None),
    ));
    // 401 #1 at t=0.
    server.enqueue_bulk(MockReply::json(
        401,
        b"{\"errorDetails\":\"revoked 1\"}".to_vec(),
    ));
    // 401 #2 after pause/resume (active elapsed 30s < 60s -> non-fatal).
    let (g2_tx, g2_rx) = oneshot::channel();
    server.enqueue_bulk(MockReply::GatedHttp {
        gate: g2_rx,
        status: 401,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: b"{\"errorDetails\":\"revoked 2\"}".to_vec(),
    });
    // 401 #3 after active elapsed reaches 70s >= 60s -> Fatal!
    let (g3_tx, g3_rx) = oneshot::channel();
    server.enqueue_bulk(MockReply::GatedHttp {
        gate: g3_rx,
        status: 401,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: b"{\"errorDetails\":\"revoked 3\"}".to_vec(),
    });

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(RetryPolicy::new(
            10,
            Duration::from_millis(20),
            Duration::from_millis(40),
            0.0,
        ))
        .auth_failure_policy(AuthFailurePolicy::grace(2, Duration::from_secs(60)))
        .clock(Arc::clone(&clock) as Arc<dyn Clock>)
        .build()?;
    let provider = FlagshipClientProvider::new(config)?;
    provider.initialize(&context("u1")).await?;

    // Trigger 401 #1 at t=0 (same identity -> keeps snapshot, enters Stale).
    let err1 = provider
        .on_context_changed(&context("u1"), &context("u1").with("tier", "a"))
        .await
        .err()
        .ok_or("expected 401 #1 error")?;
    assert_eq!(err1.code, EvaluationErrorCode::General);
    assert_eq!(provider.status(), ProviderStatus::Stale);

    // Advance 20s active, then pause, advance 300s while paused, then resume.
    clock.advance(Duration::from_secs(20));
    provider.pause();
    sleep(Duration::from_millis(20)).await;
    clock.advance(Duration::from_secs(300));
    provider.resume();

    // Release 401 #2 at active elapsed 20s + 10s = 30s < 60s -> MUST remain Stale (NOT Fatal)!
    clock.advance(Duration::from_secs(10));
    let _ = g2_tx.send(());
    server.wait_for_bulk_requests(3).await?;
    sleep(Duration::from_millis(40)).await;
    assert_eq!(
        provider.status(),
        ProviderStatus::Stale,
        "paused time must not count toward active_grace_period"
    );

    // Advance 40s active (total active elapsed = 70s >= 60s) and release 401 #3 -> Fatal!
    clock.advance(Duration::from_secs(40));
    let _ = g3_tx.send(());
    wait_until("client escalated to Fatal and exited owner", || {
        provider.status() == ProviderStatus::Fatal && provider.active_task_count() == 0
    })
    .await?;
    let eval_err = provider
        .resolve_bool_sync("f")
        .expect_err("Fatal provider must clear snapshot and block sync reads");
    assert_eq!(eval_err.code, EvaluationErrorCode::ProviderFatal);
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn client_reconcile_snapshot_policy_identity_clear_same_identity_keep_and_a_b_a()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;

    // 1) Initial load for user-A (tenant-1): f = true.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "user-a"), None),
    ));
    // 2) Same-identity update (user-A via custom "targetingKey" + tenant-1, tier=pro): gated 200.
    let (same_tx, same_rx) = oneshot::channel();
    server.enqueue_bulk(MockReply::GatedHttp {
        gate: same_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "user-a-pro"), None),
    });
    // 3) Identity change (tenant-1 -> tenant-2, same targetingKey user-A): gated 503 failure!
    let (diff_tx, diff_rx) = oneshot::channel();
    server.enqueue_bulk(MockReply::GatedHttp {
        gate: diff_rx,
        status: 503,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: b"{\"errorDetails\":\"unavailable\"}".to_vec(),
    });
    // 4) Switch back A -> B(failed) -> A: gated 200 (must NOT resurrect S_A before fetch completes!).
    let (back_tx, back_rx) = oneshot::channel();
    server.enqueue_bulk(MockReply::GatedHttp {
        gate: back_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("f", false, "user-a-fresh"),
            None,
        ),
    });

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(RetryPolicy::new(
            5,
            Duration::from_secs(30),
            Duration::from_secs(30),
            0.0,
        ))
        .identity_keys(["tenant_id"])
        .build()?;
    let provider = Arc::new(FlagshipClientProvider::new(config)?);
    let api = StaticOpenFeature::new();

    let ctx_a = context("user-A").with("tenant_id", "tenant-1");
    api.set_context(ctx_a.clone()).await?;
    api.set_provider_and_wait(Arc::clone(&provider)).await?;
    let client = api.client();
    assert!(client.bool_value("f", false));

    // Same identity (using custom attribute "targetingKey" symmetrically) keeps snapshot during fetch!
    let ctx_a_same_custom = EvaluationContext::new()
        .with("targetingKey", "user-A")
        .with("tenant_id", "tenant-1")
        .with("tier", "pro");
    let api_same = api.clone();
    let same_task = tasks::spawn(async move { api_same.set_context(ctx_a_same_custom).await })?;
    server.wait_for_bulk_requests(2).await?;
    assert!(
        provider.resolve_bool_sync("f")?.value,
        "same-identity attribute update must keep cached snapshot during reconciliation"
    );
    let _ = same_tx.send(());
    same_task.await??;

    // Different tenant_id clears snapshot IMMEDIATELY before fetch finishes!
    let ctx_b = context("user-A").with("tenant_id", "tenant-2");
    let api_diff = api.clone();
    let diff_task = tasks::spawn(async move { api_diff.set_context(ctx_b).await })?;
    server.wait_for_bulk_requests(3).await?;
    let mid_err = provider
        .resolve_bool_sync("f")
        .expect_err("identity change must clear snapshot before fetch completes");
    assert_eq!(mid_err.code, EvaluationErrorCode::ProviderNotReady);
    assert!(
        !client.bool_value("f", false),
        "OpenFeature client must return caller default while identity snapshot is cleared"
    );
    let _ = diff_tx.send(());
    let _ = diff_task.await?;
    // After B's fetch failed, snapshot must STILL be cleared (no cross-tenant leak!).
    assert_eq!(
        provider
            .resolve_bool_sync("f")
            .expect_err("failed identity change must stay cleared")
            .code,
        EvaluationErrorCode::ProviderNotReady
    );

    // A -> B -> A must NEVER resurrect S_A before A's fresh fetch succeeds!
    let api_back = api.clone();
    let back_task = tasks::spawn(async move { api_back.set_context(ctx_a).await })?;
    server.wait_for_bulk_requests(4).await?;
    assert_eq!(
        provider
            .resolve_bool_sync("f")
            .expect_err("A->B->A must not resurrect stale S_A while A fetch is in flight")
            .code,
        EvaluationErrorCode::ProviderNotReady
    );
    let _ = back_tx.send(());
    back_task.await??;
    assert_eq!(
        provider.resolve_bool_sync("f")?.variant.as_deref(),
        Some("user-a-fresh")
    );

    api.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);

    // AlwaysClear clears even on same-identity attribute change!
    let server2 = LoopbackServer::start().await?;
    server2.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "v1"), None),
    ));
    let (ac_tx, ac_rx) = oneshot::channel();
    server2.enqueue_bulk(MockReply::GatedHttp {
        gate: ac_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(VERSION_V2, &simple_bool_flag("f", false, "v2"), None),
    });
    let cfg_clear = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server2.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .reconcile_snapshot_policy(ReconcileSnapshotPolicy::AlwaysClear)
        .build()?;
    let prov_clear = Arc::new(FlagshipClientProvider::new(cfg_clear)?);
    prov_clear.initialize(&context("same-user")).await?;
    let prov_bg = Arc::clone(&prov_clear);
    let ac_task = tasks::spawn(async move {
        prov_bg
            .on_context_changed(&context("same-user"), &context("same-user").with("k", "v"))
            .await
    })?;
    server2.wait_for_bulk_requests(2).await?;
    assert_eq!(
        prov_clear
            .resolve_bool_sync("f")
            .expect_err("AlwaysClear must clear snapshot even on same-identity update")
            .code,
        EvaluationErrorCode::ProviderNotReady
    );
    let _ = ac_tx.send(());
    ac_task.await??;
    assert!(!prov_clear.resolve_bool_sync("f")?.value);
    prov_clear.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn client_running_dirty_never_publishes_superseded_identity_snapshot()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;

    // 1) Initial load for user-A: f = false.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", false, "user-a"), None),
    ));
    // 2) user-B fetch (will be superseded by user-C while in flight): f = true ("LEAKED-B").
    let (b_tx, b_rx) = oneshot::channel();
    server.enqueue_bulk(MockReply::GatedHttp {
        gate: b_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "LEAKED-B"), None),
    });
    // 3) user-C fetch: f = false ("user-c").
    let (c_tx, c_rx) = oneshot::channel();
    server.enqueue_bulk(MockReply::GatedHttp {
        gate: c_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(VERSION_V2, &simple_bool_flag("f", false, "user-c"), None),
    });

    let provider = Arc::new(FlagshipClientProvider::new(client_config_no_poll(
        server.base_url(),
        false,
    )?)?);
    provider.initialize(&context("user-A")).await?;

    // Start user-B reconciliation (clears user-A snapshot).
    let p_b = Arc::clone(&provider);
    let b_task = tasks::spawn(async move {
        p_b.on_context_changed(&context("user-A"), &context("user-B"))
            .await
    })?;
    server.wait_for_bulk_requests(2).await?;

    // Before user-B finishes, start user-C reconciliation -> enters RunningDirty!
    let p_c = Arc::clone(&provider);
    let c_task = tasks::spawn(async move {
        p_c.on_context_changed(&context("user-B"), &context("user-C"))
            .await
    })?;
    // Give user-C command a moment to reach the owner task before releasing user-B.
    sleep(Duration::from_millis(25)).await;

    // Release user-B's 200 response while user-C is STILL gated.
    let _ = b_tx.send(());
    server.wait_for_bulk_requests(3).await?;
    // CRITICAL INVARIANT: user-B's superseded snapshot ("LEAKED-B") MUST NEVER be published!
    let err_mid = provider
        .resolve_bool_sync("f")
        .expect_err("superseded RunningDirty user-B snapshot must never be published");
    assert_eq!(err_mid.code, EvaluationErrorCode::ProviderNotReady);

    // Release user-C -> both waiters finish cleanly and snapshot holds user-C!
    let _ = c_tx.send(());
    b_task.await??;
    c_task.await??;
    let res = provider.resolve_bool_sync("f")?;
    assert!(!res.value);
    assert_eq!(res.variant.as_deref(), Some("user-c"));

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn client_paused_identity_change_clears_snapshot_and_preserves_not_ready_until_resume()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let t1 = make_ticket("ticket-pnr-1-");
    let t2 = make_ticket("ticket-pnr-2-");

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", true, "user-a"),
            Some((&sse_url, &t1, None)),
        ),
    ));
    let (sse1_reply, sse1_rx) = MockReply::sse_live();
    server.enqueue_sse(sse1_reply);

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("f", false, "user-b"),
            Some((&sse_url, &t2, None)),
        ),
    ));
    let (sse2_reply, sse2_rx) = MockReply::sse_live();
    server.enqueue_sse(sse2_reply);

    // Default ReconcileSnapshotPolicy::ClearOnIdentityChange!
    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;
    let static_client = FlagshipClient::new_client(config, context("user-a")).await?;
    let sse1 = timeout(Duration::from_secs(5), sse1_rx)
        .await
        .map_err(|_| "SSE #1 connect timed out")??;
    assert!(static_client.bool_value("f", false));

    static_client.pause();
    sse1.wait_closed().await?;

    // Paused identity switch clears user-a's snapshot and settles to NotReady (no cross-user leak!).
    static_client.set_context(context("user-b")).await?;
    assert_eq!(static_client.provider_status(), ProviderStatus::NotReady);
    if let Some(p) = static_client.client_provider() {
        assert_eq!(p.status(), ProviderStatus::NotReady);
        assert_eq!(
            p.resolve_bool_sync("f")
                .expect_err("paused identity change must clear prior user snapshot")
                .code,
            EvaluationErrorCode::ProviderNotReady
        );
    }
    assert!(!static_client.bool_value("f", false));
    assert_eq!(server.bulk_requests().len(), 1);

    // Resume loads user-b's snapshot and restores Ready!
    static_client.resume();
    let _sse2 = timeout(Duration::from_secs(5), sse2_rx)
        .await
        .map_err(|_| "SSE #2 connect on resume timed out")??;
    wait_until("resumed to Ready with user-b snapshot", || {
        static_client.provider_status() == ProviderStatus::Ready
            && static_client
                .client_provider()
                .and_then(|p| p.resolve_bool_sync("f").ok())
                .is_some_and(|d| d.variant.as_deref() == Some("user-b"))
    })
    .await?;

    static_client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn client_header_factory_error_recovers_via_retry_timer_even_with_poll_interval_none()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let t1 = make_ticket("ticket-hf-1-");

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", false, "v1"),
            Some((&sse_url, &t1, None)),
        ),
    ));
    let (sse1_reply, sse1_rx) = MockReply::sse_live();
    server.enqueue_sse(sse1_reply);
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V2, &simple_bool_flag("f", true, "v2"), None),
    ));

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&calls);
    let flaky_factory: HeaderFactory = Arc::new(move || {
        let n = calls_cb.fetch_add(1, Ordering::SeqCst);
        if n == 1 {
            Err("transient token provider failure".to_owned())
        } else {
            let mut map = http::HeaderMap::new();
            map.insert(
                http::header::AUTHORIZATION,
                http::HeaderValue::from_str(&format!("Bearer {CANARY_TOKEN}"))
                    .map_err(|e| e.to_string())?,
            );
            Ok(map)
        }
    });

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .header_factory(flaky_factory)
        .build()?;
    let provider = FlagshipClientProvider::new(config)?;
    provider.initialize(&context("u1")).await?;
    let sse1 = timeout(Duration::from_secs(5), sse1_rx)
        .await
        .map_err(|_| "SSE #1 timed out")??;

    // Trigger SSE hint -> call #1 hits HeaderFactory error -> must arm RetryTimer even
    // with poll_interval(None) -> call #2 succeeds and loads v2!
    sse1.send_refetch(VERSION_V2)?;
    wait_until(
        "client recovered from HeaderFactory error with poll_interval(None)",
        || {
            provider.status() == ProviderStatus::Ready
                && provider
                    .resolve_bool_sync("f")
                    .is_ok_and(|d| d.value && d.variant.as_deref() == Some("v2"))
        },
    )
    .await?;
    assert!(calls.load(Ordering::SeqCst) >= 3);

    provider.shutdown().await;
    assert_eq!(provider.active_task_count(), 0);
    Ok(())
}

#[tokio::test]
async fn mf1_paused_not_ready_binding_reconciles_to_latest_context_on_resume()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let t1 = make_ticket("ticket-mf1-1-");
    let t2 = make_ticket("ticket-mf1-2-");

    // 1) Initial load for user-a.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", true, "user-a"),
            Some((&sse_url, &t1, None)),
        ),
    ));
    let (sse1_reply, sse1_rx) = MockReply::sse_live();
    server.enqueue_sse(sse1_reply);

    // 2) Single resumed fetch for user-c (user-b MUST NEVER be fetched or served).
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("f", false, "user-c"),
            Some((&sse_url, &t2, None)),
        ),
    ));
    let (sse2_reply, sse2_rx) = MockReply::sse_live();
    server.enqueue_sse(sse2_reply);

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;
    let static_client = FlagshipClient::new_client(config, context("user-a")).await?;
    let sse1 = timeout(Duration::from_secs(5), sse1_rx)
        .await
        .map_err(|_| "SSE #1 connect timed out")??;
    assert!(static_client.bool_value("f", false));

    static_client.pause();
    sse1.wait_closed().await?;

    // Switch identity to user-b while paused -> clears snapshot, settles to NotReady.
    static_client.set_context(context("user-b")).await?;
    assert_eq!(static_client.provider_status(), ProviderStatus::NotReady);
    assert_eq!(server.bulk_requests().len(), 1);

    // Switch identity again to user-c while still paused & NotReady -> MUST reconcile!
    static_client.set_context(context("user-c")).await?;
    assert_eq!(static_client.provider_status(), ProviderStatus::NotReady);
    assert_eq!(server.bulk_requests().len(), 1);
    if let Some(p) = static_client.client_provider() {
        assert_eq!(
            p.resolve_bool_sync("f")
                .expect_err("snapshot must remain cleared while paused")
                .code,
            EvaluationErrorCode::ProviderNotReady
        );
    }

    // Resume -> MUST issue a single fetch for user-c and never serve user-b!
    static_client.resume();
    let _sse2 = timeout(Duration::from_secs(5), sse2_rx)
        .await
        .map_err(|_| "SSE #2 connect timed out")??;
    wait_until("resumed to Ready with user-c snapshot", || {
        static_client.provider_status() == ProviderStatus::Ready
            && static_client
                .client_provider()
                .and_then(|p| p.resolve_bool_sync("f").ok())
                .is_some_and(|d| !d.value && d.variant.as_deref() == Some("user-c"))
    })
    .await?;

    let bulk_reqs = server.bulk_requests();
    assert_eq!(
        bulk_reqs.len(),
        2,
        "resume must issue exactly one fetch (init user-a + resumed user-c)"
    );
    let body_str = String::from_utf8_lossy(&bulk_reqs[1].body);
    assert!(
        body_str.contains("user-c") && !body_str.contains("user-b"),
        "resumed bulk fetch must target user-c, not user-b; body={body_str}"
    );

    static_client.shutdown().await;
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn mf2_paused_identity_clear_clears_reconciling_and_preserves_error_settlement()
-> Result<(), Box<dyn std::error::Error>> {
    // Part (a): paused identity-clear settlement updates EventDispatcher status to NotReady
    // without emitting ContextChanged or leaving a bogus sticky Reconciling replay.
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let t1 = make_ticket("ticket-mf2a-1-");
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", true, "user-a"),
            Some((&sse_url, &t1, None)),
        ),
    ));
    let (sse1_reply, sse1_rx) = MockReply::sse_live();
    server.enqueue_sse(sse1_reply);

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;
    let static_client = FlagshipClient::new_client(config, context("user-a")).await?;
    let sse1 = timeout(Duration::from_secs(5), sse1_rx)
        .await
        .map_err(|_| "SSE #1 connect timed out")??;

    let ctx_changed_count = Arc::new(AtomicUsize::new(0));
    let ctx_changed_cb = Arc::clone(&ctx_changed_count);
    let _ctx_sub = static_client.on(ProviderEvent::ContextChanged, move |_| {
        ctx_changed_cb.fetch_add(1, Ordering::SeqCst);
    });

    static_client.pause();
    sse1.wait_closed().await?;

    static_client.set_context(context("user-b")).await?;
    assert_eq!(static_client.provider_status(), ProviderStatus::NotReady);
    assert_eq!(
        ctx_changed_count.load(Ordering::SeqCst),
        0,
        "paused identity-clear settlement must NOT emit ProviderEvent::ContextChanged while NotReady"
    );

    // Late Reconciling subscriber MUST NOT receive a bogus sticky Reconciling replay.
    let late_reconciling_count = Arc::new(AtomicUsize::new(0));
    let late_reconciling_cb = Arc::clone(&late_reconciling_count);
    let _late_rec_sub = static_client.on(ProviderEvent::Reconciling, move |_| {
        late_reconciling_cb.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(
        late_reconciling_count.load(Ordering::SeqCst),
        0,
        "EventDispatcher status must be NotReady after paused identity-clear, never sticky Reconciling"
    );
    static_client.shutdown().await;

    // Part (b): identity clear -> failed fetch (Error) -> pause() -> set_context()
    // MUST preserve Error and never promote an empty snapshot to Ready.
    let server_b = LoopbackServer::start().await?;
    server_b.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "user-a"), None),
    ));
    server_b.enqueue_bulk(MockReply::json(
        503,
        r#"{"errorCode":"GENERAL","errorDetails":"backend down"}"#.to_owned(),
    ));

    let config_b = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server_b.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(RetryPolicy::new(
            5,
            Duration::from_secs(60),
            Duration::from_secs(60),
            0.0,
        ))
        .build()?;
    let client_b = FlagshipClient::new_client(config_b, context("user-a")).await?;
    assert_eq!(client_b.provider_status(), ProviderStatus::Ready);

    // Identity clear + 503 failure -> Error with empty snapshot.
    let err = client_b
        .set_context(context("user-b"))
        .await
        .expect_err("503 after identity clear must fail set_context");
    assert_eq!(err.code, EvaluationErrorCode::General);
    assert_eq!(client_b.provider_status(), ProviderStatus::Error);

    // Pause and switch context again -> MUST stay Error (never Ready or sticky Reconciling).
    client_b.pause();
    client_b.set_context(context("user-c")).await?;
    assert_eq!(
        client_b.provider_status(),
        ProviderStatus::Error,
        "paused set_context after cleared-snapshot Error must remain Error, not Ready"
    );

    let late_rec_b = Arc::new(AtomicUsize::new(0));
    let late_rec_b_cb = Arc::clone(&late_rec_b);
    let _sub_rec_b = client_b.on(ProviderEvent::Reconciling, move |_| {
        late_rec_b_cb.fetch_add(1, Ordering::SeqCst);
    });
    let late_ready_b = Arc::new(AtomicUsize::new(0));
    let late_ready_b_cb = Arc::clone(&late_ready_b);
    let _sub_ready_b = client_b.on(ProviderEvent::Ready, move |_| {
        late_ready_b_cb.fetch_add(1, Ordering::SeqCst);
    });
    let late_err_details = Arc::new(Mutex::new(Vec::<(
        Option<EvaluationErrorCode>,
        Option<String>,
    )>::new()));
    let late_err_details_cb = Arc::clone(&late_err_details);
    let _sub_err_b = client_b.on(ProviderEvent::Error, move |details| {
        late_err_details_cb
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((details.error_code, details.message.clone()));
    });
    assert_eq!(late_rec_b.load(Ordering::SeqCst), 0);
    assert_eq!(late_ready_b.load(Ordering::SeqCst), 0);
    {
        let captured_err = late_err_details
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert_eq!(
            captured_err.len(),
            1,
            "EventDispatcher must record Error so late Error subscribers receive sticky replay"
        );
        assert_eq!(
            captured_err[0].0,
            Some(EvaluationErrorCode::General),
            "sticky Error replay after paused reconciliation must preserve General error_code"
        );
        assert!(
            captured_err[0]
                .1
                .as_deref()
                .is_some_and(|msg| !msg.is_empty()),
            "sticky Error replay after paused reconciliation must preserve provider last_error message"
        );
    }

    client_b.shutdown().await;
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn mf2a_paused_context_change_during_in_flight_fetch_does_not_promote_to_ready()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    // 1) Initial load for user-a.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "user-a"), None),
    ));
    // 2) user-b fetch after resume() is gated in flight so pause() + set_context(user-c)
    //    transitions reconciliation into `RunningDirty` while paused.
    let (gate_b_tx, gate_b_rx) = oneshot::channel();
    server.enqueue_bulk(MockReply::GatedHttp {
        gate: gate_b_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(VERSION_V2, &simple_bool_flag("f", false, "user-b"), None),
    });
    // 3) Final fetch for user-c after second resume().
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V3, &simple_bool_flag("f", true, "user-c"), None),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;
    let client = FlagshipClient::new_client(config, context("user-a")).await?;
    let provider = client
        .client_provider()
        .ok_or("missing underlying FlagshipClientProvider")?;
    assert_eq!(client.provider_status(), ProviderStatus::Ready);
    assert_eq!(provider.status(), ProviderStatus::Ready);

    let ctx_changed_count = Arc::new(AtomicUsize::new(0));
    let ctx_changed_cb = Arc::clone(&ctx_changed_count);
    let _ctx_sub = client.on(ProviderEvent::ContextChanged, move |_| {
        ctx_changed_cb.fetch_add(1, Ordering::SeqCst);
    });

    // Pause and switch identity to user-b -> snapshot cleared, status becomes NotReady.
    client.pause();
    client.set_context(context("user-b")).await?;
    assert_eq!(client.provider_status(), ProviderStatus::NotReady);
    assert_eq!(provider.status(), ProviderStatus::NotReady);
    assert_eq!(ctx_changed_count.load(Ordering::SeqCst), 0);

    // Resume to kick off user-b's bulk fetch, and hold it in flight at the server gate.
    client.resume();
    server.wait_for_bulk_requests(2).await?;
    let bulk_reqs = server.bulk_requests();
    let req_b = bulk_reqs.get(1).ok_or("missing user-b bulk request")?;
    assert!(req_b.body_str().contains("\"targetingKey\":\"user-b\""));

    // Pause while user-b is in flight, then switch to user-c (`RunningDirty` while paused).
    client.pause();
    client.set_context(context("user-c")).await?;

    // Must NOT promote to Ready or emit ContextChanged while paused with no snapshot!
    assert_eq!(
        client.provider_status(),
        ProviderStatus::NotReady,
        "paused context change superseding an in-flight fetch must stay NotReady, never Ready"
    );
    assert_eq!(
        provider.status(),
        ProviderStatus::NotReady,
        "FlagshipClientProvider::status() must transition from Reconciling to NotReady before settling"
    );
    assert_eq!(
        ctx_changed_count.load(Ordering::SeqCst),
        0,
        "paused RunningDirty settlement must NOT emit bogus ProviderEvent::ContextChanged"
    );
    let details_before_release = client.bool_details("f", false);
    assert_eq!(
        details_before_release.error_code,
        Some(EvaluationErrorCode::ProviderNotReady)
    );

    // Late Ready / Reconciling subscribers must NOT receive bogus sticky replays.
    let late_ready = Arc::new(AtomicUsize::new(0));
    let late_ready_cb = Arc::clone(&late_ready);
    let _sub_ready = client.on(ProviderEvent::Ready, move |_| {
        late_ready_cb.fetch_add(1, Ordering::SeqCst);
    });
    let late_rec = Arc::new(AtomicUsize::new(0));
    let late_rec_cb = Arc::clone(&late_rec);
    let _sub_rec = client.on(ProviderEvent::Reconciling, move |_| {
        late_rec_cb.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(late_ready.load(Ordering::SeqCst), 0);
    assert_eq!(late_rec.load(Ordering::SeqCst), 0);

    // Release the superseded user-b HTTP response while still paused:
    // MUST NOT leak user-b's snapshot, flip status to Ready, or start user-c while paused.
    let _ = gate_b_tx.send(());
    wait_until("superseded user-b fetch task finishes", || {
        provider.active_task_count() == 1
    })
    .await?;
    sleep(Duration::from_millis(50)).await;

    assert_eq!(
        client.provider_status(),
        ProviderStatus::NotReady,
        "releasing superseded user-b fetch while paused must NOT flip client status to Ready"
    );
    assert_eq!(
        provider.status(),
        ProviderStatus::NotReady,
        "releasing superseded user-b fetch while paused must NOT flip provider status to Ready"
    );
    assert_eq!(
        server.bulk_requests().len(),
        2,
        "user-c fetch must remain deferred while paused"
    );
    let details_after_release = client.bool_details("f", false);
    assert_eq!(
        details_after_release.error_code,
        Some(EvaluationErrorCode::ProviderNotReady),
        "superseded user-b snapshot must NOT leak into snapshot_store"
    );
    assert_ne!(details_after_release.variant.as_deref(), Some("user-b"));
    assert_eq!(ctx_changed_count.load(Ordering::SeqCst), 0);

    // Resume: fetches user-c and transitions cleanly to Ready with user-c's snapshot.
    client.resume();
    server.wait_for_bulk_requests(3).await?;
    wait_until(
        "resume fetches user-c and transitions cleanly to Ready",
        || {
            client.provider_status() == ProviderStatus::Ready
                && provider.status() == ProviderStatus::Ready
        },
    )
    .await?;

    let final_reqs = server.bulk_requests();
    let req_c = final_reqs.get(2).ok_or("missing user-c bulk request")?;
    assert!(req_c.body_str().contains("\"targetingKey\":\"user-c\""));
    let details_c = client.bool_details("f", false);
    assert!(details_c.value);
    assert_eq!(details_c.variant.as_deref(), Some("user-c"));
    assert_eq!(details_c.error_code, None);

    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn mf3_consecutive_failed_reconciliations_after_identity_clear_emit_error_not_reconciling()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    // 1) Initial load for user-a.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "user-a"), None),
    ));
    // 2) user-b fails with 503.
    server.enqueue_bulk(MockReply::json(
        503,
        r#"{"errorCode":"GENERAL","errorDetails":"down 1"}"#.to_owned(),
    ));
    // 3) user-c fails with 503.
    server.enqueue_bulk(MockReply::json(
        503,
        r#"{"errorCode":"GENERAL","errorDetails":"down 2"}"#.to_owned(),
    ));
    // 4) user-d fails with post-init grace 401 (non-fatal).
    server.enqueue_bulk(MockReply::json(
        401,
        r#"{"errorCode":"GENERAL","errorDetails":"token rotating"}"#.to_owned(),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(RetryPolicy::new(
            5,
            Duration::from_secs(60),
            Duration::from_secs(60),
            0.0,
        ))
        .auth_failure_policy(AuthFailurePolicy::grace(3, Duration::from_secs(60)))
        .build()?;
    let provider = FlagshipClientProvider::new(config)?;
    let error_events = Arc::new(AtomicUsize::new(0));
    let error_events_cb = Arc::clone(&error_events);
    let _sub = provider.on_event(move |_status, ev, _| {
        if ev == Some(ProviderEvent::Error) {
            error_events_cb.fetch_add(1, Ordering::SeqCst);
        }
    });

    provider.initialize(&context("user-a")).await?;
    assert_eq!(provider.status(), ProviderStatus::Ready);

    // user-b fails (503) -> clears snapshot, emits Error #1, status == Error.
    let err_b = provider
        .on_context_changed(&context("user-a"), &context("user-b"))
        .await
        .expect_err("user-b 503 must fail");
    assert_eq!(err_b.code, EvaluationErrorCode::General);
    assert_eq!(provider.status(), ProviderStatus::Error);
    assert_eq!(error_events.load(Ordering::SeqCst), 1);

    // user-c also fails (503) -> MUST emit Error #2 and status == Error (NOT stuck in Reconciling!).
    let err_c = provider
        .on_context_changed(&context("user-b"), &context("user-c"))
        .await
        .expect_err("user-c 503 must fail");
    assert_eq!(err_c.code, EvaluationErrorCode::General);
    assert_eq!(
        provider.status(),
        ProviderStatus::Error,
        "provider must not remain stuck in Reconciling after second cleared-snapshot 503"
    );
    assert_eq!(error_events.load(Ordering::SeqCst), 2);

    // user-d fails with grace 401 -> MUST emit Error #3 and status == Error (NOT stuck in Reconciling!).
    let err_d = provider
        .on_context_changed(&context("user-c"), &context("user-d"))
        .await
        .expect_err("user-d grace 401 must fail");
    assert_eq!(err_d.code, EvaluationErrorCode::General);
    assert_eq!(
        provider.status(),
        ProviderStatus::Error,
        "provider must not remain stuck in Reconciling after cleared-snapshot grace 401"
    );
    assert_eq!(error_events.load(Ordering::SeqCst), 3);

    provider.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn sf4_unsolicited_304_without_snapshot_fails_waiters_and_recovers_via_retry()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    // 1) Initial load for user-a.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "user-a"), None),
    ));
    // 2) Unsolicited 304 on user-b after identity clear (snapshot is empty!).
    server.enqueue_bulk(MockReply::Http {
        status: 304,
        headers: vec![("ETag".to_owned(), "\"bogus-etag\"".to_owned())],
        body: Vec::new(),
    });
    // 3) Retry succeeds with 200 OK for user-b.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V2, &simple_bool_flag("f", false, "user-b"), None),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;
    let provider = FlagshipClientProvider::new(config)?;
    provider.initialize(&context("user-a")).await?;
    assert!(provider.resolve_bool_sync("f")?.value);

    // Identity switch clears snapshot; unsolicited 304 MUST fail waiter with ParseError!
    let err = provider
        .on_context_changed(&context("user-a"), &context("user-b"))
        .await
        .expect_err("unsolicited 304 without snapshot must fail reconcile waiter");
    assert_eq!(err.code, EvaluationErrorCode::ParseError);
    assert_ne!(provider.status(), ProviderStatus::Ready);

    // Retry timer automatically recovers and loads user-b's snapshot.
    wait_until("retry recovers from unsolicited 304", || {
        provider.status() == ProviderStatus::Ready
            && provider
                .resolve_bool_sync("f")
                .is_ok_and(|d| !d.value && d.variant.as_deref() == Some("user-b"))
    })
    .await?;

    provider.shutdown().await;
    Ok(())
}

// ============================================================================
// Astra 6.3 Regression Tests (P0-1, P0-2, P0-3, P1-2, P1-3)
// ============================================================================

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn astra63_p0_1_invalid_identity_change_clears_snapshot_and_blocks_background_repopulation()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    // 1) Initial load for Alice: show-premium = true.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("show-premium", true, "alice-premium"),
            None,
        ),
    ));
    // 2) Reload Alice after NaN test, before 101-attrs test.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("show-premium", true, "alice-premium"),
            None,
        ),
    ));
    // 3) Valid Bob recovery at end.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("show-premium", false, "bob-free"),
            None,
        ),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        // Fast poll interval so any leaked background poll for Alice would fire quickly!
        .poll_interval(Some(Duration::from_millis(30)))
        .retry_policy(fast_retry())
        .build()?;
    let provider = Arc::new(FlagshipClientProvider::new(config)?);

    let api = StaticOpenFeature::new();
    api.set_context(context("alice")).await?;
    api.set_provider_and_wait(Arc::clone(&provider)).await?;
    let client = api.client();
    assert!(client.bool_value("show-premium", false));
    let bulk_count_after_alice = server.bulk_requests().len();

    // Case 1: Alice -> Bob with NaN attribute!
    let bob_nan = EvaluationContext::new()
        .with_targeting_key("bob")
        .with("score", f64::NAN);
    let err = api
        .set_context(bob_nan)
        .await
        .expect_err("Bob with NaN must fail with InvalidContext");
    assert_eq!(err.code, EvaluationErrorCode::InvalidContext);
    assert_eq!(client.provider_status(), ProviderStatus::Error);
    assert_eq!(provider.status(), ProviderStatus::Error);

    let details = client.bool_details("show-premium", false);
    assert!(!details.value, "must NOT retain Alice's show-premium=true");
    assert_eq!(
        details.error_code,
        Some(EvaluationErrorCode::ProviderNotReady)
    );

    // Wait >3x poll_interval and confirm NO background poll repopulated Alice!
    sleep(Duration::from_millis(120)).await;
    assert_eq!(
        server.bulk_requests().len(),
        bulk_count_after_alice,
        "background polls must NOT continue refreshing Alice while invalid Bob is active"
    );
    assert!(!client.bool_value("show-premium", false));

    // Reload valid Alice before testing 101-attribute overflow.
    api.set_context(context("alice")).await?;
    assert_eq!(client.provider_status(), ProviderStatus::Ready);
    assert!(client.bool_value("show-premium", false));
    let bulk_count_after_alice_2 = server.bulk_requests().len();

    // Case 2: Alice -> Bob with 101 attributes (exceeds MAX_CONTEXT_ATTRIBUTES = 64)!
    let mut bob_101 = EvaluationContext::new().with_targeting_key("bob");
    for i in 0..101 {
        bob_101.insert(format!("attr_{i:03}"), i64::from(i));
    }
    let err2 = api
        .set_context(bob_101)
        .await
        .expect_err("Bob with 101 attrs must fail with InvalidContext");
    assert_eq!(err2.code, EvaluationErrorCode::InvalidContext);
    assert_eq!(client.provider_status(), ProviderStatus::Error);
    assert_eq!(provider.status(), ProviderStatus::Error);

    let details2 = client.bool_details("show-premium", false);
    assert!(
        !details2.value,
        "must NOT retain Alice's show-premium=true after 101-attr InvalidContext"
    );
    assert_eq!(
        details2.error_code,
        Some(EvaluationErrorCode::ProviderNotReady)
    );

    sleep(Duration::from_millis(120)).await;
    assert_eq!(
        server.bulk_requests().len(),
        bulk_count_after_alice_2,
        "background polls must NOT repopulate Alice after 101-attr InvalidContext"
    );
    assert!(!client.bool_value("show-premium", false));

    // Case 3: Subsequent valid Bob context recovers cleanly to Ready.
    api.set_context(context("bob")).await?;
    assert_eq!(client.provider_status(), ProviderStatus::Ready);
    assert_eq!(provider.status(), ProviderStatus::Ready);
    let details3 = client.bool_details("show-premium", true);
    assert!(!details3.value);
    assert_eq!(details3.variant.as_deref(), Some("bob-free"));

    api.shutdown().await;
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn astra63_p0_2_public_static_client_supersession_never_publishes_intermediate_identity()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let (bob_gate_tx, bob_gate_rx) = oneshot::channel::<()>();

    // 1) Alice loads initially.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            r#"{"key":"who","value":"alice","variant":"v-alice","reason":"TARGETING_MATCH"}"#,
            None,
        ),
    ));
    // 2) Bob is held behind a gate while Carol supersedes Bob.
    server.enqueue_bulk(MockReply::GatedHttp {
        gate: bob_gate_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(
            VERSION_V2,
            r#"{"key":"who","value":"bob","variant":"v-bob","reason":"TARGETING_MATCH"}"#,
            None,
        ),
    });
    // 3) Carol loads cleanly.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V3,
            r#"{"key":"who","value":"carol","variant":"v-carol","reason":"TARGETING_MATCH"}"#,
            None,
        ),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;
    let provider = Arc::new(FlagshipClientProvider::new(config)?);
    let api = StaticOpenFeature::new();
    api.set_context(context("alice")).await?;
    api.set_provider_and_wait(Arc::clone(&provider)).await?;
    let client = api.client();
    assert_eq!(client.string_value("who", "default"), "alice");

    // Record every value observed inside EVERY public event listener callback.
    let observed_in_callbacks: Arc<Mutex<Vec<(ProviderEvent, String)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let mut subs = Vec::new();
    for ev in [
        ProviderEvent::Ready,
        ProviderEvent::ContextChanged,
        ProviderEvent::ConfigurationChanged,
        ProviderEvent::Reconciling,
        ProviderEvent::Stale,
        ProviderEvent::Error,
    ] {
        let log = Arc::clone(&observed_in_callbacks);
        let c = client.clone();
        subs.push(api.on(ev, move |_| {
            let val = c.string_value("who", "default");
            log.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((ev, val));
        }));
    }

    // Start set_context(Bob) and wait until Bob's HTTP request is in flight.
    let api_bob = api.clone();
    let bob_task = tasks::spawn(async move { api_bob.set_context(context("bob")).await })?;
    server.wait_for_bulk_requests(2).await?;
    assert_eq!(
        client.string_value("who", "default"),
        "default",
        "Alice snapshot must be cleared while Bob is reconciling"
    );

    // While Bob is STILL in flight, call set_context(Carol) via the public API!
    let api_carol = api.clone();
    let carol_task = tasks::spawn(async move { api_carol.set_context(context("carol")).await })?;
    // Yield so set_context(Carol) enters begin_reconciliation & notify_context_superseded.
    sleep(Duration::from_millis(25)).await;

    // Release Bob's HTTP response; continuously poll direct reads until Carol settles!
    let _ = bob_gate_tx.send(());
    let mut saw_bob_direct = false;
    while !carol_task.is_finished() {
        if client.string_value("who", "default") == "bob" {
            saw_bob_direct = true;
        }
        tokio::task::yield_now().await;
    }

    timeout(Duration::from_secs(5), bob_task)
        .await
        .map_err(|_| "set_context(bob) timed out")???;
    timeout(Duration::from_secs(5), carol_task)
        .await
        .map_err(|_| "set_context(carol) timed out")???;

    assert!(
        !saw_bob_direct,
        "superseded Bob snapshot must NEVER be observable by direct reads"
    );
    let cb_log = observed_in_callbacks
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(
        !cb_log.iter().any(|(_, v)| v == "bob"),
        "superseded Bob snapshot must NEVER be observable inside event callbacks: {cb_log:?}"
    );
    assert_eq!(client.provider_status(), ProviderStatus::Ready);
    assert_eq!(client.string_value("who", "default"), "carol");

    drop(subs);
    api.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn astra63_p0_3_registry_async_bootstrap_set_context_never_publishes_obsolete_initial_identity()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let (alice_gate_tx, alice_gate_rx) = oneshot::channel::<()>();

    // 1) Initial Alice bootstrap fetch held behind a gate.
    server.enqueue_bulk(MockReply::GatedHttp {
        gate: alice_gate_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("show-premium", true, "alice-premium"),
            None,
        ),
    });
    // 2) Catch-up Bob fetch returns false.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("show-premium", false, "bob-free"),
            None,
        ),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;
    let provider = Arc::new(FlagshipClientProvider::new(config)?);

    let api = StaticOpenFeature::new();
    api.set_context(context("alice")).await?;
    let client = api.client();

    let ready_observed = Arc::new(Mutex::new(Vec::<(bool, Option<String>)>::new()));
    let ro = Arc::clone(&ready_observed);
    let c_ready = client.clone();
    let _sub_ready = api.on(ProviderEvent::Ready, move |details| {
        if details.provider_name.as_ref() == CLIENT_PROVIDER_NAME {
            let eval = c_ready.bool_details("show-premium", false);
            ro.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((eval.value, eval.variant.map(|v| v.to_string())));
        }
    });

    // Non-blocking async bootstrap for Alice.
    api.set_provider(Arc::clone(&provider));
    server.wait_for_bulk_requests(1).await?;
    assert_eq!(client.provider_status(), ProviderStatus::NotReady);

    // While Alice's bootstrap HTTP fetch is STILL in flight, switch context to Bob!
    api.set_context(context("bob")).await?;

    // Release Alice's HTTP response; Bob catch-up must load without EVER exposing Alice!
    let _ = alice_gate_tx.send(());

    wait_until(
        "Bob loaded and Ready after async bootstrap supersession",
        || {
            client.provider_status() == ProviderStatus::Ready
                && client.bool_details("show-premium", true).variant.as_deref() == Some("bob-free")
        },
    )
    .await?;

    let observed = ready_observed
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(
        !observed.is_empty(),
        "expected Ready event once Bob's snapshot loaded"
    );
    assert!(
        !observed
            .iter()
            .any(|(v, var)| *v || var.as_deref() == Some("alice-premium")),
        "Ready handler must NEVER observe obsolete Alice flags: {observed:?}"
    );
    assert!(
        observed
            .iter()
            .all(|(v, var)| !*v && var.as_deref() == Some("bob-free")),
        "Ready handler must observe ONLY Bob's snapshot: {observed:?}"
    );

    api.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn astra63_p0_3_concurrent_direct_initialize_never_publishes_superseded_identity()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let (alice_gate_tx, alice_gate_rx) = oneshot::channel::<()>();

    // 1) Alice fetch held behind gate.
    server.enqueue_bulk(MockReply::GatedHttp {
        gate: alice_gate_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(
            VERSION_V1,
            r#"{"key":"who","value":"alice","variant":"v-alice","reason":"TARGETING_MATCH"}"#,
            None,
        ),
    });
    // 2) Bob fetch succeeds cleanly.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V2,
            r#"{"key":"who","value":"bob","variant":"v-bob","reason":"TARGETING_MATCH"}"#,
            None,
        ),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;
    let provider = Arc::new(FlagshipClientProvider::new(config)?);

    let ready_vals: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let rv = Arc::clone(&ready_vals);
    let p_ev = Arc::clone(&provider);
    let _sub = provider.on_event(move |_, ev, _| {
        if ev == Some(ProviderEvent::Ready) {
            let val = p_ev.resolve_string_sync("who").ok().map(|d| d.value);
            rv.lock().unwrap_or_else(PoisonError::into_inner).push(val);
        }
    });

    // Spawn concurrent initialize(Alice) and wait until Alice's HTTP request is in flight.
    let p_alice = Arc::clone(&provider);
    let alice_task = tasks::spawn(async move { p_alice.initialize(&context("alice")).await })?;
    server.wait_for_bulk_requests(1).await?;

    // Concurrently call initialize(Bob) while initialize(Alice) is STILL in flight!
    let p_bob = Arc::clone(&provider);
    let bob_task = tasks::spawn(async move { p_bob.initialize(&context("bob")).await })?;
    // Ensure initialize(Bob) registers Bob before releasing Alice's HTTP response.
    sleep(Duration::from_millis(25)).await;

    let _ = alice_gate_tx.send(());

    // initialize(Bob) MUST only succeed once Bob's snapshot is loaded!
    timeout(Duration::from_secs(5), bob_task)
        .await
        .map_err(|_| "initialize(bob) timed out")???;
    let resolved = provider.resolve_string_sync("who")?;
    assert_eq!(
        resolved.value, "bob",
        "initialize(Bob) must NEVER return Ok with Alice's flags loaded"
    );

    timeout(Duration::from_secs(5), alice_task)
        .await
        .map_err(|_| "initialize(alice) timed out")???;

    let observed_ready = ready_vals
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(
        !observed_ready.iter().any(|v| v.as_deref() == Some("alice")),
        "superseded initialize(Alice) must NEVER emit Ready with Alice's flags: {observed_ready:?}"
    );
    assert_eq!(provider.status(), ProviderStatus::Ready);

    provider.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn astra63_p1_2_retry_after_deadline_enforced_across_sse_reconnect_and_context_change()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let tk1 = make_ticket("ticket-p12-1-");
    let tk2 = make_ticket("ticket-p12-2-");

    // 1) Initial load + live SSE stream.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", true, "v1"),
            Some((&sse_url, &tk1, None)),
        ),
    ));
    let (sse_reply_1, sse_rx_1) = MockReply::sse_live();
    server.enqueue_sse(sse_reply_1);

    // 2) SSE-hinted refresh receives 429 Retry-After: 60 (long deadline).
    server.enqueue_bulk(
        MockReply::json(429, br#"{"error":"rate limited"}"#.to_vec())
            .with_header("Retry-After", "60"),
    );
    // 3) Fallback reply if anything erroneously bypasses Retry-After (must NOT be consumed!).
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("f", false, "v2"),
            Some((&sse_url, &tk2, None)),
        ),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(Some(Duration::from_millis(40)))
        .retry_policy(fast_retry())
        // Very fast SSE reconnect timer (20ms) that fires WAY before the 60s Retry-After!
        .sse_retry_policy(RetryPolicy {
            base_delay: Duration::from_millis(20),
            max_delay: Duration::from_millis(40),
            max_retries: 4,
            jitter_factor: 0.0,
        })
        .build()?;
    let provider = Arc::new(FlagshipClientProvider::new(config)?);
    provider.initialize(&context("alice")).await?;
    let sse1 = timeout(Duration::from_secs(5), sse_rx_1)
        .await
        .map_err(|_| "SSE #1 connect timed out")??;

    // Trigger bulk refresh via SSE hint -> server returns 429 Retry-After: 60.
    sse1.send_refetch(VERSION_V2)?;
    server.wait_for_bulk_requests(2).await?;
    wait_until("provider enters Stale on 429", || {
        provider.status() == ProviderStatus::Stale
    })
    .await?;

    // Drop SSE connection immediately so the 20ms SSE reconnect timer fires while
    // the 60s Retry-After deadline is still active!
    sse1.reset();
    sleep(Duration::from_millis(160)).await;
    assert_eq!(
        server.bulk_requests().len(),
        2,
        "SSE reconnect timer and poll timer MUST NOT bypass 60s bulk Retry-After deadline"
    );

    // Also verify a static ContextChanged during Retry-After clears Alice's snapshot
    // immediately WITHOUT bypassing the 60s Retry-After deadline!
    let p_ctx = Arc::clone(&provider);
    let ctx_task = tasks::spawn(async move {
        p_ctx
            .on_context_changed(&context("alice"), &context("bob"))
            .await
    })?;
    sleep(Duration::from_millis(120)).await;
    assert_eq!(
        server.bulk_requests().len(),
        2,
        "ContextChanged MUST NOT bypass active 60s Retry-After deadline"
    );
    assert!(
        provider.resolve_bool_sync("f").is_err(),
        "Alice's snapshot must still be cleared immediately during deferred Retry-After ContextChanged"
    );

    provider.shutdown().await;
    let _ = timeout(Duration::from_secs(2), ctx_task).await;
    Ok(())
}

#[tokio::test]
async fn astra63_p1_3_reconciliation_failure_deduplicates_events_and_aligns_status()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    // 1) Initial load for Alice.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("feature", true, "alice-v1"),
            None,
        ),
    ));
    // 2) Cleared-identity switch to Bob fails with 503.
    server.enqueue_bulk(MockReply::json(
        503,
        br#"{"error":"upstream unavailable"}"#.to_vec(),
    ));
    // 3) Reload Alice succeeds.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("feature", true, "alice-v1"),
            None,
        ),
    ));
    // 4) Same-identity update for Alice (tier=pro) fails with 503.
    server.enqueue_bulk(MockReply::json(
        503,
        br#"{"error":"upstream unavailable"}"#.to_vec(),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        // Long retry delay so background retries don't interfere while asserting counts.
        .retry_policy(RetryPolicy {
            base_delay: Duration::from_secs(60),
            max_delay: Duration::from_secs(60),
            max_retries: 2,
            jitter_factor: 0.0,
        })
        .build()?;
    let provider = Arc::new(FlagshipClientProvider::new(config)?);

    let api = StaticOpenFeature::new();
    api.set_context(context("alice")).await?;
    api.set_provider_and_wait(Arc::clone(&provider)).await?;
    let client = api.client();

    let error_count = Arc::new(AtomicUsize::new(0));
    let stale_count = Arc::new(AtomicUsize::new(0));
    let ec = Arc::clone(&error_count);
    let sc = Arc::clone(&stale_count);
    let _sub_err = api.on(ProviderEvent::Error, move |d| {
        if d.provider_name.as_ref() == CLIENT_PROVIDER_NAME {
            ec.fetch_add(1, Ordering::SeqCst);
        }
    });
    let _sub_stale = api.on(ProviderEvent::Stale, move |d| {
        if d.provider_name.as_ref() == CLIENT_PROVIDER_NAME {
            sc.fetch_add(1, Ordering::SeqCst);
        }
    });

    // Case A: Cleared-identity reconciliation failure (Alice -> Bob, 503).
    assert!(api.set_context(context("bob")).await.is_err());
    assert_eq!(
        error_count.load(Ordering::SeqCst),
        1,
        "cleared-identity reconciliation failure must emit EXACTLY 1 ProviderEvent::Error"
    );
    assert_eq!(stale_count.load(Ordering::SeqCst), 0);
    assert_eq!(client.provider_status(), ProviderStatus::Error);
    assert_eq!(provider.status(), ProviderStatus::Error);

    // Recover back to Alice and reset counters.
    api.set_context(context("alice")).await?;
    assert_eq!(client.provider_status(), ProviderStatus::Ready);
    assert_eq!(provider.status(), ProviderStatus::Ready);
    error_count.store(0, Ordering::SeqCst);
    stale_count.store(0, Ordering::SeqCst);

    // Case B: Same-identity reconciliation failure (Alice -> Alice with tier=pro, 503).
    let alice_pro = EvaluationContext::new()
        .with_targeting_key("alice")
        .with("tier", "pro");
    assert!(api.set_context(alice_pro).await.is_err());
    assert_eq!(
        stale_count.load(Ordering::SeqCst),
        1,
        "same-identity reconciliation failure must emit EXACTLY 1 ProviderEvent::Stale"
    );
    assert_eq!(
        error_count.load(Ordering::SeqCst),
        0,
        "same-identity reconciliation failure must NOT emit a conflicting ProviderEvent::Error"
    );
    assert_eq!(client.provider_status(), ProviderStatus::Stale);
    assert_eq!(provider.status(), ProviderStatus::Stale);
    // Cached Alice flag remains readable while Stale.
    assert!(client.bool_value("feature", false));

    api.shutdown().await;
    Ok(())
}

// ============================================================================
// Re-Review Regression Suite (Fixes 1–7)
// ============================================================================

#[tokio::test]
async fn fix1_invalid_context_pause_resume_never_fetches_or_repopulates_prior_identity()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    // 1) Initial load for Alice.
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("show-premium", true, "alice-premium"),
            None,
        ),
    ));
    // 2) Subsequent valid Bob fetch (must NOT be consumed during pause/resume!).
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("show-premium", false, "bob-free"),
            None,
        ),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(Some(Duration::from_millis(25)))
        .retry_policy(fast_retry())
        .build()?;
    let provider = Arc::new(FlagshipClientProvider::new(config)?);

    let api = StaticOpenFeature::new();
    api.set_context(context("alice")).await?;
    api.set_provider_and_wait(Arc::clone(&provider)).await?;
    let client = api.client();
    assert!(client.bool_value("show-premium", false));
    assert_eq!(server.bulk_requests().len(), 1);

    // Transition to invalid Bob -> clears Alice snapshot and marks context invalid.
    let bob_nan = EvaluationContext::new()
        .with_targeting_key("bob")
        .with("score", f64::NAN);
    let err = api
        .set_context(bob_nan)
        .await
        .expect_err("invalid Bob must fail with InvalidContext");
    assert_eq!(err.code, EvaluationErrorCode::InvalidContext);
    assert_eq!(client.provider_status(), ProviderStatus::Error);
    assert_eq!(
        client.bool_details("show-premium", false).error_code,
        Some(EvaluationErrorCode::ProviderNotReady)
    );

    // pause() -> resume() while context is invalid MUST issue ZERO HTTP fetches
    // and MUST NEVER repopulate Alice!
    provider.pause();
    sleep(Duration::from_millis(30)).await;
    provider.resume();
    sleep(Duration::from_millis(90)).await;

    assert_eq!(
        server.bulk_requests().len(),
        1,
        "pause()->resume() while context is invalid must issue zero HTTP fetches"
    );
    assert_eq!(client.provider_status(), ProviderStatus::Error);
    assert_eq!(provider.status(), ProviderStatus::Error);
    let details_after_resume = client.bool_details("show-premium", false);
    assert!(!details_after_resume.value);
    assert_eq!(
        details_after_resume.error_code,
        Some(EvaluationErrorCode::ProviderNotReady),
        "Alice must never be repopulated after pause()->resume() under invalid Bob"
    );

    // Valid Bob recovers cleanly to Ready with Bob's snapshot.
    api.set_context(context("bob")).await?;
    assert_eq!(server.bulk_requests().len(), 2);
    assert_eq!(client.provider_status(), ProviderStatus::Ready);
    let bob_details = client.bool_details("show-premium", true);
    assert!(!bob_details.value);
    assert_eq!(bob_details.variant.as_deref(), Some("bob-free"));

    api.shutdown().await;
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn fix2_late_client_provider_installed_mid_reconciliation_loads_prospective_target()
-> Result<(), Box<dyn std::error::Error>> {
    // Part A: Provider A on domain "billing" is on global Alice; global `set_context(Bob)`
    // is gated in flight on Provider A. Late Provider B is installed on domain "checkout"
    // mid-reconciliation -> Provider B MUST initialize directly with prospective target Bob
    // (never serving Alice under committed Bob).
    let server_a = LoopbackServer::start().await?;
    let server_b = LoopbackServer::start().await?;
    let (bob_a_tx, bob_a_rx) = oneshot::channel::<()>();

    server_a.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("feature", true, "alice-a"),
            None,
        ),
    ));
    server_a.enqueue_bulk(MockReply::GatedHttp {
        gate: bob_a_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("feature", false, "bob-a"),
            None,
        ),
    });
    server_b.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("feature", false, "bob-b"),
            None,
        ),
    ));

    let make_cfg = |url: &str| {
        FlagshipClientConfig::builder("acct-1", "app-1")
            .api_token(CANARY_TOKEN)
            .base_url(url)
            .allow_insecure_http(true)
            .enable_sse(false)
            .poll_interval(None)
            .retry_policy(fast_retry())
            .build()
    };

    let provider_a = Arc::new(FlagshipClientProvider::new(make_cfg(server_a.base_url())?)?);
    let provider_b = Arc::new(FlagshipClientProvider::new(make_cfg(server_b.base_url())?)?);

    let api = StaticOpenFeature::new();
    api.set_context(context("alice")).await?;
    api.set_domain_provider_and_wait("billing", Arc::clone(&provider_a))
        .await?;
    assert!(api.named_client("billing").bool_value("feature", false));

    // Start global set_context(bob) on Provider A; wait until Provider A's Bob request is in flight.
    let api_bob = api.clone();
    let bob_task = tasks::spawn(async move { api_bob.set_context(context("bob")).await })?;
    server_a.wait_for_bulk_requests(2).await?;

    // Install Provider B on domain "checkout" mid-reconciliation -> must load prospective `bob`!
    api.set_domain_provider_and_wait("checkout", Arc::clone(&provider_b))
        .await?;
    assert_eq!(server_b.bulk_requests().len(), 1);
    let body_b = String::from_utf8(server_b.bulk_requests()[0].body.clone())?;
    assert!(
        body_b.contains("\"bob\""),
        "late Provider B installed mid-reconciliation must initialize with prospective Bob, got {body_b}"
    );
    assert!(!body_b.contains("\"alice\""));

    // Release Provider A's gated Bob fetch so set_context(bob) settles cleanly with Ok(()).
    let _ = bob_a_tx.send(());
    bob_task.await??;

    // Provider B must serve Bob's flags with zero Alice fetches and zero duplicate Bob fetches.
    let client_b = api.named_client("checkout");
    assert_eq!(client_b.provider_status(), ProviderStatus::Ready);
    let details = client_b.bool_details("feature", true);
    assert!(!details.value);
    assert_eq!(details.variant.as_deref(), Some("bob-b"));
    assert_eq!(server_b.bulk_requests().len(), 1);

    // Part B: Monotonic epoch — late Provider C installed on domain "search" mid-reconciliation
    // of `charlie`, then superseded by `dave` before `charlie` init finishes -> Provider C loads `dave`!
    let server_c = LoopbackServer::start().await?;
    let (charlie_b_tx, charlie_b_rx) = oneshot::channel::<()>();
    let (charlie_c_tx, charlie_c_rx) = oneshot::channel::<()>();

    server_a.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V3,
            &simple_bool_flag("feature", true, "charlie-a"),
            None,
        ),
    ));
    server_a.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V4,
            &simple_bool_flag("feature", true, "dave-a"),
            None,
        ),
    ));
    server_b.enqueue_bulk(MockReply::GatedHttp {
        gate: charlie_b_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(
            VERSION_V3,
            &simple_bool_flag("feature", true, "charlie-b"),
            None,
        ),
    });
    server_b.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V4,
            &simple_bool_flag("feature", true, "dave-b"),
            None,
        ),
    ));
    server_c.enqueue_bulk(MockReply::GatedHttp {
        gate: charlie_c_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(
            VERSION_V3,
            &simple_bool_flag("feature", false, "charlie-c"),
            None,
        ),
    });
    server_c.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V4,
            &simple_bool_flag("feature", true, "dave-c"),
            None,
        ),
    ));

    let provider_c = Arc::new(FlagshipClientProvider::new(make_cfg(server_c.base_url())?)?);

    let api_charlie = api.clone();
    let charlie_task =
        tasks::spawn(async move { api_charlie.set_context(context("charlie")).await })?;
    server_b.wait_for_bulk_requests(2).await?;

    let api_install_c = api.clone();
    let provider_c_clone = Arc::clone(&provider_c);
    let install_c_task = tasks::spawn(async move {
        api_install_c
            .set_domain_provider_and_wait("search", provider_c_clone)
            .await
    })?;
    server_c.wait_for_bulk_requests(1).await?;

    // Supersede with `dave` while Provider C is still initializing `charlie`!
    let api_dave = api.clone();
    let dave_task = tasks::spawn(async move { api_dave.set_context(context("dave")).await })?;
    let _ = charlie_b_tx.send(());
    let _ = charlie_c_tx.send(());

    charlie_task.await??;
    dave_task.await??;
    install_c_task.await??;

    let client_c = api.named_client("search");
    assert_eq!(client_c.provider_status(), ProviderStatus::Ready);
    let dave_details = client_c.bool_details("feature", false);
    assert!(dave_details.value);
    assert_eq!(dave_details.variant.as_deref(), Some("dave-c"));

    api.shutdown().await;
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn fix3_delayed_older_context_command_never_overwrites_newer_target()
-> Result<(), Box<dyn std::error::Error>> {
    use std::task::{Context, Poll, Waker};

    let server = LoopbackServer::start().await?;
    // 1) Alice init
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("feature", true, "alice-v1"),
            None,
        ),
    ));
    // 2) Carol (newer epoch than Bob; Bob must be ignored!)
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("feature", false, "carol-v2"),
            None,
        ),
    ));
    // 3) Dave (newer epoch than invalid Bob; invalid Bob must NOT clear Dave!)
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V3,
            &simple_bool_flag("feature", true, "dave-v3"),
            None,
        ),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;
    let provider = Arc::new(FlagshipClientProvider::new(config)?);
    let alice = context("alice");
    provider.initialize(&alice).await?;
    assert_eq!(provider.status(), ProviderStatus::Ready);
    assert_eq!(server.bulk_requests().len(), 1);

    // Part A: Delayed valid `bob` (epoch 66) arrives strictly AFTER `carol` (epoch 67).
    let waker = Waker::noop();
    let mut poll_cx = Context::from_waker(waker);

    // Fill the 64-slot OwnerCommand mpsc channel synchronously before owner task runs.
    let mut fillers = Vec::with_capacity(64);
    for i in 0..64 {
        let p = Arc::clone(&provider);
        let old = alice.clone();
        let filler_ctx = context(&format!("filler-a-{i}"));
        let mut fut = Box::pin(async move { p.on_context_changed(&old, &filler_ctx).await });
        assert!(matches!(fut.as_mut().poll(&mut poll_cx), Poll::Pending));
        fillers.push(fut);
    }

    // Poll Bob (epoch 66) first -> records target_epoch = 66 and parks on full channel!
    let p_bob = Arc::clone(&provider);
    let old_bob = alice.clone();
    let bob_ctx = context("bob");
    let mut fut_bob = Box::pin(async move { p_bob.on_context_changed(&old_bob, &bob_ctx).await });
    assert!(matches!(fut_bob.as_mut().poll(&mut poll_cx), Poll::Pending));

    // Poll Carol (epoch 67) second -> records target_epoch = 67 and parks on full channel!
    let p_carol = Arc::clone(&provider);
    let old_carol = alice.clone();
    let carol_ctx = context("carol");
    let mut fut_carol =
        Box::pin(async move { p_carol.on_context_changed(&old_carol, &carol_ctx).await });
    assert!(matches!(
        fut_carol.as_mut().poll(&mut poll_cx),
        Poll::Pending
    ));

    // Yield once so owner task drains the 64 stale fillers (all < epoch 67, zero HTTP!).
    tokio::task::yield_now().await;
    for filler in fillers {
        filler.await?;
    }

    // Deliver Carol (epoch 67) FIRST and wait for Carol to commit.
    fut_carol.await?;
    assert_eq!(provider.status(), ProviderStatus::Ready);
    assert_eq!(
        provider.resolve_bool_sync("feature")?.variant.as_deref(),
        Some("carol-v2")
    );

    // Now deliver delayed Bob (epoch 66) strictly AFTER Carol (epoch 67)!
    fut_bob.await?;
    assert_eq!(
        server.bulk_requests().len(),
        2,
        "delayed older Bob (epoch 66) must be ignored without issuing an HTTP fetch"
    );
    assert_eq!(provider.status(), ProviderStatus::Ready);
    let after_bob = provider.resolve_bool_sync("feature")?;
    assert!(!after_bob.value);
    assert_eq!(
        after_bob.variant.as_deref(),
        Some("carol-v2"),
        "delayed older Bob must NEVER overwrite committed Carol"
    );

    // Part B: Delayed `ContextInvalidated` (invalid Bob) arrives strictly AFTER valid `dave`.
    let carol = context("carol");
    let mut fillers_b = Vec::with_capacity(64);
    for i in 0..64 {
        let p = Arc::clone(&provider);
        let old = carol.clone();
        let filler_ctx = context(&format!("filler-b-{i}"));
        let mut fut = Box::pin(async move { p.on_context_changed(&old, &filler_ctx).await });
        assert!(matches!(fut.as_mut().poll(&mut poll_cx), Poll::Pending));
        fillers_b.push(fut);
    }

    let p_inv = Arc::clone(&provider);
    let old_inv = carol.clone();
    let bob_nan = EvaluationContext::new()
        .with_targeting_key("bob")
        .with("score", f64::NAN);
    let mut fut_inv = Box::pin(async move { p_inv.on_context_changed(&old_inv, &bob_nan).await });
    assert!(matches!(fut_inv.as_mut().poll(&mut poll_cx), Poll::Pending));

    let p_dave = Arc::clone(&provider);
    let old_dave = carol.clone();
    let dave_ctx = context("dave");
    let mut fut_dave =
        Box::pin(async move { p_dave.on_context_changed(&old_dave, &dave_ctx).await });
    assert!(matches!(
        fut_dave.as_mut().poll(&mut poll_cx),
        Poll::Pending
    ));

    tokio::task::yield_now().await;
    for filler in fillers_b {
        filler.await?;
    }

    // Deliver valid Dave FIRST and confirm Dave commits.
    fut_dave.await?;
    assert_eq!(provider.status(), ProviderStatus::Ready);
    assert_eq!(
        provider.resolve_bool_sync("feature")?.variant.as_deref(),
        Some("dave-v3")
    );

    // Deliver delayed invalid Bob strictly AFTER Dave -> must return InvalidContext to its
    // caller WITHOUT clearing Dave's snapshot or transitioning provider to Error!
    let inv_err = fut_inv
        .await
        .expect_err("invalid Bob caller must still receive InvalidContext");
    assert_eq!(inv_err.code, EvaluationErrorCode::InvalidContext);
    assert_eq!(
        provider.status(),
        ProviderStatus::Ready,
        "delayed ContextInvalidated must NOT clobber newer committed Dave"
    );
    let after_inv = provider.resolve_bool_sync("feature")?;
    assert!(after_inv.value);
    assert_eq!(after_inv.variant.as_deref(), Some("dave-v3"));
    assert_eq!(server.bulk_requests().len(), 3);

    provider.shutdown().await;
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn fix4_superseded_init_not_ready_defers_set_provider_and_wait_until_catchup()
-> Result<(), Box<dyn std::error::Error>> {
    // Part A: Superseded init(Alice) -> set_context(Bob) where Bob FAILS (503).
    // set_provider_and_wait MUST NOT resolve Ok(()) while NotReady; it MUST wait for
    // Bob's catch-up and return Err!
    let server_fail = LoopbackServer::start().await?;
    let (alice_fail_tx, alice_fail_rx) = oneshot::channel::<()>();
    let (bob_fail_tx, bob_fail_rx) = oneshot::channel::<()>();

    server_fail.enqueue_bulk(MockReply::GatedHttp {
        gate: alice_fail_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("feature", true, "alice-v1"),
            None,
        ),
    });
    server_fail.enqueue_bulk(MockReply::GatedHttp {
        gate: bob_fail_rx,
        status: 503,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: br#"{"errorCode":"GENERAL","errorDetails":"bob failed"}"#.to_vec(),
    });

    let cfg_fail = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server_fail.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(RetryPolicy {
            base_delay: Duration::from_secs(60),
            max_delay: Duration::from_secs(60),
            max_retries: 2,
            jitter_factor: 0.0,
        })
        .build()?;
    let provider_fail = Arc::new(FlagshipClientProvider::new(cfg_fail)?);

    let api_fail = StaticOpenFeature::new();
    api_fail.set_context(context("alice")).await?;

    let api_init = api_fail.clone();
    let prov_init = Arc::clone(&provider_fail);
    let mut set_provider_handle =
        tasks::spawn(async move { api_init.set_provider_and_wait(prov_init).await })?;
    server_fail.wait_for_bulk_requests(1).await?;

    // Supersede with Bob while Alice init is in flight.
    api_fail.set_context(context("bob")).await?;

    // Release Alice's superseded 200 OK -> provider stays NotReady and spawns Bob catch-up!
    let _ = alice_fail_tx.send(());
    server_fail.wait_for_bulk_requests(2).await?;

    // set_provider_and_wait MUST STILL BE PENDING while Bob's catch-up fetch is gated!
    assert!(
        timeout(Duration::from_millis(50), &mut set_provider_handle)
            .await
            .is_err(),
        "set_provider_and_wait MUST NOT resolve Ok(()) while provider is still NotReady awaiting Bob catch-up"
    );

    // Release Bob's 503 -> set_provider_and_wait MUST settle with Err!
    let _ = bob_fail_tx.send(());
    let wait_res = set_provider_handle.await?;
    assert!(
        wait_res.is_err(),
        "set_provider_and_wait must return Err when catch-up for Bob fails"
    );
    assert_eq!(api_fail.client().provider_status(), ProviderStatus::Error);
    api_fail.shutdown().await;

    // Part B: Superseded init(Alice) -> set_context(Bob) where Bob SUCCEEDS (200 OK).
    // set_provider_and_wait stays pending until Bob commits, then returns Ok(()) with Bob ready!
    let server_ok = LoopbackServer::start().await?;
    let (alice_ok_tx, alice_ok_rx) = oneshot::channel::<()>();
    let (bob_ok_tx, bob_ok_rx) = oneshot::channel::<()>();

    server_ok.enqueue_bulk(MockReply::GatedHttp {
        gate: alice_ok_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("feature", true, "alice-v1"),
            None,
        ),
    });
    server_ok.enqueue_bulk(MockReply::GatedHttp {
        gate: bob_ok_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("feature", false, "bob-v2"),
            None,
        ),
    });

    let cfg_ok = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server_ok.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;
    let provider_ok = Arc::new(FlagshipClientProvider::new(cfg_ok)?);

    let api_ok = StaticOpenFeature::new();
    api_ok.set_context(context("alice")).await?;

    let api_init2 = api_ok.clone();
    let prov_init2 = Arc::clone(&provider_ok);
    let mut set_provider_ok_handle =
        tasks::spawn(async move { api_init2.set_provider_and_wait(prov_init2).await })?;
    server_ok.wait_for_bulk_requests(1).await?;

    api_ok.set_context(context("bob")).await?;
    let _ = alice_ok_tx.send(());
    server_ok.wait_for_bulk_requests(2).await?;

    assert!(
        timeout(Duration::from_millis(50), &mut set_provider_ok_handle)
            .await
            .is_err(),
        "set_provider_and_wait must remain pending until Bob catch-up finishes"
    );

    let _ = bob_ok_tx.send(());
    set_provider_ok_handle.await??;

    let client_ok = api_ok.client();
    assert_eq!(client_ok.provider_status(), ProviderStatus::Ready);
    let details = client_ok.bool_details("feature", true);
    assert!(!details.value);
    assert_eq!(details.variant.as_deref(), Some("bob-v2"));
    api_ok.shutdown().await;
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn fix5_retry_after_enforced_across_pause_resume_and_invalid_context()
-> Result<(), Box<dyn std::error::Error>> {
    // Part A: 429 Retry-After: 1s -> pause() -> resume() MUST NOT bypass Retry-After.
    let server_a = LoopbackServer::start().await?;
    server_a.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "v1"), None),
    ));
    server_a.enqueue_bulk(
        MockReply::json(429, b"{\"errorDetails\":\"rate limited\"}".to_vec())
            .with_header("Retry-After", "1"),
    );
    server_a.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V2, &simple_bool_flag("f", false, "v2"), None),
    ));

    let cfg_a = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server_a.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(Some(Duration::from_millis(40)))
        .retry_policy(fast_retry())
        .build()?;
    let provider_a = FlagshipClientProvider::new(cfg_a)?;
    provider_a.initialize(&context("alice")).await?;

    // Wait for poll #1 to hit 429 Retry-After: 1s.
    server_a.wait_for_bulk_requests(2).await?;
    wait_until("provider enters Stale on 429", || {
        provider_a.status() == ProviderStatus::Stale
    })
    .await?;

    // Pause and immediately resume while ~900ms of Retry-After remain.
    provider_a.pause();
    sleep(Duration::from_millis(50)).await;
    provider_a.resume();
    sleep(Duration::from_millis(250)).await;

    assert_eq!(
        server_a.bulk_requests().len(),
        2,
        "429 -> pause() -> resume() MUST NOT bypass remaining Retry-After window"
    );

    // Once the 1s Retry-After window elapses, recovery succeeds automatically.
    server_a.wait_for_bulk_requests(3).await?;
    wait_until("provider recovers to Ready after Retry-After", || {
        provider_a.status() == ProviderStatus::Ready
    })
    .await?;
    assert!(!provider_a.resolve_bool_sync("f")?.value);
    provider_a.shutdown().await;

    // Part B: 429 Retry-After: 1s -> invalid Bob -> valid Bob MUST NOT bypass Retry-After.
    let server_b = LoopbackServer::start().await?;
    server_b.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "alice-v1"), None),
    ));
    server_b.enqueue_bulk(
        MockReply::json(429, b"{\"errorDetails\":\"rate limited\"}".to_vec())
            .with_header("Retry-After", "1"),
    );
    server_b.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V2, &simple_bool_flag("f", false, "bob-v2"), None),
    ));

    let cfg_b = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server_b.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(Some(Duration::from_millis(40)))
        .retry_policy(fast_retry())
        .build()?;
    let provider_b = Arc::new(FlagshipClientProvider::new(cfg_b)?);
    let api_b = StaticOpenFeature::new();
    api_b.set_context(context("alice")).await?;
    api_b.set_provider_and_wait(Arc::clone(&provider_b)).await?;

    // Wait for poll #1 to hit 429 Retry-After: 1s.
    server_b.wait_for_bulk_requests(2).await?;
    wait_until("provider_b enters Stale on 429", || {
        provider_b.status() == ProviderStatus::Stale
    })
    .await?;

    // Apply invalid Bob (clears snapshot, preserves Retry-After timer).
    let bob_nan = EvaluationContext::new()
        .with_targeting_key("bob")
        .with("score", f64::NAN);
    let inv_err = api_b
        .set_context(bob_nan)
        .await
        .expect_err("invalid Bob must fail with InvalidContext");
    assert_eq!(inv_err.code, EvaluationErrorCode::InvalidContext);

    // Apply valid Bob concurrently -> must wait for remaining Retry-After window!
    let api_bob = api_b.clone();
    let bob_handle = tasks::spawn(async move { api_bob.set_context(context("bob")).await })?;
    sleep(Duration::from_millis(250)).await;
    assert_eq!(
        server_b.bulk_requests().len(),
        2,
        "429 -> invalid Bob -> valid Bob MUST NOT bypass active Retry-After window"
    );

    // Once the 1s Retry-After window elapses, valid Bob fetches and commits cleanly.
    bob_handle.await??;
    assert_eq!(server_b.bulk_requests().len(), 3);
    assert_eq!(api_b.client().provider_status(), ProviderStatus::Ready);
    let bob_details = api_b.client().bool_details("f", true);
    assert!(!bob_details.value);
    assert_eq!(bob_details.variant.as_deref(), Some("bob-v2"));
    api_b.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn fix6_noop_remove_domain_context_does_not_clear_always_clear_provider()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("feature", true, "alice-v1"),
            None,
        ),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .reconcile_snapshot_policy(ReconcileSnapshotPolicy::AlwaysClear)
        .retry_policy(fast_retry())
        .build()?;
    let provider = Arc::new(FlagshipClientProvider::new(config)?);

    let api = StaticOpenFeature::new();
    api.set_context(context("alice")).await?;
    api.set_domain_provider_and_wait("billing", Arc::clone(&provider))
        .await?;

    let client = api.named_client("billing");
    assert_eq!(client.provider_status(), ProviderStatus::Ready);
    assert!(client.bool_value("feature", false));
    assert_eq!(server.bulk_requests().len(), 1);

    // Domain "billing" has NO explicit domain context (it already inherits global "alice").
    // No-op remove_domain_context("billing") MUST NOT call notify_context_superseded
    // or wipe the AlwaysClear provider's live snapshot!
    api.remove_domain_context("billing").await?;

    assert_eq!(
        server.bulk_requests().len(),
        1,
        "no-op remove_domain_context must not trigger an HTTP reconciliation"
    );
    assert_eq!(client.provider_status(), ProviderStatus::Ready);
    assert_eq!(provider.status(), ProviderStatus::Ready);
    let details = client.bool_details("feature", false);
    assert!(
        details.value,
        "no-op remove_domain_context must preserve AlwaysClear provider's live snapshot"
    );
    assert_eq!(details.variant.as_deref(), Some("alice-v1"));
    assert_eq!(details.error_code, None);

    api.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn fix7_sf2_paused_reconcile_on_error_binding_emits_live_error_event()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V1, &simple_bool_flag("f", true, "user-a"), None),
    ));
    server.enqueue_bulk(MockReply::json(
        503,
        br#"{"errorCode":"GENERAL","errorDetails":"backend down"}"#.to_vec(),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(RetryPolicy::new(
            5,
            Duration::from_secs(60),
            Duration::from_secs(60),
            0.0,
        ))
        .build()?;
    let provider = Arc::new(FlagshipClientProvider::new(config)?);
    let api = StaticOpenFeature::new();
    api.set_context(context("user-a")).await?;
    api.set_provider_and_wait(Arc::clone(&provider)).await?;
    let client = api.client();

    // Identity clear -> failed fetch -> provider enters Error.
    assert!(api.set_context(context("user-b")).await.is_err());
    assert_eq!(client.provider_status(), ProviderStatus::Error);

    // Pause, then attach LIVE listeners BEFORE set_context(user-c).
    provider.pause();
    let live_events = Arc::new(Mutex::new(Vec::<ProviderEvent>::new()));
    let live_rec = Arc::clone(&live_events);
    let _sub_rec = api.on(ProviderEvent::Reconciling, move |d| {
        if d.provider_name.as_ref() == CLIENT_PROVIDER_NAME {
            live_rec
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(ProviderEvent::Reconciling);
        }
    });
    let live_err = Arc::clone(&live_events);
    let _sub_err = api.on(ProviderEvent::Error, move |d| {
        if d.provider_name.as_ref() == CLIENT_PROVIDER_NAME {
            live_err
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(ProviderEvent::Error);
        }
    });
    // Clear the initial sticky Error replay from subscribing while already Error.
    live_events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();

    // Trigger paused reconciliation -> live listener MUST see Reconciling followed by Error
    // (never stranded in Reconciling)!
    api.set_context(context("user-c")).await?;
    assert_eq!(client.provider_status(), ProviderStatus::Error);
    let observed = live_events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(
        observed,
        vec![ProviderEvent::Reconciling, ProviderEvent::Error],
        "paused reconciliation settling on Error must emit live ProviderEvent::Error after Reconciling"
    );

    api.shutdown().await;
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn fix6_coalesced_set_then_remove_domain_context_reconciles_always_clear_provider()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("feature", true, "alice-v1"),
            None,
        ),
    ));
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("feature", true, "alice-v2"),
            None,
        ),
    ));

    let billing_config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .reconcile_snapshot_policy(ReconcileSnapshotPolicy::AlwaysClear)
        .retry_policy(fast_retry())
        .build()?;
    let billing_provider = Arc::new(FlagshipClientProvider::new(billing_config)?);

    let (other_entered_tx, other_entered_rx) = oneshot::channel::<()>();
    let (other_release_tx, other_release_rx) = oneshot::channel::<()>();
    let other_entered = Arc::new(Mutex::new(Some(other_entered_tx)));
    let other_release = Arc::new(Mutex::new(Some(other_release_rx)));
    let other_provider = Arc::new(
        InMemoryProvider::new([("other-flag", InMemoryFlag::bool_flag(true))])
            .with_on_context_changed(move |_old, _new| {
                let entered = Arc::clone(&other_entered);
                let release = Arc::clone(&other_release);
                async move {
                    let tx = entered
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take();
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                    }
                    let rx = release
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take();
                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                    Ok(())
                }
            }),
    );

    let api = StaticOpenFeature::new();
    api.set_context(context("alice")).await?;
    api.set_domain_provider_and_wait("other", other_provider)
        .await?;
    api.set_domain_provider_and_wait("billing", Arc::clone(&billing_provider))
        .await?;

    let billing_client = api.named_client("billing");
    assert_eq!(billing_client.provider_status(), ProviderStatus::Ready);
    assert_eq!(
        billing_client
            .bool_details("feature", false)
            .variant
            .as_deref(),
        Some("alice-v1")
    );
    assert_eq!(server.bulk_requests().len(), 1);

    // Block an unrelated reconciliation on domain "other".
    let api_other = api.clone();
    let other_handle = tasks::spawn(async move {
        api_other
            .set_domain_context("other", context("other-x"))
            .await
    })?;
    other_entered_rx.await?;

    // While "other" is blocked, queue set_domain_context("billing", bob) which
    // synchronously clears the AlwaysClear provider's snapshot via notify_context_superseded.
    let api_set = api.clone();
    let mut set_billing_handle =
        tasks::spawn(async move { api_set.set_domain_context("billing", context("bob")).await })?;
    wait_until(
        "billing snapshot cleared by set_domain_context(bob)",
        || {
            billing_client
                .bool_details("feature", false)
                .variant
                .is_none()
        },
    )
    .await?;
    assert!(
        timeout(Duration::from_millis(20), &mut set_billing_handle)
            .await
            .is_err(),
        "set_domain_context(billing, bob) must wait while unrelated reconciliation is blocked"
    );

    // Coalesce remove_domain_context("billing") before "other" finishes, reverting
    // the pending batch entry back to None (effective context returns to global "alice").
    let api_remove = api.clone();
    let mut remove_billing_handle =
        tasks::spawn(async move { api_remove.remove_domain_context("billing").await })?;
    assert!(
        timeout(Duration::from_millis(20), &mut remove_billing_handle)
            .await
            .is_err(),
        "remove_domain_context(billing) must coalesce into RunningDirty while blocked"
    );

    // Release the unrelated reconciliation and wait for all queued operations to settle.
    let _ = other_release_tx.send(());
    other_handle.await??;
    set_billing_handle.await??;
    remove_billing_handle.await??;

    // Billing provider MUST have reconciled against its effective context ("alice")
    // and MUST NEVER be left Ready with an empty snapshot!
    let requests = server.bulk_requests();
    assert_eq!(
        requests.len(),
        2,
        "coalesced set_domain_context + remove_domain_context after snapshot clear must reconcile"
    );
    let second_req = requests
        .get(1)
        .ok_or("expected second bulk request for billing reconciliation")?;
    let second_body: serde_json::Value = serde_json::from_slice(&second_req.body)?;
    assert_eq!(
        second_body
            .get("context")
            .and_then(|c| c.get("targetingKey"))
            .and_then(serde_json::Value::as_str),
        Some("alice"),
        "reconciliation must fetch the effective global context alice"
    );

    assert_eq!(billing_client.provider_status(), ProviderStatus::Ready);
    assert_eq!(billing_provider.status(), ProviderStatus::Ready);
    let details = billing_client.bool_details("feature", false);
    assert!(
        details.value,
        "AlwaysClear provider must have a live populated snapshot after coalesced set+remove"
    );
    assert_eq!(details.variant.as_deref(), Some("alice-v2"));
    assert_eq!(details.error_code, None);

    api.shutdown().await;
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn fix4_deferred_init_waiter_isolated_from_unrelated_domain_error()
-> Result<(), Box<dyn std::error::Error>> {
    // Part A: Same catch-up batch — default binding init(Alice) superseded by Bob,
    // while an unrelated domain binding ("unrelated") transitions Ready mid-catch-up
    // and fails inside the SAME catch-up batch. Default's set_provider_and_wait MUST
    // resolve Ok(()) with Bob ready (never inheriting the unrelated domain's error).
    let server_a = LoopbackServer::start().await?;
    let (alice_a_tx, alice_a_rx) = oneshot::channel::<()>();
    let (bob_a_tx, bob_a_rx) = oneshot::channel::<()>();

    server_a.enqueue_bulk(MockReply::GatedHttp {
        gate: alice_a_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("feature", true, "alice-v1"),
            None,
        ),
    });
    server_a.enqueue_bulk(MockReply::GatedHttp {
        gate: bob_a_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("feature", false, "bob-v2"),
            None,
        ),
    });

    let cfg_a = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server_a.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;
    let default_provider_a = Arc::new(FlagshipClientProvider::new(cfg_a)?);

    let unrelated_a = Arc::new(
        InMemoryProvider::new([("dom-flag", InMemoryFlag::bool_flag(true))])
            .with_initial_status(ProviderStatus::NotReady)
            .with_on_context_changed(|_old, _new| async {
                Err(EvaluationError::general("unrelated domain catch-up failed"))
            }),
    );

    let api_a = StaticOpenFeature::new();
    api_a.set_context(context("alice")).await?;
    api_a
        .set_domain_provider_and_wait("unrelated", Arc::clone(&unrelated_a))
        .await?;

    let api_init_a = api_a.clone();
    let prov_init_a = Arc::clone(&default_provider_a);
    let mut set_provider_a_handle =
        tasks::spawn(async move { api_init_a.set_provider_and_wait(prov_init_a).await })?;
    server_a.wait_for_bulk_requests(1).await?;

    // Supersede both bindings with Bob while default's Alice init is in flight
    // and unrelated is still NotReady.
    api_a.set_context(context("bob")).await?;

    // Release Alice's superseded 200 OK -> default spawns catch-up driver for Bob
    // with its deferred init waiter attached to default's binding.
    let _ = alice_a_tx.send(());
    server_a.wait_for_bulk_requests(2).await?;

    // Make unrelated eligible while the catch-up session is actively running Bob so
    // it runs and fails inside the exact same catch-up batch via NeedCatchUp.
    unrelated_a.set_status(ProviderStatus::Ready, None, None);

    assert!(
        timeout(Duration::from_millis(50), &mut set_provider_a_handle)
            .await
            .is_err(),
        "set_provider_and_wait must remain pending until Bob catch-up finishes"
    );

    // Release Bob's 200 OK -> default succeeds, unrelated fails in the same batch.
    let _ = bob_a_tx.send(());
    set_provider_a_handle.await??;

    let default_client_a = api_a.client();
    assert_eq!(default_client_a.provider_status(), ProviderStatus::Ready);
    let bob_details_a = default_client_a.bool_details("feature", true);
    assert!(!bob_details_a.value);
    assert_eq!(bob_details_a.variant.as_deref(), Some("bob-v2"));
    assert_eq!(bob_details_a.error_code, None);
    assert_eq!(
        api_a.named_client("unrelated").provider_status(),
        ProviderStatus::Error,
        "unrelated domain must have actually failed in the same catch-up batch"
    );
    api_a.shutdown().await;

    // Part B: Coalesced RunningDirty batch — while default's Bob catch-up is active,
    // an unrelated domain context update fails in the coalesced batch. The unrelated
    // caller observes Err, while default's deferred set_provider_and_wait resolves Ok(()).
    let server_b = LoopbackServer::start().await?;
    let (alice_b_tx, alice_b_rx) = oneshot::channel::<()>();
    let (bob_b_tx, bob_b_rx) = oneshot::channel::<()>();

    server_b.enqueue_bulk(MockReply::GatedHttp {
        gate: alice_b_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("feature", true, "alice-v1"),
            None,
        ),
    });
    server_b.enqueue_bulk(MockReply::GatedHttp {
        gate: bob_b_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("feature", false, "bob-v2"),
            None,
        ),
    });

    let cfg_b = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server_b.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;
    let default_provider_b = Arc::new(FlagshipClientProvider::new(cfg_b)?);

    let fail_next = Arc::new(AtomicUsize::new(0));
    let fail_next_cb = Arc::clone(&fail_next);
    let unrelated_b = Arc::new(
        InMemoryProvider::new([("dom-flag", InMemoryFlag::bool_flag(true))])
            .with_on_context_changed(move |_old, _new| {
                let should_fail = fail_next_cb.load(Ordering::SeqCst) > 0;
                async move {
                    if should_fail {
                        Err(EvaluationError::general("coalesced domain update failed"))
                    } else {
                        Ok(())
                    }
                }
            }),
    );

    let api_b = StaticOpenFeature::new();
    api_b.set_context(context("alice")).await?;
    api_b
        .set_domain_provider_and_wait("unrelated", unrelated_b)
        .await?;
    api_b
        .set_domain_context("unrelated", context("unrelated-init"))
        .await?;
    fail_next.store(1, Ordering::SeqCst);

    let api_init_b = api_b.clone();
    let prov_init_b = Arc::clone(&default_provider_b);
    let mut set_provider_b_handle =
        tasks::spawn(async move { api_init_b.set_provider_and_wait(prov_init_b).await })?;
    server_b.wait_for_bulk_requests(1).await?;

    api_b.set_context(context("bob")).await?;
    let _ = alice_b_tx.send(());
    server_b.wait_for_bulk_requests(2).await?;

    // Coalesce a failing unrelated domain update into the active catch-up session.
    let api_dom_b = api_b.clone();
    let mut dom_update_handle = tasks::spawn(async move {
        api_dom_b
            .set_domain_context("unrelated", context("unrelated-fail"))
            .await
    })?;
    assert!(
        timeout(Duration::from_millis(20), &mut dom_update_handle)
            .await
            .is_err(),
        "unrelated domain update must coalesce into active catch-up session"
    );
    assert!(
        timeout(Duration::from_millis(20), &mut set_provider_b_handle)
            .await
            .is_err(),
        "set_provider_and_wait must remain pending until Bob catch-up finishes"
    );

    let _ = bob_b_tx.send(());
    let dom_res = dom_update_handle.await?;
    assert!(
        dom_res.is_err(),
        "unrelated domain caller must observe its own reconciliation error"
    );
    set_provider_b_handle.await??;

    let default_client_b = api_b.client();
    assert_eq!(default_client_b.provider_status(), ProviderStatus::Ready);
    let bob_details_b = default_client_b.bool_details("feature", true);
    assert!(!bob_details_b.value);
    assert_eq!(bob_details_b.variant.as_deref(), Some("bob-v2"));
    assert_eq!(bob_details_b.error_code, None);
    assert_eq!(
        api_b.named_client("unrelated").provider_status(),
        ProviderStatus::Error
    );

    api_b.shutdown().await;
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn fix6_blocked_global_pass_coalesced_domain_set_remove_reconciles_always_clear_provider()
-> Result<(), Box<dyn std::error::Error>> {
    let default_server = LoopbackServer::start().await?;
    let billing_server = LoopbackServer::start().await?;

    let (default_carol_tx, default_carol_rx) = oneshot::channel::<()>();
    default_server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("feature", true, "default-alice"),
            None,
        ),
    ));
    default_server.enqueue_bulk(MockReply::GatedHttp {
        gate: default_carol_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("feature", false, "default-carol"),
            None,
        ),
    });

    billing_server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("feature", true, "billing-alice"),
            None,
        ),
    ));
    billing_server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("feature", false, "billing-carol"),
            None,
        ),
    ));

    let default_config = FlagshipClientConfig::builder("acct-1", "app-default")
        .api_token(CANARY_TOKEN)
        .base_url(default_server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;
    let default_provider = Arc::new(FlagshipClientProvider::new(default_config)?);

    let billing_config = FlagshipClientConfig::builder("acct-1", "app-billing")
        .api_token(CANARY_TOKEN)
        .base_url(billing_server.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .reconcile_snapshot_policy(ReconcileSnapshotPolicy::AlwaysClear)
        .retry_policy(fast_retry())
        .build()?;
    let billing_provider = Arc::new(FlagshipClientProvider::new(billing_config)?);

    let api = StaticOpenFeature::new();
    api.set_context(context("alice")).await?;
    api.set_provider_and_wait(Arc::clone(&default_provider))
        .await?;
    api.set_domain_provider_and_wait("billing", Arc::clone(&billing_provider))
        .await?;

    let default_client = api.client();
    let billing_client = api.named_client("billing");
    assert_eq!(default_client.provider_status(), ProviderStatus::Ready);
    assert_eq!(billing_client.provider_status(), ProviderStatus::Ready);
    assert_eq!(
        default_client
            .bool_details("feature", false)
            .variant
            .as_deref(),
        Some("default-alice")
    );
    assert_eq!(
        billing_client
            .bool_details("feature", false)
            .variant
            .as_deref(),
        Some("billing-alice")
    );
    assert_eq!(default_server.bulk_requests().len(), 1);
    assert_eq!(billing_server.bulk_requests().len(), 1);

    // Start global set_context(carol): synchronously clears billing's AlwaysClear
    // snapshot, then blocks on default provider's gated Carol fetch before billing runs.
    let api_carol = api.clone();
    let mut global_carol_handle =
        tasks::spawn(async move { api_carol.set_context(context("carol")).await })?;
    default_server.wait_for_bulk_requests(2).await?;
    wait_until(
        "billing snapshot cleared by global set_context(carol)",
        || {
            billing_client
                .bool_details("feature", false)
                .variant
                .is_none()
        },
    )
    .await?;
    assert_eq!(
        billing_server.bulk_requests().len(),
        1,
        "billing must not have fetched yet while default provider is blocked"
    );
    assert!(
        timeout(Duration::from_millis(20), &mut global_carol_handle)
            .await
            .is_err(),
        "global set_context(carol) must wait while default provider fetch is gated"
    );

    // While default is blocked, queue set_domain_context("billing", bob) followed
    // by remove_domain_context("billing"). Neither notification clears a snapshot
    // (already empty from the global Carol pass), so the clear obligation must
    // persist across the pass boundary even when billing's superseded Carol pass
    // returns Ok(()) without fetching.
    let api_set = api.clone();
    let mut set_billing_handle =
        tasks::spawn(async move { api_set.set_domain_context("billing", context("bob")).await })?;
    assert!(
        timeout(Duration::from_millis(20), &mut set_billing_handle)
            .await
            .is_err(),
        "set_domain_context(billing, bob) must wait while global Carol pass is blocked"
    );

    let api_remove = api.clone();
    let mut remove_billing_handle =
        tasks::spawn(async move { api_remove.remove_domain_context("billing").await })?;
    assert!(
        timeout(Duration::from_millis(20), &mut remove_billing_handle)
            .await
            .is_err(),
        "remove_domain_context(billing) must coalesce into RunningDirty while blocked"
    );

    // Release default provider's Carol fetch and await all three callers.
    let _ = default_carol_tx.send(());
    global_carol_handle.await??;
    set_billing_handle.await??;
    remove_billing_handle.await??;

    // Billing MUST have reconciled against Carol (never left Ready with an empty snapshot).
    let billing_requests = billing_server.bulk_requests();
    assert_eq!(
        billing_requests.len(),
        2,
        "billing must fetch Carol in the pending pass after its superseded pass returned early"
    );
    let billing_carol_req = billing_requests
        .get(1)
        .ok_or("expected second bulk request for billing Carol reconciliation")?;
    let billing_carol_body: serde_json::Value = serde_json::from_slice(&billing_carol_req.body)?;
    assert_eq!(
        billing_carol_body
            .get("context")
            .and_then(|c| c.get("targetingKey"))
            .and_then(serde_json::Value::as_str),
        Some("carol"),
        "billing pending reconciliation must fetch global context carol"
    );

    assert_eq!(default_client.provider_status(), ProviderStatus::Ready);
    assert_eq!(default_provider.status(), ProviderStatus::Ready);
    let default_details = default_client.bool_details("feature", true);
    assert!(!default_details.value);
    assert_eq!(default_details.variant.as_deref(), Some("default-carol"));
    assert_eq!(default_details.error_code, None);

    assert_eq!(billing_client.provider_status(), ProviderStatus::Ready);
    assert_eq!(billing_provider.status(), ProviderStatus::Ready);
    let billing_details = billing_client.bool_details("feature", true);
    assert!(
        !billing_details.value,
        "billing must evaluate Carol's populated snapshot rather than falling back to default"
    );
    assert_eq!(billing_details.variant.as_deref(), Some("billing-carol"));
    assert_eq!(billing_details.error_code, None);

    api.shutdown().await;
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_to_b_to_a_epoch_guard_rejects_stale_in_flight_200_and_304()
-> Result<(), Box<dyn std::error::Error>> {
    // Part A: A -> B -> A switch while an epoch-1 `200 OK` fetch for Alice is
    // still in flight MUST reject the stale epoch-1 `200` even though the final
    // target context is again identical to Alice.
    let server_200 = LoopbackServer::start().await?;
    let (alice1_gate_tx, alice1_gate_rx) = oneshot::channel::<()>();

    server_200.enqueue_bulk(MockReply::GatedHttp {
        gate: alice1_gate_rx,
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("feature", true, "alice-stale-v1"),
            None,
        ),
    });
    server_200.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("feature", false, "alice-fresh-v2"),
            None,
        ),
    ));

    let cfg_200 = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server_200.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(None)
        .retry_policy(fast_retry())
        .build()?;
    let provider_200 = Arc::new(FlagshipClientProvider::new(cfg_200)?);

    let api_200 = StaticOpenFeature::new();
    api_200.set_context(context("alice")).await?;
    let client_200 = api_200.client();

    let observed_200 = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let obs_200_ready = Arc::clone(&observed_200);
    let c_200_ready = client_200.clone();
    let _sub_200_ready = api_200.on(ProviderEvent::Ready, move |d| {
        if d.provider_name.as_ref() == CLIENT_PROVIDER_NAME {
            let var = c_200_ready
                .bool_details("feature", false)
                .variant
                .map(|v| v.to_string());
            obs_200_ready
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(var);
        }
    });

    // Start async bootstrap for epoch-1 Alice and wait until HTTP request #1 is in flight.
    api_200.set_provider(Arc::clone(&provider_200));
    server_200.wait_for_bulk_requests(1).await?;

    // Switch Alice -> Bob -> Alice BEFORE releasing epoch-1's 200 OK.
    api_200.set_context(context("bob")).await?;
    api_200.set_context(context("alice")).await?;

    // Release stale epoch-1 200 OK: MUST be rejected by `target_epoch < required_context_epoch`.
    let _ = alice1_gate_tx.send(());

    wait_until(
        "fresh epoch-3 Alice loads after A->B->A 200 rejection",
        || {
            client_200.provider_status() == ProviderStatus::Ready
                && client_200.bool_details("feature", true).variant.as_deref()
                    == Some("alice-fresh-v2")
        },
    )
    .await?;

    let seen_200 = observed_200
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(
        !seen_200
            .iter()
            .any(|v| v.as_deref() == Some("alice-stale-v1")),
        "A->B->A must reject stale in-flight epoch-1 200 OK: {seen_200:?}"
    );
    assert_eq!(server_200.bulk_requests().len(), 2);
    assert!(!client_200.bool_value("feature", true));
    api_200.shutdown().await;

    // Part B: A -> B -> A switch while an epoch-1 conditional `304 Not Modified`
    // poll for Alice is in flight MUST reject the stale epoch-1 `304` and never
    // resurrect Alice's cleared v1 snapshot.
    let server_304 = LoopbackServer::start().await?;
    let (not_mod_gate_tx, not_mod_gate_rx) = oneshot::channel::<()>();

    server_304.enqueue_bulk(
        MockReply::json(
            200,
            bulk_payload_json(
                VERSION_V1,
                &simple_bool_flag("feature", true, "alice-v1"),
                None,
            ),
        )
        .with_header("ETag", "\"etag-alice-v1\""),
    );
    server_304.enqueue_bulk(MockReply::GatedHttp {
        gate: not_mod_gate_rx,
        status: 304,
        headers: vec![("ETag".to_owned(), "\"etag-alice-v1\"".to_owned())],
        body: Vec::new(),
    });
    server_304.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V2,
            &simple_bool_flag("feature", false, "alice-fresh-v2"),
            None,
        ),
    ));
    server_304.enqueue_bulk(MockReply::Http {
        status: 304,
        headers: Vec::new(),
        body: Vec::new(),
    });

    let cfg_304 = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server_304.base_url())
        .allow_insecure_http(true)
        .enable_sse(false)
        .poll_interval(Some(Duration::from_millis(40)))
        .retry_policy(fast_retry())
        .build()?;
    let provider_304 = Arc::new(FlagshipClientProvider::new(cfg_304)?);

    let (other_entered_tx, other_entered_rx) = oneshot::channel::<()>();
    let (other_release_tx, other_release_rx) = oneshot::channel::<()>();
    let other_entered = Arc::new(Mutex::new(Some(other_entered_tx)));
    let other_release = Arc::new(Mutex::new(Some(other_release_rx)));
    let other_provider = Arc::new(
        InMemoryProvider::new([("other-flag", InMemoryFlag::bool_flag(true))])
            .with_on_context_changed(move |_old, _new| {
                let entered = Arc::clone(&other_entered);
                let release = Arc::clone(&other_release);
                async move {
                    let tx = entered
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take();
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                    }
                    let rx = release
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take();
                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                    Ok(())
                }
            }),
    );

    let api_304 = StaticOpenFeature::new();
    api_304.set_context(context("alice")).await?;
    api_304
        .set_domain_provider_and_wait("other", other_provider)
        .await?;
    api_304
        .set_provider_and_wait(Arc::clone(&provider_304))
        .await?;
    let client_304 = api_304.client();
    assert!(client_304.bool_value("feature", false));

    // Wait for epoch-1 conditional poll #2 (`If-None-Match: "etag-alice-v1"`) to block on gate.
    server_304.wait_for_bulk_requests(2).await?;
    assert_eq!(
        server_304.bulk_requests()[1].header("if-none-match"),
        Some("\"etag-alice-v1\"")
    );

    // Block an unrelated domain reconciliation so A -> B -> A updates `required_context_epoch`
    // and clears the snapshot BEFORE `OwnerCommand::ContextChanged` reaches the owner loop.
    let api_other = api_304.clone();
    let other_handle = tasks::spawn(async move {
        api_other
            .set_domain_context("other", context("other-x"))
            .await
    })?;
    other_entered_rx.await?;

    let api_bob = api_304.clone();
    let bob_handle = tasks::spawn(async move { api_bob.set_context(context("bob")).await })?;
    wait_until(
        "Bob clears Alice snapshot while 304 poll is in flight",
        || {
            client_304.bool_details("feature", false).error_code
                == Some(EvaluationErrorCode::ProviderNotReady)
        },
    )
    .await?;

    let api_alice = api_304.clone();
    let alice_handle = tasks::spawn(async move { api_alice.set_context(context("alice")).await })?;
    sleep(Duration::from_millis(25)).await;

    // Release epoch-1 304 Not Modified while `latest_target_context` is again Alice
    // (`is_current_context == true`, `target_epoch (1) < required_context_epoch`).
    // MUST be rejected without resurrecting Alice's cleared v1 snapshot!
    let _ = not_mod_gate_tx.send(());
    wait_until("superseded epoch-1 304 fetch task finishes", || {
        provider_304.active_task_count() == 1
    })
    .await?;
    sleep(Duration::from_millis(25)).await;

    let after_stale_304 = client_304.bool_details("feature", false);
    assert_eq!(
        after_stale_304.error_code,
        Some(EvaluationErrorCode::ProviderNotReady),
        "stale epoch-1 304 must NOT resurrect cleared alice-v1 snapshot"
    );
    assert_ne!(after_stale_304.variant.as_deref(), Some("alice-v1"));
    assert_eq!(server_304.bulk_requests().len(), 2);

    // Release unrelated domain reconciliation; provider reconciles fresh epoch-3 Alice.
    let _ = other_release_tx.send(());
    other_handle.await??;
    bob_handle.await??;
    alice_handle.await??;

    let reqs_304 = server_304.bulk_requests();
    assert!(
        reqs_304.len() >= 3,
        "expected fresh unconditional Alice fetch after stale 304 rejection"
    );
    assert_eq!(
        reqs_304[2].header("if-none-match"),
        None,
        "fresh Alice fetch after A->B->A clear must not carry stale If-None-Match"
    );
    assert_eq!(client_304.provider_status(), ProviderStatus::Ready);
    let final_304 = client_304.bool_details("feature", true);
    assert!(!final_304.value);
    assert_eq!(final_304.variant.as_deref(), Some("alice-fresh-v2"));
    assert_eq!(final_304.error_code, None);

    api_304.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn sse_reader_does_not_panic_on_duration_max_inactivity_timeout()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LoopbackServer::start().await?;
    let sse_url = server.sse_url();
    let tk1 = make_ticket("ticket-dmax-1-");

    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(
            VERSION_V1,
            &simple_bool_flag("f", true, "v1"),
            Some((&sse_url, &tk1, None)),
        ),
    ));
    let (sse_reply, sse_rx) = MockReply::sse_live();
    server.enqueue_sse(sse_reply);
    server.enqueue_bulk(MockReply::json(
        200,
        bulk_payload_json(VERSION_V2, &simple_bool_flag("f", false, "v2"), None),
    ));

    let config = FlagshipClientConfig::builder("acct-1", "app-1")
        .api_token(CANARY_TOKEN)
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(None)
        .sse_inactivity_timeout_fallback(Duration::MAX)
        .retry_policy(fast_retry())
        .build()?;
    let provider = FlagshipClientProvider::new(config)?;
    provider.initialize(&context("alice")).await?;

    let sse = timeout(Duration::from_secs(5), sse_rx)
        .await
        .map_err(|_| "SSE connect timed out")??;
    // Send a live SSE frame so both initial deadline computation and activity reset execute.
    sse.send_refetch(VERSION_V2)?;
    server.wait_for_bulk_requests(2).await?;
    wait_until(
        "SSE update applied under Duration::MAX inactivity timeout",
        || {
            provider
                .resolve_bool_sync("f")
                .is_ok_and(|d| !d.value && d.variant.as_deref() == Some("v2"))
        },
    )
    .await?;

    provider.shutdown().await;
    Ok(())
}
