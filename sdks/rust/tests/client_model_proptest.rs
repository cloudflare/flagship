//! Deterministic zero-socket model-based property tests driving the real public
//! `StaticOpenFeature` + `FlagshipClientProvider` API under Tokio's paused
//! virtual clock (`TokioVirtualClock`) and an interactive in-process
//! `MockHttpBackend`.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use cloudflare_flagship::openfeature::{
    EvaluationContext, EvaluationErrorCode, EvaluationReason, ProviderEvent, ProviderStatus,
    StaticClient, StaticOpenFeature,
};
use cloudflare_flagship::proto::{AuthFailurePolicy, RetryPolicy, parse_retry_after};
use cloudflare_flagship::providers::{
    CLIENT_PROVIDER_NAME, FlagshipClientConfig, FlagshipClientProvider, ReconcileSnapshotPolicy,
    TransportError,
};
use cloudflare_flagship::runtime::clock::{Clock, TokioVirtualClock, timeout};
use cloudflare_flagship::runtime::tasks;
use cloudflare_flagship::test_support::{MockHttpBackend, MockSseResponse};
use http::header::{AUTHORIZATION, CONTENT_TYPE, ETAG, IF_NONE_MATCH, RETRY_AFTER};
use http::{HeaderMap, HeaderValue, Request, Response, StatusCode};
use proptest::prelude::*;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

const MOCK_BASE_URL: &str = "https://mock.flagship.test";
const MOCK_SSE_URL: &str = "https://mock.flagship.test/configuration-events";

// ============================================================================
// Deterministic IMF-fixdate Formatter (RFC 9110 §5.6.7)
// ============================================================================

/// Formats UTC Unix epoch seconds as an exact 29-byte RFC 9110 IMF-fixdate
/// string (`"DDD, DD MMM YYYY HH:MM:SS GMT"`).
fn format_imf_fixdate(epoch_secs: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];

    let days_since_epoch = epoch_secs / 86_400;
    let secs_of_day = epoch_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let weekday_idx = usize::try_from(days_since_epoch % 7).unwrap_or(0);
    // Howard Hinnant's `civil_from_days` algorithm.
    let z = i64::try_from(days_since_epoch).unwrap_or(0) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = u64::try_from(z - era * 146_097).unwrap_or(0);
    let yoe = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let y = i64::try_from(yoe).unwrap_or(0) + era * 400;
    let day_of_year = day_of_era - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    let month_idx = usize::try_from(month.saturating_sub(1)).unwrap_or(0);
    let day_name = DAYS.get(weekday_idx).copied().unwrap_or("Thu");
    let month_name = MONTHS.get(month_idx).copied().unwrap_or("Jan");
    format!("{day_name}, {day:02} {month_name} {year:04} {hour:02}:{minute:02}:{second:02} GMT")
}

fn version_hex(index: u64) -> String {
    let mut out = String::with_capacity(64);
    let _ = write!(&mut out, "{index:064x}");
    out
}

fn make_ticket(seq: u64) -> String {
    format!("tkt_{seq:039}")
}

fn extract_targeting_key(body: &[u8]) -> String {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            v.get("context")
                .and_then(|c| c.get("targetingKey"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

fn extract_ticket_from_uri(uri: &http::Uri) -> Option<String> {
    let query = uri.query()?;
    for pair in query.split('&') {
        if let Some(val) = pair.strip_prefix("ticket=") {
            return Some(val.to_owned());
        }
    }
    None
}

fn build_http_response(
    status: StatusCode,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> Response<Vec<u8>> {
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    for &(name, value) in headers {
        if let (Ok(h_name), Ok(h_val)) = (
            http::header::HeaderName::from_bytes(name.as_bytes()),
            http::header::HeaderValue::from_str(value),
        ) {
            resp.headers_mut().insert(h_name, h_val);
        }
    }
    resp
}

fn build_ok_200_response(
    targeting_key: &str,
    version: &str,
    with_etag: bool,
    sse_ticket: Option<&str>,
) -> Response<Vec<u8>> {
    let flags = vec![
        serde_json::json!({
            "key": "owner",
            "value": targeting_key,
            "reason": "TARGETING_MATCH",
            "variant": "v1"
        }),
        serde_json::json!({
            "key": "tier_enabled",
            "value": true,
            "reason": "STATIC",
            "variant": "on"
        }),
        serde_json::json!({
            "key": "disabled_flag",
            "value": true,
            "reason": "DISABLED"
        }),
    ];
    let mut payload = serde_json::Map::new();
    payload.insert("flags".to_owned(), serde_json::Value::Array(flags));
    payload.insert(
        "metadata".to_owned(),
        serde_json::json!({ "version": version }),
    );
    if let Some(ticket) = sse_ticket {
        payload.insert(
            "eventStreams".to_owned(),
            serde_json::json!([{
                "type": "sse",
                "url": format!("{MOCK_SSE_URL}?ticket={ticket}"),
                "inactivityDelaySec": 45
            }]),
        );
    }

    let body = serde_json::to_vec(&serde_json::Value::Object(payload)).unwrap_or_default();
    let etag_val = format!("\"{version}\"");
    if with_etag {
        build_http_response(
            StatusCode::OK,
            &[
                (CONTENT_TYPE.as_str(), "application/json"),
                (ETAG.as_str(), &etag_val),
            ],
            body,
        )
    } else {
        build_http_response(
            StatusCode::OK,
            &[(CONTENT_TYPE.as_str(), "application/json")],
            body,
        )
    }
}

// ============================================================================
// Interactive Scriptable Zero-Socket Mock Server
// ============================================================================

struct PendingBulkSlot {
    id: u64,
    targeting_key: String,
    if_none_match: Option<String>,
    reply_tx: oneshot::Sender<Result<Response<Vec<u8>>, TransportError>>,
}

struct PendingSseSlot {
    reply_tx: oneshot::Sender<Result<MockSseResponse, TransportError>>,
}

struct MockServerState {
    pending_bulk: Vec<PendingBulkSlot>,
    pending_sse: Vec<PendingSseSlot>,
    active_sse: Vec<mpsc::Sender<Result<Bytes, TransportError>>>,
    issued_tickets: HashSet<String>,
    used_tickets: HashSet<String>,
    next_ticket_seq: u64,
    next_slot_id: u64,
    rate_limit_until: Option<Instant>,
    rate_limit_violations: Vec<String>,
    sse_security_violations: Vec<String>,
    auto_reply_ok: bool,
    auto_version_seq: u64,
    total_bulk_requests: usize,
    total_sse_requests: usize,
    ever_ready: bool,
    auth_failures_delivered: usize,
    post_init_auth_failures_delivered: usize,
}

impl MockServerState {
    fn new() -> Self {
        Self {
            pending_bulk: Vec::new(),
            pending_sse: Vec::new(),
            active_sse: Vec::new(),
            issued_tickets: HashSet::new(),
            used_tickets: HashSet::new(),
            next_ticket_seq: 1,
            next_slot_id: 1,
            rate_limit_until: None,
            rate_limit_violations: Vec::new(),
            sse_security_violations: Vec::new(),
            auto_reply_ok: false,
            auto_version_seq: 1000,
            total_bulk_requests: 0,
            total_sse_requests: 0,
            ever_ready: false,
            auth_failures_delivered: 0,
            post_init_auth_failures_delivered: 0,
        }
    }

    fn mint_ticket(&mut self) -> String {
        let seq = self.next_ticket_seq;
        self.next_ticket_seq += 1;
        let ticket = make_ticket(seq);
        self.issued_tickets.insert(ticket.clone());
        ticket
    }

    fn prune_closed(&mut self) {
        self.pending_bulk.retain(|s| !s.reply_tx.is_closed());
        self.pending_sse.retain(|s| !s.reply_tx.is_closed());
        self.active_sse.retain(|tx| !tx.is_closed());
    }
}

fn build_scripted_bulk_reply(
    guard: &mut MockServerState,
    slot: &PendingBulkSlot,
    reply: BulkReply,
    now: Instant,
    now_epoch: u64,
) -> (Result<Response<Vec<u8>>, TransportError>, Option<Instant>) {
    match reply {
        BulkReply::Ok200 {
            version_idx,
            with_etag,
            with_sse_ticket,
        } => {
            let ver = version_hex(u64::from(version_idx) + 1);
            let ticket = with_sse_ticket.then(|| guard.mint_ticket());
            let resp =
                build_ok_200_response(&slot.targeting_key, &ver, with_etag, ticket.as_deref());
            (Ok(resp), None)
        }
        BulkReply::NotModified304 => {
            if slot.if_none_match.is_some() {
                let resp = build_http_response(StatusCode::NOT_MODIFIED, &[], Vec::new());
                (Ok(resp), None)
            } else {
                let ver = version_hex(slot.id + 50);
                let resp = build_ok_200_response(&slot.targeting_key, &ver, true, None);
                (Ok(resp), None)
            }
        }
        BulkReply::Auth401 => (
            Ok(build_http_response(
                StatusCode::UNAUTHORIZED,
                &[],
                b"{\"error\":\"unauthorized\"}".to_vec(),
            )),
            None,
        ),
        BulkReply::Auth403 => (
            Ok(build_http_response(
                StatusCode::FORBIDDEN,
                &[],
                b"{\"error\":\"forbidden\"}".to_vec(),
            )),
            None,
        ),
        BulkReply::RateLimit429 {
            secs,
            use_http_date,
        } => {
            let header_val = if use_http_date {
                format_imf_fixdate(now_epoch + u64::from(secs))
            } else {
                secs.to_string()
            };
            let resp = build_http_response(
                StatusCode::TOO_MANY_REQUESTS,
                &[(RETRY_AFTER.as_str(), &header_val)],
                b"{\"error\":\"rate limited\"}".to_vec(),
            );
            (Ok(resp), Some(now + Duration::from_secs(u64::from(secs))))
        }
        BulkReply::Server503 => (
            Ok(build_http_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &[],
                b"{\"error\":\"unavailable\"}".to_vec(),
            )),
            None,
        ),
        BulkReply::NetworkErr => (
            Err(TransportError::Network(
                "simulated network reset".to_owned(),
            )),
            None,
        ),
        BulkReply::Timeout => (
            Err(TransportError::Timeout {
                duration: Duration::from_secs(1),
            }),
            None,
        ),
    }
}

#[derive(Clone)]
struct ModelMockServer {
    clock: Arc<dyn Clock>,
    state: Arc<Mutex<MockServerState>>,
}

impl std::fmt::Debug for ModelMockServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelMockServer").finish_non_exhaustive()
    }
}

impl ModelMockServer {
    fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            state: Arc::new(Mutex::new(MockServerState::new())),
        }
    }

    fn pending_bulk_count(&self) -> usize {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.prune_closed();
        guard.pending_bulk.len()
    }

    fn total_bulk_requests(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .total_bulk_requests
    }

    fn rate_limit_violations(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rate_limit_violations
            .clone()
    }

    fn sse_security_violations(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sse_security_violations
            .clone()
    }

    fn mark_ever_ready(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ever_ready = true;
    }

    fn ever_ready(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ever_ready
    }

    fn auth_failures_delivered(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .auth_failures_delivered
    }

    fn post_init_auth_failures_delivered(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .post_init_auth_failures_delivered
    }

    fn complete_bulk(&self, slot_pick: usize, reply: BulkReply) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.prune_closed();
        if guard.pending_bulk.is_empty() {
            return false;
        }
        let idx = slot_pick % guard.pending_bulk.len();
        let slot = guard.pending_bulk.remove(idx);
        let now = self.clock.now();
        let now_epoch = self.clock.unix_epoch_secs();

        let (result, new_rate_limit_deadline) =
            build_scripted_bulk_reply(&mut guard, &slot, reply, now, now_epoch);

        let is_auth_failure = matches!(reply, BulkReply::Auth401 | BulkReply::Auth403);
        let delivered = slot.reply_tx.send(result).is_ok();
        if delivered {
            if is_auth_failure {
                guard.auth_failures_delivered += 1;
                if guard.ever_ready {
                    guard.post_init_auth_failures_delivered += 1;
                }
            }
            if let Some(deadline) = new_rate_limit_deadline {
                guard.rate_limit_until = Some(
                    guard
                        .rate_limit_until
                        .map_or(deadline, |prev| prev.max(deadline)),
                );
            }
        }
        delivered
    }

    fn complete_sse_connect(&self, slot_pick: usize, reply: SseConnectReply) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.prune_closed();
        if guard.pending_sse.is_empty() {
            return false;
        }
        let idx = slot_pick % guard.pending_sse.len();
        let slot = guard.pending_sse.remove(idx);

        match reply {
            SseConnectReply::Accept200 => {
                let (tx, rx) = mpsc::channel(32);
                let mut headers = HeaderMap::new();
                headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
                let resp = MockSseResponse {
                    status: StatusCode::OK,
                    headers,
                    chunks: rx,
                };
                if slot.reply_tx.send(Ok(resp)).is_ok() {
                    guard.active_sse.push(tx);
                    true
                } else {
                    false
                }
            }
            SseConnectReply::Reject401 => {
                let (_tx, rx) = mpsc::channel(1);
                let resp = MockSseResponse {
                    status: StatusCode::UNAUTHORIZED,
                    headers: HeaderMap::new(),
                    chunks: rx,
                };
                slot.reply_tx.send(Ok(resp)).is_ok()
            }
            SseConnectReply::Reject503 => {
                let (_tx, rx) = mpsc::channel(1);
                let resp = MockSseResponse {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    headers: HeaderMap::new(),
                    chunks: rx,
                };
                slot.reply_tx.send(Ok(resp)).is_ok()
            }
        }
    }

    fn push_sse(&self, stream_pick: usize, push: SsePush) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.prune_closed();
        if guard.active_sse.is_empty() {
            return false;
        }
        let idx = stream_pick % guard.active_sse.len();
        match push {
            SsePush::ConfigChanged { version_idx } => {
                let payload = if version_idx == 0 {
                    b"data: {\"type\":\"refetchEvaluation\"}\n\n".to_vec()
                } else {
                    let ver = version_hex(u64::from(version_idx) + 500);
                    format!("data: {{\"type\":\"refetchEvaluation\",\"etag\":\"{ver}\"}}\n\n")
                        .into_bytes()
                };
                guard
                    .active_sse
                    .get(idx)
                    .is_some_and(|tx| tx.try_send(Ok(Bytes::from(payload))).is_ok())
            }
            SsePush::Deleted => guard.active_sse.get(idx).is_some_and(|tx| {
                tx.try_send(Ok(Bytes::from_static(b"event: deleted\ndata: {}\n\n")))
                    .is_ok()
            }),
            SsePush::Keepalive => guard.active_sse.get(idx).is_some_and(|tx| {
                tx.try_send(Ok(Bytes::from_static(b": keepalive\n\n")))
                    .is_ok()
            }),
            SsePush::Malformed => guard.active_sse.get(idx).is_some_and(|tx| {
                tx.try_send(Ok(Bytes::from_static(b"data: {malformed-json\n\n")))
                    .is_ok()
            }),
            SsePush::Eof => {
                drop(guard.active_sse.remove(idx));
                true
            }
            SsePush::NetworkErr => {
                let tx = guard.active_sse.remove(idx);
                tx.try_send(Err(TransportError::Network(
                    "simulated SSE stream error".to_owned(),
                )))
                .is_ok()
            }
        }
    }

    fn enable_auto_reply_ok(&self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.auto_reply_ok = true;
        guard.prune_closed();
        let pending_bulk = std::mem::take(&mut guard.pending_bulk);
        for slot in pending_bulk {
            let ver = version_hex(guard.auto_version_seq);
            guard.auto_version_seq += 1;
            let resp = build_ok_200_response(&slot.targeting_key, &ver, true, None);
            let _ = slot.reply_tx.send(Ok(resp));
        }
        let pending_sse = std::mem::take(&mut guard.pending_sse);
        for slot in pending_sse {
            let (tx, rx) = mpsc::channel(8);
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
            if slot
                .reply_tx
                .send(Ok(MockSseResponse {
                    status: StatusCode::OK,
                    headers,
                    chunks: rx,
                }))
                .is_ok()
            {
                guard.active_sse.push(tx);
            }
        }
    }
}

impl MockHttpBackend for ModelMockServer {
    fn send_buffered(
        &self,
        req: Request<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Response<Vec<u8>>, TransportError>> + Send + '_>> {
        let targeting_key = extract_targeting_key(req.body());
        let if_none_match = req
            .headers()
            .get(IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let arrived_at = self.clock.now();

        let immediate = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.total_bulk_requests += 1;
            if let Some(deadline) = guard.rate_limit_until
                && arrived_at < deadline
            {
                let early_ms = deadline.saturating_duration_since(arrived_at).as_millis();
                guard.rate_limit_violations.push(format!(
                    "bulk request for targetingKey='{targeting_key}' arrived {early_ms}ms \
                     before Retry-After deadline"
                ));
            }
            if guard.auto_reply_ok {
                let ver = version_hex(guard.auto_version_seq);
                guard.auto_version_seq += 1;
                Some(Ok(build_ok_200_response(&targeting_key, &ver, true, None)))
            } else {
                None
            }
        };

        if let Some(resp) = immediate {
            return Box::pin(async move { resp });
        }

        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let id = guard.next_slot_id;
            guard.next_slot_id += 1;
            guard.pending_bulk.push(PendingBulkSlot {
                id,
                targeting_key,
                if_none_match,
                reply_tx: tx,
            });
        }

        Box::pin(async move { rx.await.unwrap_or(Err(TransportError::Cancelled)) })
    }

    fn open_sse(
        &self,
        req: Request<()>,
    ) -> Pin<Box<dyn Future<Output = Result<MockSseResponse, TransportError>> + Send + '_>> {
        let has_auth = req.headers().contains_key(AUTHORIZATION);
        let ticket = extract_ticket_from_uri(req.uri());

        let immediate = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.total_sse_requests += 1;
            if has_auth {
                guard
                    .sse_security_violations
                    .push("SSE request carried an Authorization header".to_owned());
            }
            match ticket {
                None => guard
                    .sse_security_violations
                    .push("SSE request missing ?ticket= query parameter".to_owned()),
                Some(ref t) => {
                    if !guard.issued_tickets.contains(t) {
                        guard
                            .sse_security_violations
                            .push("SSE request used an unrecognized ticket".to_owned());
                    }
                    if !guard.used_tickets.insert(t.clone()) {
                        guard
                            .sse_security_violations
                            .push("SSE single-use ticket was reused across connections".to_owned());
                    }
                }
            }
            if guard.auto_reply_ok {
                let (tx, rx) = mpsc::channel(8);
                guard.active_sse.push(tx);
                let mut headers = HeaderMap::new();
                headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
                Some(Ok(MockSseResponse {
                    status: StatusCode::OK,
                    headers,
                    chunks: rx,
                }))
            } else {
                None
            }
        };

        if let Some(resp) = immediate {
            return Box::pin(async move { resp });
        }

        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.pending_sse.push(PendingSseSlot { reply_tx: tx });
        }

        Box::pin(async move { rx.await.unwrap_or(Err(TransportError::Cancelled)) })
    }
}

// ============================================================================
// Operation Language & Strategies
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UserId {
    Alice,
    Bob,
    Carol,
    Empty,
}

impl UserId {
    fn as_targeting_key(self) -> Option<&'static str> {
        match self {
            Self::Alice => Some("alice"),
            Self::Bob => Some("bob"),
            Self::Carol => Some("carol"),
            Self::Empty => None,
        }
    }

    fn to_context(self, tier: u8) -> EvaluationContext {
        let ctx = EvaluationContext::new().with("tier", i64::from(tier));
        match self.as_targeting_key() {
            Some(key) => ctx.with_targeting_key(key),
            None => ctx,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContextMode {
    Blocking,
    CancelledEarly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BulkReply {
    Ok200 {
        version_idx: u8,
        with_etag: bool,
        with_sse_ticket: bool,
    },
    NotModified304,
    Auth401,
    Auth403,
    RateLimit429 {
        secs: u8,
        use_http_date: bool,
    },
    Server503,
    NetworkErr,
    Timeout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SseConnectReply {
    Accept200,
    Reject401,
    Reject503,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SsePush {
    ConfigChanged { version_idx: u8 },
    Deleted,
    Keepalive,
    Malformed,
    Eof,
    NetworkErr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelOp {
    SetContext {
        user: UserId,
        tier: u8,
        mode: ContextMode,
    },
    CompleteBulk {
        slot_pick: u8,
        reply: BulkReply,
    },
    CompleteSseConnect {
        slot_pick: u8,
        reply: SseConnectReply,
    },
    PushSse {
        stream_pick: u8,
        push: SsePush,
    },
    Pause,
    Resume,
    AdvanceTime {
        secs: u16,
    },
    EvaluateAndCheck,
    Shutdown,
}

#[derive(Debug, Clone)]
struct PolicySpec {
    reconcile: ReconcileSnapshotPolicy,
    auth: AuthFailurePolicy,
}

fn arb_user() -> impl Strategy<Value = UserId> {
    prop_oneof![
        Just(UserId::Alice),
        Just(UserId::Bob),
        Just(UserId::Carol),
        Just(UserId::Empty),
    ]
}

fn arb_context_mode() -> impl Strategy<Value = ContextMode> {
    prop_oneof![
        Just(ContextMode::Blocking),
        Just(ContextMode::CancelledEarly)
    ]
}

fn arb_bulk_reply() -> impl Strategy<Value = BulkReply> {
    prop_oneof![
        5 => (0_u8..16, any::<bool>(), any::<bool>()).prop_map(|(v, etag, sse)| BulkReply::Ok200 {
            version_idx: v,
            with_etag: etag,
            with_sse_ticket: sse,
        }),
        2 => Just(BulkReply::NotModified304),
        1 => Just(BulkReply::Auth401),
        1 => Just(BulkReply::Auth403),
        3 => (1_u8..=30, any::<bool>()).prop_map(|(secs, use_http_date)| BulkReply::RateLimit429 {
            secs,
            use_http_date,
        }),
        2 => Just(BulkReply::Server503),
        1 => Just(BulkReply::NetworkErr),
        1 => Just(BulkReply::Timeout),
    ]
}

fn arb_sse_connect_reply() -> impl Strategy<Value = SseConnectReply> {
    prop_oneof![
        3 => Just(SseConnectReply::Accept200),
        1 => Just(SseConnectReply::Reject401),
        1 => Just(SseConnectReply::Reject503),
    ]
}

fn arb_sse_push() -> impl Strategy<Value = SsePush> {
    prop_oneof![
        3 => (0_u8..16).prop_map(|version_idx| SsePush::ConfigChanged { version_idx }),
        1 => Just(SsePush::Deleted),
        2 => Just(SsePush::Keepalive),
        1 => Just(SsePush::Malformed),
        1 => Just(SsePush::Eof),
        1 => Just(SsePush::NetworkErr),
    ]
}

fn arb_convergence_op() -> impl Strategy<Value = ModelOp> {
    prop_oneof![
        5 => (arb_user(), 0_u8..4, arb_context_mode()).prop_map(|(user, tier, mode)| {
            ModelOp::SetContext { user, tier, mode }
        }),
        8 => (0_u8..8, arb_bulk_reply()).prop_map(|(slot_pick, reply)| ModelOp::CompleteBulk {
            slot_pick,
            reply,
        }),
        3 => (0_u8..4, arb_sse_connect_reply()).prop_map(|(slot_pick, reply)| {
            ModelOp::CompleteSseConnect { slot_pick, reply }
        }),
        4 => (0_u8..4, arb_sse_push()).prop_map(|(stream_pick, push)| ModelOp::PushSse {
            stream_pick,
            push,
        }),
        2 => Just(ModelOp::Pause),
        2 => Just(ModelOp::Resume),
        5 => (1_u16..=180).prop_map(|secs| ModelOp::AdvanceTime { secs }),
        4 => Just(ModelOp::EvaluateAndCheck),
    ]
}

fn arb_convergence_ops() -> impl Strategy<Value = Vec<ModelOp>> {
    prop::collection::vec(arb_convergence_op(), 15..=35)
}

fn arb_shutdown_op() -> impl Strategy<Value = ModelOp> {
    prop_oneof![
        16 => arb_convergence_op(),
        2 => Just(ModelOp::Shutdown),
    ]
}

fn arb_shutdown_ops() -> impl Strategy<Value = Vec<ModelOp>> {
    prop::collection::vec(arb_shutdown_op(), 10..=30)
}

fn arb_policy_spec() -> impl Strategy<Value = PolicySpec> {
    let reconcile = prop_oneof![
        Just(ReconcileSnapshotPolicy::clear_on_identity_change()),
        Just(ReconcileSnapshotPolicy::AlwaysClear),
        Just(ReconcileSnapshotPolicy::AlwaysKeep),
    ];
    let auth = prop_oneof![
        Just(AuthFailurePolicy::ImmediateFatal),
        Just(AuthFailurePolicy::grace(2, Duration::from_secs(30))),
        Just(AuthFailurePolicy::NeverFatal),
    ];
    (reconcile, auth).prop_map(|(reconcile, auth)| PolicySpec { reconcile, auth })
}

// ============================================================================
// Model Harness & Invariant Verifier
// ============================================================================

async fn settle_tasks() {
    for _ in 0..24 {
        tokio::task::yield_now().await;
    }
}

struct HandlerObserver {
    violations: Arc<Mutex<Vec<String>>>,
    saw_fatal: Arc<AtomicBool>,
    events_seen: Arc<AtomicUsize>,
    _subs: Vec<cloudflare_flagship::openfeature::Subscription>,
}

impl HandlerObserver {
    fn attach(client: &StaticClient, server: &ModelMockServer) -> Self {
        let violations = Arc::new(Mutex::new(Vec::new()));
        let saw_fatal = Arc::new(AtomicBool::new(false));
        let events_seen = Arc::new(AtomicUsize::new(0));
        let mut subs = Vec::new();

        for event in [
            ProviderEvent::Ready,
            ProviderEvent::Error,
            ProviderEvent::Stale,
            ProviderEvent::Reconciling,
            ProviderEvent::ContextChanged,
            ProviderEvent::ConfigurationChanged,
        ] {
            let client_ref = client.clone();
            let server_ref = server.clone();
            let violations_ref = Arc::clone(&violations);
            let saw_fatal_ref = Arc::clone(&saw_fatal);
            let events_seen_ref = Arc::clone(&events_seen);

            subs.push(client.on(event, move |details| {
                if details.provider_name.as_ref() != CLIENT_PROVIDER_NAME {
                    return;
                }
                events_seen_ref.fetch_add(1, Ordering::Relaxed);
                let status = client_ref.provider_status();
                if event == ProviderEvent::Ready || status == ProviderStatus::Ready {
                    server_ref.mark_ever_ready();
                }
                // Re-entrant evaluation inside the event handler must never deadlock.
                let _ = client_ref.bool_value("tier_enabled", false);

                if saw_fatal_ref.load(Ordering::SeqCst) && status != ProviderStatus::Fatal {
                    violations_ref
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(format!(
                            "Fatal monotonicity violated inside {event:?} handler: status={status:?}"
                        ));
                }
                if status == ProviderStatus::Fatal {
                    saw_fatal_ref.store(true, Ordering::SeqCst);
                }

                let ok = match event {
                    ProviderEvent::Ready => status == ProviderStatus::Ready,
                    ProviderEvent::ContextChanged => {
                        matches!(status, ProviderStatus::Ready | ProviderStatus::Stale)
                    }
                    ProviderEvent::Error => {
                        matches!(status, ProviderStatus::Error | ProviderStatus::Fatal)
                    }
                    ProviderEvent::Stale => status == ProviderStatus::Stale,
                    ProviderEvent::Reconciling => status == ProviderStatus::Reconciling,
                    ProviderEvent::ConfigurationChanged => true,
                };
                if !ok {
                    violations_ref
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(format!(
                            "event {event:?} observed inconsistent provider_status={status:?}"
                        ));
                }
            }));
        }

        Self {
            violations,
            saw_fatal,
            events_seen,
            _subs: subs,
        }
    }

    fn take_violations(&self) -> Vec<String> {
        self.violations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

struct TraceState {
    api: StaticOpenFeature,
    client: StaticClient,
    provider: Arc<FlagshipClientProvider>,
    server: ModelMockServer,
    observer: HandlerObserver,
    policy: PolicySpec,
    latest_target_key: String,
    saw_fatal: bool,
    shut_down: bool,
    pending_ctx_tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl TraceState {
    fn assert_auth_backed_fatal(&self, step_label: &str) {
        let total_auth = self.server.auth_failures_delivered();
        let post_init_auth = self.server.post_init_auth_failures_delivered();
        let ever_ready = self.server.ever_ready();
        assert!(
            total_auth >= 1,
            "[{step_label}] ProviderStatus::Fatal observed without any delivered bulk 401/403 auth failure"
        );
        if ever_ready {
            match self.policy.auth {
                AuthFailurePolicy::ImmediateFatal => {
                    assert!(
                        post_init_auth >= 1,
                        "[{step_label}] post-init Fatal under ImmediateFatal requires >= 1 \
                         delivered bulk 401/403 failure, got {post_init_auth}"
                    );
                }
                AuthFailurePolicy::Grace {
                    min_consecutive_failures,
                    ..
                } => {
                    let required = usize::try_from(min_consecutive_failures).unwrap_or(usize::MAX);
                    assert!(
                        post_init_auth >= required,
                        "[{step_label}] post-init Fatal under Grace(min={required}) requires \
                         >= {required} delivered bulk 401/403 failures, got {post_init_auth}"
                    );
                }
                AuthFailurePolicy::NeverFatal => {
                    assert_ne!(
                        self.policy.auth,
                        AuthFailurePolicy::NeverFatal,
                        "[{step_label}] post-init Fatal must NEVER be observed under \
                         AuthFailurePolicy::NeverFatal (total_auth={total_auth}, \
                         post_init_auth={post_init_auth})"
                    );
                }
            }
        }
    }

    fn check_invariants(&mut self, step_label: &str) {
        let rate_violations = self.server.rate_limit_violations();
        assert!(
            rate_violations.is_empty(),
            "[{step_label}] Retry-After violations: {rate_violations:?}"
        );
        let sse_violations = self.server.sse_security_violations();
        assert!(
            sse_violations.is_empty(),
            "[{step_label}] SSE security violations: {sse_violations:?}"
        );
        let handler_violations = self.observer.take_violations();
        assert!(
            handler_violations.is_empty(),
            "[{step_label}] handler violations: {handler_violations:?}"
        );

        if self.shut_down {
            return;
        }

        let status = self.client.provider_status();
        if status == ProviderStatus::Ready {
            self.server.mark_ever_ready();
        }
        if self.observer.saw_fatal.load(Ordering::SeqCst) || status == ProviderStatus::Fatal {
            self.saw_fatal = true;
            self.observer.saw_fatal.store(true, Ordering::SeqCst);
        }

        let owner_details = self.client.string_details("owner", "DEFAULT");
        let owner_fast = self.client.string_value("owner", "DEFAULT");
        assert_eq!(
            owner_fast, owner_details.value,
            "[{step_label}] string_value fast path diverged from string_details"
        );

        let tier_details = self.client.bool_details("tier_enabled", false);
        let tier_fast = self.client.bool_value("tier_enabled", false);
        assert_eq!(
            tier_fast, tier_details.value,
            "[{step_label}] bool_value fast path diverged from bool_details"
        );

        // Invariant 4: Terminal Fatal monotonicity & auth-backed Fatal guard.
        if self.saw_fatal {
            self.assert_auth_backed_fatal(step_label);
            assert_eq!(
                status,
                ProviderStatus::Fatal,
                "[{step_label}] status left Fatal: {status:?}"
            );
            assert_eq!(
                owner_details.error_code,
                Some(EvaluationErrorCode::ProviderFatal),
                "[{step_label}] owner_details must return ProviderFatal once Fatal"
            );
            assert_eq!(owner_details.value, "DEFAULT");
            assert_eq!(
                tier_details.error_code,
                Some(EvaluationErrorCode::ProviderFatal)
            );
            assert!(!tier_details.value);
            return;
        }

        // Invariant 1: Zero cross-identity snapshot leak.
        let clears_on_identity = matches!(
            self.policy.reconcile,
            ReconcileSnapshotPolicy::ClearOnIdentityChange { .. }
                | ReconcileSnapshotPolicy::AlwaysClear
        );
        if clears_on_identity
            && owner_details.error_code.is_none()
            && owner_details.reason != EvaluationReason::Default
            && owner_details.reason != EvaluationReason::Error
        {
            let expected_key = &self.latest_target_key;
            assert_eq!(
                &owner_details.value, expected_key,
                "[{step_label}] CROSS-IDENTITY LEAK! cached owner='{}' != target='{expected_key}' (status={status:?})",
                owner_details.value
            );
        }

        // Invariant 5: DISABLED caller-default invariant.
        let dis_false = self.client.bool_details("disabled_flag", false);
        if dis_false.error_code.is_none() {
            assert!(
                !dis_false.value,
                "[{step_label}] disabled flag ignored caller default=false"
            );
            assert_eq!(dis_false.reason, EvaluationReason::Disabled);
            assert!(dis_false.variant.is_none());

            let dis_true = self.client.bool_details("disabled_flag", true);
            assert!(
                dis_true.value,
                "[{step_label}] disabled flag ignored caller default=true"
            );
            assert_eq!(dis_true.reason, EvaluationReason::Disabled);
            assert!(dis_true.variant.is_none());
            assert!(dis_true.error_code.is_none());
        }
    }

    async fn apply_op(&mut self, op: ModelOp) {
        if self.shut_down {
            return;
        }
        match op {
            ModelOp::SetContext { user, tier, mode } => {
                let ctx = user.to_context(tier);
                ctx.targeting_key()
                    .unwrap_or_default()
                    .clone_into(&mut self.latest_target_key);
                match mode {
                    ContextMode::Blocking => {
                        let api = self.api.clone();
                        if let Ok(handle) = tasks::spawn(async move {
                            let _ = api.set_context(ctx).await;
                        }) {
                            self.pending_ctx_tasks.push(handle);
                        }
                        settle_tasks().await;
                    }
                    ContextMode::CancelledEarly => {
                        let fut = self.api.set_context(ctx);
                        let _ = timeout(Duration::from_millis(1), fut).await;
                        settle_tasks().await;
                    }
                }
            }
            ModelOp::CompleteBulk { slot_pick, reply } => {
                let _ = self.server.complete_bulk(usize::from(slot_pick), reply);
                settle_tasks().await;
            }
            ModelOp::CompleteSseConnect { slot_pick, reply } => {
                let _ = self
                    .server
                    .complete_sse_connect(usize::from(slot_pick), reply);
                settle_tasks().await;
            }
            ModelOp::PushSse { stream_pick, push } => {
                let _ = self.server.push_sse(usize::from(stream_pick), push);
                settle_tasks().await;
            }
            ModelOp::Pause => {
                self.provider.pause();
                settle_tasks().await;
            }
            ModelOp::Resume => {
                self.provider.resume();
                settle_tasks().await;
            }
            ModelOp::AdvanceTime { secs } => {
                tokio::time::advance(Duration::from_secs(u64::from(secs))).await;
                settle_tasks().await;
            }
            ModelOp::EvaluateAndCheck => {}
            ModelOp::Shutdown => {
                self.shut_down = true;
                self.api.shutdown().await;
                settle_tasks().await;
            }
        }
    }

    async fn assert_all_ctx_tasks_completed(&mut self, phase: &str) {
        for _ in 0..60 {
            settle_tasks().await;
            if self
                .pending_ctx_tasks
                .iter()
                .all(tokio::task::JoinHandle::is_finished)
            {
                break;
            }
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        settle_tasks().await;

        for (idx, handle) in self.pending_ctx_tasks.drain(..).enumerate() {
            assert!(
                handle.is_finished(),
                "[{phase}] spawned blocking set_context task #{idx} hung without completing \
                 (status={:?}, provider.status={:?}, shut_down={}, saw_fatal={})",
                self.client.provider_status(),
                self.provider.status(),
                self.shut_down,
                self.saw_fatal,
            );
            let res = handle.await;
            assert!(
                res.is_ok(),
                "[{phase}] set_context task #{idx} panicked: {:?}",
                res.err()
            );
        }
    }

    async fn verify_quiescence_convergence(&mut self) {
        if self.shut_down {
            self.assert_all_ctx_tasks_completed("quiescence_shutdown")
                .await;
            return;
        }
        if self.saw_fatal {
            self.check_invariants("quiescence_fatal");
            self.assert_all_ctx_tasks_completed("quiescence_fatal")
                .await;
            return;
        }

        self.provider.resume();
        self.server.enable_auto_reply_ok();
        settle_tasks().await;

        let expected_key = self.latest_target_key.clone();

        // Advance virtual time in 1s increments so timers and timeouts fire in
        // chronological order across any active Retry-After / backoff / poll window.
        for _ in 0..360 {
            if self.client.provider_status() == ProviderStatus::Fatal {
                self.saw_fatal = true;
                self.check_invariants("quiescence_fatal");
                self.assert_all_ctx_tasks_completed("quiescence_fatal")
                    .await;
                return;
            }
            if self.client.provider_status() == ProviderStatus::Ready
                && self.client.string_value("owner", "DEFAULT") == expected_key
                && self.api.context().targeting_key().unwrap_or_default() == expected_key
                && self
                    .pending_ctx_tasks
                    .iter()
                    .all(tokio::task::JoinHandle::is_finished)
            {
                break;
            }
            tokio::time::advance(Duration::from_secs(1)).await;
            settle_tasks().await;
        }

        self.check_invariants("quiescence");
        if self.saw_fatal {
            self.assert_all_ctx_tasks_completed("quiescence_fatal")
                .await;
            return;
        }

        assert_eq!(
            self.client.provider_status(),
            ProviderStatus::Ready,
            "provider failed to converge to Ready on quiescence \
             (provider.status={:?}, last_error={:?}, owner={:?}, expected_key={:?}, \
             total_bulk={}, pending_bulk={})",
            self.provider.status(),
            self.provider.last_error(),
            self.client.string_value("owner", "DEFAULT"),
            expected_key,
            self.server.total_bulk_requests(),
            self.server.pending_bulk_count(),
        );
        assert_eq!(
            self.api.context().targeting_key().unwrap_or_default(),
            expected_key,
            "registry context failed to converge to latest target on quiescence"
        );
        assert_eq!(
            self.client.string_value("owner", "DEFAULT"),
            expected_key,
            "provider converged to wrong targetingKey snapshot on quiescence"
        );
        assert!(
            self.observer.events_seen.load(Ordering::SeqCst) > 0,
            "expected at least one lifecycle event to be observed before quiescence"
        );
        self.assert_all_ctx_tasks_completed("quiescence").await;
    }

    async fn finish(mut self) {
        if !self.shut_down {
            self.api.shutdown().await;
        }
        self.assert_all_ctx_tasks_completed("finish").await;
        settle_tasks().await;
        assert_eq!(
            self.provider.active_task_count(),
            0,
            "provider leaked background tasks after shutdown"
        );
    }
}

fn run_model_trace(seed: u64, policy: PolicySpec, ops: &[ModelOp]) -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .map_err(|err| format!("runtime build failed: {err}"))?;

    rt.block_on(async move {
        let clock = TokioVirtualClock::at_epoch(1_700_000_000).shared();
        let server = ModelMockServer::new(Arc::clone(&clock));

        let config = FlagshipClientConfig::builder("acct_model", "app_model")
            .base_url(MOCK_BASE_URL)
            .api_token("model-test-token")
            .clock(Arc::clone(&clock))
            .mock_transport(Arc::new(server.clone()))
            .jitter_seed(seed)
            .retry_policy(RetryPolicy {
                base_delay: Duration::from_secs(2),
                max_delay: Duration::from_secs(16),
                max_retries: 4,
                jitter_factor: 0.25,
            })
            .sse_retry_policy(RetryPolicy {
                base_delay: Duration::from_secs(2),
                max_delay: Duration::from_secs(16),
                max_retries: 4,
                jitter_factor: 0.25,
            })
            .poll_interval(Some(Duration::from_secs(20)))
            .enable_sse(true)
            .auth_failure_policy(policy.auth)
            .reconcile_snapshot_policy(policy.reconcile.clone())
            .request_timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|err| format!("client config build failed: {err}"))?;

        let provider = Arc::new(
            FlagshipClientProvider::new(config)
                .map_err(|err| format!("client provider init failed: {err}"))?,
        );
        let api = StaticOpenFeature::new().with_reconcile_timeout(Duration::from_secs(15));
        let client = api.client();
        let observer = HandlerObserver::attach(&client, &server);

        // Start with initial user Alice, then attach provider non-blockingly so
        // init itself participates in the model's fault/reconcile interleavings.
        let _ = api.set_context(UserId::Alice.to_context(0)).await;
        api.set_provider(Arc::clone(&provider));
        settle_tasks().await;

        let mut trace = TraceState {
            api,
            client,
            provider,
            server,
            observer,
            policy,
            latest_target_key: "alice".to_owned(),
            saw_fatal: false,
            shut_down: false,
            pending_ctx_tasks: Vec::new(),
        };

        trace.check_invariants("init");
        for (idx, &op) in ops.iter().enumerate() {
            trace.apply_op(op).await;
            trace.check_invariants(&format!("op[{idx}]={op:?}"));
        }

        trace.verify_quiescence_convergence().await;
        trace.finish().await;
        Ok(())
    })
}

// ============================================================================
// Proptest Suites (48+ cases per policy configuration, pinned distinct seeds)
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 48,
        max_shrink_iters: 2048,
        rng_seed: proptest::test_runner::RngSeed::Fixed(0xF1A6_5101_0000_0001),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn model_proptest_clear_on_identity_change_grace(
        seed in any::<u64>(),
        ops in arb_convergence_ops(),
    ) {
        assert_eq!(
            run_model_trace(
                seed,
                PolicySpec {
                    reconcile: ReconcileSnapshotPolicy::clear_on_identity_change(),
                    auth: AuthFailurePolicy::grace(2, Duration::from_secs(30)),
                },
                &ops,
            ),
            Ok(())
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 48,
        max_shrink_iters: 2048,
        rng_seed: proptest::test_runner::RngSeed::Fixed(0xF1A6_5101_0000_0002),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn model_proptest_always_clear_immediate_fatal(
        seed in any::<u64>(),
        ops in arb_convergence_ops(),
    ) {
        assert_eq!(
            run_model_trace(
                seed,
                PolicySpec {
                    reconcile: ReconcileSnapshotPolicy::AlwaysClear,
                    auth: AuthFailurePolicy::ImmediateFatal,
                },
                &ops,
            ),
            Ok(())
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 48,
        max_shrink_iters: 2048,
        rng_seed: proptest::test_runner::RngSeed::Fixed(0xF1A6_5101_0000_0003),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn model_proptest_always_keep_never_fatal(
        seed in any::<u64>(),
        ops in arb_convergence_ops(),
    ) {
        assert_eq!(
            run_model_trace(
                seed,
                PolicySpec {
                    reconcile: ReconcileSnapshotPolicy::AlwaysKeep,
                    auth: AuthFailurePolicy::NeverFatal,
                },
                &ops,
            ),
            Ok(())
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 48,
        max_shrink_iters: 2048,
        rng_seed: proptest::test_runner::RngSeed::Fixed(0xF1A6_5101_0000_0004),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn model_proptest_all_policy_combinations(
        seed in any::<u64>(),
        policy in arb_policy_spec(),
        ops in arb_convergence_ops(),
    ) {
        assert_eq!(run_model_trace(seed, policy, &ops), Ok(()));
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 48,
        max_shrink_iters: 2048,
        rng_seed: proptest::test_runner::RngSeed::Fixed(0xF1A6_5101_0000_0005),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn proptest_shutdown_interleavings(
        seed in any::<u64>(),
        policy in arb_policy_spec(),
        ops in arb_shutdown_ops(),
    ) {
        assert_eq!(run_model_trace(seed, policy, &ops), Ok(()));
    }
}

// ============================================================================
// Dedicated Regression Canaries & Multi-Domain / Panicking Handler Tests
// ============================================================================

#[test]
fn imf_fixdate_formatter_roundtrips_with_parse_retry_after() {
    let base = 1_700_000_000_u64;
    for delta in [0_u64, 1, 5, 30, 125, 300] {
        let formatted = format_imf_fixdate(base + delta);
        let parsed = parse_retry_after(&formatted, base);
        assert_eq!(
            parsed,
            Some(Duration::from_secs(delta)),
            "IMF-fixdate '{formatted}' failed to parse back to {delta}s"
        );
    }
    // Durations above MAX_RETRY_AFTER_CAP (300s) clamp cleanly to 300s.
    let far_future = format_imf_fixdate(base + 3_600);
    assert_eq!(
        parse_retry_after(&far_future, base),
        Some(Duration::from_secs(300))
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn regression_canary_a_b_a_and_retry_after_across_pause_resume_set_context() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();

    rt.block_on(async {
        let clock = TokioVirtualClock::at_epoch(1_700_000_000).shared();
        let server = ModelMockServer::new(Arc::clone(&clock));

        let config = FlagshipClientConfig::builder("acct_canary", "app_canary")
            .base_url(MOCK_BASE_URL)
            .api_token("canary-token")
            .clock(Arc::clone(&clock))
            .mock_transport(Arc::new(server.clone()))
            .jitter_seed(99)
            .poll_interval(Some(Duration::from_secs(60)))
            .enable_sse(false)
            .reconcile_snapshot_policy(ReconcileSnapshotPolicy::clear_on_identity_change())
            .build()
            .unwrap();

        let provider = Arc::new(FlagshipClientProvider::new(config).unwrap());
        let api = StaticOpenFeature::new();
        let client = api.client();

        // 1. Initialize as Alice (epoch 1).
        let _ = api.set_context(UserId::Alice.to_context(1)).await;
        api.set_provider(Arc::clone(&provider));
        settle_tasks().await;
        assert!(server.complete_bulk(
            0,
            BulkReply::Ok200 {
                version_idx: 1,
                with_etag: true,
                with_sse_ticket: false,
            }
        ));
        settle_tasks().await;
        assert_eq!(client.provider_status(), ProviderStatus::Ready);
        assert_eq!(client.string_value("owner", "DEFAULT"), "alice");

        // 2. Exact A -> B -> A rapid switch: Alice -> Bob -> Alice before Bob completes.
        let api_b = api.clone();
        let h_b = tasks::spawn(async move {
            let _ = api_b.set_context(UserId::Bob.to_context(1)).await;
        })
        .unwrap();
        settle_tasks().await;
        // Under ClearOnIdentityChange, snapshot is cleared immediately on switch to Bob.
        assert_eq!(client.string_value("owner", "DEFAULT"), "DEFAULT");

        let api_a2 = api.clone();
        let h_a2 = tasks::spawn(async move {
            let _ = api_a2.set_context(UserId::Alice.to_context(2)).await;
        })
        .unwrap();
        settle_tasks().await;

        // Complete Bob's superseded slot: SDK MUST drop Bob's snapshot without leaking it
        // and immediately dispatch the coalesced fetch for Alice (tier 2).
        assert!(server.complete_bulk(
            0,
            BulkReply::Ok200 {
                version_idx: 2,
                with_etag: true,
                with_sse_ticket: false,
            }
        ));
        settle_tasks().await;
        assert_ne!(
            client.string_value("owner", "DEFAULT"),
            "bob",
            "superseded Bob snapshot must NEVER leak after A->B->A switch"
        );
        // Complete Alice's coalesced slot: provider converges to Ready with Alice!
        if server.pending_bulk_count() > 0 {
            assert!(server.complete_bulk(
                0,
                BulkReply::Ok200 {
                    version_idx: 3,
                    with_etag: true,
                    with_sse_ticket: false,
                }
            ));
            settle_tasks().await;
        }
        assert_eq!(client.provider_status(), ProviderStatus::Ready);
        assert_eq!(client.string_value("owner", "DEFAULT"), "alice");
        h_b.await.expect("h_b task panicked");
        h_a2.await.expect("h_a2 task panicked");

        // 3. Retry-After (IMF-fixdate 30s) must be respected across Pause, SetContext, Resume.
        let api_c = api.clone();
        let h_c = tasks::spawn(async move {
            let _ = api_c.set_context(UserId::Carol.to_context(1)).await;
        })
        .unwrap();
        settle_tasks().await;
        assert!(server.complete_bulk(
            0,
            BulkReply::RateLimit429 {
                secs: 30,
                use_http_date: true,
            }
        ));
        settle_tasks().await;

        let count_after_429 = server.total_bulk_requests();
        provider.pause();
        settle_tasks().await;

        // Switch context while paused under active Retry-After, then resume.
        let api_paused_bob = api.clone();
        let paused_bob_handle = tasks::spawn(async move {
            let _ = api_paused_bob.set_context(UserId::Bob.to_context(2)).await;
        })
        .expect("spawn paused bob context switch");
        settle_tasks().await;
        provider.resume();
        settle_tasks().await;

        // Advance 29s total (still inside the 30s Retry-After window): NO request may fire!
        tokio::time::advance(Duration::from_secs(15)).await;
        settle_tasks().await;
        tokio::time::advance(Duration::from_secs(14)).await;
        settle_tasks().await;
        assert_eq!(
            server.total_bulk_requests(),
            count_after_429,
            "bulk request fired before Retry-After window elapsed"
        );
        assert_eq!(server.rate_limit_violations(), Vec::<String>::new());

        // Advance final 1s (30s elapsed): request fires now and converges to Bob!
        tokio::time::advance(Duration::from_secs(1)).await;
        settle_tasks().await;
        assert_eq!(server.pending_bulk_count(), 1);
        assert!(server.complete_bulk(
            0,
            BulkReply::Ok200 {
                version_idx: 3,
                with_etag: true,
                with_sse_ticket: false,
            }
        ));
        settle_tasks().await;
        assert_eq!(server.rate_limit_violations(), Vec::<String>::new());
        assert_eq!(client.provider_status(), ProviderStatus::Ready);
        assert_eq!(client.string_value("owner", "DEFAULT"), "bob");

        h_c.await.expect("h_c task panicked");
        paused_bob_handle
            .await
            .expect("paused_bob_handle task panicked");
        api.shutdown().await;
        assert_eq!(provider.active_task_count(), 0);
    });
}

#[test]
fn reconciling_uninitialized_binding_does_not_strand_coalesced_context_updates() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();

    rt.block_on(async {
        let clock = TokioVirtualClock::at_epoch(1_700_000_000).shared();
        let server = ModelMockServer::new(Arc::clone(&clock));

        let config = FlagshipClientConfig::builder("acct_reconcile_bug", "app_reconcile_bug")
            .base_url(MOCK_BASE_URL)
            .api_token("reconcile-canary-token")
            .clock(Arc::clone(&clock))
            .mock_transport(Arc::new(server.clone()))
            .jitter_seed(7)
            .retry_policy(RetryPolicy {
                base_delay: Duration::from_secs(2),
                max_delay: Duration::from_secs(16),
                max_retries: 0,
                jitter_factor: 0.0,
            })
            .poll_interval(Some(Duration::from_secs(20)))
            .enable_sse(false)
            .reconcile_snapshot_policy(ReconcileSnapshotPolicy::clear_on_identity_change())
            .build()
            .unwrap();

        let provider = Arc::new(FlagshipClientProvider::new(config).unwrap());
        let api = StaticOpenFeature::new().with_reconcile_timeout(Duration::from_secs(15));
        let client = api.client();

        // 1. Initial fetch for Alice fails with 503 -> binding remains `!initialized` with status `Error`.
        let _ = api.set_context(UserId::Alice.to_context(0)).await;
        api.set_provider(Arc::clone(&provider));
        settle_tasks().await;
        assert_eq!(server.pending_bulk_count(), 1);
        assert!(server.complete_bulk(0, BulkReply::Server503));
        settle_tasks().await;
        assert_eq!(client.provider_status(), ProviderStatus::Error);

        // 2. First set_context(Bob) transitions the uninitialized binding into `Reconciling`
        //    and dispatches Bob's bulk fetch (held open in-flight).
        let api_bob = api.clone();
        let h_bob = tasks::spawn(async move {
            let _ = api_bob.set_context(UserId::Bob.to_context(1)).await;
        })
        .unwrap();
        settle_tasks().await;
        assert_eq!(client.provider_status(), ProviderStatus::Reconciling);
        assert_eq!(server.pending_bulk_count(), 1);

        // 3. While the uninitialized binding is `Reconciling`, coalesce set_context(Carol)
        //    into `RunningDirty` (advancing required_context_epoch to Carol).
        let api_carol = api.clone();
        let h_carol = tasks::spawn(async move {
            let _ = api_carol.set_context(UserId::Carol.to_context(2)).await;
        })
        .unwrap();
        settle_tasks().await;
        assert_eq!(client.provider_status(), ProviderStatus::Reconciling);

        // 4. Fail Bob's in-flight fetch with 429 Retry-After (5s) so pass 1 finishes while
        //    `binding.initialized` is STILL `false` and `binding.status` is STILL `Reconciling`.
        assert!(server.complete_bulk(
            0,
            BulkReply::RateLimit429 {
                secs: 5,
                use_http_date: false,
            }
        ));
        settle_tasks().await;

        // 5. Quiescence: enable auto-200 replies and advance virtual time across Retry-After.
        //    Pass 2 MUST treat the `!initialized && Reconciling` binding as eligible, reconcile
        //    Carol, converge to `Ready` with `"carol"`, and finish both `set_context` tasks.
        server.enable_auto_reply_ok();
        for _ in 0..60 {
            settle_tasks().await;
            if client.provider_status() == ProviderStatus::Ready
                && client.string_value("owner", "DEFAULT") == "carol"
                && h_bob.is_finished()
                && h_carol.is_finished()
            {
                break;
            }
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        settle_tasks().await;

        assert_eq!(
            client.provider_status(),
            ProviderStatus::Ready,
            "uninitialized Reconciling binding stranded coalesced context update"
        );
        assert_eq!(
            api.context().targeting_key(),
            Some("carol"),
            "registry context did not converge to Carol"
        );
        assert_eq!(
            client.string_value("owner", "DEFAULT"),
            "carol",
            "provider snapshot did not converge to Carol"
        );
        assert!(
            h_bob.is_finished(),
            "first set_context(Bob) task hung instead of completing"
        );
        assert!(
            h_carol.is_finished(),
            "coalesced set_context(Carol) task hung instead of completing"
        );
        h_bob.await.expect("h_bob panicked");
        h_carol.await.expect("h_carol panicked");

        api.shutdown().await;
        assert_eq!(provider.active_task_count(), 0);
    });
}

#[test]
fn multi_domain_provider_swap_and_panicking_event_handler_isolation() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();

    rt.block_on(async {
        let clock = TokioVirtualClock::at_epoch(1_700_000_000).shared();
        let server_old = ModelMockServer::new(Arc::clone(&clock));
        let server_new = ModelMockServer::new(Arc::clone(&clock));

        let make_provider = |srv: &ModelMockServer, seed: u64| {
            let cfg = FlagshipClientConfig::builder("acct_swap", "app_swap")
                .base_url(MOCK_BASE_URL)
                .api_token("swap-token")
                .clock(Arc::clone(&clock))
                .mock_transport(Arc::new(srv.clone()))
                .jitter_seed(seed)
                .poll_interval(Some(Duration::from_secs(60)))
                .enable_sse(false)
                .build()
                .unwrap();
            Arc::new(FlagshipClientProvider::new(cfg).unwrap())
        };

        let provider_old = make_provider(&server_old, 1);
        let provider_new = make_provider(&server_new, 2);

        let api = StaticOpenFeature::new();
        let domain_client = api.named_client("checkout");
        let default_client = api.client();

        // Register a panicking handler BEFORE a healthy observer to prove isolation.
        let healthy_ready_count = Arc::new(AtomicUsize::new(0));
        let healthy_ref = Arc::clone(&healthy_ready_count);
        let _panic_sub = domain_client.on(ProviderEvent::Ready, |details| {
            assert_ne!(
                details.provider_name.as_ref(),
                CLIENT_PROVIDER_NAME,
                "intentional handler panic to verify isolation"
            );
        });
        let _healthy_sub = domain_client.on(ProviderEvent::Ready, move |details| {
            if details.provider_name.as_ref() == CLIENT_PROVIDER_NAME {
                healthy_ref.fetch_add(1, Ordering::SeqCst);
            }
        });

        let _ = api
            .set_domain_context("checkout", UserId::Alice.to_context(1))
            .await;
        api.set_domain_provider("checkout", Arc::clone(&provider_old));
        settle_tasks().await;

        // Initialize old provider: panicking handler fires, healthy handler STILL runs!
        assert!(server_old.complete_bulk(
            0,
            BulkReply::Ok200 {
                version_idx: 1,
                with_etag: true,
                with_sse_ticket: false,
            }
        ));
        settle_tasks().await;
        assert_eq!(domain_client.provider_status(), ProviderStatus::Ready);
        assert_eq!(domain_client.string_value("owner", "DEFAULT"), "alice");
        assert_eq!(healthy_ready_count.load(Ordering::SeqCst), 1);
        // Default domain remains untouched (NoOpProvider).
        assert_eq!(default_client.provider_status(), ProviderStatus::Ready);
        assert_eq!(default_client.string_value("owner", "DEFAULT"), "DEFAULT");

        // Swap checkout domain provider mid-operation while updating context to Bob.
        server_new.enable_auto_reply_ok();
        api.set_domain_provider_and_wait("checkout", Arc::clone(&provider_new))
            .await
            .unwrap();
        settle_tasks().await;

        // Old provider was cleanly shut down with zero leaked tasks.
        assert_eq!(provider_old.active_task_count(), 0);
        assert_eq!(domain_client.provider_status(), ProviderStatus::Ready);
        assert_eq!(domain_client.string_value("owner", "DEFAULT"), "alice");
        assert_eq!(healthy_ready_count.load(Ordering::SeqCst), 2);

        // Context reconciliation on new provider works cleanly after the panicking handler.
        api.set_domain_context("checkout", UserId::Bob.to_context(2))
            .await
            .unwrap();
        assert_eq!(domain_client.provider_status(), ProviderStatus::Ready);
        assert_eq!(domain_client.string_value("owner", "DEFAULT"), "bob");

        api.shutdown().await;
        assert_eq!(provider_new.active_task_count(), 0);
    });
}
