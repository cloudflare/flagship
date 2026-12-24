# Changelog & Migration Guide

This page tracks notable changes to the `cloudflare-flagship` Rust crate, including the **0.8.0 (alpha successor)** redesign replacing the `0.7.x` `open-feature` 0.3 wrapper.

---

## Unreleased — 0.8.0 (Alpha Successor)

A ground-up successor to `cloudflare-flagship` 0.7.x built with `#![forbid(unsafe_code)]`, a complete built-in **OpenFeature v0.9.0** runtime, wait-free local evaluation, client-side OFREP bulk evaluation with real-time SSE, and formal concurrency verification.

### Highlights

- **Built-in OpenFeature v0.9.0 runtime (`OpenFeature` & `StaticOpenFeature`)**
  - Replaces the external `open-feature` 0.3 dependency with a full v0.9.0 implementation supporting dynamic and static-context evaluation, multi-domain provider routing, provider hot-swapping (`set_provider_and_wait`), transaction context propagation, sticky provider lifecycle events (`Ready`, `Stale`, `Error`, `ConfigurationChanged`, `Reconciling`, `ContextChanged`), and full hook lifecycles (`before`, `after`, `error`, `finally`) with per-hook isolated `HookData`.
  - Typed evaluations always accept a caller default and never fail open on disabled flags: disabled flags return the caller default with `EvaluationReason::Disabled`, `variant: None`, and `error_code: None` before type-checking, while preserving `flag_metadata` and running `after`/`finally` hooks.
- **Wait-free, zero-allocation local evaluation (`eval` + `FlagshipServerProvider`)**
  - Pure, runtime-free local evaluation engine (`cloudflare_flagship::eval`) is the unconditional core of the crate (`serde`, `serde_json`, and `ryu-js` only). Compiling with `default-features = false` pulls in zero async runtime or HTTP dependencies (the networked SDK lives behind the default-enabled `client` feature).
  - Implements targeting rules, nested dotted paths, leaf-level `case_sensitive`, ECMAScript `Number::toString` coercions (`ryu-js`), `SemVer` comparisons, and `MurmurHash3` percentage rollouts — verified 100% against the shared Flagship evaluation spec (`spec/local-evaluation/cases.json`).
  - Snapshots compile once into immutable `Arc<ValidatedSnapshot>` cells published atomically via `arc_swap::ArcSwap`. Synchronous reads (`bool_value`, `int_value`, `float_value`) perform zero locks, zero `.await`, and zero heap allocations on the hot path.
- **Client-side static-context mode with real-time SSE (`FlagshipStaticClient` / `FlagshipClientProvider`)**
  - Supports OFREP bulk evaluation (`POST /ofrep/v1/evaluate/flags`), real-time SSE configuration streams (`refetchEvaluation` / `deleted`), `If-None-Match` / `304 Not Modified`, `pause()` / `resume()`, and 3-state static context reconciliation with `ReconcileSnapshotPolicy::ClearOnIdentityChange` (default on `targetingKey`) so newly authenticated users never read a prior user's flags.
- **Ergonomic high-level facades & transport customization**
  - High-level `FlagshipClient` (server remote & local) and `FlagshipStaticClient` (client OFREP + SSE), cheaply `Clone`-able (`Arc`-backed) and `Send + Sync + 'static`.
  - Uses `reqwest 0.13` with HTTP/2 multiplexing enabled (`http2` feature). Supports custom HTTP transport via `.http_client_builder(reqwest::ClientBuilder)` (SDK enforces `redirect::Policy::none()`, `connect_timeout`, and `User-Agent`) or `.http_client(reqwest::Client)` (with defense-in-depth redirect rejection).
  - Explicit full endpoint override via `builder_for_endpoint(...)` / `.endpoint(...)` for custom Cloudflare Workers or API gateways.
  - Per-attempt `.request_timeout(...)` with a bounded `.total_timeout(...)` that defaults to covering configured retries plus backoff (or set `.total_timeout(...)` explicitly for a strict wall-clock cap). Remote-mode timeout delegation via `TimeoutPolicy::Disabled` (rejected in background polling modes so background tasks always stay bounded).
  - Cross-SDK naming parity aliases: `.auth_token(...)`, `.auth_token_secret(...)`, and `.refresh_interval(...)` alongside `.api_token(...)` and `.poll_interval(...)`.
- **Zero-allocation, PII-safe hooks (`LoggingHook` & `TelemetryHook`)**
  - Support both structured `tracing` events (default) and zero-allocation borrowed callback sinks via `LoggingHook::with_sink(|event| ...)` and `TelemetryHook::with_sink(|event| ...)`, with optional `.also_emit_tracing(true)`.
  - `TelemetryEvent::context_id` comes strictly from flag-configured `"contextId"` metadata — never caller context or `targetingKey`.
- **Security & reliability hardening**
  - `Secret<String>` and move-only SSE tickets redacted in `Debug`, `Display`, and sanitized error messages.
  - Default HTTP clients disable redirects (`Policy::none()`) and ignore ambient `HTTP(S)_PROXY` env vars (`allow_env_proxy(false)`).
  - `AuthFailurePolicy::Grace { min_consecutive_failures: 3, active_grace_period: 120s }` prevents transient token rotation errors from flapping healthy fleets to `Fatal`.
  - Hard 32 KiB context payload budget matching Flagship's Data Plane, persistent `Retry-After` enforcement, and GET-to-POST safety promotion.
  - Formally verified with TLA+ composite models (`everystate` trace conformance), Loom atomic concurrency proofs, property-based state-machine testing, and cancellation-safety sweeps.

### Migrating from 0.7.x

| 0.7.x API                                                                                   | 0.8.0 API                                                                                                                                                                                                           |
| ------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `FlagshipClientOptions::builder().account_id(...).app_id(...).auth_token(...).build()?`     | `FlagshipServerConfig::builder(account_id, app_id).auth_token(...).build()?`                                                                                                                                        |
| `FlagshipClientOptions::builder().endpoint(url)...`                                         | `FlagshipServerConfig::builder_for_endpoint(url)...` (add `.account_id(...)` in local mode)                                                                                                                         |
| `FlagshipServerProvider::builder(opts).local_evaluation(true).refresh_interval(d).build()?` | `FlagshipServerConfig::builder(acct, app).with_local_evaluation(d).build()?` -> `FlagshipClient::new_server(cfg).await?`                                                                                            |
| `provider.initialize_provider().await?` / `provider.shutdown_provider().await`              | Automatic in `FlagshipClient::new_server(cfg).await?` and `api.set_provider_and_wait(provider).await?`; clean up with `.shutdown().await` (also drop-safe)                                                          |
| `open_feature::OpenFeature` (`get_bool_value("k", Some(&ctx), None)` without default)       | `cloudflare_flagship::OpenFeature` or `FlagshipClient` (`bool_value("k", false, &ctx)` / `bool_value_async("k", false, &ctx).await`)                                                                                |
| `LoggingHook::new(\|ev\| ...)` / `TelemetryHook::new(\|ev\| ...)`                           | `LoggingHook::with_sink(\|ev\| ...)` / `TelemetryHook::with_sink(\|ev\| ...)` (or `::new()` for `tracing`)                                                                                                          |
| `FlagshipClientOptions::builder().disable_timeout()`                                        | `.timeout_policy(TimeoutPolicy::Disabled)` (remote server mode only; wrap calls in an outer deadline)                                                                                                               |
| `FlagshipClientOptions::builder().http_client(client)`                                      | `.http_client_builder(reqwest::Client::builder().no_proxy()...)` (preferred) or `.http_client(client)`                                                                                                              |
| `default-features = false` (required one TLS feature in `0.7.x`)                            | Pure runtime-free `eval` engine only (`serde`, `serde_json`, `ryu-js`); use `features = ["client"]` for HTTP-only SDK without TLS, or `features = ["native-tls"]` / `["rustls-no-provider"]` (which imply `client`) |
| Disabled flags returned served value (`open-feature` 0.3 limitation)                        | Disabled flags return the caller default with `EvaluationReason::Disabled` and `variant: None`                                                                                                                      |

---

## 0.7.1

- Initial Rust OpenFeature 0.3 provider release supporting remote HTTP evaluation, optional in-memory cache, and local `/definitions` evaluation.
