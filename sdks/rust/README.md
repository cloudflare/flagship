# Cloudflare Flagship Rust SDK (`cloudflare-flagship`)

[![crates.io version](https://img.shields.io/crates/v/cloudflare-flagship.svg)](https://crates.io/crates/cloudflare-flagship)
[![docs.rs](https://docs.rs/cloudflare-flagship/badge.svg)](https://docs.rs/cloudflare-flagship)
[![license](https://img.shields.io/crates/l/cloudflare-flagship.svg)](LICENSE)

Rust SDK and built-in **OpenFeature v0.9.0** runtime for [Cloudflare Flagship](https://developers.cloudflare.com/flagship/), written with `#![forbid(unsafe_code)]` and **Rust 1.88+** (Edition 2024).

## Features at a Glance

- **Modular single-crate architecture:** the pure, runtime-free local evaluation engine (`cloudflare_flagship::eval`) is the unconditional core (`ryu-js`, `serde`, and `serde_json` only), while the networked SDK lives behind the default-enabled `client` feature.
- **Wait-free server-side local evaluation:** polls `/definitions` in the background, compiles immutable snapshots atomically via `arc-swap`, and serves synchronous scalar reads (`bool_value`, `int_value`, `float_value`) with zero locks, zero `.await`, and zero heap allocations on steady-state fast paths (allocating only when case-insensitive matching must fold uppercase strings or coerce multiple distinct string attributes).
- **Server-side remote evaluation + caching:** per-request `/evaluate` calls with optional LRU+TTL caching, automatic GET→POST promotion for large contexts, and 32 KiB payload validation.
- **Client-side static context + real-time SSE (`FlagshipStaticClient`):** OFREP bulk evaluation (`POST /ofrep/v1/evaluate/flags`), real-time SSE configuration streams (`refetchEvaluation` / `deleted`), `If-None-Match` / `304 Not Modified`, `pause()` / `resume()`, and identity-safe `set_context()` reconciliation (`ReconcileSnapshotPolicy::ClearOnIdentityChange` by default on `targetingKey`).
- **Built-in OpenFeature v0.9.0 runtime:** `OpenFeature` (dynamic) and `StaticOpenFeature` (static) with multi-domain routing, provider hot-swapping (`set_provider_and_wait`), sticky lifecycle events, hook lifecycles (`before`, `after`, `error`, `finally`), and strict disabled-flag semantics (always returns the caller's code default with `EvaluationReason::Disabled` and `variant: None`).
- **Transport, security, and observability:** `#![forbid(unsafe_code)]`, `reqwest::ClientBuilder` / `reqwest::Client` injection, explicit full `.endpoint(...)` override, remote-mode `TimeoutPolicy::Disabled`, no HTTP redirects (`Policy::none()`), ambient proxy opt-in, `AuthFailurePolicy::Grace` during token rotation, redacted `Secret` / SSE tickets, and zero-allocation callback hooks (`LoggingHook::with_sink` / `TelemetryHook::with_sink`).

> **Upgrading from `0.7.x`?**
>
> - Read [`RELEASE_NOTES.md`](RELEASE_NOTES.md) (also rendered as `cloudflare_flagship::changelog` on docs.rs) for the full 0.8.0 alpha successor changelog and migration table.
> - Using a coding agent? Install the migration skill from [`skills/flagship-rust-migrate-v08`](https://github.com/cloudflare/flagship/tree/main/skills/flagship-rust-migrate-v08):
>   ```sh
>   npx skills add cloudflare/flagship --skill flagship-rust-migrate-v08
>   ```

## Installation & Cargo Feature Flags

Requires **Rust 1.88+** (Edition 2024).

| Feature                               | Default | Implies  | Description                                                                                                                                                                                      |
| ------------------------------------- | ------- | -------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| _(none — `default-features = false`)_ | —       | —        | Pure runtime-free `eval` engine only. Depends strictly on `serde`, `serde_json`, and `ryu-js` — zero Tokio, Reqwest, Hyper, or TLS dependencies.                                                 |
| `client`                              | **Yes** | —        | Full networked SDK, OpenFeature v0.9.0 runtime, background polling, OFREP, and SSE (`tokio`, `reqwest`, `arc-swap`, `tracing`, `http`, `url`) without a TLS backend (HTTP-only / local testing). |
| `rustls`                              | **Yes** | `client` | Enables `client` with HTTPS transport via `reqwest`'s `rustls` backend (`reqwest/rustls`).                                                                                                       |
| `native-tls`                          | No      | `client` | Enables `client` with HTTPS transport via the platform native TLS backend (`reqwest/native-tls`).                                                                                                |
| `rustls-no-provider`                  | No      | `client` | Enables `client` with `rustls` (`reqwest/rustls-no-provider`) without installing a default crypto provider. Install a `rustls::crypto::CryptoProvider` before making HTTPS requests.             |

### Choosing a Dependency Profile

```sh
# 1. Full SDK with rustls (default — recommended for most services)
cargo add cloudflare-flagship
# Direct dependencies used by the async/typed quickstarts below:
cargo add tokio --features macros,rt-multi-thread
cargo add serde --features derive
cargo add serde_json

# 2. Pure runtime-free evaluator only (serde + serde_json + ryu-js; ideal for sync, FFI, or custom transport)
cargo add cloudflare-flagship --no-default-features
cargo add serde_json

# 3. Full SDK with platform native TLS
cargo add cloudflare-flagship --no-default-features --features native-tls

# 4. Full SDK with custom rustls CryptoProvider
cargo add cloudflare-flagship --no-default-features --features rustls-no-provider

# 5. Full SDK without TLS (HTTP-only / loopback testing)
cargo add cloudflare-flagship --no-default-features --features client
```

Or in `Cargo.toml`:

```toml
[dependencies]
# Full SDK with rustls (default)
cloudflare-flagship = "0.8.0-alpha"

# Pure runtime-free evaluator only (`serde` + `serde_json` + `ryu-js`, zero Tokio/Reqwest)
cloudflare-flagship = { version = "0.8.0-alpha", default-features = false }

# Full SDK with native TLS
cloudflare-flagship = { version = "0.8.0-alpha", default-features = false, features = ["native-tls"] }

# Full SDK with custom rustls CryptoProvider
cloudflare-flagship = { version = "0.8.0-alpha", default-features = false, features = ["rustls-no-provider"] }

# Full SDK without TLS (HTTP-only / local testing)
cloudflare-flagship = { version = "0.8.0-alpha", default-features = false, features = ["client"] }
```

## Quickstarts

### 1. Pure Runtime-Free Local Evaluator (`default-features = false`)

Evaluates Flagship `/definitions` payloads synchronously with only `serde`, `serde_json`, and `ryu-js` — no Tokio runtime and no HTTP client (on targets without an OS entropy source such as `wasm32-unknown-unknown`, pass a custom `BucketRandom` via `evaluate_with_random` when using percentage rollouts without a rollout attribute):

```rust
use std::collections::BTreeMap;
use cloudflare_flagship::eval::{ValidatedSnapshot, Value, WireDefinitions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let raw_json = r#"{
      "flags": {
        "new-checkout": {
          "key": "new-checkout",
          "enabled": true,
          "default_variation": "off",
          "variations": { "on": true, "off": false },
          "rules": [
            {
              "conditions": [
                { "attribute": "plan", "operator": "equals", "value": "enterprise" }
              ],
              "serve_variation": "on"
            }
          ]
        }
      }
    }"#;

    let wire: WireDefinitions = serde_json::from_str(raw_json)?;
    let snapshot = ValidatedSnapshot::from_wire(wire);

    let mut ctx = BTreeMap::new();
    ctx.insert("targetingKey".to_owned(), Value::from("user-123"));
    ctx.insert("plan".to_owned(), Value::from("enterprise"));

    let outcome = snapshot.evaluate_bool("new-checkout", &ctx, "account-id")?;
    println!("new-checkout = {} ({:?})", outcome.value, outcome.reason);
    Ok(())
}
```

### 2. Server-Side Local Evaluation (Wait-Free, Zero Allocation)

Downloads `/definitions` once on startup, refreshes in the background, and serves synchronous reads over an immutable `ArcSwap` snapshot:

```rust
use std::time::Duration;
use cloudflare_flagship::{context, FlagshipClient, FlagshipServerConfig};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize)]
struct CheckoutConfig {
    max_retries: u32,
    banner: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = FlagshipServerConfig::builder("account-id", "app-id")
        .auth_token("read-token")
        .with_local_evaluation(Duration::from_secs(30))
        .build()?;

    let client = FlagshipClient::new_server(config).await?;
    let ctx = context!(
        targeting_key: "user-123",
        "plan" => "enterprise",
        "beta" => true,
    );

    let enabled = client.bool_value("new-checkout", false, &ctx);
    let cfg = client.object_details::<CheckoutConfig>(
        "checkout-config",
        CheckoutConfig::default(),
        &ctx,
    );
    println!("enabled={enabled}, max_retries={}", cfg.value.max_retries);

    client.shutdown().await;
    Ok(())
}
```

### 3. Server-Side Remote Evaluation + Optional Cache

```rust
use std::time::Duration;
use cloudflare_flagship::{context, FlagshipClient, FlagshipServerConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = FlagshipServerConfig::builder("account-id", "app-id")
        .auth_token("evaluate-token")
        .cache_ttl(Duration::from_secs(30))
        .cache_capacity(1_000)
        .build()?;

    let client = FlagshipClient::new_server(config).await?;
    let ctx = context!(targeting_key: "user-123", "country" => "US");

    let dark_mode = client.bool_value_async("dark-mode", false, &ctx).await;
    println!("dark-mode = {dark_mode}");

    client.shutdown().await;
    Ok(())
}
```

### 4. Client-Side Static Context + Real-Time SSE (`FlagshipStaticClient`)

```rust
use std::time::Duration;
use cloudflare_flagship::{
    EvaluationContext, FlagshipClientConfig, FlagshipStaticClient, ProviderEvent,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = FlagshipClientConfig::builder("account-id", "app-id")
        .auth_token("evaluate-token")
        .enable_sse(true)
        .refresh_interval(Some(Duration::from_secs(30)))
        .build()?;

    let client = FlagshipStaticClient::new(
        config,
        EvaluationContext::new()
            .with_targeting_key("user-123")
            .with("plan", "free"),
    )
    .await?;

    let sub = client.on(ProviderEvent::ConfigurationChanged, |event| {
        println!("flags updated: {:?}", event.flags_changed);
    });

    let enabled = client.bool_value("new-checkout", false);
    println!("new-checkout = {enabled}");

    client
        .set_context(
            EvaluationContext::new()
                .with_targeting_key("user-123")
                .with("plan", "enterprise"),
        )
        .await?;

    client.pause();
    client.resume();
    sub.unsubscribe();
    client.shutdown().await;
    Ok(())
}
```

### 5. Transport Customization, Timeouts, Hooks, and Direct OpenFeature v0.9.0

- **Explicit endpoint override:** `FlagshipServerConfig::builder_for_endpoint("https://proxy.example.com/evaluate")` or `FlagshipClientConfig::builder_for_endpoint("https://proxy.example.com/ofrep/bulk")` (in local server mode, also set `.account_id(...)` and use a path ending in `/evaluate` or `/definitions`).
- **Custom HTTP client:** prefer `.http_client_builder(reqwest::Client::builder().no_proxy()...)` so the SDK unconditionally enforces `reqwest::redirect::Policy::none()`, `connect_timeout`, and `User-Agent`. Proxy settings are owned by caller-supplied builders/clients (`allow_env_proxy` applies only to the default SDK-constructed client). To share an existing pool, use `.http_client(client)` with `redirect::Policy::none()`.
- **Timeouts & delegation:** `.request_timeout(...)` sets the per-attempt timeout (default `10s`) and `.total_timeout(...)` bounds overall elapsed time across retries (defaulting to cover all configured retry attempts plus backoff; set `.total_timeout(...)` explicitly for a strict wall-clock cap). In remote server mode, `.timeout_policy(TimeoutPolicy::Disabled)` delegates deadlines to an outer `tokio::time::timeout` or Tower layer (rejected in background polling modes so background tasks always stay bounded).
- **Zero-allocation callback hooks:** `LoggingHook::with_sink(|event| ...)` and `TelemetryHook::with_sink(|event| ...)` deliver borrowed, redacted events to `log`, `slog`, `metrics`, Prometheus, or custom exporters (or use `::new()` for `tracing`, and `.also_emit_tracing(true)` to run both).
- **Direct OpenFeature v0.9.0 runtime:** use `OpenFeature::new()` or `StaticOpenFeature::new()` directly for multi-domain routing, `set_provider_and_wait(...)`, transaction context propagation, and custom `Hook` implementations.

## Examples

Runnable examples live in [`examples/`](examples):

- [`examples/eval.rs`](examples/eval.rs) — synchronous, runtime-free local evaluation (`cargo run --example eval --no-default-features`)
- [`examples/local.rs`](examples/local.rs) — local wait-free evaluation with callback `LoggingHook`
- [`examples/server.rs`](examples/server.rs) — remote evaluation via `OpenFeature` v0.9.0 with caching and hooks
- [`examples/client_sse.rs`](examples/client_sse.rs) — static-context OFREP bulk evaluation with real-time SSE

## Development & Verification

Run from `sdks/rust/`:

```sh
cargo fmt --check
cargo check --locked --lib --no-default-features
cargo clippy --locked --lib --no-default-features -- -D warnings
cargo test --locked --no-default-features
cargo clippy --locked --lib -- -D warnings
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
RUSTDOCFLAGS='-D warnings' cargo test --locked --doc --all-features
RUSTDOCFLAGS='-D warnings' cargo doc --locked --no-deps --no-default-features
RUSTDOCFLAGS='-D warnings' cargo doc --locked --no-deps --all-features
cargo package --locked --no-default-features
cargo package --locked
cargo publish --dry-run --locked
```

## License

[Apache-2.0](LICENSE)
