#![forbid(unsafe_code)]
//! Criterion micro-benchmarks for `cloudflare-flagship` public wait-free hot paths.

use std::hint::black_box;
use std::time::Duration;

use cloudflare_flagship::openfeature::{
    EvaluationContext, InMemoryFlag, InMemoryProvider, OpenFeature, StaticOpenFeature, context,
};
use cloudflare_flagship::providers::{FlagshipServerConfig, FlagshipServerProvider};
use criterion::{Criterion, criterion_main};
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Builder as RuntimeBuilder;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const BENCH_ACCOUNT_ID: &str = "0123456789abcdef0123456789abcdef";
const BENCH_APP_ID: &str = "app-bench-local";
const BENCH_VERSION: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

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

#[allow(
    clippy::disallowed_methods,
    reason = "loopback benchmark fixture outside the library crate"
)]
async fn start_single_definitions_server(
    body: Vec<u8>,
) -> std::io::Result<(String, oneshot::Sender<()>, JoinHandle<()>)> {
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

            let mut req_buf = [0_u8; 4096];
            let mut total = 0_usize;
            while total < req_buf.len() {
                let Some(slice) = req_buf.get_mut(total..) else {
                    break;
                };
                match tcp_read(&stream, slice).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        total += n;
                        if req_buf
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
                 ETag: \"bench-etag-v1\"\r\n\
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

fn bench_openfeature_dynamic_inmemory_bool(c: &mut Criterion) {
    let api = OpenFeature::new();
    api.set_provider(InMemoryProvider::new([
        ("static-bool", InMemoryFlag::bool_flag(true)),
        (
            "targeted-bool",
            InMemoryFlag::bool_flag(false).with_variant_evaluator(|view| {
                if view.get("plan").and_then(|v| v.as_str()) == Some("enterprise") {
                    Some("on")
                } else {
                    Some("off")
                }
            }),
        ),
    ]));
    let client = api.client();

    let empty_ctx = EvaluationContext::new();
    let five_attr_ctx = context!(
        targeting_key: "user-42",
        "plan" => "enterprise",
        "country" => "US",
        "region" => "us-east-1",
        "seats" => 120_i64,
        "beta" => true
    );

    assert!(client.bool_value("static-bool", false, &empty_ctx));
    assert!(client.bool_value("targeted-bool", false, &five_attr_ctx));

    let mut group = c.benchmark_group("openfeature_dynamic_inmemory_bool");
    group.bench_function("empty_context", |b| {
        b.iter(|| {
            black_box(client.bool_value(
                black_box("static-bool"),
                black_box(false),
                black_box(&empty_ctx),
            ))
        });
    });
    group.bench_function("five_attr_context", |b| {
        b.iter(|| {
            black_box(client.bool_value(
                black_box("targeted-bool"),
                black_box(false),
                black_box(&five_attr_ctx),
            ))
        });
    });
    group.finish();
}

fn bench_openfeature_static_inmemory_bool(c: &mut Criterion) {
    let api = StaticOpenFeature::new();
    api.set_provider(InMemoryProvider::new([(
        "static-flag",
        InMemoryFlag::bool_flag(true),
    )]));
    let client = api.client();

    assert!(client.bool_value("static-flag", false));

    c.bench_function("openfeature_static_inmemory_bool", |b| {
        b.iter(|| black_box(client.bool_value(black_box("static-flag"), black_box(false))));
    });
}

#[allow(clippy::expect_used, clippy::panic)]
fn bench_server_provider_local_eval(c: &mut Criterion) {
    let rt = RuntimeBuilder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio benchmark runtime must build");

    let definitions = json!({
        "flags": {
            "checkout-v2": {
                "key": "checkout-v2",
                "enabled": true,
                "default_variation": "off",
                "variations": { "off": false, "on": true },
                "rules": [
                    {
                        "conditions": [
                            { "attribute": "plan", "operator": "equals", "value": "enterprise" },
                            { "attribute": "country", "operator": "in", "value": ["US", "GB", "DE"] }
                        ],
                        "serve_variation": "on"
                    }
                ]
            }
        },
        "metadata": { "version": BENCH_VERSION }
    });
    let body =
        serde_json::to_vec(&definitions).expect("benchmark definitions fixture must serialize");

    let setup_result: Result<(OpenFeature, oneshot::Sender<()>, JoinHandle<()>), String> = rt
        .block_on(async {
            let (base_url, shutdown_tx, server_handle) = start_single_definitions_server(body)
                .await
                .map_err(|err| format!("loopback bind: {err}"))?;

            let config = FlagshipServerConfig::builder(BENCH_ACCOUNT_ID, BENCH_APP_ID)
                .base_url(base_url)
                .allow_insecure_http(true)
                .api_token("bench-token")
                .with_local_evaluation(Duration::from_secs(3600))
                .build()
                .map_err(|err| format!("config build: {err}"))?;

            let provider = FlagshipServerProvider::new(config)
                .map_err(|err| format!("provider new: {err}"))?;

            let api = OpenFeature::new();
            api.set_provider_and_wait(provider)
                .await
                .map_err(|err| format!("provider init: {err}"))?;

            Ok((api, shutdown_tx, server_handle))
        });

    let (api, shutdown_tx, server_handle) =
        setup_result.expect("local-evaluation server provider benchmark setup must succeed");

    let client = api.client();
    let eval_ctx = context!(
        targeting_key: "user-9001",
        "plan" => "enterprise",
        "country" => "US"
    );

    assert!(client.bool_value("checkout-v2", false, &eval_ctx));

    c.bench_function("server_provider_local_eval", |b| {
        b.iter(|| {
            black_box(client.bool_value(
                black_box("checkout-v2"),
                black_box(false),
                black_box(&eval_ctx),
            ))
        });
    });

    rt.block_on(async {
        api.shutdown().await;
        let _ = shutdown_tx.send(());
        #[allow(
            clippy::disallowed_methods,
            reason = "loopback benchmark fixture shutdown outside the library crate"
        )]
        tokio::time::timeout(Duration::from_secs(5), server_handle)
            .await
            .expect("loopback definitions server must shut down within 5s")
            .expect("loopback definitions server task must terminate cleanly");
    });
}

#[allow(missing_docs)]
mod bench_group {
    use criterion::criterion_group;

    use super::{
        bench_openfeature_dynamic_inmemory_bool, bench_openfeature_static_inmemory_bool,
        bench_server_provider_local_eval,
    };

    criterion_group!(
        benches,
        bench_openfeature_dynamic_inmemory_bool,
        bench_openfeature_static_inmemory_bool,
        bench_server_provider_local_eval
    );
}

use bench_group::benches;
criterion_main!(benches);
