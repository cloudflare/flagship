#![forbid(unsafe_code)]
//! Milestone 6 Concurrency & Repeated Lifecycle Soak Suite.
//!
//! Fast, deterministic soak tests (< 3–5s total) exercising:
//! 1. Multi-threaded wait-free reads concurrent with 15 consecutive `/definitions`
//!    snapshot swaps (changing `ETags` and targeting rules).
//! 2. 30 consecutive provider replacements (`InMemoryProvider` + `FlagshipServerProvider`)
//!    on both `OpenFeature` and `StaticOpenFeature` under concurrent reads and
//!    re-entrant event `Subscription` churn.
//! 3. 20 rapid cycles of `FlagshipClientProvider` SSE connect/disconnect, `pause()` /
//!    `resume()`, `on_context_changed()`, SSE refetch hints, and forced TCP FIN closes,
//!    plus drop-without-`shutdown()` leak verification.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use cloudflare_flagship::FlagshipClient;
use cloudflare_flagship::openfeature::{
    EvaluationDetails, EvaluationErrorCode, EvaluationReason, Hook, InMemoryFlag, InMemoryProvider,
    OpenFeature, ProviderEvent, StaticOpenFeature, Subscription, context,
};
use cloudflare_flagship::proto::{ConfigVersion, RetryPolicy};
use cloudflare_flagship::providers::{
    FlagshipClientConfig, FlagshipClientProvider, FlagshipServerConfig, FlagshipServerProvider,
    ServerEvaluationMode,
};
use cloudflare_flagship::runtime::clock::{sleep, timeout};
use cloudflare_flagship::runtime::tasks;
use http::StatusCode;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Barrier, Notify, mpsc, oneshot};

const fn fast_retry() -> RetryPolicy {
    RetryPolicy {
        base_delay: Duration::from_millis(10),
        max_delay: Duration::from_millis(30),
        max_retries: 3,
        jitter_factor: 0.0,
    }
}

fn version_for_gen(gen_num: usize) -> String {
    format!("{gen_num:064x}")
}

fn make_ticket(seq: usize) -> String {
    let mut ticket = format!("soak_ticket_{seq:05}_");
    while ticket.len() < 43 {
        ticket.push('z');
    }
    ticket.truncate(43);
    ticket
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
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| desc)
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

struct ParsedHttpRequest {
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl ParsedHttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

async fn read_http_request(stream: &TcpStream) -> Option<ParsedHttpRequest> {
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

    let mut headers = Vec::new();
    let mut content_length = 0_usize;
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

    Some(ParsedHttpRequest {
        target,
        headers,
        body,
    })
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
// 1. Multi-Threaded Wait-Free Read + 15 Consecutive Definitions Swap Soak
// ============================================================================

struct RotatingDefinitionsServer {
    base_url: String,
    served_generations: Arc<AtomicUsize>,
    max_generations: usize,
    shutdown: Option<oneshot::Sender<()>>,
}

async fn handle_rotating_definitions_conn(
    stream: TcpStream,
    served: &AtomicUsize,
    max_generations: usize,
) {
    let Some(req) = read_http_request(&stream).await else {
        return;
    };
    if !req.target.contains("/definitions") {
        write_http_response(&stream, 404, &[], b"{}").await;
        return;
    }
    let mut prev = served.load(Ordering::Acquire);
    let gen_num = loop {
        let next = (prev + 1).min(max_generations);
        match served.compare_exchange_weak(prev, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break next,
            Err(actual) => prev = actual,
        }
    };
    let etag = format!("\"soak-etag-{gen_num}\"");
    if req.header("if-none-match") == Some(etag.as_str()) {
        write_http_response(&stream, 304, &[("ETag", &etag)], b"").await;
        return;
    }

    let version = version_for_gen(gen_num);
    let bool_default = if gen_num % 2 == 1 { "on" } else { "off" };
    let target_cohort = format!("cohort-{}", gen_num % 4);
    let gen_str = format!("gen-{gen_num}");
    let gen_i64 = i64::try_from(gen_num).unwrap_or(1);

    let body = serde_json::to_vec(&serde_json::json!({
        "metadata": { "version": version },
        "flags": {
            "bool-flag": {
                "key": "bool-flag",
                "enabled": true,
                "default_variation": bool_default,
                "variations": { "on": true, "off": false },
                "rules": [
                    {
                        "conditions": [
                            {
                                "attribute": "cohort",
                                "operator": "equals",
                                "value": target_cohort
                            }
                        ],
                        "serve_variation": "on"
                    }
                ]
            },
            "int-flag": {
                "key": "int-flag",
                "enabled": true,
                "default_variation": "v",
                "variations": { "v": gen_i64 },
                "rules": []
            },
            "string-flag": {
                "key": "string-flag",
                "enabled": true,
                "default_variation": "v",
                "variations": { "v": gen_str },
                "rules": []
            }
        }
    }))
    .unwrap_or_default();

    write_http_response(
        &stream,
        200,
        &[("Content-Type", "application/json"), ("ETag", &etag)],
        &body,
    )
    .await;
}

impl RotatingDefinitionsServer {
    async fn start(max_generations: usize) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|err| format!("bind definitions soak listener: {err}"))?;
        let addr = listener
            .local_addr()
            .map_err(|err| format!("local addr: {err}"))?;
        let base_url = format!("http://{addr}");
        let served_generations = Arc::new(AtomicUsize::new(0));
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        let served_clone = Arc::clone(&served_generations);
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
                let served = Arc::clone(&served_clone);
                if tasks::spawn(async move {
                    handle_rotating_definitions_conn(stream, &served, max_generations).await;
                })
                .is_err()
                {
                    break;
                }
            }
        })
        .map_err(|err| format!("spawn definitions soak accept task: {err}"))?;

        Ok(Self {
            base_url,
            served_generations,
            max_generations,
            shutdown: Some(shutdown_tx),
        })
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }

    fn served(&self) -> usize {
        self.served_generations.load(Ordering::Acquire)
    }
}

impl Drop for RotatingDefinitionsServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

fn spawn_wait_free_reader(
    reader_idx: usize,
    total_snapshots: usize,
    client: FlagshipClient,
    stop: Arc<AtomicBool>,
    total_reads: Arc<AtomicUsize>,
) -> Result<tokio::task::JoinHandle<(i64, i64)>, cloudflare_flagship::runtime::RuntimeError> {
    tasks::spawn(async move {
        let cohort = format!("cohort-{}", reader_idx % 4);
        let ctx = context!(
            targeting_key: format!("reader-{reader_idx}"),
            "cohort" => cohort,
        );
        let mut local_reads = 0_usize;
        let mut min_seen_int = i64::MAX;
        let mut max_seen_int = 0_i64;
        let max_gen = i64::try_from(total_snapshots).unwrap_or(16);

        while !stop.load(Ordering::Acquire) {
            let b_details = client.bool_details("bool-flag", false, &ctx);
            assert!(
                !b_details.is_error(),
                "wait-free bool read errored: {:?}",
                b_details.error_code
            );
            assert!(matches!(b_details.variant.as_deref(), Some("on" | "off")));

            let int_val = client.int_value("int-flag", -1, &ctx);
            assert!(
                (1..=max_gen).contains(&int_val),
                "int-flag saw corrupted value: {int_val}"
            );
            assert!(
                int_val >= max_seen_int,
                "snapshot generation regressed: {int_val} < {max_seen_int}"
            );
            min_seen_int = min_seen_int.min(int_val);
            max_seen_int = int_val;

            let str_val = client.string_value("string-flag", "ERROR", &ctx);
            let parsed_gen = str_val
                .strip_prefix("gen-")
                .and_then(|s| s.parse::<usize>().ok());
            assert!(
                matches!(parsed_gen, Some(g) if (1..=total_snapshots).contains(&g)),
                "string-flag saw corrupted value: {str_val}"
            );

            local_reads += 1;
            if local_reads.is_multiple_of(64) {
                tokio::task::yield_now().await;
            }
        }

        total_reads.fetch_add(local_reads, Ordering::AcqRel);
        (min_seen_int, max_seen_int)
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn soak_multithreaded_wait_free_reads_during_15_snapshot_swaps() {
    // 1 initial snapshot + 15 consecutive swaps = 16 generations (even final
    // generation so `bool-flag` default is `"off"` and targeting is genuinely tested).
    const TOTAL_SNAPSHOTS: usize = 16;
    const READER_TASKS: usize = 8;

    let server = RotatingDefinitionsServer::start(TOTAL_SNAPSHOTS)
        .await
        .expect("start definitions soak server");
    let config = FlagshipServerConfig::builder("acct-soak", "app-soak")
        .api_token("soak-token")
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .mode(ServerEvaluationMode::Local)
        .poll_interval(Duration::from_millis(12))
        .retry_policy(fast_retry())
        .build()
        .expect("build local soak config");

    let provider = Arc::new(FlagshipServerProvider::new(config).expect("server provider"));
    let client = FlagshipClient::from_server_provider(Arc::clone(&provider))
        .await
        .expect("init FlagshipClient");

    let stop = Arc::new(AtomicBool::new(false));
    let total_reads = Arc::new(AtomicUsize::new(0));
    let handles: Vec<_> = (0..READER_TASKS)
        .map(|reader_idx| {
            spawn_wait_free_reader(
                reader_idx,
                TOTAL_SNAPSHOTS,
                client.clone(),
                Arc::clone(&stop),
                Arc::clone(&total_reads),
            )
            .expect("spawn reader task")
        })
        .collect();

    let final_version = version_for_gen(TOTAL_SNAPSHOTS);
    wait_until("all 15 consecutive definitions snapshots swapped", || {
        provider.snapshot_version().as_deref() == Some(final_version.as_str())
    })
    .await
    .expect("15 snapshot swaps completed");

    assert_eq!(server.served(), server.max_generations);

    stop.store(true, Ordering::Release);
    let mut readers_with_multi_gen = 0_usize;
    for handle in handles {
        let (min_seen, max_seen) = handle.await.expect("reader task must not panic");
        assert!(
            min_seen <= max_seen,
            "reader observed no valid generation: min={min_seen}, max={max_seen}"
        );
        if max_seen > min_seen {
            readers_with_multi_gen += 1;
        }
    }
    assert!(
        readers_with_multi_gen >= 1,
        "at least one reader must observe >= 2 distinct snapshot generations to prove read/swap overlap"
    );

    let reads = total_reads.load(Ordering::Acquire);
    assert!(
        reads >= READER_TASKS * 10,
        "expected substantial concurrent reads, got {reads}"
    );

    // Final generation is 16 (even): `bool-flag` default is `"off"` (`false`) and
    // targeting rule matches `"cohort-0"` -> `"on"` (`true`). Verify both arms!
    let matching_ctx = context!(targeting_key: "final-match", "cohort" => "cohort-0");
    let matching_bool = client.bool_details("bool-flag", false, &matching_ctx);
    assert!(matching_bool.value);
    assert_eq!(matching_bool.variant.as_deref(), Some("on"));
    assert_eq!(matching_bool.reason, EvaluationReason::TargetingMatch);

    let non_matching_ctx = context!(targeting_key: "final-miss", "cohort" => "cohort-1");
    let non_matching_bool = client.bool_details("bool-flag", true, &non_matching_ctx);
    assert!(!non_matching_bool.value);
    assert_eq!(non_matching_bool.variant.as_deref(), Some("off"));
    assert_eq!(non_matching_bool.reason, EvaluationReason::Default);

    assert_eq!(
        client.int_value("int-flag", -1, &matching_ctx),
        i64::try_from(TOTAL_SNAPSHOTS).unwrap_or(16)
    );
    assert_eq!(
        client.string_value("string-flag", "err", &matching_ctx),
        format!("gen-{TOTAL_SNAPSHOTS}")
    );

    timeout(Duration::from_secs(5), client.shutdown())
        .await
        .expect("soak client shutdown timed out");
    assert_eq!(provider.active_task_count(), 0);
}

// ============================================================================
// 2. Repeated Provider Replacement Soak (30 Swaps on OpenFeature & StaticOpenFeature)
// ============================================================================

fn build_soak_in_memory_provider(
    prefix: &str,
    index: usize,
    shutdown_count: Arc<AtomicUsize>,
) -> InMemoryProvider {
    InMemoryProvider::new([
        (
            "bool-flag",
            InMemoryFlag::bool_flag(index.is_multiple_of(4)),
        ),
        (
            "int-flag",
            InMemoryFlag::static_value("v", i64::try_from(index).unwrap_or(0)),
        ),
        (
            "string-flag",
            InMemoryFlag::static_value("v", format!("{prefix}-{index}")),
        ),
    ])
    .with_name(format!("mem-{prefix}-{index}"))
    .with_on_initialize(|_| async {
        tokio::task::yield_now().await;
        Ok(())
    })
    .with_on_shutdown(move || {
        let c = Arc::clone(&shutdown_count);
        async move {
            tokio::task::yield_now().await;
            c.fetch_add(1, Ordering::AcqRel);
        }
    })
}

fn build_soak_local_server_provider(base_url: &str) -> Result<Arc<FlagshipServerProvider>, String> {
    let cfg = FlagshipServerConfig::builder("acct-soak", "app-soak")
        .api_token("soak-token")
        .base_url(base_url)
        .allow_insecure_http(true)
        .mode(ServerEvaluationMode::Local)
        .poll_interval(Duration::from_secs(30))
        .retry_policy(fast_retry())
        .build()
        .map_err(|e| format!("server config: {e}"))?;
    FlagshipServerProvider::new(cfg)
        .map(Arc::new)
        .map_err(|e| format!("server provider: {e}"))
}

fn validate_replacement_evals(
    prefix: &str,
    swaps: usize,
    bool_d: &EvaluationDetails<bool>,
    int_d: &EvaluationDetails<i64>,
    str_d: &EvaluationDetails<String>,
    seen_generations: &mut HashSet<String>,
) {
    let max_in_mem = i64::try_from(swaps).unwrap_or(30);

    if let Some(code) = bool_d.error_code {
        assert_eq!(
            code,
            EvaluationErrorCode::ProviderNotReady,
            "unexpected bool-flag error during replacement soak: {bool_d:?}"
        );
        assert!(
            !bool_d.value && bool_d.reason == EvaluationReason::Error,
            "ProviderNotReady bool fallback must return caller default with Error reason: {bool_d:?}"
        );
    } else {
        assert!(
            matches!(
                bool_d.reason,
                EvaluationReason::Static
                    | EvaluationReason::Default
                    | EvaluationReason::TargetingMatch
            ),
            "unexpected bool-flag reason during replacement soak: {:?}",
            bool_d.reason
        );
    }

    if let Some(code) = int_d.error_code {
        assert_eq!(
            code,
            EvaluationErrorCode::ProviderNotReady,
            "unexpected int-flag error during replacement soak: {int_d:?}"
        );
        assert!(
            int_d.value == -1 && int_d.reason == EvaluationReason::Error,
            "ProviderNotReady int fallback must return caller default with Error reason: {int_d:?}"
        );
    } else {
        let valid = int_d.value == 1
            || ((0..max_in_mem).contains(&int_d.value) && int_d.value % 2 == 0)
            || (int_d.value == -1 && int_d.reason == EvaluationReason::Default);
        assert!(
            valid,
            "int-flag returned out-of-range value during replacement soak: {int_d:?}"
        );
    }

    if let Some(code) = str_d.error_code {
        assert_eq!(
            code,
            EvaluationErrorCode::ProviderNotReady,
            "unexpected string-flag error during replacement soak: {str_d:?}"
        );
        assert!(
            str_d.value == "noop-default" && str_d.reason == EvaluationReason::Error,
            "ProviderNotReady string fallback must return caller default with Error reason: {str_d:?}"
        );
    } else {
        let expected_prefix = format!("{prefix}-");
        if str_d.value == "gen-1" {
            seen_generations.insert(str_d.value.clone());
        } else if let Some(idx_str) = str_d.value.strip_prefix(&expected_prefix) {
            let parsed = idx_str.parse::<usize>().ok();
            assert!(
                matches!(parsed, Some(idx) if idx < swaps && idx.is_multiple_of(2)),
                "string-flag returned unexpected InMemoryProvider generation: {str_d:?}"
            );
            seen_generations.insert(str_d.value.clone());
        } else {
            assert!(
                str_d.value == "noop-default" && str_d.reason == EvaluationReason::Default,
                "string-flag returned corrupted value during replacement soak: {str_d:?}"
            );
        }
    }
}

fn assert_retired_providers_cleaned_up_before_shutdown(
    label: &str,
    in_mem_shutdown_counts: &[Arc<AtomicUsize>],
    server_providers: &[Arc<FlagshipServerProvider>],
) -> Result<Arc<FlagshipServerProvider>, String> {
    // Since `SWAPS = 30` ends on `i = 29` (odd -> FlagshipServerProvider), all 15
    // InMemoryProviders and the first 14 FlagshipServerProviders are already retired.
    for (idx, count) in in_mem_shutdown_counts.iter().enumerate() {
        assert_eq!(
            count.load(Ordering::Acquire),
            1,
            "retired {label} InMemoryProvider #{idx} must shut down before final api.shutdown()"
        );
    }
    let (final_server, retired_servers) = server_providers
        .split_last()
        .ok_or_else(|| format!("{label}: at least one FlagshipServerProvider must be installed"))?;
    for (idx, sp) in retired_servers.iter().enumerate() {
        assert_eq!(
            sp.active_task_count(),
            0,
            "retired {label} FlagshipServerProvider #{idx} must drain to 0 active tasks before final api.shutdown()"
        );
    }
    assert_eq!(
        final_server.active_task_count(),
        1,
        "currently active final {label} FlagshipServerProvider must still run its polling owner before api.shutdown()"
    );
    Ok(Arc::clone(final_server))
}

async fn wait_start_barrier(label: &str, barrier: &Barrier) {
    assert!(
        timeout(Duration::from_secs(5), barrier.wait())
            .await
            .is_ok(),
        "{label} start barrier timed out"
    );
}

async fn join_replacement_readers(
    label: &str,
    readers: Vec<tokio::task::JoinHandle<HashSet<String>>>,
) -> Result<HashSet<String>, String> {
    let mut all_seen = HashSet::new();
    for h in readers {
        let seen = timeout(Duration::from_secs(5), h)
            .await
            .map_err(|_| format!("{label}: replacement reader task join timed out"))?
            .map_err(|err| format!("{label}: replacement reader task panicked: {err}"))?;
        all_seen.extend(seen);
    }
    assert!(
        all_seen.len() >= 2,
        "{label} readers must observe multiple distinct provider generations across replacements; saw {all_seen:?}"
    );
    Ok(all_seen)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn soak_30_provider_replacements_openfeature() {
    const SWAPS: usize = 30;
    const READERS: usize = 4;
    let server = RotatingDefinitionsServer::start(1)
        .await
        .expect("start server");

    let api = OpenFeature::new();
    let client = api.client();
    let stop = Arc::new(AtomicBool::new(false));
    let eval_count = Arc::new(AtomicUsize::new(0));
    let callback_fires = Arc::new(AtomicUsize::new(0));
    let start_barrier = Arc::new(Barrier::new(READERS + 1));

    let readers: Vec<_> = (0..READERS)
        .map(|idx| {
            let c = client.clone();
            let s = Arc::clone(&stop);
            let cnt = Arc::clone(&eval_count);
            let barrier = Arc::clone(&start_barrier);
            tasks::spawn(async move {
                let ctx = context!(targeting_key: format!("dyn-{idx}"));
                let mut seen_generations = HashSet::new();
                wait_start_barrier("dynamic reader", &barrier).await;
                while !s.load(Ordering::Acquire) {
                    let b = c.bool_details("bool-flag", false, &ctx);
                    let i = c.int_details("int-flag", -1, &ctx);
                    let st = c.string_details("string-flag", "noop-default", &ctx);
                    validate_replacement_evals("dyn", SWAPS, &b, &i, &st, &mut seen_generations);
                    cnt.fetch_add(1, Ordering::Relaxed);
                    tokio::task::yield_now().await;
                }
                seen_generations
            })
            .expect("spawn dynamic reader")
        })
        .collect();

    // Re-entrant Subscription creation and drop INSIDE an event callback.
    let inner_sub_slot: Arc<Mutex<Option<Subscription>>> = Arc::new(Mutex::new(None));
    let inner_sub_for_cb = Arc::clone(&inner_sub_slot);
    let fires_for_cb = Arc::clone(&callback_fires);
    let api_for_cb = api.clone();
    let _reentrant_sub = api.on(ProviderEvent::Ready, move |_| {
        fires_for_cb.fetch_add(1, Ordering::AcqRel);
        let next_sub = api_for_cb.on(ProviderEvent::ConfigurationChanged, |_| {});
        let prev = inner_sub_for_cb
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(next_sub);
        drop(prev);
    });

    wait_start_barrier("OpenFeature replacement", &start_barrier).await;

    let mut in_mem_shutdown_counts = Vec::new();
    let mut server_providers = Vec::new();
    for i in 0..SWAPS {
        let ephemeral_sub = api.on(ProviderEvent::Ready, |_| {});
        if i % 2 == 0 {
            let sd_count = Arc::new(AtomicUsize::new(0));
            let provider = build_soak_in_memory_provider("dyn", i, Arc::clone(&sd_count));
            timeout(Duration::from_secs(5), api.set_provider_and_wait(provider))
                .await
                .expect("set in-memory dynamic provider timed out")
                .expect("set in-memory dynamic provider failed");
            in_mem_shutdown_counts.push(sd_count);
        } else {
            let sp = build_soak_local_server_provider(server.base_url()).expect("server provider");
            timeout(
                Duration::from_secs(5),
                api.set_provider_and_wait(Arc::clone(&sp)),
            )
            .await
            .expect("set server dynamic provider timed out")
            .expect("set server dynamic provider failed");
            server_providers.push(sp);
        }
        tokio::task::yield_now().await;
        drop(ephemeral_sub);
    }

    stop.store(true, Ordering::Release);
    let _ = join_replacement_readers("OpenFeature", readers)
        .await
        .expect("join dynamic readers");
    assert!(eval_count.load(Ordering::Acquire) > 0);
    assert!(callback_fires.load(Ordering::Acquire) >= 1);

    let final_server = assert_retired_providers_cleaned_up_before_shutdown(
        "OpenFeature",
        &in_mem_shutdown_counts,
        &server_providers,
    )
    .expect("retired OpenFeature providers cleaned up");

    drop(
        inner_sub_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take(),
    );
    timeout(Duration::from_secs(5), api.shutdown())
        .await
        .expect("OpenFeature api.shutdown() timed out");
    assert_eq!(final_server.active_task_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn soak_30_provider_replacements_static_openfeature() {
    const SWAPS: usize = 30;
    const READERS: usize = 4;
    let server = RotatingDefinitionsServer::start(1)
        .await
        .expect("start server");

    let api = StaticOpenFeature::new();
    let client = api.client();
    let stop = Arc::new(AtomicBool::new(false));
    let eval_count = Arc::new(AtomicUsize::new(0));
    let callback_fires = Arc::new(AtomicUsize::new(0));
    let start_barrier = Arc::new(Barrier::new(READERS + 1));

    let readers: Vec<_> = (0..READERS)
        .map(|_| {
            let c = client.clone();
            let s = Arc::clone(&stop);
            let cnt = Arc::clone(&eval_count);
            let barrier = Arc::clone(&start_barrier);
            tasks::spawn(async move {
                let mut seen_generations = HashSet::new();
                wait_start_barrier("static reader", &barrier).await;
                while !s.load(Ordering::Acquire) {
                    let b = c.bool_details("bool-flag", false);
                    let i = c.int_details("int-flag", -1);
                    let st = c.string_details("string-flag", "noop-default");
                    validate_replacement_evals("static", SWAPS, &b, &i, &st, &mut seen_generations);
                    cnt.fetch_add(1, Ordering::Relaxed);
                    tokio::task::yield_now().await;
                }
                seen_generations
            })
            .expect("spawn static reader")
        })
        .collect();

    let inner_sub_slot: Arc<Mutex<Option<Subscription>>> = Arc::new(Mutex::new(None));
    let inner_sub_for_cb = Arc::clone(&inner_sub_slot);
    let fires_for_cb = Arc::clone(&callback_fires);
    let api_for_cb = api.clone();
    let _reentrant_sub = api.on(ProviderEvent::Ready, move |_| {
        fires_for_cb.fetch_add(1, Ordering::AcqRel);
        let next_sub = api_for_cb.on(ProviderEvent::ContextChanged, |_| {});
        let prev = inner_sub_for_cb
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(next_sub);
        drop(prev);
    });

    wait_start_barrier("StaticOpenFeature replacement", &start_barrier).await;

    let mut in_mem_shutdown_counts = Vec::new();
    let mut server_providers = Vec::new();
    for i in 0..SWAPS {
        let ephemeral_sub = api.on(ProviderEvent::Ready, |_| {});
        if i % 2 == 0 {
            let sd_count = Arc::new(AtomicUsize::new(0));
            let provider = build_soak_in_memory_provider("static", i, Arc::clone(&sd_count));
            timeout(Duration::from_secs(5), api.set_provider_and_wait(provider))
                .await
                .expect("set in-memory static provider timed out")
                .expect("set in-memory static provider failed");
            in_mem_shutdown_counts.push(sd_count);
        } else {
            let sp = build_soak_local_server_provider(server.base_url()).expect("server provider");
            timeout(
                Duration::from_secs(5),
                api.set_provider_and_wait(Arc::clone(&sp)),
            )
            .await
            .expect("set server static provider timed out")
            .expect("set server static provider failed");
            server_providers.push(sp);
        }
        tokio::task::yield_now().await;
        drop(ephemeral_sub);
    }

    stop.store(true, Ordering::Release);
    let _ = join_replacement_readers("StaticOpenFeature", readers)
        .await
        .expect("join static readers");
    assert!(eval_count.load(Ordering::Acquire) > 0);
    assert!(
        callback_fires.load(Ordering::Acquire) >= 1,
        "re-entrant Ready event callback must fire at least once on StaticOpenFeature"
    );

    let final_server = assert_retired_providers_cleaned_up_before_shutdown(
        "StaticOpenFeature",
        &in_mem_shutdown_counts,
        &server_providers,
    )
    .expect("retired StaticOpenFeature providers cleaned up");

    drop(
        inner_sub_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take(),
    );
    timeout(Duration::from_secs(5), api.shutdown())
        .await
        .expect("StaticOpenFeature api.shutdown() timed out");
    assert_eq!(final_server.active_task_count(), 0);
}

// ============================================================================
// 3. Repeated SSE Connect/Disconnect + pause/resume + set_context Churn Soak
// ============================================================================

enum SseCmd {
    Refetch(String),
    CloseFin,
}

#[derive(Clone)]
struct SseHandle {
    tx: mpsc::UnboundedSender<SseCmd>,
    closed: Arc<Notify>,
    closed_flag: Arc<AtomicBool>,
}

impl SseHandle {
    fn send_refetch(&self, version: &str) -> Result<(), mpsc::error::SendError<SseCmd>> {
        self.tx.send(SseCmd::Refetch(version.to_owned()))
    }

    fn close_fin(&self) {
        let _ = self.tx.send(SseCmd::CloseFin);
    }

    fn is_closed(&self) -> bool {
        self.closed_flag.load(Ordering::Acquire)
    }

    async fn wait_closed(&self) -> Result<(), &'static str> {
        timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.closed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.closed_flag.load(Ordering::Acquire) {
                    return;
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| "timed out waiting for SSE disconnect")
    }
}

fn extract_query_param<'a>(target: &'a str, key: &str) -> Option<&'a str> {
    let (_, query) = target.split_once('?')?;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return Some(v);
        }
    }
    None
}

struct ChurnServerShared {
    base_url: String,
    current_version_num: AtomicUsize,
    hinted_version: Mutex<Option<(usize, String)>>,
    recorded_hint_etags: Mutex<Vec<String>>,
    bulk_count: AtomicUsize,
    sse_count: AtomicUsize,
    ticket_seq: AtomicUsize,
    sse_handles: Mutex<Vec<SseHandle>>,
    sse_notify: Notify,
}

async fn serve_churn_ofrep_bulk(
    stream: &TcpStream,
    req: &ParsedHttpRequest,
    shared: &ChurnServerShared,
) {
    shared.bulk_count.fetch_add(1, Ordering::AcqRel);
    let hint_param = extract_query_param(&req.target, "flagConfigEtag").map(str::to_owned);
    if let Some(etag) = &hint_param {
        shared
            .recorded_hint_etags
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(etag.clone());
    }

    let user = serde_json::from_slice::<serde_json::Value>(&req.body)
        .ok()
        .and_then(|v| {
            v.get("context")
                .and_then(|c| c.get("targetingKey"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "anon".to_owned());

    let hinted_match = {
        let guard = shared
            .hinted_version
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match (guard.as_ref(), hint_param.as_deref()) {
            (Some((hinted_num, expected_ver)), Some(actual)) if actual == expected_ver => {
                Some(*hinted_num)
            }
            _ => None,
        }
    };
    let v_num = hinted_match.unwrap_or_else(|| shared.current_version_num.load(Ordering::Acquire));
    let version = version_for_gen(v_num);
    let ticket = make_ticket(shared.ticket_seq.fetch_add(1, Ordering::Relaxed));
    let sse_url = format!("{}/configuration-events?ticket={ticket}", shared.base_url);

    let body = serde_json::to_vec(&serde_json::json!({
        "flags": [
            {
                "key": "version-num",
                "value": i64::try_from(v_num).unwrap_or(0),
                "variant": format!("v{v_num}"),
                "reason": "STATIC"
            },
            {
                "key": "user-echo",
                "value": user,
                "variant": "echo",
                "reason": "TARGETING_MATCH"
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

async fn handle_churn_connection(stream: TcpStream, shared: Arc<ChurnServerShared>) {
    let Some(req) = read_http_request(&stream).await else {
        return;
    };

    if req.target.contains("/ofrep/v1/evaluate/flags") {
        serve_churn_ofrep_bulk(&stream, &req, &shared).await;
    } else if req.target.contains("/configuration-events") {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
        if tcp_write_all(&stream, head.as_bytes()).await.is_err() {
            return;
        }
        let (tx, mut rx) = mpsc::unbounded_channel();
        let closed = Arc::new(Notify::new());
        let closed_flag = Arc::new(AtomicBool::new(false));
        shared
            .sse_handles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(SseHandle {
                tx,
                closed: Arc::clone(&closed),
                closed_flag: Arc::clone(&closed_flag),
            });
        shared.sse_count.fetch_add(1, Ordering::AcqRel);
        shared.sse_notify.notify_waiters();

        let mut read_buf = [0_u8; 64];
        loop {
            tokio::select! {
                cmd = rx.recv() => {
                    match cmd {
                        Some(SseCmd::Refetch(v)) => {
                            let frame = format!(
                                "event: refetchEvaluation\ndata: {{\"version\":\"{v}\"}}\n\n"
                            );
                            let chunk = format!("{:x}\r\n{frame}\r\n", frame.len());
                            if tcp_write_all(&stream, chunk.as_bytes()).await.is_err() {
                                break;
                            }
                        }
                        Some(SseCmd::CloseFin) | None => break,
                    }
                }
                read_res = tcp_read(&stream, &mut read_buf) => {
                    if !matches!(read_res, Ok(n) if n > 0) {
                        break;
                    }
                }
            }
        }
        closed_flag.store(true, Ordering::Release);
        closed.notify_waiters();
    } else {
        write_http_response(&stream, 404, &[], b"{}").await;
    }
}

struct ChurnOfrepSseServer {
    shared: Arc<ChurnServerShared>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl ChurnOfrepSseServer {
    async fn start() -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|err| format!("bind churn server: {err}"))?;
        let addr = listener
            .local_addr()
            .map_err(|err| format!("churn local addr: {err}"))?;
        let shared = Arc::new(ChurnServerShared {
            base_url: format!("http://{addr}"),
            current_version_num: AtomicUsize::new(1),
            hinted_version: Mutex::new(None),
            recorded_hint_etags: Mutex::new(Vec::new()),
            bulk_count: AtomicUsize::new(0),
            sse_count: AtomicUsize::new(0),
            ticket_seq: AtomicUsize::new(0),
            sse_handles: Mutex::new(Vec::new()),
            sse_notify: Notify::new(),
        });
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        let shared_accept = Arc::clone(&shared);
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
                let conn_shared = Arc::clone(&shared_accept);
                if tasks::spawn(async move {
                    handle_churn_connection(stream, conn_shared).await;
                })
                .is_err()
                {
                    break;
                }
            }
        })
        .map_err(|err| format!("spawn churn accept task: {err}"))?;

        Ok(Self {
            shared,
            shutdown: Some(shutdown_tx),
        })
    }

    fn base_url(&self) -> &str {
        &self.shared.base_url
    }

    fn set_version_num(&self, v: usize) {
        self.shared.current_version_num.store(v, Ordering::Release);
    }

    /// Configures a version served ONLY when the client's bulk request carries
    /// the exact `?flagConfigEtag=<version>` query parameter.
    fn set_hinted_version_num(&self, v: usize) {
        *self
            .shared
            .hinted_version
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((v, version_for_gen(v)));
    }

    fn recorded_hint_etags(&self) -> Vec<String> {
        self.shared
            .recorded_hint_etags
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn bulk_count(&self) -> usize {
        self.shared.bulk_count.load(Ordering::Acquire)
    }

    fn sse_count(&self) -> usize {
        self.shared.sse_count.load(Ordering::Acquire)
    }

    fn latest_sse(&self) -> Option<SseHandle> {
        self.shared
            .sse_handles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last()
            .cloned()
    }

    fn latest_live_sse(&self) -> Option<SseHandle> {
        self.shared
            .sse_handles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .rev()
            .find(|h| !h.is_closed())
            .cloned()
    }

    fn latest_live_sse_after(&self, min_index: usize) -> Option<SseHandle> {
        self.shared
            .sse_handles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(min_index..)
            .and_then(|slice| slice.iter().rev().find(|h| !h.is_closed()).cloned())
    }

    fn all_sse_handles(&self) -> Vec<SseHandle> {
        self.shared
            .sse_handles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    async fn wait_for_sse_count(&self, target: usize) -> Result<(), &'static str> {
        timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.shared.sse_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.shared.sse_count.load(Ordering::Acquire) >= target {
                    return;
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| "timed out waiting for SSE connections")
    }

    async fn wait_for_live_sse(&self) -> Result<SseHandle, &'static str> {
        timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.shared.sse_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(handle) = self.latest_live_sse() {
                    return handle;
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| "timed out waiting for a live SSE handle")
    }

    async fn wait_for_live_sse_after(&self, min_index: usize) -> Result<SseHandle, &'static str> {
        timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.shared.sse_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(handle) = self.latest_live_sse_after(min_index) {
                    return handle;
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| "timed out waiting for a fresh live SSE handle after context change")
    }
}

impl Drop for ChurnOfrepSseServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

/// Witness hook holding an `Arc<()>` inside `FlagshipClientProvider`'s shared inner
/// state so a `Weak<()>` externally proves that the provider's inner state and owner
/// task dropped and released all references after `Drop` without `shutdown()`.
/// (Full `TaskTracker::active_task_count() == 0` drain is verified separately via
/// explicit `shutdown()` and crate-internal tracker checks.)
struct DropWitnessHook {
    _witness: Arc<()>,
}

impl Hook for DropWitnessHook {}

async fn verify_pause_resume_and_close_fin(
    provider: &FlagshipClientProvider,
    server: &ChurnOfrepSseServer,
) -> Result<(), String> {
    let sse_initial = server.wait_for_live_sse().await.map_err(str::to_owned)?;
    let sse_before_pause = server.sse_count();
    provider.pause();
    sse_initial
        .wait_closed()
        .await
        .map_err(|err| format!("pause() must close active SSE: {err}"))?;

    provider.resume();
    server
        .wait_for_sse_count(sse_before_pause + 1)
        .await
        .map_err(|err| format!("resume() must reconnect SSE: {err}"))?;

    let sse_after_resume = server.wait_for_live_sse().await.map_err(str::to_owned)?;
    let sse_before_fin = server.sse_count();
    sse_after_resume.close_fin();
    sse_after_resume
        .wait_closed()
        .await
        .map_err(|err| format!("CloseFin closes server SSE stream: {err}"))?;
    server
        .wait_for_sse_count(sse_before_fin + 1)
        .await
        .map_err(|err| format!("CloseFin must trigger SSE reconnect: {err}"))
}

async fn verify_refetch_hint_convergence(
    provider: &FlagshipClientProvider,
    server: &ChurnOfrepSseServer,
    prev_ctx: &cloudflare_flagship::openfeature::EvaluationContext,
    cycles: usize,
) -> Result<(), String> {
    // Pause and close any pre-existing SSE connections from the churn loop so we
    // capture an exact `sse_count_before` baseline and guarantee the refetch hint
    // is sent over a brand-new, live SSE connection opened for the final context.
    provider.pause();
    for handle in server.all_sse_handles() {
        handle
            .wait_closed()
            .await
            .map_err(|err| format!("prior SSE handle failed to close on pause: {err}"))?;
    }
    let sse_count_before = server.sse_count();

    // Reconcile final context at `pre_hint_ver_num`, THEN gate `hinted_ver_num`
    // behind the exact `?flagConfigEtag=<hinted_ver_str>` query parameter and prove
    // SSE refetch-hint delivery drives the versioned bulk request and convergence.
    let pre_hint_ver_num = cycles + 100;
    let pre_hint_ver = ConfigVersion::new(version_for_gen(pre_hint_ver_num))
        .map_err(|e| format!("valid pre-hint version: {e}"))?;
    server.set_version_num(pre_hint_ver_num);
    provider.resume();

    let final_ctx = context!(targeting_key: "user-converged");
    timeout(
        Duration::from_secs(5),
        provider.on_context_changed(prev_ctx, &final_ctx),
    )
    .await
    .map_err(|_| "final context reconciliation timed out".to_owned())?
    .map_err(|e| format!("final context reconciliation failed: {e}"))?;

    if provider.snapshot_version().as_ref() != Some(&pre_hint_ver)
        || provider
            .resolve_string_sync("user-echo")
            .map_err(|e| e.to_string())?
            .value
            != "user-converged"
        || provider
            .resolve_int_sync("version-num")
            .map_err(|e| e.to_string())?
            .value
            != i64::try_from(pre_hint_ver_num).unwrap_or(0)
    {
        return Err("provider did not settle at pre-hint version before hint".to_owned());
    }

    let live_sse = server
        .wait_for_live_sse_after(sse_count_before)
        .await
        .map_err(|e| format!("fresh live SSE after context change: {e}"))?;

    let hinted_ver_num = cycles + 200;
    let hinted_ver_str = version_for_gen(hinted_ver_num);
    let hinted_ver = ConfigVersion::new(hinted_ver_str.clone())
        .map_err(|e| format!("valid hinted version: {e}"))?;
    server.set_hinted_version_num(hinted_ver_num);
    live_sse
        .send_refetch(&hinted_ver_str)
        .map_err(|err| format!("send_refetch on fresh live SSE failed: {err}"))?;

    wait_until(
        "SSE refetch hint converges client provider to hinted version",
        || {
            provider.snapshot_version().as_ref() == Some(&hinted_ver)
                && provider
                    .resolve_string_sync("user-echo")
                    .is_ok_and(|r| r.value == "user-converged")
                && provider
                    .resolve_int_sync("version-num")
                    .is_ok_and(|r| r.value == i64::try_from(hinted_ver_num).unwrap_or(0))
        },
    )
    .await
    .map_err(str::to_owned)?;

    let recorded_etags = server.recorded_hint_etags();
    if !recorded_etags.iter().any(|etag| etag == &hinted_ver_str) {
        return Err(format!(
            "mock server never recorded hinted bulk request with flagConfigEtag={hinted_ver_str}; saw {recorded_etags:?}"
        ));
    }

    Ok(())
}

async fn run_churn_cycle(
    cycle: usize,
    provider: &FlagshipClientProvider,
    server: &ChurnOfrepSseServer,
    prev_ctx: &mut cloudflare_flagship::openfeature::EvaluationContext,
) -> Result<(), String> {
    let next_ver = cycle + 1;
    server.set_version_num(next_ver);
    let ver_str = version_for_gen(next_ver);

    match cycle % 4 {
        0 => {
            provider.pause();
            let next_ctx = context!(targeting_key: format!("user-{cycle}"));
            timeout(
                Duration::from_secs(5),
                provider.on_context_changed(prev_ctx, &next_ctx),
            )
            .await
            .map_err(|_| format!("paused on_context_changed timed out (cycle={cycle})"))?
            .map_err(|err| {
                format!("paused on_context_changed must succeed (cycle={cycle}): {err}")
            })?;
            *prev_ctx = next_ctx;
            provider.resume();
        }
        1 => {
            if let Some(sse) = server.latest_live_sse() {
                let _ = sse.send_refetch(&ver_str);
            }
            sleep(Duration::from_millis(8)).await;
        }
        2 => {
            if let Some(sse) = server.latest_sse() {
                sse.close_fin();
            }
            let next_ctx = context!(targeting_key: format!("user-{cycle}"));
            timeout(
                Duration::from_secs(5),
                provider.on_context_changed(prev_ctx, &next_ctx),
            )
            .await
            .map_err(|_| format!("post-CloseFin on_context_changed timed out (cycle={cycle})"))?
            .map_err(|err| {
                format!("post-CloseFin on_context_changed must succeed (cycle={cycle}): {err}")
            })?;
            *prev_ctx = next_ctx;
        }
        _ => {
            provider.pause();
            provider.resume();
            let next_ctx = context!(targeting_key: format!("user-{cycle}"));
            timeout(
                Duration::from_secs(5),
                provider.on_context_changed(prev_ctx, &next_ctx),
            )
            .await
            .map_err(|_| format!("post-resume on_context_changed timed out (cycle={cycle})"))?
            .map_err(|err| {
                format!("post-resume on_context_changed must succeed (cycle={cycle}): {err}")
            })?;
            *prev_ctx = next_ctx;
        }
    }

    let v_res = match provider.resolve_int_sync("version-num") {
        Ok(res) => res,
        Err(err)
            if cycle.is_multiple_of(4) && err.code == EvaluationErrorCode::ProviderNotReady =>
        {
            // Under default `ReconcileSnapshotPolicy::ClearOnIdentityChange`, switching
            // `targetingKey` while paused clears the prior user's snapshot until the
            // post-`resume()` bulk fetch completes.
            wait_until("post-resume snapshot loaded after identity clear", || {
                provider.resolve_int_sync("version-num").is_ok()
            })
            .await
            .map_err(str::to_owned)?;
            provider
                .resolve_int_sync("version-num")
                .map_err(|e| format!("wait-free read after resume (cycle={cycle}): {e}"))?
        }
        Err(err) => {
            return Err(format!(
                "wait-free read during churn (cycle={cycle}): {err}"
            ));
        }
    };
    if v_res.value < 1 {
        return Err(format!(
            "unexpected version-num during churn (cycle={cycle}): {}",
            v_res.value
        ));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn soak_client_sse_pause_resume_and_context_churn() {
    const CYCLES: usize = 20;
    let server = ChurnOfrepSseServer::start()
        .await
        .expect("start churn server");

    // Long poll_interval ensures hinted SSE refetch and resume/CloseFin reconnect
    // assertions are genuinely driven by SSE & lifecycle events, not periodic polling.
    let config = FlagshipClientConfig::builder("acct-churn", "app-churn")
        .api_token("churn-token")
        .base_url(server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(Some(Duration::from_secs(30)))
        .retry_policy(fast_retry())
        .sse_retry_policy(fast_retry())
        .build()
        .expect("build churn client config");

    let provider = FlagshipClientProvider::new(config).expect("client provider");
    let mut prev_ctx = context!(targeting_key: "user-init");
    timeout(Duration::from_secs(5), provider.initialize(&prev_ctx))
        .await
        .expect("initial client init timed out")
        .expect("initial client init failed");
    server.wait_for_sse_count(1).await.expect("initial SSE");

    verify_pause_resume_and_close_fin(&provider, &server)
        .await
        .expect("pause/resume/CloseFin SSE lifecycle");

    for cycle in 1..=CYCLES {
        run_churn_cycle(cycle, &provider, &server, &mut prev_ctx)
            .await
            .expect("churn cycle");
    }

    verify_refetch_hint_convergence(&provider, &server, &prev_ctx, CYCLES)
        .await
        .expect("SSE refetch-hint convergence");

    timeout(Duration::from_secs(5), provider.shutdown())
        .await
        .expect("churn client provider shutdown timed out");
    assert_eq!(
        provider.active_task_count(),
        0,
        "client provider must drain to 0 tasks after shutdown"
    );

    // Prove zero leaked sockets: EVERY SSE handle created during the soak is closed.
    let all_handles = server.all_sse_handles();
    assert!(
        all_handles.len() >= 3,
        "expected multiple SSE connections during churn, got {}",
        all_handles.len()
    );
    for (idx, handle) in all_handles.iter().enumerate() {
        handle
            .wait_closed()
            .await
            .unwrap_or_else(|err| panic!("SSE handle #{idx} leaked open after shutdown: {err}"));
        assert!(
            handle.is_closed(),
            "SSE handle #{idx} must report closed_flag == true after shutdown"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn soak_client_drop_without_shutdown_releases_inner_and_closes_sse() {
    let drop_server = ChurnOfrepSseServer::start()
        .await
        .expect("start drop server");
    let witness_strong = Arc::new(());
    let witness_weak: Weak<()> = Arc::downgrade(&witness_strong);

    let drop_config = FlagshipClientConfig::builder("acct-drop", "app-drop")
        .api_token("drop-token")
        .base_url(drop_server.base_url())
        .allow_insecure_http(true)
        .enable_sse(true)
        .poll_interval(Some(Duration::from_millis(25)))
        .retry_policy(fast_retry())
        .hook(Arc::new(DropWitnessHook {
            _witness: witness_strong,
        }))
        .build()
        .expect("build drop config");

    let drop_provider = FlagshipClientProvider::new(drop_config).expect("drop provider");
    timeout(
        Duration::from_secs(5),
        drop_provider.initialize(&context!(targeting_key: "drop-user")),
    )
    .await
    .expect("drop provider init timed out")
    .expect("drop provider init failed");
    drop_server
        .wait_for_sse_count(1)
        .await
        .expect("SSE connected");
    assert!(drop_provider.active_task_count() > 0);

    let live_sse = drop_server
        .latest_sse()
        .expect("SSE handle for drop provider");

    drop(drop_provider);

    live_sse.wait_closed().await.expect("SSE closed on Drop");

    // This black-box integration check proves via `Weak<()>` that the provider's
    // shared inner state and owner task dropped and released all references, the
    // live SSE stream closed cleanly, and zero further bulk requests are sent.
    // (Exact `TaskTracker::active_task_count() == 0` drain is verified separately
    // via `shutdown()` and crate-internal tracker tests.)
    wait_until(
        "provider shared inner state and owner task drop after provider Drop",
        || witness_weak.strong_count() == 0,
    )
    .await
    .expect("provider inner state and owner task released all references after Drop");

    // Capture baseline AFTER the Weak witness has reached 0 to eliminate any
    // tiny pre-drop in-flight request race.
    let bulk_after_drain = drop_server.bulk_count();
    sleep(Duration::from_millis(80)).await;
    assert_eq!(
        drop_server.bulk_count(),
        bulk_after_drain,
        "no background bulk polling may occur after provider Drop released inner state"
    );
}
