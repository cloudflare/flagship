---
name: flagship-rust-migrate-v08
description: >-
  Migrate a Rust application from cloudflare-flagship 0.7.x (open-feature 0.3
  wrapper) to 0.8.0+ (built-in OpenFeature v0.9.0 runtime, wait-free local
  evaluation, client-side OFREP + SSE, and optional runtime-free eval core).
  Use when upgrading cloudflare-flagship in Cargo.toml, replacing
  FlagshipClientOptions or open-feature 0.3 calls, migrating LoggingHook /
  TelemetryHook callbacks, or fixing breaking changes after upgrading
  cloudflare-flagship.
metadata:
  author: cloudflare-eti
  version: "1.1"
---

# Migrate `cloudflare-flagship` from `0.7.x` to `0.8.0+`

Guide a developer or execute an end-to-end migration of a Rust codebase from `cloudflare-flagship` `0.7.x` (which wrapped `open-feature` `0.3`) to `0.8.0+` (which ships a built-in OpenFeature v0.9.0 runtime, wait-free local evaluation, client-side OFREP + SSE, and an optional runtime-free evaluator core).

Load [`references/api-mapping.md`](references/api-mapping.md) when you need exact symbol-by-symbol mappings.

## Prerequisites

- Rust **1.88+** (Edition 2024).
- Confirm the project currently uses `cloudflare-flagship` `0.7.x` (check `Cargo.toml` and `Cargo.lock`).

## Workflow

### 1. Audit the codebase first (infer before asking)

Search the repository before asking questions or editing files so you capture every integration point and avoid asking things the codebase already answers:

```sh
rg -n "cloudflare_flagship|open_feature|FlagshipClientOptions|FlagshipServerProvider|FlagshipClient|LoggingHook|TelemetryHook|initialize_provider|shutdown_provider|disable_timeout|FLAGSHIP_DEFAULT_BASE_URL"
```

Inspect `Cargo.toml` and call sites to note:

1. Current `cloudflare-flagship` feature flags (`rustls`, `native-tls`, `rustls-no-provider`) and whether `open-feature` is used by any other provider in the workspace.
2. Whether the crate uses Tokio / async or is synchronous / custom-runtime.
3. Current evaluation style:
   - Server local (`local_evaluation(true)`)
   - Server remote (`cache_ttl` / `cache_max_entries` or uncached `/evaluate`)
   - Direct `FlagshipClient::new(options).evaluate(...)`
   - OpenFeature global singleton (`open_feature::OpenFeature::singleton().await`), multiple domains, or custom providers
4. Custom transport / auth (`endpoint`, `base_url`, `http_client`, `header_factory`, `static_headers`, `disable_timeout`, `retries`, `retry_delay`) and hooks (`LoggingHook`, `TelemetryHook`).

### 2. Ask targeted scoping questions before editing

Do **not** blindly enable default features or assume server-remote mode. Before modifying `Cargo.toml` or rewriting code, summarize what Step 1 found and ask **only the unanswered questions** from this checklist in one concise prompt:

1. **Server-side vs. client-side:**
   - Is this a **server-side** multi-user service (evaluating per-request contexts), or a **client-side** single-user/session app (CLI, desktop, mobile, edge agent) that should migrate to `FlagshipStaticClient` with OFREP bulk evaluation and optional real-time SSE?
2. **Async (SDK-managed HTTP) vs. pure sync (runtime-free evaluator):**
   - Should the SDK fetch/poll Flagship over HTTP on Tokio (requires `client` feature), or does the app fetch `/definitions` itself / run without Tokio and only want the pure synchronous evaluator (`default-features = false` — strictly `serde`, `serde_json`, and `ryu-js`, zero Tokio/Reqwest/TLS)?
   - If server-side on Tokio: should evaluations use **wait-free synchronous local reads** (`with_local_evaluation`, `client.bool_value(...)`) or **async remote `/evaluate` calls** (`client.bool_value_async(...).await`, optionally cached)?
3. **Minimal TLS / Cargo feature profile** _(ask only when networked `client` is needed and not already fixed in `Cargo.toml`)_:
   - Standard HTTPS with `rustls` _(default: `["client", "rustls"]`)_
   - Platform TLS (`default-features = false, features = ["native-tls"]`)
   - Custom `rustls::crypto::CryptoProvider` (`default-features = false, features = ["rustls-no-provider"]`)
   - HTTP-only / local proxy / loopback with no TLS (`default-features = false, features = ["client"]`)
4. **Facade vs. direct OpenFeature v0.9.0 runtime** _(ask only if `0.7.x` used `open_feature::OpenFeature`)_:
   - Do you need multi-domain routing, provider hot-swapping, custom `Provider` implementations, or transaction context (`OpenFeature::new()` / `StaticOpenFeature::new()`), or is the simpler high-level facade (`FlagshipClient` / `FlagshipStaticClient`) sufficient?
5. **Conditional follow-ups** _(ask only if Step 1 detected them)_:
   - **Hooks / telemetry:** Use built-in `tracing` (`LoggingHook::new()` / `TelemetryHook::new()`), custom callback sinks (`with_sink` for `log`/`slog`/`metrics`/Prometheus), or drop hooks? If using `TelemetryHook`, should resolved flag values be emitted (`.with_emit_value(true)`)?
   - **Proxy / custom HTTP / timeouts:** Does this app rely on ambient `HTTP(S)_PROXY` env vars (needs `.allow_env_proxy(true)` or custom `.http_client_builder(...)`), a shared `reqwest::Client`, or outer Tokio/Tower timeouts (`.timeout_policy(TimeoutPolicy::Disabled)`)?
   - **`open-feature` 0.3:** Confirm whether `open-feature` can be removed from `Cargo.toml` (no other non-Flagship provider uses it).
   - **Disabled flags:** Confirm whether any callers or tests expect `0.7.x`'s old behavior of returning the server's variation value for disabled flags (in `0.8.0+`, disabled flags always return the caller's code default with `EvaluationReason::Disabled` and `variant: None`).

#### Path & Minimal Feature Decision Matrix

Enable **only** the minimal Cargo features required by the chosen path:

| Path                                 | When to choose                                                  | Minimal `Cargo.toml` entry                                                    | Primary API                                                                                                     |
| ------------------------------------ | --------------------------------------------------------------- | ----------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------- |
| **A. Pure sync evaluator**           | Sync / FFI / custom transport / no Tokio                        | `cloudflare-flagship = { version = "0.8.0-alpha", default-features = false }` | `cloudflare_flagship::eval::{WireDefinitions, ValidatedSnapshot}`                                               |
| **B1. Server local (sync hot path)** | Multi-user Tokio service, lowest latency                        | `cloudflare-flagship = "0.8.0-alpha"` _(or minimal TLS feature below)_        | `FlagshipClient::new_server(cfg.with_local_evaluation(...))` → `client.bool_value(...)`                         |
| **B2. Server remote (async)**        | Multi-user Tokio service, remote `/evaluate` (+ optional cache) | `cloudflare-flagship = "0.8.0-alpha"` _(or minimal TLS feature below)_        | `FlagshipClient::new_server(cfg)` → `client.bool_value_async(...).await`                                        |
| **C. Client static + SSE**           | Single active user/session, OFREP bulk + live updates           | `cloudflare-flagship = "0.8.0-alpha"` _(or minimal TLS feature below)_        | `FlagshipStaticClient::new(cfg, initial_ctx)` → `client.bool_value(...)`, `set_context()`, `pause()`/`resume()` |
| **D. Direct OpenFeature v0.9.0**     | Multi-domain, provider swapping, or custom `Provider`s          | `cloudflare-flagship = "0.8.0-alpha"` _(or minimal TLS feature below)_        | `OpenFeature::new()` or `StaticOpenFeature::new()` + `FlagshipServerProvider` / `FlagshipClientProvider`        |

**Minimal TLS feature override for Paths B–D** (never enable unused TLS backends; replace `"0.8.0-alpha"` with `"0.8"` once stable `0.8.0` is published):

- **Rustls (default):** `cloudflare-flagship = "0.8.0-alpha"` (`default = ["client", "rustls"]`)
- **Platform native TLS:** `cloudflare-flagship = { version = "0.8.0-alpha", default-features = false, features = ["native-tls"] }`
- **Custom rustls `CryptoProvider`:** `cloudflare-flagship = { version = "0.8.0-alpha", default-features = false, features = ["rustls-no-provider"] }`
- **No TLS (HTTP-only / internal loopback):** `cloudflare-flagship = { version = "0.8.0-alpha", default-features = false, features = ["client"] }`

Note: `rustls`, `native-tls`, and `rustls-no-provider` each imply `client`, so do not add redundant feature flags.

### 3. Update `Cargo.toml` dependencies and features

1. Set `cloudflare-flagship` using the **exact minimal feature profile** from the Decision Matrix above.
2. **Remove `open-feature` `0.3`** from `Cargo.toml` unless confirmed to be used by another provider in the crate.
3. For **Path A (Pure sync evaluator)**, also remove `tokio` / `reqwest` if Flagship was the only reason they were in `Cargo.toml`.

### 4. Migrate code according to the chosen path

#### Path A: Pure runtime-free evaluator (`default-features = false`)

Skip Steps 5–6 (no HTTP transport or OpenFeature hooks) and evaluate parsed `/definitions` payloads directly with zero async runtime:

```rust
use std::collections::BTreeMap;
use cloudflare_flagship::eval::{ValidatedSnapshot, Value, WireDefinitions};

let wire: WireDefinitions = serde_json::from_str(definitions_json)?;
let snapshot = ValidatedSnapshot::from_wire(wire);

let mut ctx = BTreeMap::new();
ctx.insert("targetingKey".to_owned(), Value::from("user-123"));
ctx.insert("plan".to_owned(), Value::from("enterprise"));

let outcome = snapshot.evaluate_bool("new-checkout", &ctx, "account-id")?;
```

#### Paths B & D (Server): Migrate configuration (`FlagshipClientOptions` + `FlagshipServerProviderBuilder` → `FlagshipServerConfig`)

In `0.7.x`, options were split across `FlagshipClientOptions::builder()` and `FlagshipServerProvider::builder(opts)`. In `0.8.0+`, **all options live on `FlagshipServerConfig::builder(account_id, app_id)`** (or `FlagshipServerConfig::builder_for_endpoint(url)`).

**Before (`0.7.x`):**

```rust
use std::time::Duration;
use cloudflare_flagship::{FlagshipClientOptions, FlagshipServerProvider};

let opts = FlagshipClientOptions::builder()
    .account_id(account_id)
    .app_id(app_id)
    .auth_token(token)
    .timeout(Duration::from_secs(5))
    .retries(3)
    .retry_delay(Duration::from_millis(200))
    .build()?;

let provider = FlagshipServerProvider::builder(opts)
    .local_evaluation(true)
    .refresh_interval(Duration::from_secs(30))
    .build()?;
provider.initialize_provider().await?;
```

**After (`0.8.0+` — Path B1 server local facade):**

```rust
use std::time::Duration;
use cloudflare_flagship::{FlagshipClient, FlagshipServerConfig, RetryPolicy};

let config = FlagshipServerConfig::builder(account_id, app_id)
    .auth_token(token)
    .request_timeout(Duration::from_secs(5))
    .retry_policy(RetryPolicy::new(
        3,
        Duration::from_millis(200),
        Duration::from_secs(5),
        0.2,
    ))
    .with_local_evaluation(Duration::from_secs(30))
    .build()?;

// Initializes /definitions and starts background polling automatically.
let client = FlagshipClient::new_server(config).await?;
// ...
client.shutdown().await; // also drop-safe if omitted
```

Key option changes to check carefully:

- **Explicit endpoint override:** replace `FlagshipClientOptions::builder().endpoint(url)` with `FlagshipServerConfig::builder_for_endpoint(url)`. In local mode, also call `.account_id(...)` and ensure the URL path ends in `/evaluate` or `/definitions`. Do not combine `.endpoint(...)` with `.base_url(...)`.
- **Static headers:** replace `.static_headers(header_map)` with per-header `.static_header(name, value)` calls.
- **Dynamic header factory (`HeaderFactory`) is now synchronous:** in `0.7.x`, `header_factory` took an async closure; in `0.8.0+`, `HeaderFactory` is `Arc<dyn Fn() -> Result<HeaderMap, String> + Send + Sync>`. Read cached/rotated tokens from an `ArcSwap` or `RwLock` inside the closure instead of awaiting I/O there.
- **Custom HTTP client:** prefer `.http_client_builder(reqwest::Client::builder().no_proxy()...)` over `.http_client(client)` so the SDK unconditionally applies `reqwest::redirect::Policy::none()`, `connect_timeout`, and `User-Agent`. If reusing an existing `reqwest::Client` via `.http_client(client)`, configure `reqwest::redirect::Policy::none()` on it; proxy settings are owned by caller-supplied builders/clients (`allow_env_proxy` only affects the default SDK-constructed client).
- **Disabled timeouts:** replace `.disable_timeout()` with `.timeout_policy(TimeoutPolicy::Disabled)` (remote server mode only; always wrap calls in an outer `tokio::time::timeout` or Tower timeout).
- **Cache sizing:** `.cache_max_entries(n)` → `.cache_capacity(n)`.

#### Path C (Client-side static context + OFREP + SSE)

```rust
use std::time::Duration;
use cloudflare_flagship::{
    EvaluationContext, FlagshipClientConfig, FlagshipStaticClient, ProviderEvent,
};

let config = FlagshipClientConfig::builder(account_id, app_id)
    .auth_token(token)
    .enable_sse(true)
    .refresh_interval(Some(Duration::from_secs(30)))
    .build()?;

let client = FlagshipStaticClient::new(
    config,
    EvaluationContext::new().with_targeting_key("user-123"),
)
.await?;

let sub = client.on(ProviderEvent::ConfigurationChanged, |ev| {
    tracing::info!(changed = ?ev.flags_changed, "flags updated");
});
let enabled = client.bool_value("new-checkout", false);
// Later: client.set_context(next_ctx).await?; client.pause(); client.resume();
sub.unsubscribe();
client.shutdown().await;
```

### 5. Migrate evaluation calls, context, and OpenFeature lifecycle _(Paths B–D)_

1. **Evaluation context:** replace `open_feature::EvaluationContext` with `cloudflare_flagship::EvaluationContext` or the `context!` macro:

   ```rust
   // Before (0.7.x)
   let ctx = open_feature::EvaluationContext::default()
       .with_targeting_key("user-123")
       .with_custom_field("plan", "enterprise");

   // After (0.8.0+)
   let ctx = cloudflare_flagship::context!(
       targeting_key: "user-123",
       "plan" => "enterprise",
   );
   // or: EvaluationContext::new().with_targeting_key("user-123").with("plan", "enterprise")
   ```

2. **Typed evaluation calls always take a caller default:**
   - **Local server mode (wait-free, synchronous):** `client.bool_value("flag", false, &ctx)`, `client.int_value("flag", 0, &ctx)`, `client.float_value("flag", 0.0, &ctx)`, `client.string_value("flag", "default", &ctx)`, `client.object_details::<MyType>("flag", MyType::default(), &ctx)`.
   - **Remote server mode (async):** `client.bool_value_async("flag", false, &ctx).await`, `client.bool_details_async("flag", false, &ctx).await`, `client.object_details_async::<MyType>("flag", MyType::default(), &ctx).await`, etc.
   - **Direct `0.7.x` `FlagshipClient::evaluate("flag", &ctx).await?`:** migrate to `FlagshipClient::new_server(config).await?` and call the typed `*_details_async` / `*_value_async` method (or `value_details_async("flag", Value::Null, &ctx).await` if you need dynamic `Value`).
   - **Client static mode (`FlagshipStaticClient`):** no per-call context argument — `client.bool_value("flag", false)`, `client.object_details::<MyType>("flag", MyType::default())`, etc.
3. **OpenFeature API instance _(Path D)_:** replace `open_feature::OpenFeature::singleton().await` with `let api = cloudflare_flagship::OpenFeature::new();`, bind providers with `api.set_provider_and_wait(Arc::new(FlagshipServerProvider::new(config)?)).await?`, and clean up with `api.shutdown().await`. Store `api` (or `client = api.named_client("...")`, cheaply `Clone`-able and `Send + Sync + 'static`) in application state instead of relying on a process global.

### 6. Migrate `LoggingHook` and `TelemetryHook` _(Paths B–D)_

In `0.8.0+`, `LoggingHook::new()` and `TelemetryHook::new()` emit structured `tracing` events by default, while custom callbacks use `with_sink(...)` and receive **borrowed** events (`&LoggingEvent<'_>` / `&TelemetryEvent<'_>`) with zero heap allocations.

**Before (`0.7.x`):**

```rust
let logging = LoggingHook::new(|ev: LoggingEvent| {
    tracing::info!(flag = %ev.flag_key, kind = ?ev.kind);
});
let telemetry = TelemetryHook::new(|ev: TelemetryEvent| {
    record_metric(&ev.flag_key, ev.variant.as_deref());
});
```

**After (`0.8.0+`):**

```rust
use std::sync::Arc;
use cloudflare_flagship::{LoggingHook, TelemetryHook};

// Option A: Built-in structured tracing (no callback needed)
let logging = Arc::new(LoggingHook::new());
let telemetry = Arc::new(TelemetryHook::new());

// Option B: Custom sink (zero-allocation borrowed event)
let logging = Arc::new(LoggingHook::with_sink(|ev| {
    eprintln!("{:?} flag={} err={}", ev.kind, ev.flag_key, ev.is_error);
}));
let telemetry = Arc::new(TelemetryHook::with_sink(|ev| {
    record_metric(ev.flag_key, ev.variant, ev.reason);
}));
```

Important hook behavioral changes:

- `TelemetryEvent` **no longer carries `evaluation_context` or `timestamp`** (PII protection). `event.context_id` comes strictly from flag-configured `"contextId"` metadata, never caller context or `targetingKey`.
- Resolved flag values in `TelemetryHook` are **opt-in**: call `.with_emit_value(true)` if your sink needs `event.value_json`.
- Pass hooks as `Arc<dyn Hook>` (`.hook(Arc::new(...))`). Add `.also_emit_tracing(true)` if you want both a custom sink and `tracing` output.

### 7. Audit breaking behavioral changes

Check existing application logic and tests for these intentional improvements:

1. **Disabled flags now return the caller's code default:** in `0.7.x`, `open-feature` 0.3 lacked default values so disabled flags resolved to the server's served value. In `0.8.0+`, disabled flags **always** return the caller's default with `EvaluationReason::Disabled`, `variant: None`, and `error_code: None` (before type-checking). Update any test or caller that expected a disabled flag's variation value to be returned.
2. **HTTP redirects are blocked (`Policy::none()`):** if an old custom endpoint returned `301`/`302`/`307`/`308`, point `.endpoint(...)` or `.base_url(...)` at the final destination URL instead.
3. **Default client ignores ambient `HTTP(S)_PROXY`:** if the app relies on environment proxy variables with the default SDK client, explicitly opt in with `.allow_env_proxy(true)` (or configure `.proxy(...)` on `.http_client_builder(...)`).
4. **Auth failure grace period:** post-init `401`/`403` responses follow `AuthFailurePolicy::Grace` (3 consecutive failures AND 120s active elapsed time) before escalating to `Fatal`. Customize via `.auth_failure_policy(...)` if immediate fatal escalation is desired.
5. **No `open-feature` 0.3 re-export:** `cloudflare_flagship::open_feature` and `cloudflare_flagship::serde_json` root re-exports were replaced by `cloudflare_flagship::openfeature`, `cloudflare_flagship::eval` (`flagship_eval`), `cloudflare_flagship::http`, `cloudflare_flagship::reqwest`, and `cloudflare_flagship::url`.

### 8. Verify the migration and minimal dependency tree

Run the target project's full validation suite:

```sh
cargo check --all-targets
cargo clippy --all-targets -- -D warnings
cargo test
```

Confirm specifically:

- `Cargo.toml` enables **only** the minimal features needed for the chosen path (no unnecessary TLS backend or `client` feature when Path A was chosen).
- No remaining `open_feature::` imports (unless intentionally kept for another provider).
- No manual `initialize_provider()` / `shutdown_provider()` calls left behind; networked clients/APIs shut down via `.shutdown().await`.
- Tests covering disabled flags expect the caller's code default with `EvaluationReason::Disabled` and `variant: None`.
- For **Path A** (`default-features = false`), run `cargo tree -p cloudflare-flagship --edges normal,build` and confirm its only direct dependencies are `ryu-js`, `serde`, and `serde_json` (zero `tokio`, `reqwest`, `hyper`, or TLS crates).
