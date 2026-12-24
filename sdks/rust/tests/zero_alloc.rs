#![allow(unsafe_code)]
//! Zero-allocation steady-state hot-path tests for OpenFeature evaluations.
//!
//! Installs a `#[global_allocator]` wrapper (`CountingAlloc`) around
//! [`std::alloc::System`] and asserts that steady-state zero-hook evaluations on
//! `DynamicClient` and `StaticClient` perform strictly `0` heap allocations.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
#[cfg(not(all(
    feature = "rustls-no-provider",
    not(any(feature = "rustls", feature = "native-tls"))
)))]
use std::collections::BTreeMap;
#[cfg(not(all(
    feature = "rustls-no-provider",
    not(any(feature = "rustls", feature = "native-tls"))
)))]
use std::time::Duration;

#[cfg(not(all(
    feature = "rustls-no-provider",
    not(any(feature = "rustls", feature = "native-tls"))
)))]
use cloudflare_flagship::openfeature::{ContextValue, Timestamp};
use cloudflare_flagship::openfeature::{
    ContextView, EvaluationContext, FlagMetadata, HookData, InMemoryFlag, InMemoryProvider,
    OpenFeature, StaticOpenFeature, context,
};
#[cfg(not(all(
    feature = "rustls-no-provider",
    not(any(feature = "rustls", feature = "native-tls"))
)))]
use cloudflare_flagship::providers::{FlagshipServerConfig, FlagshipServerProvider};
#[cfg(not(all(
    feature = "rustls-no-provider",
    not(any(feature = "rustls", feature = "native-tls"))
)))]
use serde_json::json;
#[cfg(not(all(
    feature = "rustls-no-provider",
    not(any(feature = "rustls", feature = "native-tls"))
)))]
use tokio::net::{TcpListener, TcpStream};
#[cfg(not(all(
    feature = "rustls-no-provider",
    not(any(feature = "rustls", feature = "native-tls"))
)))]
use tokio::runtime::Builder as RuntimeBuilder;
#[cfg(not(all(
    feature = "rustls-no-provider",
    not(any(feature = "rustls", feature = "native-tls"))
)))]
use tokio::sync::oneshot;

struct CountingAlloc;

thread_local! {
    static COUNTING_ENABLED: Cell<bool> = const { Cell::new(false) };
    static THREAD_ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
}

fn record_alloc() {
    let _ = COUNTING_ENABLED.try_with(|enabled| {
        if enabled.get() {
            let _ = THREAD_ALLOC_COUNT.try_with(|count| count.set(count.get().saturating_add(1)));
        }
    });
}

// SAFETY: Delegates all allocation operations directly to `std::alloc::System`
// while incrementing the current thread's allocation counter when enabled.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_alloc();
        // SAFETY: Forwarded directly to `System::alloc` with the caller's layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwarded directly to `System::dealloc` with the caller's pointer and layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_alloc();
        // SAFETY: Forwarded directly to `System::alloc_zeroed` with the caller's layout.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_alloc();
        // SAFETY: Forwarded directly to `System::realloc` with the caller's arguments.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn reset_alloc_count() {
    THREAD_ALLOC_COUNT.with(|count| count.set(0));
    COUNTING_ENABLED.with(|enabled| enabled.set(true));
}

fn finish_alloc_count() -> usize {
    COUNTING_ENABLED.with(|enabled| enabled.set(false));
    THREAD_ALLOC_COUNT.with(Cell::get)
}

#[test]
fn zero_hook_fast_path_steady_state_evaluations() {
    let api = OpenFeature::new();
    api.set_context(context!(targeting_key: "global-user", "region" => "us-east"));
    api.set_provider(InMemoryProvider::new([
        ("flag", InMemoryFlag::bool_flag(true)),
        ("count", InMemoryFlag::static_value("v1", 42_i64)),
        ("ratio", InMemoryFlag::static_value("v1", 0.75_f64)),
    ]));

    let client = api.client();
    client.set_context(context!("service" => "checkout"));
    let ctx = context!(targeting_key: "user-123", "tier" => "pro");

    let static_api = StaticOpenFeature::new();
    static_api.set_provider(InMemoryProvider::new([(
        "flag",
        InMemoryFlag::bool_flag(true),
    )]));
    let static_client = static_api.client();

    let global = EvaluationContext::new()
        .with_targeting_key("global")
        .with("a", "1");
    let client_layer = EvaluationContext::new().with("b", "2");

    // Warm up one-time thread-local storage (`arc_swap` debt slots & `task_local!` slot).
    assert!(client.bool_value("flag", false, &ctx));
    assert_eq!(client.int_value("count", 0, &ctx), 42);
    assert!((client.float_value("ratio", 0.0, &ctx) - 0.75).abs() < f64::EPSILON);
    assert!(client.bool_value("missing-flag", true, &ctx));
    assert!(static_client.bool_value("flag", false));

    // Steady-state zero-hook evaluations MUST perform strictly 0 heap allocations.
    reset_alloc_count();

    for _ in 0..1_000 {
        assert!(client.bool_value("flag", false, &ctx));
        assert_eq!(client.int_value("count", 0, &ctx), 42);
        assert!((client.float_value("ratio", 0.0, &ctx) - 0.75).abs() < f64::EPSILON);
        assert!(client.bool_value("missing-flag", true, &ctx));
        assert!(static_client.bool_value("flag", false));
    }

    // Layered ContextView resolves all layers without materialization.
    let view = ContextView::from_layers(Some(&global), None, Some(&client_layer), Some(&ctx), None);
    assert_eq!(view.targeting_key(), Some("user-123"));
    assert_eq!(view.get("a").and_then(|v| v.as_str()), Some("1"));
    assert_eq!(view.get("b").and_then(|v| v.as_str()), Some("2"));
    assert_eq!(view.get("tier").and_then(|v| v.as_str()), Some("pro"));

    // Empty metadata and unpopulated HookData allocate nothing.
    let empty_meta = FlagMetadata::empty();
    assert!(empty_meta.is_empty());
    let lazy_data = HookData::new();
    assert!(!lazy_data.contains_key("k"));

    let measured = finish_alloc_count();
    assert_eq!(
        measured, 0,
        "steady-state zero-hook evaluation hot path must perform zero heap allocations"
    );
}

#[cfg(not(all(
    feature = "rustls-no-provider",
    not(any(feature = "rustls", feature = "native-tls"))
)))]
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

#[cfg(not(all(
    feature = "rustls-no-provider",
    not(any(feature = "rustls", feature = "native-tls"))
)))]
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

#[cfg(not(all(
    feature = "rustls-no-provider",
    not(any(feature = "rustls", feature = "native-tls"))
)))]
fn ten_rule_definitions_body() -> Vec<u8> {
    // 9 non-matching rules followed by the 10th matching rule exercising string,
    // set membership (`in`), boolean, integer ordering, and float ordering conditions,
    // plus non-empty flag metadata (which the fast path must skip cloning).
    let mut rules = Vec::with_capacity(10);
    for idx in 0..9 {
        rules.push(json!({
            "conditions": [
                { "attribute": "plan", "operator": "equals", "value": format!("tier-{idx}") },
                { "attribute": "seats", "operator": "greater_than", "value": 500 + idx }
            ],
            "serve_variation": "off"
        }));
    }
    rules.push(json!({
        "conditions": [
            { "attribute": "plan", "operator": "equals", "value": "enterprise" },
            { "attribute": "country", "operator": "in", "value": ["US", "GB", "DE"] },
            { "attribute": "region", "operator": "starts_with", "value": "us-" },
            { "attribute": "seats", "operator": "greater_than_or_equals", "value": 100 },
            { "attribute": "score", "operator": "greater_than", "value": 3.5 },
            { "attribute": "beta", "operator": "equals", "value": "true" }
        ],
        "serve_variation": "on"
    }));

    serde_json::to_vec(&json!({
        "metadata": {
            "version": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        },
        "flags": {
            "ten-rule-targeting": {
                "key": "ten-rule-targeting",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "metadata": { "owner": "core", "contextId": "ctx-ten-rules" },
                "rules": rules
            },
            "limit-int": {
                "key": "limit-int",
                "enabled": true,
                "default_variation": "small",
                "variations": { "small": 10, "large": 250 },
                "metadata": { "owner": "core" },
                "rules": [
                    {
                        "conditions": [
                            { "attribute": "plan", "operator": "equals", "value": "enterprise" }
                        ],
                        "serve_variation": "large"
                    }
                ]
            },
            "weight-float": {
                "key": "weight-float",
                "enabled": true,
                "default_variation": "base",
                "variations": { "base": 0.25, "boost": 1.75 },
                "metadata": { "owner": "core" },
                "rules": [
                    {
                        "conditions": [
                            { "attribute": "country", "operator": "in", "value": ["US", "CA"] }
                        ],
                        "serve_variation": "boost"
                    }
                ]
            }
        }
    }))
    .unwrap_or_default()
}

#[cfg(not(all(
    feature = "rustls-no-provider",
    not(any(feature = "rustls", feature = "native-tls"))
)))]
#[allow(
    clippy::disallowed_methods,
    reason = "loopback test fixture in black-box integration test"
)]
async fn start_definitions_server(
    body: Vec<u8>,
) -> std::io::Result<(String, oneshot::Sender<()>, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let base_url = format!("http://{addr}");
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

    let server_handle = tokio::spawn(async move {
        loop {
            let accept_res = tokio::select! {
                biased;
                _ = &mut shutdown_rx => break,
                res = listener.accept() => res,
            };
            let Ok((stream, _)) = accept_res else {
                break;
            };
            let mut buf = [0_u8; 4096];
            let mut total = 0_usize;
            while total < buf.len() {
                let Some(slice) = buf.get_mut(total..) else {
                    break;
                };
                match tcp_read(&stream, slice).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        total += n;
                        if buf
                            .get(..total)
                            .is_some_and(|head| head.windows(4).any(|w| w == b"\r\n\r\n"))
                        {
                            break;
                        }
                    }
                }
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/json\r\n\
                 ETag: \"v1\"\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n",
                body.len()
            );
            let _ = tcp_write_all(&stream, head.as_bytes()).await;
            let _ = tcp_write_all(&stream, &body).await;
        }
    });

    Ok((base_url, shutdown_tx, server_handle))
}

#[cfg(not(all(
    feature = "rustls-no-provider",
    not(any(feature = "rustls", feature = "native-tls"))
)))]
#[test]
fn server_provider_local_mode_ten_rule_targeting_is_strictly_zero_allocation() {
    // Use a current-thread Tokio runtime so no background OS threads run during
    // the synchronous allocation measurement window.
    let rt = RuntimeBuilder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime");

    let body = ten_rule_definitions_body();
    assert_ne!(body, b"");

    let (api, shutdown_tx, server_handle) = rt.block_on(async move {
        let (base_url, shutdown_tx, server_handle) = start_definitions_server(body)
            .await
            .expect("start loopback definitions server");

        let config = FlagshipServerConfig::builder("0123456789abcdef0123456789abcdef", "app-zero")
            .base_url(base_url)
            .allow_insecure_http(true)
            .api_token("zero-alloc-token")
            .with_local_evaluation(Duration::from_secs(3600))
            .build()
            .expect("server config");
        let provider = FlagshipServerProvider::new(config).expect("server provider");

        let api = OpenFeature::new();
        api.set_provider_and_wait(provider)
            .await
            .expect("provider ready");

        (api, shutdown_tx, server_handle)
    });

    // Multi-layer context spanning global, client, and invocation layers (6 effective attributes
    // including overlapping keys resolved by OpenFeature precedence).
    api.set_context(context!(
        targeting_key: "global-user",
        "region" => "us-east-1",
        "plan" => "free",
        "beta" => false,
    ));
    let client = api.client();
    client.set_context(context!(
        "country" => "US",
        "plan" => "pro",
        "score" => 4.25_f64,
    ));
    let invocation_ctx = context!(
        targeting_key: "user-9001",
        "plan" => "enterprise",
        "seats" => 150_i64,
        "beta" => true,
    );

    // Warm up one-time thread-local storage (`arc_swap` debt slots & `task_local!`).
    assert!(client.bool_value("ten-rule-targeting", false, &invocation_ctx));
    assert_eq!(client.int_value("limit-int", 0, &invocation_ctx), 250);
    assert!((client.float_value("weight-float", 0.0, &invocation_ctx) - 1.75).abs() < f64::EPSILON);

    // Steady-state local evaluation through the full OpenFeature SDK MUST perform 0 heap allocations!
    reset_alloc_count();

    for _ in 0..1_000 {
        assert!(client.bool_value("ten-rule-targeting", false, &invocation_ctx));
        assert_eq!(client.int_value("limit-int", 0, &invocation_ctx), 250);
        assert!(
            (client.float_value("weight-float", 0.0, &invocation_ctx) - 1.75).abs() < f64::EPSILON
        );
    }

    let measured = finish_alloc_count();

    rt.block_on(async move {
        api.shutdown().await;
        let _ = shutdown_tx.send(());
        #[allow(
            clippy::disallowed_methods,
            reason = "loopback test fixture shutdown in black-box integration test"
        )]
        let _ = tokio::time::timeout(Duration::from_secs(5), server_handle).await;
    });

    assert_eq!(
        measured, 0,
        "FlagshipServerProvider (Local) steady-state 10-rule targeting evaluation through OpenFeature DynamicClient must perform strictly 0 heap allocations"
    );
}

#[cfg(not(all(
    feature = "rustls-no-provider",
    not(any(feature = "rustls", feature = "native-tls"))
)))]
fn zero_alloc_polish_definitions_body() -> Vec<u8> {
    serde_json::to_vec(&json!({
        "metadata": {
            "version": "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
        },
        "flags": {
            "dotted-miss-flag": {
                "key": "dotted-miss-flag",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": [
                    {
                        "conditions": [
                            { "attribute": "user.profile.nonexistent", "operator": "equals", "value": "x" }
                        ],
                        "serve_variation": "on"
                    },
                    {
                        "conditions": [
                            { "attribute": "user.profile.region", "operator": "equals", "value": "eu" }
                        ],
                        "serve_variation": "on"
                    }
                ]
            },
            "int-string-rollout-flag": {
                "key": "int-string-rollout-flag",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": [
                    {
                        "conditions": [
                            { "attribute": "seats", "operator": "equals", "value": "150" },
                            { "attribute": "seats", "operator": "starts_with", "value": "15" },
                            { "attribute": "score", "operator": "equals", "value": "4.25" },
                            { "attribute": "expFloat", "operator": "contains", "value": "e+21" }
                        ],
                        "case_sensitive": false,
                        "rollout": { "percentage": 100, "attribute": "accountNum" },
                        "serve_variation": "on"
                    }
                ]
            },
            "timestamp-flag": {
                "key": "timestamp-flag",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": [
                    {
                        "conditions": [
                            { "attribute": "signupAt", "operator": "greater_than", "value": "2024-01-01T00:00:00.000Z" },
                            { "attribute": "signupAt", "operator": "equals", "value": "2024-06-15T12:30:00.123Z" },
                            { "attribute": "farFuture", "operator": "equals", "value": "+010000-01-01T00:00:00.000Z" }
                        ],
                        "serve_variation": "on"
                    }
                ]
            },
            "disabled-mismatched-flag": {
                "key": "disabled-mismatched-flag",
                "enabled": false,
                "default_variation": "wrong",
                "variations": { "wrong": "not-a-bool-or-number" },
                "metadata": { "owner": "core" },
                "rules": []
            }
        }
    }))
    .unwrap_or_default()
}

#[cfg(not(all(
    feature = "rustls-no-provider",
    not(any(feature = "rustls", feature = "native-tls"))
)))]
#[test]
fn zero_alloc_dotted_miss_numeric_coercion_rollout_timestamp_and_disabled_fast_paths() {
    let rt = RuntimeBuilder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime");

    let defs_body = zero_alloc_polish_definitions_body();

    let (api, shutdown_tx, server_handle) = rt.block_on(async move {
        let (base_url, shutdown_tx, server_handle) = start_definitions_server(defs_body)
            .await
            .expect("start loopback definitions server");

        let config = FlagshipServerConfig::builder("0123456789abcdef0123456789abcdef", "app-zero")
            .base_url(base_url)
            .allow_insecure_http(true)
            .api_token("zero-alloc-token")
            .with_local_evaluation(Duration::from_secs(3600))
            .build()
            .expect("server config");
        let provider = FlagshipServerProvider::new(config).expect("server provider");

        let api = OpenFeature::new();
        api.set_provider_and_wait(provider)
            .await
            .expect("provider ready");

        (api, shutdown_tx, server_handle)
    });

    let client = api.client();

    let mut profile = BTreeMap::new();
    profile.insert("region".to_owned(), ContextValue::String("eu".to_owned()));
    profile.insert(
        "sibling".to_owned(),
        ContextValue::String("untouched-payload".to_owned()),
    );
    let mut user_obj = BTreeMap::new();
    user_obj.insert("profile".to_owned(), ContextValue::Object(profile));
    user_obj.insert(
        "roles".to_owned(),
        ContextValue::Array(vec![
            ContextValue::String("admin".to_owned()),
            ContextValue::String("billing".to_owned()),
        ]),
    );

    let signup_ts = Timestamp::parse_rfc3339("2024-06-15T12:30:00.123999999Z").expect("signup ts");
    let far_future_ts = Timestamp::parse_rfc3339("+10000-01-01T00:00:00Z").expect("far future ts");

    let eval_ctx = EvaluationContext::new()
        .with_targeting_key("user-zero")
        .with("user", ContextValue::Object(user_obj))
        .with("seats", 150_i64)
        .with("score", 4.25_f64)
        .with("expFloat", 1e21_f64)
        .with("accountNum", 987_654_321_i64)
        .with("signupAt", ContextValue::DateTime(signup_ts))
        .with("farFuture", ContextValue::DateTime(far_future_ts));

    // Warm up one-time TLS slots.
    assert!(client.bool_value("dotted-miss-flag", false, &eval_ctx));
    assert!(client.bool_value("int-string-rollout-flag", false, &eval_ctx));
    assert!(client.bool_value("timestamp-flag", false, &eval_ctx));
    assert!(client.bool_value("disabled-mismatched-flag", true, &eval_ctx));
    assert_eq!(
        client.int_value("disabled-mismatched-flag", 77, &eval_ctx),
        77
    );
    assert!(
        (client.float_value("disabled-mismatched-flag", 3.5, &eval_ctx) - 3.5).abs() < f64::EPSILON
    );

    reset_alloc_count();

    for _ in 0..500 {
        assert!(client.bool_value("dotted-miss-flag", false, &eval_ctx));
        assert!(client.bool_value("int-string-rollout-flag", false, &eval_ctx));
        assert!(client.bool_value("timestamp-flag", false, &eval_ctx));
        assert!(client.bool_value("disabled-mismatched-flag", true, &eval_ctx));
        assert_eq!(
            client.int_value("disabled-mismatched-flag", 77, &eval_ctx),
            77
        );
        assert!(
            (client.float_value("disabled-mismatched-flag", 3.5, &eval_ctx) - 3.5).abs()
                < f64::EPSILON
        );
    }

    let measured = finish_alloc_count();

    rt.block_on(async move {
        api.shutdown().await;
        let _ = shutdown_tx.send(());
        #[allow(
            clippy::disallowed_methods,
            reason = "loopback test fixture shutdown in black-box integration test"
        )]
        let _ = tokio::time::timeout(Duration::from_secs(5), server_handle).await;
    });

    assert_eq!(
        measured, 0,
        "dotted-path miss, numeric string/rollout coercion, Timestamp validation+eval, and DISABLED fast paths must perform strictly 0 heap allocations"
    );
}

#[test]
fn mixed_targeting_key_layer_precedence_is_strictly_zero_allocation() {
    let global = EvaluationContext::new()
        .with_targeting_key("alice")
        .with("region", "us-east");
    let client = EvaluationContext::new().with("plan", "pro");
    let inv_empty = EvaluationContext::new().with("targetingKey", "");
    let inv_int = EvaluationContext::new().with("targetingKey", 123_i64);

    let view_empty =
        ContextView::from_layers(Some(&global), None, Some(&client), Some(&inv_empty), None);
    let view_int =
        ContextView::from_layers(Some(&global), None, Some(&client), Some(&inv_int), None);

    // Warm up.
    assert_eq!(view_empty.targeting_key(), Some(""));
    assert_eq!(view_int.targeting_key(), None);

    reset_alloc_count();
    for _ in 0..1_000 {
        assert_eq!(view_empty.targeting_key(), Some(""));
        assert_eq!(view_int.targeting_key(), None);
    }
    let measured = finish_alloc_count();
    assert_eq!(
        measured, 0,
        "mixed targetingKey precedence resolution must perform strictly 0 heap allocations"
    );
}
