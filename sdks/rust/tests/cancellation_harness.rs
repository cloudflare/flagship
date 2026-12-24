#![forbid(unsafe_code)]
//! Milestone 6 Cancellation-Safety Harness (`PollNAndDrop` sweep tests).
//!
//! Systematically polls every major async SDK entrypoint `0..=N` times and drops
//! the future mid-flight before completion, asserting that background state
//! machines never wedge, supervised shutdown still drains, subsequent operations
//! succeed cleanly, no duplicate owner tasks spawn, and zero background tasks leak.

use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use cloudflare_flagship::openfeature::{
    EvaluationContext, InMemoryFlag, InMemoryProvider, OpenFeature, ProviderStatus,
    StaticOpenFeature, context,
};
use cloudflare_flagship::proto::RetryPolicy;
use cloudflare_flagship::providers::{
    FlagshipClientConfig, FlagshipClientProvider, FlagshipServerConfig, FlagshipServerProvider,
    ServerEvaluationMode,
};
use cloudflare_flagship::runtime::clock::{sleep, timeout};
use cloudflare_flagship::runtime::tasks;
use http::StatusCode;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

const VERSION_V1: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const VERSION_V2: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

// ============================================================================
// 100%-Safe Poll-N-Times-Then-Drop Future Wrapper & Sweep Coverage Tracker
// ============================================================================

/// Wraps an arbitrary future, polling it at most `max_polls` times and dropping
/// it immediately if it has not yet completed.
///
/// Resolves to `Some(output)` when the inner future completed within `max_polls`
/// polls, or `None` when it was cancelled (dropped) mid-flight. Returning the
/// actual `F::Output` ensures every sweep validates completed `Result`s instead
/// of silently treating `Poll::Ready(Err(_))` as a successful completion.
struct PollNAndDrop<F> {
    future: Option<Pin<Box<F>>>,
    remaining_polls: usize,
}

impl<F> PollNAndDrop<F> {
    fn new(max_polls: usize, future: F) -> Self {
        Self {
            future: Some(Box::pin(future)),
            remaining_polls: max_polls,
        }
    }
}

impl<F: Future> Future for PollNAndDrop<F> {
    type Output = Option<F::Output>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.remaining_polls == 0 {
            drop(self.future.take());
            return Poll::Ready(None);
        }

        self.remaining_polls -= 1;
        let Some(fut) = self.future.as_mut() else {
            return Poll::Ready(None);
        };

        match fut.as_mut().poll(cx) {
            Poll::Ready(out) => {
                drop(self.future.take());
                Poll::Ready(Some(out))
            }
            Poll::Pending => {
                if self.remaining_polls == 0 {
                    drop(self.future.take());
                    Poll::Ready(None)
                } else {
                    Poll::Pending
                }
            }
        }
    }
}

/// Tracks that a `PollNAndDrop` sweep genuinely exercised BOTH post-poll
/// cancellation (`polls >= 1 && !completed`) and natural completion (`completed`).
#[derive(Default)]
struct SweepCoverage {
    saw_post_poll_cancelled: bool,
    saw_completed: bool,
}

impl SweepCoverage {
    fn record(&mut self, polls: usize, completed: bool) {
        if polls == 0 {
            assert!(!completed, "0 polls must never complete");
        } else if completed {
            self.saw_completed = true;
        } else {
            self.saw_post_poll_cancelled = true;
        }
    }

    fn check_both(&self, label: &str) -> Result<(), String> {
        if !self.saw_post_poll_cancelled {
            return Err(format!(
                "{label}: sweep did not exercise post-poll cancellation (n >= 1 && !completed)"
            ));
        }
        if !self.saw_completed {
            return Err(format!("{label}: sweep did not reach natural completion"));
        }
        Ok(())
    }

    fn assert_both(&self, label: &str) {
        assert!(
            self.saw_post_poll_cancelled,
            "{label}: sweep did not exercise post-poll cancellation (n >= 1 && !completed)"
        );
        assert!(
            self.saw_completed,
            "{label}: sweep did not reach natural completion"
        );
    }
}

async fn poll_n_and_drop<F: Future>(
    max_polls: usize,
    future: F,
) -> Result<Option<F::Output>, &'static str> {
    timeout(Duration::from_secs(5), PollNAndDrop::new(max_polls, future))
        .await
        .map_err(|_| "PollNAndDrop future timed out")
}

async fn wait_until_within<F>(
    budget: Duration,
    desc: &'static str,
    mut predicate: F,
) -> Result<(), &'static str>
where
    F: FnMut() -> bool,
{
    timeout(budget, async {
        loop {
            if predicate() {
                return;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| desc)
}

async fn wait_until<F>(desc: &'static str, predicate: F) -> Result<(), &'static str>
where
    F: FnMut() -> bool,
{
    wait_until_within(Duration::from_secs(5), desc, predicate).await
}

const fn fast_retry() -> RetryPolicy {
    RetryPolicy {
        base_delay: Duration::from_millis(10),
        max_delay: Duration::from_millis(30),
        max_retries: 3,
        jitter_factor: 0.0,
    }
}

fn make_ticket(seq: usize) -> String {
    let mut ticket = format!("cancel_ticket_{seq:04}_");
    while ticket.len() < 43 {
        ticket.push('x');
    }
    ticket.truncate(43);
    ticket
}

// ============================================================================
// Dynamic Loopback HTTP + SSE Server for Cancellation Sweeps
// ============================================================================

struct SseConnection {
    _tx: mpsc::UnboundedSender<Vec<u8>>,
}

struct LoopbackCounters {
    sse_connects: AtomicUsize,
    definitions_requests: AtomicUsize,
    ofrep_bulk_requests: AtomicUsize,
    ticket_seq: AtomicUsize,
}

impl LoopbackCounters {
    const fn new() -> Self {
        Self {
            sse_connects: AtomicUsize::new(0),
            definitions_requests: AtomicUsize::new(0),
            ofrep_bulk_requests: AtomicUsize::new(0),
            ticket_seq: AtomicUsize::new(0),
        }
    }
}

struct DynamicLoopbackServer {
    base_url: String,
    shutdown: Option<oneshot::Sender<()>>,
    counters: Arc<LoopbackCounters>,
    _sse_rx: Arc<Mutex<Vec<SseConnection>>>,
}

impl DynamicLoopbackServer {
    async fn start(response_delay: Duration) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|err| format!("bind loopback listener: {err}"))?;
        let addr = listener
            .local_addr()
            .map_err(|err| format!("listener local addr: {err}"))?;
        let base_url = format!("http://{addr}");
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let counters = Arc::new(LoopbackCounters::new());
        let sse_conns = Arc::new(Mutex::new(Vec::new()));

        let base_clone = base_url.clone();
        let counters_clone = Arc::clone(&counters);
        let sse_conns_clone = Arc::clone(&sse_conns);

        let _accept = tasks::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    biased;
                    _ = &mut shutdown_rx => break,
                    res = listener.accept() => res,
                };
                let Ok((stream, _)) = accepted else {
                    break;
                };
                let base = base_clone.clone();
                let counters = Arc::clone(&counters_clone);
                let conns = Arc::clone(&sse_conns_clone);
                if tasks::spawn(async move {
                    serve_connection(stream, &base, response_delay, counters, conns).await;
                })
                .is_err()
                {
                    break;
                }
            }
        })
        .map_err(|err| format!("spawn loopback accept task: {err}"))?;

        Ok(Self {
            base_url,
            shutdown: Some(shutdown_tx),
            counters,
            _sse_rx: sse_conns,
        })
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }

    fn sse_connect_count(&self) -> usize {
        self.counters.sse_connects.load(Ordering::Acquire)
    }

    fn definitions_request_count(&self) -> usize {
        self.counters.definitions_requests.load(Ordering::Acquire)
    }

    fn ofrep_bulk_request_count(&self) -> usize {
        self.counters.ofrep_bulk_requests.load(Ordering::Acquire)
    }
}

impl Drop for DynamicLoopbackServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

struct ParsedRequest {
    target: String,
    body: Vec<u8>,
}

async fn serve_sse_stream(
    stream: TcpStream,
    sse_connects: &AtomicUsize,
    sse_conns: &Mutex<Vec<SseConnection>>,
) {
    sse_connects.fetch_add(1, Ordering::AcqRel);
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    if tcp_write_all(&stream, head.as_bytes()).await.is_err() {
        return;
    }
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    sse_conns
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(SseConnection { _tx: tx });
    let mut buf = [0_u8; 64];
    loop {
        tokio::select! {
            maybe_msg = rx.recv() => {
                let Some(bytes) = maybe_msg else {
                    break;
                };
                let header = format!("{:x}\r\n", bytes.len());
                if tcp_write_all(&stream, header.as_bytes()).await.is_err()
                    || tcp_write_all(&stream, &bytes).await.is_err()
                    || tcp_write_all(&stream, b"\r\n").await.is_err()
                {
                    break;
                }
            }
            read_res = tcp_read(&stream, &mut buf) => {
                if !matches!(read_res, Ok(n) if n > 0) {
                    break;
                }
            }
        }
    }
}

async fn serve_ofrep_bulk(
    stream: &TcpStream,
    req_body: &[u8],
    base_url: &str,
    ticket_seq: &AtomicUsize,
) {
    let user = serde_json::from_slice::<serde_json::Value>(req_body)
        .ok()
        .and_then(|v| {
            v.get("context")
                .and_then(|c| c.get("targetingKey"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "anon".to_owned());
    let ticket = make_ticket(ticket_seq.fetch_add(1, Ordering::Relaxed));
    let sse_url = format!("{base_url}/configuration-events?ticket={ticket}");
    let version = if user.contains("final") || user.contains("next") {
        VERSION_V2
    } else {
        VERSION_V1
    };
    let body = serde_json::to_vec(&serde_json::json!({
        "flags": [
            {
                "key": "user",
                "value": user,
                "variant": "echo",
                "reason": "TARGETING_MATCH"
            },
            {
                "key": "dark-mode",
                "value": true,
                "variant": "on",
                "reason": "STATIC"
            }
        ],
        "metadata": { "version": version },
        "eventStreams": [
            { "type": "sse", "url": sse_url }
        ]
    }))
    .unwrap_or_default();
    write_http_response(stream, 200, &[("Content-Type", "application/json")], &body).await;
}

async fn serve_connection(
    stream: TcpStream,
    base_url: &str,
    response_delay: Duration,
    counters: Arc<LoopbackCounters>,
    sse_conns: Arc<Mutex<Vec<SseConnection>>>,
) {
    let Some(req) = read_http_request(&stream).await else {
        return;
    };

    if req.target.contains("/configuration-events") {
        serve_sse_stream(stream, &counters.sse_connects, &sse_conns).await;
        return;
    }

    if !response_delay.is_zero() {
        sleep(response_delay).await;
    }

    if req.target.contains("/definitions") {
        counters.definitions_requests.fetch_add(1, Ordering::AcqRel);
        let body = serde_json::to_vec(&serde_json::json!({
            "metadata": { "version": VERSION_V1 },
            "flags": {
                "dark-mode": {
                    "key": "dark-mode",
                    "enabled": true,
                    "default_variation": "on",
                    "variations": { "on": true, "off": false },
                    "rules": []
                }
            }
        }))
        .unwrap_or_default();
        write_http_response(
            &stream,
            200,
            &[
                ("Content-Type", "application/json"),
                ("ETag", "\"cancel-etag-1\""),
            ],
            &body,
        )
        .await;
    } else if req.target.contains("/ofrep/v1/evaluate/flags") {
        counters.ofrep_bulk_requests.fetch_add(1, Ordering::AcqRel);
        serve_ofrep_bulk(&stream, &req.body, base_url, &counters.ticket_seq).await;
    } else if req.target.contains("/evaluate") {
        let body = br#"{"flagKey":"dark-mode","value":true,"variant":"on","reason":"STATIC"}"#;
        write_http_response(&stream, 200, &[("Content-Type", "application/json")], body).await;
    } else {
        write_http_response(&stream, 404, &[("Content-Type", "application/json")], b"{}").await;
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
            Ok(n) => data = data.get(n..).unwrap_or_default(),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

async fn read_http_request(stream: &TcpStream) -> Option<ParsedRequest> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0_u8; 4096];

    let header_end = loop {
        let n = tcp_read(stream, &mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(tmp.get(..n)?);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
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
    let _method = parts.next()?;
    let target = parts.next()?.to_owned();

    let mut content_length = 0_usize;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, val)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = val.trim().parse::<usize>().unwrap_or(0);
        }
    }

    while buf.len() < header_end.saturating_add(content_length) {
        let n = tcp_read(stream, &mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(tmp.get(..n)?);
    }

    let body = buf
        .get(header_end..header_end.saturating_add(content_length).min(buf.len()))
        .unwrap_or_default()
        .to_vec();

    Some(ParsedRequest { target, body })
}

async fn write_http_response(
    stream: &TcpStream,
    status: u16,
    headers: &[(&str, &str)],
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
    for (k, v) in headers {
        let _ = write!(head, "{k}: {v}\r\n");
    }
    head.push_str("\r\n");
    let _ = tcp_write_all(stream, head.as_bytes()).await;
    if !body.is_empty() {
        let _ = tcp_write_all(stream, body).await;
    }
}

// ============================================================================
// 1. OpenFeature::set_provider_and_wait Cancellation Sweep (0..=16)
// ============================================================================

#[tokio::test]
async fn cancel_sweep_openfeature_set_provider_and_wait() {
    let mut coverage = SweepCoverage::default();

    for n in 0..=16 {
        let api = OpenFeature::new();
        let init_done = Arc::new(AtomicUsize::new(0));
        let init_done_clone = Arc::clone(&init_done);
        let p1_shutdown = Arc::new(AtomicUsize::new(0));
        let p1_shutdown_clone = Arc::clone(&p1_shutdown);

        let provider1 = InMemoryProvider::new([("flag", InMemoryFlag::bool_flag(true))])
            .with_name(format!("async-init-{n}"))
            .with_on_initialize(move |_ctx| {
                let done = Arc::clone(&init_done_clone);
                async move {
                    for _ in 0..4 {
                        tokio::task::yield_now().await;
                    }
                    sleep(Duration::from_millis(2)).await;
                    done.fetch_add(1, Ordering::AcqRel);
                    Ok(())
                }
            })
            .with_on_shutdown(move || {
                let sd = Arc::clone(&p1_shutdown_clone);
                async move {
                    tokio::task::yield_now().await;
                    sd.fetch_add(1, Ordering::AcqRel);
                }
            });

        let completed_out = poll_n_and_drop(n, api.set_provider_and_wait(provider1))
            .await
            .expect("poll_n_and_drop set_provider_and_wait");
        if let Some(res) = &completed_out {
            res.as_ref().unwrap_or_else(|err| {
                panic!("completed set_provider_and_wait must succeed (n={n}): {err}")
            });
        }
        coverage.record(n, completed_out.is_some());

        if n == 0 {
            assert_eq!(init_done.load(Ordering::Acquire), 0);
        } else {
            wait_until(
                "background provider init completes after caller drop",
                || init_done.load(Ordering::Acquire) == 1,
            )
            .await
            .expect("background init finishes");
            wait_until("provider transitions to Ready", || {
                api.provider_status() == ProviderStatus::Ready
            })
            .await
            .expect("provider reaches Ready");
        }

        let provider2 = InMemoryProvider::new([("flag", InMemoryFlag::bool_flag(false))])
            .with_name(format!("replacement-{n}"));
        timeout(Duration::from_secs(5), api.set_provider_and_wait(provider2))
            .await
            .expect("replacement set_provider_and_wait timed out")
            .expect("replacement set_provider_and_wait failed");

        let client = api.client();
        assert!(!client.bool_value("flag", true, &EvaluationContext::new()));

        if n >= 1 {
            assert_eq!(
                p1_shutdown.load(Ordering::Acquire),
                1,
                "replaced provider1 must shut down exactly once (n={n})"
            );
        }

        timeout(Duration::from_secs(5), api.shutdown())
            .await
            .expect("api.shutdown() must not hang after cancelled set_provider_and_wait");
    }

    coverage.assert_both("OpenFeature::set_provider_and_wait");
}

// ============================================================================
// 2. StaticOpenFeature Context Reconciliation Cancellation Sweeps (0..=16)
// ============================================================================

fn build_recording_static_provider(
    name: &str,
    default_val: bool,
    applied_slot: Arc<Mutex<Option<String>>>,
) -> InMemoryProvider {
    InMemoryProvider::new([("k", InMemoryFlag::bool_flag(default_val))])
        .with_name(name.to_owned())
        .with_on_context_changed(move |_old, new_ctx| {
            let slot = Arc::clone(&applied_slot);
            async move {
                for _ in 0..3 {
                    tokio::task::yield_now().await;
                }
                sleep(Duration::from_millis(2)).await;
                *slot.lock().unwrap_or_else(PoisonError::into_inner) =
                    new_ctx.targeting_key().map(str::to_owned);
                Ok(())
            }
        })
}

async fn poll_cancel_unit_result<F, E>(n: usize, label: &str, future: F) -> Result<bool, String>
where
    F: Future<Output = Result<(), E>>,
    E: std::fmt::Display,
{
    match poll_n_and_drop(n, future).await.map_err(str::to_owned)? {
        Some(res) => {
            res.map_err(|e| format!("completed {label} failed (n={n}): {e}"))?;
            Ok(true)
        }
        None => Ok(false),
    }
}

fn applied_key(slot: &Mutex<Option<String>>) -> Option<String> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

async fn run_static_context_cancel_iteration(n: usize) -> Result<(bool, bool, bool), String> {
    let api = StaticOpenFeature::new();
    let default_applied: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let billing_applied: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    timeout(
        Duration::from_secs(5),
        api.set_provider_and_wait(build_recording_static_provider(
            "default-static",
            true,
            Arc::clone(&default_applied),
        )),
    )
    .await
    .map_err(|_| "bind default timed out".to_owned())?
    .map_err(|e| format!("bind default: {e}"))?;

    timeout(
        Duration::from_secs(5),
        api.set_domain_provider_and_wait(
            "billing",
            build_recording_static_provider("billing-static", false, Arc::clone(&billing_applied)),
        ),
    )
    .await
    .map_err(|_| "bind billing timed out".to_owned())?
    .map_err(|e| format!("bind billing: {e}"))?;

    // (a) Global `set_context`
    let global_final = format!("global-final-{n}");
    let global_completed = poll_cancel_unit_result(
        n,
        "set_context",
        api.set_context(context!(targeting_key: format!("global-mid-{n}"))),
    )
    .await?;
    timeout(
        Duration::from_secs(5),
        api.set_context(context!(targeting_key: global_final.clone())),
    )
    .await
    .map_err(|_| format!("subsequent set_context timed out (n={n})"))?
    .map_err(|e| format!("subsequent set_context failed (n={n}): {e}"))?;

    if api.context().targeting_key() != Some(global_final.as_str())
        || applied_key(&default_applied).as_deref() != Some(global_final.as_str())
        || applied_key(&billing_applied).as_deref() != Some(global_final.as_str())
    {
        return Err(format!("global context failed to converge (n={n})"));
    }

    // (b) `set_domain_context`
    let dom_final = format!("dom-final-{n}");
    let domain_completed = poll_cancel_unit_result(
        n,
        "set_domain_context",
        api.set_domain_context("billing", context!(targeting_key: format!("dom-mid-{n}"))),
    )
    .await?;
    timeout(
        Duration::from_secs(5),
        api.set_domain_context("billing", context!(targeting_key: dom_final.clone())),
    )
    .await
    .map_err(|_| format!("subsequent set_domain_context timed out (n={n})"))?
    .map_err(|e| format!("subsequent set_domain_context failed (n={n}): {e}"))?;

    if api
        .domain_context("billing")
        .as_ref()
        .and_then(EvaluationContext::targeting_key)
        != Some(dom_final.as_str())
        || applied_key(&billing_applied).as_deref() != Some(dom_final.as_str())
    {
        return Err(format!("domain context failed to converge (n={n})"));
    }

    // (c) `remove_domain_context`
    let remove_completed = poll_cancel_unit_result(
        n,
        "remove_domain_context",
        api.remove_domain_context("billing"),
    )
    .await?;
    timeout(Duration::from_secs(5), api.remove_domain_context("billing"))
        .await
        .map_err(|_| format!("subsequent remove_domain_context timed out (n={n})"))?
        .map_err(|e| format!("subsequent remove_domain_context failed (n={n}): {e}"))?;

    if api.domain_context("billing").is_some()
        || applied_key(&billing_applied).as_deref() != Some(global_final.as_str())
    {
        return Err(format!("remove_domain_context failed to revert (n={n})"));
    }

    timeout(Duration::from_secs(5), api.shutdown())
        .await
        .map_err(|_| format!("static api shutdown timed out (n={n})"))?;

    Ok((global_completed, domain_completed, remove_completed))
}

#[tokio::test]
async fn cancel_sweep_static_openfeature_context_reconciliation() {
    let mut global_cov = SweepCoverage::default();
    let mut domain_cov = SweepCoverage::default();
    let mut remove_cov = SweepCoverage::default();

    for n in 0..=16 {
        let (gc, dc, rc) = run_static_context_cancel_iteration(n)
            .await
            .expect("static context cancellation iteration");
        global_cov.record(n, gc);
        domain_cov.record(n, dc);
        remove_cov.record(n, rc);
    }

    global_cov.assert_both("StaticOpenFeature::set_context");
    domain_cov.assert_both("StaticOpenFeature::set_domain_context");
    remove_cov.assert_both("StaticOpenFeature::remove_domain_context");
}

#[tokio::test]
async fn cancel_sweep_static_openfeature_running_dirty_coalescing_drop() {
    let mut bg_cov = SweepCoverage::default();
    let mut fg_cov = SweepCoverage::default();

    for n in 0..=12 {
        let api = StaticOpenFeature::new();
        let applied: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let applied_clone = Arc::clone(&applied);

        let provider = InMemoryProvider::new([("k", InMemoryFlag::bool_flag(true))])
            .with_name("dirty-coalesce")
            .with_on_context_changed(move |_old, new_ctx| {
                let slot = Arc::clone(&applied_clone);
                async move {
                    for _ in 0..2 {
                        tokio::task::yield_now().await;
                    }
                    sleep(Duration::from_millis(4)).await;
                    *slot.lock().unwrap_or_else(PoisonError::into_inner) =
                        new_ctx.targeting_key().map(str::to_owned);
                    Ok(())
                }
            });

        timeout(Duration::from_secs(5), api.set_provider_and_wait(provider))
            .await
            .expect("bind timed out")
            .expect("bind failed");

        let api_bg = api.clone();
        let bg_task = tasks::spawn(async move {
            poll_n_and_drop(n, api_bg.set_context(context!(targeting_key: "first"))).await
        })
        .expect("spawn bg");

        let fg_polls = n % 8;
        let second_fut = api.set_context(context!(targeting_key: "second"));
        let fg_out = poll_n_and_drop(fg_polls, second_fut)
            .await
            .expect("fg poll_n_and_drop timed out");
        if let Some(res) = &fg_out {
            res.as_ref().unwrap_or_else(|err| {
                panic!("completed fg set_context must succeed (n={n}, fg_polls={fg_polls}): {err}")
            });
        }
        let bg_out = timeout(Duration::from_secs(5), bg_task)
            .await
            .expect("background task timed out")
            .expect("background task panicked")
            .expect("bg poll_n_and_drop timed out");
        if let Some(res) = &bg_out {
            res.as_ref().unwrap_or_else(|err| {
                panic!("completed bg set_context must succeed (n={n}): {err}")
            });
        }

        bg_cov.record(n, bg_out.is_some());
        fg_cov.record(fg_polls, fg_out.is_some());

        let final_key = format!("settled-{n}");
        timeout(
            Duration::from_secs(5),
            api.set_context(context!(targeting_key: final_key.clone())),
        )
        .await
        .expect("final set_context must settle without wedging")
        .expect("final set_context succeeds");

        assert_eq!(
            *applied.lock().unwrap_or_else(PoisonError::into_inner),
            Some(final_key)
        );
        timeout(Duration::from_secs(5), api.shutdown())
            .await
            .expect("static api shutdown timed out");
    }

    bg_cov.assert_both("running-dirty bg set_context");
    fg_cov.assert_both("running-dirty fg set_context");
}

// ============================================================================
// 3. OpenFeature::shutdown & StaticOpenFeature::shutdown Sweep (0..=12)
// ============================================================================

fn make_shutdown_counting_provider(name: &str, counter: Arc<AtomicUsize>) -> InMemoryProvider {
    InMemoryProvider::new([("k", InMemoryFlag::bool_flag(true))])
        .with_name(name.to_owned())
        .with_on_shutdown(move || {
            let c = Arc::clone(&counter);
            async move {
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
                sleep(Duration::from_millis(3)).await;
                c.fetch_add(1, Ordering::AcqRel);
            }
        })
}

async fn run_static_shutdown_iteration(
    n: usize,
    counts: &[Arc<AtomicUsize>; 3],
) -> Result<bool, String> {
    let api = StaticOpenFeature::new();
    timeout(
        Duration::from_secs(5),
        api.set_provider_and_wait(make_shutdown_counting_provider(
            "s-default",
            Arc::clone(&counts[0]),
        )),
    )
    .await
    .map_err(|_| "bind default timed out".to_owned())?
    .map_err(|e| format!("bind default: {e}"))?;
    timeout(
        Duration::from_secs(5),
        api.set_domain_provider_and_wait(
            "alpha",
            make_shutdown_counting_provider("s-alpha", Arc::clone(&counts[1])),
        ),
    )
    .await
    .map_err(|_| "bind alpha timed out".to_owned())?
    .map_err(|e| format!("bind alpha: {e}"))?;
    timeout(
        Duration::from_secs(5),
        api.set_domain_provider_and_wait(
            "beta",
            make_shutdown_counting_provider("s-beta", Arc::clone(&counts[2])),
        ),
    )
    .await
    .map_err(|_| "bind beta timed out".to_owned())?
    .map_err(|e| format!("bind beta: {e}"))?;

    let done = poll_n_and_drop(n, api.shutdown())
        .await
        .map_err(str::to_owned)?
        .is_some();
    if n >= 1 {
        wait_until(
            "StaticOpenFeature supervised shutdown drains all providers",
            || counts.iter().all(|c| c.load(Ordering::Acquire) == 1),
        )
        .await
        .map_err(str::to_owned)?;
    }
    timeout(Duration::from_secs(5), api.shutdown())
        .await
        .map_err(|_| format!("StaticOpenFeature follow-up shutdown timed out (n={n})"))?;
    Ok(done)
}

async fn run_dynamic_shutdown_iteration(
    n: usize,
    counts: &[Arc<AtomicUsize>; 3],
) -> Result<bool, String> {
    let api = OpenFeature::new();
    timeout(
        Duration::from_secs(5),
        api.set_provider_and_wait(make_shutdown_counting_provider(
            "d-default",
            Arc::clone(&counts[0]),
        )),
    )
    .await
    .map_err(|_| "bind default timed out".to_owned())?
    .map_err(|e| format!("bind default: {e}"))?;
    timeout(
        Duration::from_secs(5),
        api.set_domain_provider_and_wait(
            "alpha",
            make_shutdown_counting_provider("d-alpha", Arc::clone(&counts[1])),
        ),
    )
    .await
    .map_err(|_| "bind alpha timed out".to_owned())?
    .map_err(|e| format!("bind alpha: {e}"))?;
    timeout(
        Duration::from_secs(5),
        api.set_domain_provider_and_wait(
            "beta",
            make_shutdown_counting_provider("d-beta", Arc::clone(&counts[2])),
        ),
    )
    .await
    .map_err(|_| "bind beta timed out".to_owned())?
    .map_err(|e| format!("bind beta: {e}"))?;

    let done = poll_n_and_drop(n, api.shutdown())
        .await
        .map_err(str::to_owned)?
        .is_some();
    if n >= 1 {
        wait_until(
            "OpenFeature supervised shutdown drains all providers",
            || counts.iter().all(|c| c.load(Ordering::Acquire) == 1),
        )
        .await
        .map_err(str::to_owned)?;
    }
    timeout(Duration::from_secs(5), api.shutdown())
        .await
        .map_err(|_| format!("OpenFeature follow-up shutdown timed out (n={n})"))?;
    Ok(done)
}

async fn run_shutdown_sweep(is_static: bool) -> Result<(), String> {
    let mut coverage = SweepCoverage::default();

    for n in 0..=12 {
        let counts = [
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        ];

        let completed = if is_static {
            run_static_shutdown_iteration(n, &counts).await?
        } else {
            run_dynamic_shutdown_iteration(n, &counts).await?
        };

        coverage.record(n, completed);

        for (idx, c) in counts.iter().enumerate() {
            let actual = c.load(Ordering::Acquire);
            if actual != 1 {
                return Err(format!(
                    "provider {idx} shut down {actual} times, expected 1 (is_static={is_static}, n={n})"
                ));
            }
        }
    }

    coverage.check_both(if is_static {
        "StaticOpenFeature::shutdown"
    } else {
        "OpenFeature::shutdown"
    })
}

#[tokio::test]
async fn cancel_sweep_openfeature_and_static_openfeature_shutdown() {
    run_shutdown_sweep(false)
        .await
        .expect("OpenFeature shutdown sweep");
    run_shutdown_sweep(true)
        .await
        .expect("StaticOpenFeature shutdown sweep");
}

// ============================================================================
// 4. FlagshipServerProvider Local initialize & Remote resolve_bool Sweep
// ============================================================================

#[tokio::test]
async fn cancel_sweep_server_provider_local_initialize() {
    let server = DynamicLoopbackServer::start(Duration::from_millis(3))
        .await
        .expect("start loopback server");
    let mut coverage = SweepCoverage::default();

    for n in 0..=12 {
        let defs_before = server.definitions_request_count();
        let config = FlagshipServerConfig::builder("acct-cancel", "app-cancel")
            .api_token("cancel-token")
            .base_url(server.base_url())
            .allow_insecure_http(true)
            .mode(ServerEvaluationMode::Local)
            .poll_interval(Duration::from_secs(30))
            .retry_policy(fast_retry())
            .build()
            .expect("build server local config");

        let provider = FlagshipServerProvider::new(config).expect("server provider");

        let init_out = poll_n_and_drop(n, provider.initialize())
            .await
            .expect("poll_n_and_drop server initialize");
        if let Some(res) = &init_out {
            res.as_ref().unwrap_or_else(|err| {
                panic!("completed server local initialize must succeed (n={n}): {err}")
            });
        }
        coverage.record(n, init_out.is_some());

        timeout(Duration::from_secs(5), provider.initialize())
            .await
            .expect("follow-up initialize timed out")
            .expect("follow-up initialize failed");

        assert_eq!(
            provider.active_task_count(),
            1,
            "cancelled initialize must not spawn a duplicate local polling owner (n={n})"
        );
        assert!(
            server.definitions_request_count() - defs_before <= 1,
            "cancelled initialize must issue at most 1 /definitions request before shutdown (n={n})"
        );

        let res = provider
            .resolve_bool_sync("dark-mode", &EvaluationContext::new().as_view())
            .expect("local resolve_bool_sync succeeds after cancelled init");
        assert!(res.value);

        timeout(Duration::from_secs(5), provider.shutdown())
            .await
            .expect("server local shutdown timed out");
        assert_eq!(
            provider.active_task_count(),
            0,
            "server local provider must have 0 active tasks after shutdown (n={n})"
        );
    }

    coverage.assert_both("FlagshipServerProvider::initialize(Local)");
}

#[tokio::test]
async fn cancel_sweep_server_provider_remote_resolve_bool() {
    let server = DynamicLoopbackServer::start(Duration::from_millis(3))
        .await
        .expect("start loopback server");
    let config = FlagshipServerConfig::builder("acct-cancel", "app-cancel")
        .api_token("cancel-token")
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .mode(ServerEvaluationMode::Remote)
        .cache_capacity(0)
        .retry_policy(fast_retry())
        .build()
        .expect("build server remote config");

    let provider = FlagshipServerProvider::new(config).expect("server remote provider");
    let mut coverage = SweepCoverage::default();

    for n in 0..=12 {
        let ctx = context!(targeting_key: format!("remote-user-{n}"));
        let resolve_out = poll_n_and_drop(n, provider.resolve_bool("dark-mode", &ctx.as_view()))
            .await
            .expect("poll_n_and_drop remote resolve_bool");
        let completed = match resolve_out {
            Some(res) => {
                let details = res.unwrap_or_else(|err| {
                    panic!("completed remote resolve_bool must succeed (n={n}): {err}")
                });
                assert!(
                    details.value,
                    "completed remote resolve_bool must resolve to true (n={n})"
                );
                true
            }
            None => false,
        };
        coverage.record(n, completed);

        let res = timeout(
            Duration::from_secs(5),
            provider.resolve_bool("dark-mode", &ctx.as_view()),
        )
        .await
        .expect("follow-up remote resolve_bool timed out")
        .expect("follow-up remote resolve_bool failed");
        assert!(res.value);
    }

    timeout(Duration::from_secs(5), provider.shutdown())
        .await
        .expect("server remote shutdown timed out");
    assert_eq!(provider.active_task_count(), 0);
    coverage.assert_both("FlagshipServerProvider::resolve_bool(Remote)");
}

// ============================================================================
// 5. FlagshipClientProvider initialize, on_context_changed & shutdown Sweeps
// ============================================================================

fn build_client_provider(base_url: &str) -> Result<FlagshipClientProvider, String> {
    let config = FlagshipClientConfig::builder("acct-cancel", "app-cancel")
        .api_token("cancel-token")
        .base_url(base_url)
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(Some(Duration::from_secs(30)))
        .retry_policy(fast_retry())
        .build()
        .map_err(|e| format!("client config: {e}"))?;
    FlagshipClientProvider::new(config).map_err(|e| format!("client provider: {e}"))
}

#[tokio::test]
async fn cancel_sweep_client_provider_initialize() {
    let server = DynamicLoopbackServer::start(Duration::from_millis(3))
        .await
        .expect("start loopback server");
    let mut coverage = SweepCoverage::default();

    for n in 0..=12 {
        let bulk_before = server.ofrep_bulk_request_count();
        let sse_before = server.sse_connect_count();
        let provider = build_client_provider(server.base_url()).expect("client provider");
        let init_ctx = context!(targeting_key: format!("init-{n}"));

        let init_out = poll_n_and_drop(n, provider.initialize(&init_ctx))
            .await
            .expect("poll_n_and_drop client initialize");
        if let Some(res) = &init_out {
            res.as_ref().unwrap_or_else(|err| {
                panic!("completed client initialize must succeed (n={n}): {err}")
            });
        }
        coverage.record(n, init_out.is_some());

        timeout(Duration::from_secs(5), provider.initialize(&init_ctx))
            .await
            .expect("follow-up client initialize timed out")
            .expect("follow-up client initialize failed");

        wait_until("single SSE connects after client initialize", || {
            server.sse_connect_count() > sse_before
        })
        .await
        .expect("SSE connected after initialize");

        // Wait briefly for any transiently exiting initial fetch task to finish,
        // then assert exact steady-state task count (1 owner + 1 SSE reader = 2)
        // and at most 1 bulk fetch + 1 SSE connect.
        wait_until_within(
            Duration::from_millis(500),
            "client provider settles to 2 steady-state tasks (owner + SSE reader)",
            || provider.active_task_count() == 2,
        )
        .await
        .unwrap_or_else(|err| panic!("{err} (n={n}, active={})", provider.active_task_count()));
        assert!(
            server.ofrep_bulk_request_count() - bulk_before <= 1,
            "cancelled client initialize must issue at most 1 bulk fetch (n={n})"
        );
        assert!(
            server.sse_connect_count() - sse_before <= 1,
            "cancelled client initialize must open at most 1 SSE connection (n={n})"
        );

        assert_eq!(
            provider
                .resolve_string_sync("user")
                .expect("resolve_string_sync after init")
                .value,
            format!("init-{n}")
        );

        let next_ctx = context!(targeting_key: format!("next-{n}"));
        timeout(
            Duration::from_secs(5),
            provider.on_context_changed(&init_ctx, &next_ctx),
        )
        .await
        .expect("post-init on_context_changed timed out")
        .expect("post-init on_context_changed failed");
        assert_eq!(
            provider
                .resolve_string_sync("user")
                .expect("resolve after context change")
                .value,
            format!("next-{n}")
        );

        timeout(Duration::from_secs(5), provider.shutdown())
            .await
            .expect("client shutdown timed out");
        assert_eq!(provider.active_task_count(), 0);
    }

    coverage.assert_both("FlagshipClientProvider::initialize");
}

#[tokio::test]
async fn cancel_sweep_client_provider_on_context_changed() {
    let server = DynamicLoopbackServer::start(Duration::from_millis(3))
        .await
        .expect("start loopback server");
    let provider = build_client_provider(server.base_url()).expect("client provider");
    let mut prev_ctx = context!(targeting_key: "ctx-start");
    timeout(Duration::from_secs(5), provider.initialize(&prev_ctx))
        .await
        .expect("initial client initialize timed out")
        .expect("initial client initialize failed");

    let mut coverage = SweepCoverage::default();
    for n in 0..=12 {
        let mid_ctx = context!(targeting_key: format!("mid-{n}"));
        let ctx_out = poll_n_and_drop(n, provider.on_context_changed(&prev_ctx, &mid_ctx))
            .await
            .expect("poll_n_and_drop on_context_changed");
        if let Some(res) = &ctx_out {
            res.as_ref().unwrap_or_else(|err| {
                panic!("completed client on_context_changed must succeed (n={n}): {err}")
            });
        }
        coverage.record(n, ctx_out.is_some());

        let final_user = format!("final-{n}");
        let final_ctx = context!(targeting_key: final_user.clone());
        timeout(
            Duration::from_secs(5),
            provider.on_context_changed(&mid_ctx, &final_ctx),
        )
        .await
        .expect("follow-up on_context_changed timed out")
        .expect("follow-up on_context_changed failed");

        assert_eq!(
            provider
                .resolve_string_sync("user")
                .expect("resolve_string_sync after on_context_changed")
                .value,
            final_user
        );
        prev_ctx = final_ctx;
    }

    timeout(Duration::from_secs(5), provider.shutdown())
        .await
        .expect("client shutdown timed out");
    assert_eq!(provider.active_task_count(), 0);
    coverage.assert_both("FlagshipClientProvider::on_context_changed");
}

#[tokio::test]
async fn cancel_sweep_client_provider_shutdown() {
    let server = DynamicLoopbackServer::start(Duration::from_millis(3))
        .await
        .expect("start loopback server");
    let mut coverage = SweepCoverage::default();

    for n in 0..=12 {
        let before_sse = server.sse_connect_count();
        let provider = build_client_provider(server.base_url()).expect("client provider");
        timeout(
            Duration::from_secs(5),
            provider.initialize(&context!(targeting_key: format!("sd-{n}"))),
        )
        .await
        .expect("init before shutdown sweep timed out")
        .expect("init before shutdown sweep failed");

        wait_until("SSE connected before shutdown sweep", || {
            server.sse_connect_count() > before_sse
        })
        .await
        .expect("SSE connected");
        assert!(provider.active_task_count() > 0);

        let completed = poll_n_and_drop(n, provider.shutdown())
            .await
            .expect("poll_n_and_drop client shutdown")
            .is_some();
        coverage.record(n, completed);

        if n >= 1 {
            wait_until(
                "client provider background tasks drain after mid-shutdown drop",
                || provider.active_task_count() == 0,
            )
            .await
            .expect("tasks drained after mid-shutdown drop");
        }

        timeout(Duration::from_secs(5), provider.shutdown())
            .await
            .expect("follow-up client shutdown timed out");
        assert_eq!(provider.active_task_count(), 0);
    }

    coverage.assert_both("FlagshipClientProvider::shutdown");
}

// ============================================================================
// 6. Cross-Thread (Multi-Thread Runtime) Cancellation Sweeps
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_thread_cancel_sweep_static_openfeature() {
    let mut init_cov = SweepCoverage::default();
    let mut ctx_cov = SweepCoverage::default();

    for n in 0..=16 {
        let api = StaticOpenFeature::new();
        let init_done = Arc::new(AtomicUsize::new(0));
        let init_done_clone = Arc::clone(&init_done);
        let applied: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let applied_clone = Arc::clone(&applied);

        let provider = InMemoryProvider::new([("flag", InMemoryFlag::bool_flag(true))])
            .with_name(format!("mt-static-{n}"))
            .with_on_initialize(move |_ctx| {
                let done = Arc::clone(&init_done_clone);
                async move {
                    for _ in 0..3 {
                        tokio::task::yield_now().await;
                    }
                    sleep(Duration::from_millis(4)).await;
                    done.fetch_add(1, Ordering::AcqRel);
                    Ok(())
                }
            })
            .with_on_context_changed(move |_old, new_ctx| {
                let slot = Arc::clone(&applied_clone);
                async move {
                    for _ in 0..3 {
                        tokio::task::yield_now().await;
                    }
                    sleep(Duration::from_millis(4)).await;
                    *slot.lock().unwrap_or_else(PoisonError::into_inner) =
                        new_ctx.targeting_key().map(str::to_owned);
                    Ok(())
                }
            });

        let init_out = poll_n_and_drop(n, api.set_provider_and_wait(provider))
            .await
            .expect("mt set_provider_and_wait");
        if let Some(res) = &init_out {
            res.as_ref().unwrap_or_else(|err| {
                panic!("completed mt set_provider_and_wait must succeed (n={n}): {err}")
            });
        }
        init_cov.record(n, init_out.is_some());

        if n == 0 {
            let ready_provider =
                build_recording_static_provider("mt-ready-fallback", true, Arc::clone(&applied));
            timeout(
                Duration::from_secs(5),
                api.set_provider_and_wait(ready_provider),
            )
            .await
            .expect("mt fallback bind timed out")
            .expect("mt fallback bind failed");
        } else {
            wait_until("mt background init completes", || {
                init_done.load(Ordering::Acquire) == 1
                    && api.provider_status() == ProviderStatus::Ready
            })
            .await
            .expect("mt provider reaches Ready");
        }

        let mid_key = format!("mt-mid-{n}");
        let final_key = format!("mt-final-{n}");
        let ctx_out = poll_n_and_drop(n, api.set_context(context!(targeting_key: mid_key)))
            .await
            .expect("mt set_context");
        if let Some(res) = &ctx_out {
            res.as_ref().unwrap_or_else(|err| {
                panic!("completed mt set_context must succeed (n={n}): {err}")
            });
        }
        ctx_cov.record(n, ctx_out.is_some());

        timeout(
            Duration::from_secs(5),
            api.set_context(context!(targeting_key: final_key.clone())),
        )
        .await
        .expect("mt follow-up set_context timed out")
        .expect("mt follow-up set_context failed");

        assert_eq!(api.context().targeting_key(), Some(final_key.as_str()));
        assert_eq!(
            *applied.lock().unwrap_or_else(PoisonError::into_inner),
            Some(final_key)
        );

        timeout(Duration::from_secs(5), api.shutdown())
            .await
            .expect("mt StaticOpenFeature shutdown timed out");
    }

    init_cov.assert_both("multi-thread StaticOpenFeature::set_provider_and_wait");
    ctx_cov.assert_both("multi-thread StaticOpenFeature::set_context");
}

async fn run_mt_server_cancel_iteration(
    n: usize,
    server: &DynamicLoopbackServer,
) -> Result<bool, String> {
    let defs_before = server.definitions_request_count();
    let server_cfg = FlagshipServerConfig::builder("acct-mt", "app-mt")
        .api_token("mt-token")
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .mode(ServerEvaluationMode::Local)
        .poll_interval(Duration::from_secs(30))
        .retry_policy(fast_retry())
        .build()
        .map_err(|e| format!("build mt server config: {e}"))?;
    let server_provider =
        FlagshipServerProvider::new(server_cfg).map_err(|e| format!("mt server provider: {e}"))?;

    let completed =
        poll_cancel_unit_result(n, "mt server initialize", server_provider.initialize()).await?;

    timeout(Duration::from_secs(5), server_provider.initialize())
        .await
        .map_err(|_| format!("mt follow-up server initialize timed out (n={n})"))?
        .map_err(|e| format!("mt follow-up server initialize failed (n={n}): {e}"))?;
    assert_eq!(server_provider.active_task_count(), 1);
    assert!(server.definitions_request_count() - defs_before <= 1);
    assert!(
        server_provider
            .resolve_bool_sync("dark-mode", &EvaluationContext::new().as_view())
            .map_err(|e| format!("mt server resolve: {e}"))?
            .value
    );

    timeout(Duration::from_secs(5), server_provider.shutdown())
        .await
        .map_err(|_| format!("mt server shutdown timed out (n={n})"))?;
    assert_eq!(server_provider.active_task_count(), 0);
    Ok(completed)
}

async fn run_mt_client_cancel_iteration(
    n: usize,
    server: &DynamicLoopbackServer,
) -> Result<(bool, bool), String> {
    let bulk_before = server.ofrep_bulk_request_count();
    let sse_before = server.sse_connect_count();
    let client_provider = build_client_provider(server.base_url())?;
    let init_ctx = context!(targeting_key: format!("mt-init-{n}"));

    let init_completed = poll_cancel_unit_result(
        n,
        "mt client initialize",
        client_provider.initialize(&init_ctx),
    )
    .await?;

    timeout(
        Duration::from_secs(5),
        client_provider.initialize(&init_ctx),
    )
    .await
    .map_err(|_| format!("mt follow-up client initialize timed out (n={n})"))?
    .map_err(|e| format!("mt follow-up client initialize failed (n={n}): {e}"))?;

    wait_until("mt SSE connected", || {
        server.sse_connect_count() > sse_before
    })
    .await
    .map_err(str::to_owned)?;

    // Converge briefly on the multi-thread runtime so any transiently exiting
    // initial fetch task completes, then assert exact steady-state count (2:
    // 1 owner + 1 SSE reader) so neither transient flakes nor leaked tasks slip by.
    wait_until_within(
        Duration::from_millis(500),
        "mt client provider settles to 2 steady-state tasks (owner + SSE reader)",
        || client_provider.active_task_count() == 2,
    )
    .await
    .map_err(|err| {
        format!(
            "{err} (n={n}, active={})",
            client_provider.active_task_count()
        )
    })?;
    assert!(server.ofrep_bulk_request_count() - bulk_before <= 1);
    assert!(server.sse_connect_count() - sse_before <= 1);

    let mid_ctx = context!(targeting_key: format!("mt-mid-{n}"));
    let ctx_completed = poll_cancel_unit_result(
        n,
        "mt client on_context_changed",
        client_provider.on_context_changed(&init_ctx, &mid_ctx),
    )
    .await?;

    let final_user = format!("mt-final-{n}");
    let final_ctx = context!(targeting_key: final_user.clone());
    timeout(
        Duration::from_secs(5),
        client_provider.on_context_changed(&mid_ctx, &final_ctx),
    )
    .await
    .map_err(|_| format!("mt follow-up client on_context_changed timed out (n={n})"))?
    .map_err(|e| format!("mt follow-up client on_context_changed failed (n={n}): {e}"))?;

    assert_eq!(
        client_provider
            .resolve_string_sync("user")
            .map_err(|e| format!("mt client resolve: {e}"))?
            .value,
        final_user
    );

    timeout(Duration::from_secs(5), client_provider.shutdown())
        .await
        .map_err(|_| format!("mt client shutdown timed out (n={n})"))?;
    assert_eq!(client_provider.active_task_count(), 0);
    Ok((init_completed, ctx_completed))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_thread_cancel_sweep_flagship_providers() {
    let server = DynamicLoopbackServer::start(Duration::from_millis(5))
        .await
        .expect("start mt loopback server");
    let mut server_init_cov = SweepCoverage::default();
    let mut client_init_cov = SweepCoverage::default();
    let mut client_ctx_cov = SweepCoverage::default();

    for n in 0..=12 {
        let s_completed = run_mt_server_cancel_iteration(n, &server)
            .await
            .expect("mt server cancel iteration");
        server_init_cov.record(n, s_completed);

        let (c_init_completed, c_ctx_completed) = run_mt_client_cancel_iteration(n, &server)
            .await
            .expect("mt client cancel iteration");
        client_init_cov.record(n, c_init_completed);
        client_ctx_cov.record(n, c_ctx_completed);
    }

    server_init_cov.assert_both("multi-thread FlagshipServerProvider::initialize(Local)");
    client_init_cov.assert_both("multi-thread FlagshipClientProvider::initialize");
    client_ctx_cov.assert_both("multi-thread FlagshipClientProvider::on_context_changed");
}
