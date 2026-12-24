#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
//! Cloudflare Flagship SDK and OpenFeature v0.9.0 implementation for Rust.
//!
//! `cloudflare-flagship` evaluates Cloudflare Flagship feature flags across
//! server-side backends, client-side / edge applications, and runtime-free
//! embedded environments (`#![forbid(unsafe_code)]`).
//!
//! - The pure, runtime-free [`eval`] engine is **always available** and depends
//!   only on `serde`, `serde_json`, and `ryu-js` (compile with
//!   `default-features = false` for zero async runtime or HTTP dependencies).
//! - The networked SDK and OpenFeature v0.9.0 runtime live behind the
//!   default-enabled `client` feature (paired with `rustls` by default).
#![cfg_attr(
    feature = "client",
    doc = r#"
# Choosing an Integration Mode

| Use case | Entry point | Evaluation path |
| --- | --- | --- |
| **Server — Local Evaluation** *(recommended for low-latency backends)* | [`FlagshipClient::new_server`] with [`FlagshipServerConfigBuilder::with_local_evaluation`] | Background `/definitions` polling + wait-free synchronous reads (zero-allocation on `bool_value`, `int_value`, `float_value`; owned deserialization for `string_value`, `object_details<T>`) |
| **Server — Remote Evaluation** | [`FlagshipClient::new_server`] (default [`ServerEvaluationMode::Remote`]) | Per-request HTTP `/evaluate` calls with optional LRU+TTL caching (`*_value_async`, `*_details_async`) |
| **Client-Side / Static Context + SSE** | [`FlagshipStaticClient::new`] with [`FlagshipClientConfig`] | OFREP bulk evaluation (`POST /ofrep/v1/evaluate/flags`) + real-time SSE configuration streams, `set_context`, and `pause`/`resume` |
| **Direct OpenFeature v0.9.0 Runtime** | [`OpenFeature`] / [`StaticOpenFeature`] | Multi-domain routing, provider hot-swapping (`set_provider_and_wait`), transaction context propagation, and custom hooks |
| **Embedded / No-Runtime Evaluator** | [`eval`] (`default-features = false`) | Pure `serde` + `serde_json` + `ryu-js` local evaluation engine with zero async or HTTP dependencies |

# Quickstarts

## 1. Server-Side Local Evaluation (Wait-Free, Zero Allocation)

```no_run
use std::time::Duration;
use cloudflare_flagship::{
    context, FlagshipClient, FlagshipServerConfig,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize)]
struct CheckoutConfig {
    max_retries: u32,
    banner: String,
}

# #[tokio::main]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
let config = FlagshipServerConfig::builder("account-id", "app-id")
    .auth_token("api-token")
    .with_local_evaluation(Duration::from_secs(30))
    .build()?;

// Downloads initial /definitions and starts background polling.
let client = FlagshipClient::new_server(config).await?;

// Evaluate per-request without blocking or allocating on the hot path.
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

// Gracefully cancels background tasks (also drop-safe if omitted).
client.shutdown().await;
# Ok(())
# }
```

## 2. Client-Side Static Context with Real-Time SSE

```no_run
use std::time::Duration;
use cloudflare_flagship::{
    EvaluationContext, FlagshipClientConfig, FlagshipStaticClient, ProviderEvent,
};

# #[tokio::main]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
let config = FlagshipClientConfig::builder("account-id", "app-id")
    .auth_token("api-token")
    .enable_sse(true)
    .refresh_interval(Some(Duration::from_secs(30)))
    .build()?;

let initial_ctx = EvaluationContext::new()
    .with_targeting_key("user-123")
    .with("plan", "free");

// Performs initial OFREP bulk fetch and opens the SSE notification stream.
let client = FlagshipStaticClient::new(config, initial_ctx).await?;

// React to live flag updates pushed over SSE.
let sub = client.on(ProviderEvent::ConfigurationChanged, |event| {
    println!("flags changed: {:?}", event.flags_changed);
});

// Wait-free read from the latest reconciled snapshot.
let enabled = client.bool_value("new-checkout", false);
println!("new-checkout = {enabled}");

// Reconcile when the active user's attributes change.
client
    .set_context(
        EvaluationContext::new()
            .with_targeting_key("user-123")
            .with("plan", "enterprise"),
    )
    .await?;

// Pause background traffic while backgrounded; resume when foregrounded.
client.pause();
client.resume();

sub.unsubscribe();
client.shutdown().await;
# Ok(())
# }
```

## 3. Custom Endpoint, Custom `reqwest::ClientBuilder`, and Timeout Policy

Services running behind a custom Cloudflare Worker proxy, corporate root CA,
mTLS, or outer Tower/Tonic request deadlines can customize the transport:

```no_run
use std::time::Duration;
use cloudflare_flagship::{
    reqwest, FlagshipClient, FlagshipServerConfig, TimeoutPolicy,
};

# #[tokio::main]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
// Prefer `http_client_builder` so the SDK unconditionally applies
// `reqwest::redirect::Policy::none()`, `connect_timeout`, and `User-Agent`.
// Call `.no_proxy()` on the builder unless you want ambient `HTTP(S)_PROXY`
// or an explicit `.proxy(...)` to be used.
let http_builder = reqwest::Client::builder()
    .no_proxy()
    .pool_idle_timeout(Duration::from_secs(60));

let config = FlagshipServerConfig::builder_for_endpoint(
    "https://flags.example.com/custom/evaluate",
)
.auth_token("api-token")
.http_client_builder(http_builder)
.timeout_policy(TimeoutPolicy::Disabled) // delegate deadlines to caller
.build()?;

let client = FlagshipClient::new_server(config).await?;
// Always wrap remote calls in an outer deadline when `TimeoutPolicy::Disabled` is used.
let on = tokio::time::timeout(
    Duration::from_secs(2),
    client.bool_value_async("dark-mode", false, &Default::default()),
)
.await
.unwrap_or(false);
println!("dark-mode = {on}");
client.shutdown().await;
# Ok(())
# }
```

## 4. Structured Hooks (`tracing` or Callback Sinks)

[`LoggingHook`] and [`TelemetryHook`] emit structured [`tracing`] events by
default, or accept a callback via `with_sink(...)` for `log`, `slog`,
`metrics`, Prometheus, or custom OpenTelemetry pipelines — while keeping
caller evaluation context and `targetingKey` redacted:

```
use std::sync::Arc;
use cloudflare_flagship::{LoggingHook, TelemetryHook};

let telemetry = Arc::new(TelemetryHook::with_sink(|event| {
    // `event.context_id` comes ONLY from flag-configured `"contextId"` metadata,
    // never from caller context or `targetingKey`.
    let _ = (&event.flag_key, &event.reason, &event.variant);
}));

let logging = Arc::new(LoggingHook::with_sink(|event| {
    let _ = (&event.kind, &event.flag_key, event.is_error);
}));
```

## 5. Direct OpenFeature v0.9.0 Multi-Domain API

```no_run
use std::sync::Arc;
use std::time::Duration;
use cloudflare_flagship::{
    context, FlagshipServerConfig, FlagshipServerProvider, OpenFeature,
};

# #[tokio::main]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
let api = OpenFeature::new();
let provider = Arc::new(FlagshipServerProvider::new(
    FlagshipServerConfig::builder("account-id", "app-id")
        .auth_token("api-token")
        .with_local_evaluation(Duration::from_secs(30))
        .build()?,
)?);

api.set_provider_and_wait(provider).await?;
let client = api.named_client("checkout");
let ctx = context!(targeting_key: "user-123");
let _ = client.bool_value("dark-mode", false, &ctx);
api.shutdown().await;
# Ok(())
# }
```

# Thread Safety & Performance

- Every client, provider, snapshot, subscription, and configuration type is
  `Send + Sync + 'static`, and every async method returns a `Send` future.
- [`FlagshipClient`] and [`FlagshipStaticClient`] are cheaply `Clone`-able
  (`Arc`-backed) and designed to be shared across Tokio worker threads.
- Local server reads and client-side static reads use wait-free
  `arc_swap::ArcSwap` snapshot loads — zero mutexes, zero `.await`, and zero
  heap allocations on primitive evaluations.

# Security & Reliability Defaults

- **Disabled flags**: always return the caller's code default with
  [`EvaluationReason::Disabled`], `variant: None`, and `error_code: None`
  before type-checking, preserving `flag_metadata` and running `after`/`finally`
  hooks.
- **No HTTP redirects**: built-in HTTP clients disable redirects unconditionally
  so `Authorization` headers and single-use SSE `?ticket=` parameters can never
  leak cross-origin.
- **No ambient proxy interception (default client)**: default SDK-constructed
  HTTP clients ignore `HTTP(S)_PROXY` environment variables unless explicitly
  opted in via `allow_env_proxy(true)`. When supplying a custom
  `http_client_builder` or `http_client`, configure `.no_proxy()` or explicit
  `.proxy(...)` directly on your `reqwest::ClientBuilder`.
- **Redacted diagnostics**: API tokens (`Secret`), SSE tickets, and URLs are
  redacted in `Debug`, `Display`, and error strings.
- **Auth grace period**: post-initialization HTTP `401`/`403` responses follow
  [`AuthFailurePolicy`] (defaulting to 3 consecutive failures AND 120 seconds
  of active elapsed time) so transient token rotation hiccups never flap a
  healthy fleet.
- **Identity-safe context switches**: [`FlagshipStaticClient::set_context`]
  follows [`ReconcileSnapshotPolicy`] (defaulting to
  `ClearOnIdentityChange` on `targetingKey`) so a newly logged-in user never
  reads the previous user's cached flag values.
"#
)]
#![cfg_attr(
    not(feature = "client"),
    doc = r"
# Evaluator-Only Build (`default-features = false`)

This build includes only the pure [`eval`] engine (`serde` + `serde_json`), with
zero async runtime or HTTP dependencies. Enable the `client` feature (and a TLS
feature such as `rustls` or `native-tls`) for `FlagshipClient`,
`FlagshipStaticClient`, OpenFeature v0.9.0, polling, OFREP, and SSE.
"
)]
//! # Feature Flags
//!
//! | Feature | Default | Description |
//! | --- | --- | --- |
//! | `client` | **Yes** | Networked SDK, OpenFeature v0.9.0 runtime, background polling, OFREP, and SSE (`tokio`, `reqwest`, `arc-swap`, `tracing`, `http`, `url`). |
//! | `rustls` | **Yes** | Enables `client` with HTTPS transport using `reqwest`'s `rustls` backend (`reqwest/rustls`). |
//! | `native-tls` | No | Enables `client` with HTTPS transport using the platform native TLS backend (`reqwest/native-tls`). |
//! | `rustls-no-provider` | No | Enables `client` with `rustls` (`reqwest/rustls-no-provider`) without installing a default crypto provider. Callers must install a `rustls::crypto::CryptoProvider` before making HTTPS requests. |
//!
//! - `default-features = false`: pure runtime-free [`eval`] engine only
//!   (`serde`, `serde_json`, and `ryu-js` — zero Tokio or HTTP dependencies).
//! - `default-features = false, features = ["client"]`: full SDK without a TLS
//!   backend (useful for local, in-memory, or HTTP loopback testing; HTTPS
//!   requests fail at runtime unless a TLS feature is also enabled).
//!
//! # Changelog & Migration from 0.7.x
//!
//! See the embedded [`changelog`] module for the full release notes and a
//! side-by-side migration guide from `cloudflare-flagship` `0.7.x` to `0.8.0`
//! (alpha successor release).

pub mod changelog {
    #![doc = include_str!("../RELEASE_NOTES.md")]
}

pub mod eval;

#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub mod client;
#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub mod hooks;
#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub mod openfeature;
#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub mod providers;

#[cfg(feature = "client")]
#[allow(dead_code, unused_imports)]
pub(crate) mod cache;

#[cfg(feature = "client")]
#[allow(dead_code, unused_imports)]
pub(crate) mod proto;

#[cfg(feature = "client")]
#[allow(dead_code, unused_imports)]
pub(crate) mod runtime;

// Crate and module re-exports to prevent downstream dependency-version mismatches.
pub use eval as flagship_eval;
pub use eval::Value;

#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub use http;
#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub use reqwest;
#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub use url;

#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub use http::{HeaderMap, HeaderName, HeaderValue};
#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub use url::Url;

// High-level facades and errors.
#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub use client::{FlagshipClient, FlagshipError, FlagshipStaticClient};

// Built-in hooks and callback event types.
#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub use hooks::{
    LoggingEvent, LoggingEventKind, LoggingHook, TelemetryEvent, TelemetryEventKind, TelemetryHook,
};

// OpenFeature v0.9.0 runtime surface.
#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub use openfeature::{
    DynamicClient, EvaluationContext, EvaluationDetails, EvaluationError, EvaluationErrorCode,
    EvaluationOptions, EvaluationReason, EventDetails, EventStream, FlagMetadata,
    FlagMetadataValue, FlagType, Hook, HookContext, HookHints, OpenFeature, ProviderEvent,
    ProviderKind, ProviderStatus, StaticClient, StaticOpenFeature, Subscription,
};

// Provider configuration, policies, identifiers, and types.
#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub use proto::{
    AccountId, ApiPathStyle, AppId, AuthFailurePolicy, ConfigVersion, DEFAULT_BASE_URL,
    DEFAULT_CLIENT_POLL_INTERVAL, MAX_DEFINITIONS_BODY_BYTES, MAX_RESPONSE_BODY_BYTES, RetryPolicy,
    Secret, ValidationError,
};
#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub use providers::{
    CLIENT_PROVIDER_NAME, ClientConfigError, DEFAULT_CACHE_CAPACITY, DEFAULT_CONNECT_TIMEOUT,
    DEFAULT_POLL_INTERVAL, DEFAULT_REQUEST_TIMEOUT, DEFAULT_SSE_INACTIVITY_TIMEOUT,
    FlagshipClientConfig, FlagshipClientConfigBuilder, FlagshipClientProvider,
    FlagshipServerConfig, FlagshipServerConfigBuilder, FlagshipServerProvider, HeaderFactory,
    ReconcileSnapshotPolicy, SERVER_PROVIDER_NAME, ServerConfigError, ServerEvaluationMode,
    TimeoutPolicy,
};

/// In-process test helpers for deterministic zero-socket provider testing.
#[cfg(all(test, feature = "client"))]
pub(crate) mod test_support {
    pub use crate::providers::transport::{MockHttpBackend, MockSseResponse};
}

#[cfg(all(test, feature = "client"))]
extern crate self as cloudflare_flagship;

#[cfg(all(test, feature = "client"))]
#[path = "../tests"]
mod internal_tests {
    #[cfg(not(all(
        feature = "rustls-no-provider",
        not(any(feature = "rustls", feature = "native-tls"))
    )))]
    mod api_surface;
    #[cfg(not(all(
        feature = "rustls-no-provider",
        not(any(feature = "rustls", feature = "native-tls"))
    )))]
    mod cancellation_harness;
    mod client_model_proptest;
    #[cfg(not(all(
        feature = "rustls-no-provider",
        not(any(feature = "rustls", feature = "native-tls"))
    )))]
    mod client_provider;
    mod openfeature_spec;
    mod proptest_proto;
    mod proto_and_cache;
    #[cfg(not(all(
        feature = "rustls-no-provider",
        not(any(feature = "rustls", feature = "native-tls"))
    )))]
    mod server_provider;
    #[cfg(not(all(
        feature = "rustls-no-provider",
        not(any(feature = "rustls", feature = "native-tls"))
    )))]
    mod soak_and_lifecycle;
    mod state_method_matrix;
    mod tla_conformance;
    #[cfg(not(all(
        feature = "rustls-no-provider",
        not(any(feature = "rustls", feature = "native-tls"))
    )))]
    mod ts_parity_matrix;
    mod wire_contract_ts;
}
