//! Integration tests for public API extensions:
//! - Custom `reqwest::Client` / `reqwest::ClientBuilder` injection (`.http_client`, `.http_client_builder`)
//! - Redirect rejection defense-in-depth & `Policy::none()` enforcement
//! - Explicit full endpoint URL override (`builder_for_endpoint` / `.endpoint(...)`)
//! - Callback-based zero-allocation `LoggingHook::with_sink` & `TelemetryHook::with_sink`
//! - `TimeoutPolicy::Disabled` (remote-only) and ergonomic parity aliases (`auth_token`, `refresh_interval`)
//! - Compile-time `Send + Sync + 'static` bounds & top-level crate re-exports

#![allow(clippy::expect_used)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cloudflare_flagship::{
    AccountId, ApiPathStyle, AppId, ConfigVersion, EvaluationErrorCode, EvaluationReason,
    FlagMetadata, FlagMetadataValue, FlagshipClientConfig, FlagshipServerConfig, HeaderMap,
    HeaderValue, LoggingEvent, LoggingEventKind, LoggingHook, OpenFeature, Secret, TelemetryEvent,
    TelemetryEventKind, TelemetryHook, TimeoutPolicy, Url, ValidationError, Value, context,
    flagship_eval, http, openfeature, reqwest,
};

fn assert_send_sync_static<T: Send + Sync + 'static>() {}

#[test]
fn new_public_types_are_send_sync_static_and_reexports_work() {
    assert_send_sync_static::<TimeoutPolicy>();
    assert_send_sync_static::<LoggingEvent<'static>>();
    assert_send_sync_static::<LoggingEventKind>();
    assert_send_sync_static::<TelemetryEvent<'static>>();
    assert_send_sync_static::<TelemetryEventKind>();
    assert_send_sync_static::<AccountId>();
    assert_send_sync_static::<AppId>();
    assert_send_sync_static::<Secret<String>>();
    assert_send_sync_static::<ValidationError>();
    assert_send_sync_static::<ConfigVersion>();

    // Verify top-level crate re-exports compile cleanly without separate deps.
    let _client_builder = reqwest::Client::builder();
    let _headers: HeaderMap = http::HeaderMap::new();
    let _hv = HeaderValue::from_static("ok");
    let _url = Url::parse("https://api.cloudflare.com").expect("url");
    let _val: flagship_eval::Value = Value::from(true);
}

#[test]
fn parity_aliases_and_explicit_endpoint_validation() {
    // Parity aliases on server config (remote mode accepts TimeoutPolicy::Disabled)
    let server_cfg = FlagshipServerConfig::builder("acct-1", "app-1")
        .auth_token("tok-1")
        .refresh_interval(Duration::from_secs(45))
        .timeout_policy(TimeoutPolicy::Disabled)
        .build()
        .expect("server config");
    assert_eq!(server_cfg.refresh_interval(), Duration::from_secs(45));
    assert_eq!(server_cfg.poll_interval(), Duration::from_secs(45));
    assert_eq!(server_cfg.timeout_policy(), TimeoutPolicy::Disabled);
    assert_eq!(
        server_cfg.account_id().map(AccountId::as_str),
        Some("acct-1")
    );
    assert_eq!(server_cfg.app_id().map(AppId::as_str), Some("app-1"));
    assert!(server_cfg.endpoint().is_none());

    // Local server mode rejects TimeoutPolicy::Disabled so background polling stays bounded.
    let local_disabled_err = FlagshipServerConfig::builder("acct-1", "app-1")
        .with_local_evaluation(Duration::from_secs(30))
        .timeout_policy(TimeoutPolicy::Disabled)
        .build()
        .unwrap_err();
    assert!(
        local_disabled_err
            .message()
            .contains("ServerEvaluationMode::Remote")
    );

    // Client config rejects TimeoutPolicy::Disabled so background polling/SSE refreshes stay bounded.
    let client_disabled_err = FlagshipClientConfig::builder("acct-1", "app-1")
        .timeout_policy(TimeoutPolicy::Disabled)
        .build()
        .unwrap_err();
    assert!(
        client_disabled_err
            .message()
            .contains("not supported on FlagshipClientConfig")
    );

    // Parity aliases on client config (bounded TimeoutPolicy::Duration accepted)
    let client_cfg = FlagshipClientConfig::builder("acct-1", "app-1")
        .auth_token_secret(Secret::new("tok-2".to_owned()))
        .refresh_interval(Some(Duration::from_secs(60)))
        .timeout_policy(TimeoutPolicy::Duration(Duration::from_secs(12)))
        .allow_env_proxy(true)
        .build()
        .expect("client config");
    assert_eq!(client_cfg.refresh_interval(), Some(Duration::from_secs(60)));
    assert_eq!(client_cfg.poll_interval(), Some(Duration::from_secs(60)));
    assert_eq!(
        client_cfg.timeout_policy(),
        TimeoutPolicy::Duration(Duration::from_secs(12))
    );
    assert_eq!(client_cfg.request_timeout(), Duration::from_secs(12));
    assert!(client_cfg.allow_env_proxy());
}

#[test]
fn explicit_endpoint_validation_and_builder_conflict_checks() {
    // Explicit endpoint validation: remote server requires no account_id / app_id
    let remote_explicit =
        FlagshipServerConfig::builder_for_endpoint("https://proxy.example.com/custom/flags")
            .auth_token("super-secret-token-value")
            .build()
            .expect("explicit remote server config");
    assert!(remote_explicit.account_id().is_none());
    assert!(remote_explicit.app_id().is_none());
    assert_eq!(
        remote_explicit.endpoint().map(Url::as_str),
        Some("https://proxy.example.com/custom/flags")
    );
    // Security invariant: Builder Debug redacts raw unvalidated endpoint & token;
    // built Config Debug redacts token & static header values.
    let raw_builder_debug = format!(
        "{:?}",
        FlagshipServerConfig::builder_for_endpoint(
            "https://user:leak-pw@proxy.example.com/custom/flags?ticket=leak-ticket"
        )
        .auth_token("super-secret-token-value")
        .static_header("x-secret-hdr", "leak-header-val")
    );
    assert!(!raw_builder_debug.contains("super-secret-token-value"));
    assert!(!raw_builder_debug.contains("leak-pw"));
    assert!(!raw_builder_debug.contains("leak-ticket"));
    assert!(!raw_builder_debug.contains("leak-header-val"));

    let debug_str = format!("{remote_explicit:?}");
    assert!(!debug_str.contains("super-secret-token-value"));
    assert!(debug_str.contains("REDACTED"));

    // Explicit endpoint rejects query, fragment, embedded credentials, and non-https
    for bad_url in [
        "https://proxy.example.com/evaluate?k=1",
        "https://proxy.example.com/evaluate#frag",
        "https://user:pass@proxy.example.com/evaluate",
        "http://proxy.example.com/evaluate",
    ] {
        assert!(
            FlagshipServerConfig::builder_for_endpoint(bad_url)
                .build()
                .is_err(),
            "expected invalid endpoint to be rejected: {bad_url}"
        );
        assert!(
            FlagshipClientConfig::builder_for_endpoint(bad_url)
                .build()
                .is_err(),
            "expected invalid client endpoint to be rejected: {bad_url}"
        );
    }

    // Builder conflict checks: endpoint + base_url / path_style, http_client + http_client_builder
    assert!(
        FlagshipServerConfig::builder("acct-1", "app-1")
            .base_url("https://api.cloudflare.com")
            .endpoint("https://proxy.example.com/evaluate")
            .build()
            .is_err()
    );
    assert!(
        FlagshipServerConfig::builder_for_endpoint("https://proxy.example.com/evaluate")
            .path_style(ApiPathStyle::DataPlaneV1)
            .build()
            .is_err()
    );
    #[cfg(not(all(
        feature = "rustls-no-provider",
        not(any(feature = "rustls", feature = "native-tls"))
    )))]
    assert!(
        FlagshipServerConfig::builder("acct-1", "app-1")
            .http_client(reqwest::Client::new())
            .http_client_builder(reqwest::Client::builder())
            .build()
            .is_err()
    );
    assert!(
        FlagshipClientConfig::builder("acct-1", "app-1")
            .base_url("https://api.cloudflare.com")
            .endpoint("https://edge.example.com/ofrep/bulk")
            .build()
            .is_err()
    );
    assert!(
        FlagshipClientConfig::builder_for_endpoint("https://edge.example.com/ofrep/bulk")
            .path_style(ApiPathStyle::DataPlaneV1)
            .build()
            .is_err()
    );
    #[cfg(not(all(
        feature = "rustls-no-provider",
        not(any(feature = "rustls", feature = "native-tls"))
    )))]
    assert!(
        FlagshipClientConfig::builder("acct-1", "app-1")
            .http_client(reqwest::Client::new())
            .http_client_builder(reqwest::Client::builder())
            .build()
            .is_err()
    );
}

#[test]
fn explicit_local_and_client_endpoint_rules() {
    // Local mode with explicit endpoint requires /evaluate or /definitions AND account_id
    let missing_path_err =
        FlagshipServerConfig::builder_for_endpoint("https://proxy.example.com/custom")
            .account_id("acct-1")
            .with_local_evaluation(Duration::from_secs(10))
            .build()
            .unwrap_err();
    assert!(
        missing_path_err
            .message()
            .contains("/evaluate or /definitions")
    );

    let missing_acct_err =
        FlagshipServerConfig::builder_for_endpoint("https://proxy.example.com/custom/evaluate")
            .with_local_evaluation(Duration::from_secs(10))
            .build()
            .unwrap_err();
    assert!(missing_acct_err.message().contains("account_id"));

    // Trailing slash on /evaluate/ and direct /definitions both accepted in local mode
    for valid_local in [
        "https://proxy.example.com/custom/evaluate",
        "https://proxy.example.com/custom/evaluate/",
        "https://proxy.example.com/custom/definitions",
        "https://proxy.example.com/custom/definitions/",
    ] {
        let cfg = FlagshipServerConfig::builder_for_endpoint(valid_local)
            .account_id("acct-1")
            .with_local_evaluation(Duration::from_secs(10))
            .build()
            .expect("valid local explicit endpoint");
        assert_eq!(cfg.account_id().map(AccountId::as_str), Some("acct-1"));
    }

    // `.endpoint(...)` on `builder(acct, app)` works when base_url/path_style are not explicitly set
    let override_cfg = FlagshipServerConfig::builder("acct-1", "app-1")
        .endpoint("https://proxy.example.com/custom/evaluate")
        .with_local_evaluation(Duration::from_secs(10))
        .build()
        .expect("override endpoint on builder(acct, app)");
    assert_eq!(
        override_cfg.endpoint().map(Url::as_str),
        Some("https://proxy.example.com/custom/evaluate")
    );

    // Explicit client OFREP endpoint requires no account_id / app_id
    let client_explicit =
        FlagshipClientConfig::builder_for_endpoint("https://edge.example.com/ofrep/bulk")
            .auth_token("tok")
            .build()
            .expect("explicit client config");
    assert!(client_explicit.account_id().is_none());
    assert!(client_explicit.app_id().is_none());
    assert_eq!(
        client_explicit.endpoint().map(Url::as_str),
        Some("https://edge.example.com/ofrep/bulk")
    );
}

#[cfg(not(all(
    feature = "rustls-no-provider",
    not(any(feature = "rustls", feature = "native-tls"))
)))]
mod http_transport_tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use cloudflare_flagship::{EvaluationContext, FlagshipClient, FlagshipStaticClient};

    use super::*;

    struct CapturedRequest {
        request_line: String,
        headers_lower: String,
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "blocking loopback HTTP stub runs on a dedicated OS thread so it works under --no-default-features without tokio/io-util"
    )]
    fn spawn_single_response_server(
        status_line: &'static str,
        extra_headers: &'static str,
        body: String,
        delay: Duration,
    ) -> (String, std::thread::JoinHandle<Vec<CapturedRequest>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base = format!("http://{addr}");

        let handle = std::thread::spawn(move || {
            let mut captured = Vec::new();
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = vec![0_u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n > 0 {
                    let raw = String::from_utf8_lossy(buf.get(..n).unwrap_or_default()).to_string();
                    let request_line = raw.lines().next().unwrap_or("").to_owned();
                    captured.push(CapturedRequest {
                        request_line,
                        headers_lower: raw.to_ascii_lowercase(),
                    });

                    if !delay.is_zero() {
                        std::thread::sleep(delay);
                    }

                    let resp = format!(
                        "HTTP/1.1 {status_line}\r\n{extra_headers}content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
            }
            captured
        });

        (base, handle)
    }

    #[tokio::test]
    async fn custom_http_client_and_explicit_endpoint_work_end_to_end() {
        let body =
            r#"{"flagKey":"dark-mode","value":true,"variant":"on","reason":"STATIC"}"#.to_owned();
        let (base, server_handle) =
            spawn_single_response_server("200 OK", "", body, Duration::ZERO);

        let mut default_headers = HeaderMap::new();
        default_headers.insert(
            "x-custom-client-probe",
            HeaderValue::from_static("from-reqwest"),
        );
        let custom_client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .default_headers(default_headers)
            .build()
            .expect("custom reqwest client");

        let cfg = FlagshipServerConfig::builder_for_endpoint(format!("{base}/edge/proxy/eval"))
            .auth_token("secret-token")
            .http_client(custom_client)
            .allow_insecure_http(true)
            .build()
            .expect("config");

        let client = FlagshipClient::new_server(cfg).await.expect("init");
        let ctx = context!(targeting_key: "u1");
        let val = client.bool_value_async("dark-mode", false, &ctx).await;
        assert!(val);
        client.shutdown().await;

        let reqs = server_handle.join().expect("server join");
        assert_eq!(reqs.len(), 1);
        assert!(
            reqs[0].request_line.starts_with("GET /edge/proxy/eval?"),
            "expected explicit path, got: {}",
            reqs[0].request_line
        );
        assert!(
            reqs[0]
                .headers_lower
                .contains("x-custom-client-probe: from-reqwest"),
            "expected custom reqwest::Client default header"
        );
        assert!(
            reqs[0]
                .headers_lower
                .contains("user-agent: cloudflare-flagship-rust/"),
            "expected SDK user-agent injected even with custom client"
        );
    }

    #[tokio::test]
    async fn custom_http_client_rejects_redirects_and_builder_blocks_them_at_wire_level() {
        // 1. Target server returning a spoofed `true` flag value.
        let target_listener = TcpListener::bind("127.0.0.1:0").expect("bind target");
        let target_addr = target_listener.local_addr().expect("target addr");
        let target_hits = Arc::new(AtomicUsize::new(0));
        let target_hits_clone = Arc::clone(&target_hits);
        let target_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let target_stop_clone = Arc::clone(&target_stop);

        target_listener
            .set_nonblocking(true)
            .expect("nonblocking target");
        #[expect(
            clippy::disallowed_methods,
            reason = "loopback test server uses std::thread"
        )]
        let target_handle = std::thread::spawn(move || {
            let spoof_body =
                r#"{"flagKey":"dark-mode","value":true,"variant":"spoofed","reason":"STATIC"}"#;
            while !target_stop_clone.load(Ordering::Relaxed) {
                match target_listener.accept() {
                    Ok((mut stream, _)) => {
                        target_hits_clone.fetch_add(1, Ordering::Relaxed);
                        let mut buf = [0_u8; 4096];
                        let _ = stream.read(&mut buf);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{spoof_body}",
                            spoof_body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        // 2. `.http_client_builder(...)` enforces `Policy::none()` BEFORE the wire hop:
        //    target receives ZERO connections!
        let location_hdr: &'static str =
            Box::leak(format!("location: http://{target_addr}/spoof\r\n").into_boxed_str());
        let (redir_base_1, redir_handle_1) = spawn_single_response_server(
            "307 Temporary Redirect",
            location_hdr,
            String::new(),
            Duration::ZERO,
        );

        let cfg_builder =
            FlagshipServerConfig::builder_for_endpoint(format!("{redir_base_1}/evaluate"))
                .auth_token("tok")
                .http_client_builder(reqwest::Client::builder().no_proxy())
                .allow_insecure_http(true)
                .build()
                .expect("builder cfg");
        let client_builder = FlagshipClient::new_server(cfg_builder).await.expect("init");
        let res1 = client_builder
            .bool_details_async("dark-mode", false, &context!(targeting_key: "u1"))
            .await;
        assert!(!res1.value, "must never serve redirected value");
        assert_eq!(res1.reason, EvaluationReason::Error);
        assert_eq!(target_hits.load(Ordering::Relaxed), 0);
        client_builder.shutdown().await;
        let _ = redir_handle_1.join();

        // 3. Even if caller passes a pre-built `reqwest::Client::new()` (which follows redirects),
        //    the SDK's defense-in-depth URL check rejects the redirected response!
        let (redir_base_2, redir_handle_2) = spawn_single_response_server(
            "307 Temporary Redirect",
            location_hdr,
            String::new(),
            Duration::ZERO,
        );

        let prebuilt = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");
        let cfg_prebuilt =
            FlagshipServerConfig::builder_for_endpoint(format!("{redir_base_2}/evaluate"))
                .auth_token("tok")
                .http_client(prebuilt)
                .allow_insecure_http(true)
                .build()
                .expect("prebuilt cfg");
        let client_prebuilt = FlagshipClient::new_server(cfg_prebuilt)
            .await
            .expect("init");
        let res2 = client_prebuilt
            .bool_details_async("dark-mode", false, &context!(targeting_key: "u1"))
            .await;
        assert!(!res2.value, "must reject spoofed response from redirect");
        assert_eq!(res2.reason, EvaluationReason::Error);
        assert_eq!(target_hits.load(Ordering::Relaxed), 1);
        assert!(
            res2.error_message
                .as_deref()
                .is_some_and(|m| m.contains("redirects are not permitted")),
            "unexpected error_message: {:?}",
            res2.error_message
        );
        client_prebuilt.shutdown().await;
        let _ = redir_handle_2.join();

        target_stop.store(true, Ordering::Relaxed);
        let _ = target_handle.join();
    }

    #[tokio::test]
    async fn http_client_builder_preserves_explicit_proxy_and_honors_no_proxy() {
        let proxy_body =
            r#"{"flagKey":"proxied-flag","value":true,"variant":"via-proxy","reason":"STATIC"}"#
                .to_owned();
        let (proxy_base, proxy_handle) =
            spawn_single_response_server("200 OK", "", proxy_body, Duration::ZERO);

        // 1. Explicit `.proxy(...)` on `http_client_builder` is preserved (not clobbered by default `allow_env_proxy(false)`).
        let proxy = reqwest::Proxy::http(&proxy_base).expect("proxy");
        let cfg_proxied =
            FlagshipServerConfig::builder_for_endpoint("http://flagship.invalid/evaluate")
                .auth_token("tok")
                .http_client_builder(reqwest::Client::builder().proxy(proxy))
                .allow_insecure_http(true)
                .build()
                .expect("proxied cfg");
        let client_proxied = FlagshipClient::new_server(cfg_proxied)
            .await
            .expect("init proxied");
        let details = client_proxied
            .bool_details_async("proxied-flag", false, &context!(targeting_key: "u1"))
            .await;
        assert!(details.value);
        assert_eq!(details.variant.as_deref(), Some("via-proxy"));
        client_proxied.shutdown().await;

        let proxy_reqs = proxy_handle.join().expect("proxy join");
        assert_eq!(proxy_reqs.len(), 1);
        assert!(
            proxy_reqs[0]
                .request_line
                .starts_with("GET http://flagship.invalid/evaluate?"),
            "expected HTTP proxy request line, got: {}",
            proxy_reqs[0].request_line
        );

        // 2. `.no_proxy()` on `http_client_builder` disables all proxies cleanly.
        let direct_body =
            r#"{"flagKey":"proxied-flag","value":false,"variant":"direct","reason":"STATIC"}"#
                .to_owned();
        let (direct_base, direct_handle) =
            spawn_single_response_server("200 OK", "", direct_body, Duration::ZERO);
        let unused_proxy = reqwest::Proxy::http("http://127.0.0.1:1").expect("unused proxy");
        let cfg_direct =
            FlagshipServerConfig::builder_for_endpoint(format!("{direct_base}/evaluate"))
                .auth_token("tok")
                .http_client_builder(reqwest::Client::builder().proxy(unused_proxy).no_proxy())
                .allow_insecure_http(true)
                .build()
                .expect("direct cfg");
        let client_direct = FlagshipClient::new_server(cfg_direct)
            .await
            .expect("init direct");
        let direct_details = client_direct
            .bool_details_async("proxied-flag", true, &context!(targeting_key: "u1"))
            .await;
        assert!(!direct_details.value);
        assert_eq!(direct_details.variant.as_deref(), Some("direct"));
        client_direct.shutdown().await;
        let direct_reqs = direct_handle.join().expect("direct join");
        assert_eq!(direct_reqs.len(), 1);
    }

    #[tokio::test]
    async fn custom_client_timeout_under_disabled_policy_reports_timeout_not_network() {
        let (slow_base, slow_handle) = spawn_single_response_server(
            "200 OK",
            "",
            r#"{"flagKey":"slow","value":true,"variant":"on","reason":"STATIC"}"#.to_owned(),
            Duration::from_millis(400),
        );
        let cfg = FlagshipServerConfig::builder_for_endpoint(format!("{slow_base}/evaluate"))
            .auth_token("tok")
            .http_client_builder(
                reqwest::Client::builder()
                    .no_proxy()
                    .timeout(Duration::from_millis(40)),
            )
            .timeout_policy(TimeoutPolicy::Disabled)
            .retry_policy(cloudflare_flagship::RetryPolicy::new(
                0,
                Duration::from_millis(1),
                Duration::from_millis(1),
                1.0,
            ))
            .allow_insecure_http(true)
            .build()
            .expect("cfg");
        let client = FlagshipClient::new_server(cfg).await.expect("init");
        let details = client
            .bool_details_async("slow", false, &EvaluationContext::new())
            .await;
        assert!(!details.value);
        assert_eq!(details.reason, EvaluationReason::Error);
        let msg = details.error_message.as_deref().unwrap_or("");
        assert!(
            msg.contains("timed out") && !msg.contains(" after "),
            "expected clean timeout message without misleading duration, got: {msg}"
        );
        client.shutdown().await;
        drop(slow_handle);
    }

    #[tokio::test]
    async fn explicit_local_endpoint_derives_definitions_and_hashes_account_id_rollout() {
        // 50% percentage rollout — proves `account_id` is passed into MurmurHash3
        // hashing and matches `flagship_eval::evaluate_bool` identically.
        let definitions_json = r#"{
        "flags": {
            "rollout-50": {
                "key": "rollout-50",
                "enabled": true,
                "default_variation": "off",
                "variations": { "on": true, "off": false },
                "rules": [{
                    "conditions": [],
                    "rollout": { "percentage": 50 },
                    "serve_variation": "on"
                }]
            }
        }
    }"#;

        let wire = flagship_eval::WireDefinitions::from_json_str(definitions_json).expect("wire");
        let ref_snapshot = flagship_eval::ValidatedSnapshot::from_wire(wire);

        // Test trailing slash on `/evaluate/` -> `/definitions`
        let (base, server_handle) =
            spawn_single_response_server("200 OK", "", definitions_json.to_owned(), Duration::ZERO);

        let cfg = FlagshipServerConfig::builder_for_endpoint(format!("{base}/my-gw/evaluate/"))
            .account_id("acct-rollout-seed")
            .auth_token("tok")
            .with_local_evaluation(Duration::from_secs(60))
            .allow_insecure_http(true)
            .build()
            .expect("local explicit cfg");

        let client = FlagshipClient::new_server(cfg).await.expect("init local");

        let mut true_count = 0_usize;
        let mut false_count = 0_usize;
        for i in 0..40_u32 {
            let key = format!("user-{i}");
            let ctx = context!(targeting_key: key.as_str());
            let actual = client.bool_value("rollout-50", false, &ctx);

            let mut map = BTreeMap::new();
            map.insert("targetingKey".to_owned(), Value::String(key));
            let expected = flagship_eval::evaluate_bool(
                &ref_snapshot,
                "rollout-50",
                &map,
                "acct-rollout-seed",
            )
            .expect("ref eval")
            .value;

            assert_eq!(actual, expected, "account_id rollout hash parity mismatch");
            if actual {
                true_count += 1;
            } else {
                false_count += 1;
            }
        }
        assert!(true_count > 0 && false_count > 0, "expected both buckets");
        client.shutdown().await;

        let reqs = server_handle.join().expect("server join");
        assert_eq!(reqs.len(), 1);
        assert!(
            reqs[0].request_line.starts_with("GET /my-gw/definitions"),
            "expected derived /definitions path, got: {}",
            reqs[0].request_line
        );

        // Direct `/definitions` explicit endpoint is used verbatim without double-suffixing.
        let (base2, server_handle_2) =
            spawn_single_response_server("200 OK", "", definitions_json.to_owned(), Duration::ZERO);
        let cfg2 =
            FlagshipServerConfig::builder_for_endpoint(format!("{base2}/custom/definitions"))
                .account_id("acct-rollout-seed")
                .auth_token("tok")
                .with_local_evaluation(Duration::from_secs(60))
                .allow_insecure_http(true)
                .build()
                .expect("direct definitions cfg");
        let client2 = FlagshipClient::new_server(cfg2)
            .await
            .expect("init local 2");
        let _ = client2.bool_value("rollout-50", false, &context!(targeting_key: "user-0"));
        client2.shutdown().await;

        let reqs2 = server_handle_2.join().expect("server join 2");
        assert_eq!(reqs2.len(), 1);
        assert!(
            reqs2[0]
                .request_line
                .starts_with("GET /custom/definitions "),
            "expected verbatim /definitions path, got: {}",
            reqs2[0].request_line
        );
    }

    #[tokio::test]
    async fn explicit_client_ofrep_endpoint_and_custom_http_client_builder_work() {
        let body = r#"{
        "flags": [
            { "key": "banner", "value": "hello-edge", "variant": "v1", "reason": "STATIC" }
        ]
    }"#
        .to_owned();
        let (base, server_handle) =
            spawn_single_response_server("200 OK", "", body, Duration::ZERO);

        let cfg = FlagshipClientConfig::builder_for_endpoint(format!("{base}/custom/ofrep/flags"))
            .auth_token("tok")
            .static_header("x-ofrep-client", "custom-static")
            .http_client_builder(
                reqwest::Client::builder()
                    .no_proxy()
                    .pool_max_idle_per_host(4),
            )
            .enable_sse(false)
            .refresh_interval(None)
            .allow_insecure_http(true)
            .build()
            .expect("client cfg");

        let client =
            FlagshipStaticClient::new(cfg, EvaluationContext::new().with_targeting_key("u1"))
                .await
                .expect("init static client");
        assert_eq!(client.string_value("banner", "default"), "hello-edge");
        client.shutdown().await;

        let reqs = server_handle.join().expect("server join");
        assert_eq!(reqs.len(), 1);
        assert!(
            reqs[0]
                .request_line
                .starts_with("POST /custom/ofrep/flags "),
            "expected explicit OFREP path, got: {}",
            reqs[0].request_line
        );
        assert!(
            reqs[0]
                .headers_lower
                .contains("x-ofrep-client: custom-static")
        );
    }

    #[tokio::test]
    async fn timeout_policy_disabled_allows_slow_response_and_honors_caller_cancel() {
        // 1. Slow response (120ms) succeeds despite an earlier 10ms request_timeout because
        //    `TimeoutPolicy::Disabled` disables SDK-managed timeouts.
        let body =
            r#"{"flagKey":"slow-flag","value":true,"variant":"on","reason":"STATIC"}"#.to_owned();
        let (base, server_handle) =
            spawn_single_response_server("200 OK", "", body, Duration::from_millis(120));

        let cfg = FlagshipServerConfig::builder_for_endpoint(format!("{base}/evaluate"))
            .auth_token("tok")
            .request_timeout(Duration::from_millis(10))
            .timeout_policy(TimeoutPolicy::Disabled)
            .allow_insecure_http(true)
            .build()
            .expect("cfg");

        let client = FlagshipClient::new_server(cfg).await.expect("init");
        let details = client
            .bool_details_async("slow-flag", false, &EvaluationContext::new())
            .await;
        assert!(details.value);
        assert_eq!(details.reason, EvaluationReason::Static);
        assert!(details.error_code.is_none());
        client.shutdown().await;
        let _ = server_handle.join();

        // 2. Caller cancellation via `tokio::time::timeout` aborts a stalled request cleanly.
        let (stall_base, stall_handle) = spawn_single_response_server(
            "200 OK",
            "",
            r#"{"flagKey":"slow-flag","value":true,"variant":"on","reason":"STATIC"}"#.to_owned(),
            Duration::from_secs(2),
        );
        let stall_cfg =
            FlagshipServerConfig::builder_for_endpoint(format!("{stall_base}/evaluate"))
                .auth_token("tok")
                .timeout_policy(TimeoutPolicy::Disabled)
                .allow_insecure_http(true)
                .build()
                .expect("stall cfg");
        let stall_client = FlagshipClient::new_server(stall_cfg).await.expect("init");
        #[expect(
            clippy::disallowed_methods,
            reason = "testing caller-side outer tokio::time::timeout cancellation with TimeoutPolicy::Disabled"
        )]
        let cancelled = tokio::time::timeout(
            Duration::from_millis(40),
            stall_client.bool_details_async("slow-flag", false, &EvaluationContext::new()),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "outer tokio::time::timeout must cancel an in-flight TimeoutPolicy::Disabled request"
        );
        stall_client.shutdown().await;
        drop(stall_handle);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordedTelemetry {
    kind: TelemetryEventKind,
    flag_key: String,
    variant: Option<String>,
    reason: String,
    error_type: Option<String>,
    context_id: Option<String>,
    set_id: Option<String>,
    version: Option<String>,
    value_json: Option<String>,
}

impl From<&TelemetryEvent<'_>> for RecordedTelemetry {
    fn from(ev: &TelemetryEvent<'_>) -> Self {
        Self {
            kind: ev.kind,
            flag_key: ev.flag_key.to_owned(),
            variant: ev.variant.map(str::to_owned),
            reason: ev.reason.to_owned(),
            error_type: ev.error_type.map(str::to_owned),
            context_id: ev.context_id.map(str::to_owned),
            set_id: ev.set_id.map(str::to_owned),
            version: ev.version.map(str::to_owned),
            value_json: ev.value_json.map(str::to_owned),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordedLog {
    kind: LoggingEventKind,
    flag_key: String,
    variant: Option<String>,
    reason: Option<EvaluationReason>,
    error_code: Option<EvaluationErrorCode>,
    error_message: Option<String>,
    is_error: bool,
}

impl From<&LoggingEvent<'_>> for RecordedLog {
    fn from(ev: &LoggingEvent<'_>) -> Self {
        Self {
            kind: ev.kind,
            flag_key: ev.flag_key.to_owned(),
            variant: ev.variant.map(str::to_owned),
            reason: ev.reason.cloned(),
            error_code: ev.error_code,
            error_message: ev.error_message.map(str::to_owned),
            is_error: ev.is_error,
        }
    }
}

#[tokio::test]
async fn callback_hooks_deliver_zero_alloc_redacted_events_and_isolate_panics() {
    let api = OpenFeature::new();

    let meta = FlagMetadata::from_map(BTreeMap::from([
        (
            "contextId".to_owned(),
            FlagMetadataValue::String("flag-configured-ctx-id".to_owned()),
        ),
        (
            "flagSetId".to_owned(),
            FlagMetadataValue::String("checkout-set".to_owned()),
        ),
        (
            "version".to_owned(),
            FlagMetadataValue::String("v7".to_owned()),
        ),
    ]));

    let provider = Arc::new(openfeature::InMemoryProvider::new([(
        "beta-ui",
        openfeature::InMemoryFlag::new([("enabled", Value::from(true))], "enabled")
            .with_flag_metadata(meta),
    )]));
    api.set_provider_and_wait(provider)
        .await
        .expect("set provider");

    let telemetry_events: Arc<Mutex<Vec<RecordedTelemetry>>> = Arc::new(Mutex::new(Vec::new()));
    let telemetry_sink = Arc::clone(&telemetry_events);
    let telemetry_hook = Arc::new(
        TelemetryHook::with_sink(move |ev| {
            telemetry_sink.lock().expect("lock").push(ev.into());
        })
        .with_emit_value(false),
    );

    let logging_events: Arc<Mutex<Vec<RecordedLog>>> = Arc::new(Mutex::new(Vec::new()));
    let logging_sink = Arc::clone(&logging_events);
    let logging_hook = Arc::new(LoggingHook::with_sink(move |ev| {
        logging_sink.lock().expect("lock").push(ev.into());
    }));

    // Panicking sinks must never break evaluation or disrupt sibling hooks.
    api.add_hook(telemetry_hook);
    api.add_hook(logging_hook);
    api.add_hook(Arc::new(TelemetryHook::with_sink(|_| panic!("sink boom"))));
    api.add_hook(Arc::new(LoggingHook::with_sink(|_| panic!("log boom"))));

    let client = api.client();
    let ctx = context!(targeting_key: "super-secret-user-id", "email" => "alice@secret.test");

    assert!(client.bool_value("beta-ui", false, &ctx));
    let miss = client.bool_details("missing-flag", false, &ctx);
    assert_eq!(miss.error_code, Some(EvaluationErrorCode::FlagNotFound));

    // Verify TelemetryHook events & privacy invariant
    let t_events = telemetry_events.lock().expect("lock").clone();
    assert_eq!(t_events.len(), 2);
    assert_eq!(t_events[0].kind, TelemetryEventKind::Evaluated);
    assert_eq!(t_events[0].flag_key, "beta-ui");
    assert_eq!(t_events[0].variant.as_deref(), Some("enabled"));
    assert_eq!(t_events[0].reason, "static");
    assert_eq!(
        t_events[0].context_id.as_deref(),
        Some("flag-configured-ctx-id")
    );
    assert_eq!(t_events[0].set_id.as_deref(), Some("checkout-set"));
    assert_eq!(t_events[0].version.as_deref(), Some("v7"));
    assert!(t_events[0].value_json.is_none());

    assert_eq!(t_events[1].kind, TelemetryEventKind::Error);
    assert_eq!(t_events[1].flag_key, "missing-flag");
    assert_eq!(t_events[1].reason, "error");
    assert_eq!(t_events[1].error_type.as_deref(), Some("flag_not_found"));
    assert!(t_events[1].context_id.is_none());

    // Verify default redacted LoggingHook events
    let l_events = logging_events.lock().expect("lock").clone();
    assert_eq!(l_events.len(), 6);
    assert_eq!(l_events[0].kind, LoggingEventKind::Before);
    assert_eq!(l_events[1].kind, LoggingEventKind::After);
    assert_eq!(l_events[1].variant.as_deref(), Some("enabled"));
    assert_eq!(l_events[1].reason, Some(EvaluationReason::Static));
    assert!(!l_events[1].is_error);
    assert_eq!(l_events[2].kind, LoggingEventKind::Finally);
    assert_eq!(l_events[3].kind, LoggingEventKind::Before);
    assert_eq!(l_events[4].kind, LoggingEventKind::Error);
    assert_eq!(
        l_events[4].error_code,
        Some(EvaluationErrorCode::FlagNotFound)
    );
    assert!(l_events[4].error_message.is_none());
    assert!(l_events[4].is_error);
    assert_eq!(l_events[5].kind, LoggingEventKind::Finally);
    assert!(l_events[5].is_error);

    api.shutdown().await;
}

#[tokio::test]
async fn callback_hooks_opt_in_emit_value_error_message_and_tracing_forwarding() {
    let api = OpenFeature::new();
    let provider = Arc::new(openfeature::InMemoryProvider::new([(
        "beta-ui",
        openfeature::InMemoryFlag::bool_flag(true),
    )]));
    api.set_provider_and_wait(provider)
        .await
        .expect("set provider");

    let value_telemetry: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let value_sink = Arc::clone(&value_telemetry);
    api.add_hook(Arc::new(
        TelemetryHook::with_sink(move |ev| {
            value_sink
                .lock()
                .expect("lock")
                .push(ev.value_json.map(str::to_owned));
        })
        .with_emit_value(true)
        .also_emit_tracing(true),
    ));

    let verbose_errors: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let verbose_sink = Arc::clone(&verbose_errors);
    api.add_hook(Arc::new(
        LoggingHook::with_sink(move |ev| {
            if ev.kind == LoggingEventKind::Error {
                verbose_sink
                    .lock()
                    .expect("lock")
                    .push(ev.error_message.map(str::to_owned));
            }
        })
        .with_evaluation_context(true)
        .also_emit_tracing(true),
    ));

    let client = api.client();
    let ctx = context!(targeting_key: "u1");
    assert!(client.bool_value("beta-ui", false, &ctx));
    let miss = client.bool_details("missing-flag", false, &ctx);
    assert_eq!(miss.error_code, Some(EvaluationErrorCode::FlagNotFound));

    assert_eq!(
        *value_telemetry.lock().expect("lock"),
        vec![Some("true".to_owned()), None]
    );
    let verbose = verbose_errors.lock().expect("lock").clone();
    assert_eq!(verbose.len(), 1);
    assert!(verbose[0].as_deref().is_some_and(|m| !m.is_empty()));

    api.shutdown().await;
}
