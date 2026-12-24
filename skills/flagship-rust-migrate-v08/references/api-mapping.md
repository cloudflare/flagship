# `cloudflare-flagship` `0.7.x` → `0.8.0+` API Mapping Reference

## Cargo Features & Dependencies

| `0.7.x`                                                       | `0.8.0+`                                                          | Notes                                                        |
| ------------------------------------------------------------- | ----------------------------------------------------------------- | ------------------------------------------------------------ |
| `open-feature = "0.3"` in app `Cargo.toml`                    | Remove                                                            | Built-in OpenFeature v0.9.0 runtime in `cloudflare_flagship` |
| `default = ["rustls"]`                                        | `default = ["client", "rustls"]`                                  | Same default behavior (full SDK + rustls)                    |
| `default-features = false` (compile error)                    | Pure runtime-free `eval` engine (`serde`, `serde_json`, `ryu-js`) | Zero Tokio/Reqwest/TLS deps                                  |
| _(none)_                                                      | `default-features = false, features = ["client"]`                 | Full SDK without TLS (HTTP-only / local testing)             |
| `default-features = false, features = ["native-tls"]`         | Unchanged (`native-tls` implies `client`)                         | Full SDK + native TLS                                        |
| `default-features = false, features = ["rustls-no-provider"]` | Unchanged (`rustls-no-provider` implies `client`)                 | Full SDK + custom rustls `CryptoProvider`                    |

## Configuration & Builder Methods

| `0.7.x`                                                                            | `0.8.0+`                                                                                                                      |
| ---------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------- |
| `FLAGSHIP_DEFAULT_BASE_URL`                                                        | `DEFAULT_BASE_URL`                                                                                                            |
| `FlagshipClientOptions::builder().account_id(a).app_id(b)`                         | `FlagshipServerConfig::builder(a, b)` (or `FlagshipClientConfig::builder(a, b)`)                                              |
| `FlagshipClientOptions::builder().endpoint(url)`                                   | `FlagshipServerConfig::builder_for_endpoint(url)` (add `.account_id(...)` for local mode)                                     |
| `.base_url(url)`                                                                   | `.base_url(url)` (mutually exclusive with `.endpoint(...)`)                                                                   |
| `.auth_token(tok)`                                                                 | `.auth_token(tok)` / `.api_token(tok)` / `.auth_token_secret(Secret::new(tok))`                                               |
| `.static_headers(header_map)`                                                      | `.static_header(name, value)` (call once per header)                                                                          |
| `.header_factory(async move \|\| ...)`                                             | `.header_factory(Arc::new(\|\| Ok(headers)))` (**synchronous** `HeaderFactory`)                                               |
| `.http_client(client)`                                                             | Prefer `.http_client_builder(reqwest::Client::builder()...)`; `.http_client(client)` still supported (must disable redirects) |
| `.timeout(duration)`                                                               | `.request_timeout(duration)` (and optional `.total_timeout(duration)` to cap total time across retries)                       |
| `.disable_timeout()`                                                               | `.timeout_policy(TimeoutPolicy::Disabled)` (remote server mode only)                                                          |
| `.retries(n).retry_delay(d)`                                                       | `.retry_policy(RetryPolicy::new(n, d, max_delay, jitter_ratio))`                                                              |
| `FlagshipServerProvider::builder(opts).local_evaluation(true).refresh_interval(d)` | `FlagshipServerConfig::builder(a, b).with_local_evaluation(d)` (or `.refresh_interval(d)` / `.poll_interval(d)`)              |
| `FlagshipServerProvider::builder(opts).cache_ttl(t).cache_max_entries(n)`          | `FlagshipServerConfig::builder(a, b).cache_ttl(t).cache_capacity(n)`                                                          |
| `FlagshipServerProvider::builder(opts).hook(h)`                                    | `FlagshipServerConfig::builder(a, b).hook(Arc::new(h))`                                                                       |
| `ConfigError`                                                                      | `ServerConfigError` / `ClientConfigError`                                                                                     |

## Providers, Clients & Lifecycle

| `0.7.x`                                                | `0.8.0+`                                                                                                                     |
| ------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------- |
| `FlagshipServerProvider::builder(opts).build()?`       | `FlagshipServerProvider::new(config)?` or `FlagshipClient::new_server(config).await?`                                        |
| `provider.initialize_provider().await?`                | Automatic in `FlagshipClient::new_server(cfg).await?` and `api.set_provider_and_wait(provider).await?`                       |
| `provider.shutdown_provider().await`                   | `client.shutdown().await` / `api.shutdown().await` (also drop-safe)                                                          |
| `provider.last_refresh_error()`                        | `provider.last_error()` (returns `Option<String>`, sanitized)                                                                |
| `FlagshipClient::new(opts).evaluate(key, &ctx).await?` | `FlagshipClient::new_server(cfg).await?` + typed `bool_value_async` / `bool_details_async` / `value_details_async`           |
| `open_feature::OpenFeature::singleton().await`         | `OpenFeature::new()` (server/dynamic) or `StaticOpenFeature::new()` (client/static)                                          |
| `api.set_provider(provider).await`                     | `api.set_provider_and_wait(Arc::new(provider)).await?` (or `api.set_provider(Arc::new(provider))`)                           |
| `api.create_client()` / `api.create_named_client("x")` | `api.client()` / `api.named_client("x")`                                                                                     |
| `client.get_bool_value("k", Some(&ctx), None).await`   | `client.bool_value("k", false, &ctx)` (sync local) or `client.bool_value_async("k", false, &ctx).await` (async remote/local) |
| `client.get_bool_details("k", Some(&ctx), None).await` | `client.bool_details("k", false, &ctx)` / `client.bool_details_async("k", false, &ctx).await`                                |
| `client.get_struct_value::<T>(...)`                    | `client.object_details::<T>("k", default, &ctx)` / `client.object_details_async::<T>("k", default, &ctx).await`              |
| _(none)_                                               | `FlagshipStaticClient::new(client_cfg, initial_ctx).await?` (OFREP bulk + real-time SSE + `set_context` + `pause`/`resume`)  |
| _(none)_                                               | `cloudflare_flagship::eval::{WireDefinitions, ValidatedSnapshot}` (pure synchronous evaluator)                               |

## Evaluation Context, Types & Errors

| `0.7.x`                                                                                        | `0.8.0+`                                                                                                                                                        |
| ---------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `open_feature::EvaluationContext::default().with_targeting_key("u").with_custom_field("k", v)` | `EvaluationContext::new().with_targeting_key("u").with("k", v)` or `context!(targeting_key: "u", "k" => v)`                                                     |
| `EvaluationReason::STATIC` (struct const)                                                      | `EvaluationReason::Static` (enum variant: `Static`, `TargetingMatch`, `Split`, `Default`, `Disabled`, `Cached`, `Error`, `Stale`, `Unknown`, `Other(Arc<str>)`) |
| `FlagshipError` / `ErrorCode`                                                                  | `FlagshipError` (facade lifecycle/config errors) and `EvaluationError` / `EvaluationErrorCode` (OpenFeature evaluation errors)                                  |
| `FlagshipEvaluationResponse`                                                                   | `EvaluationDetails<T>` (`value`, `flag_key`, `variant`, `reason`, `error_code`, `error_message`, `flag_metadata`)                                               |

## Hooks

| `0.7.x`                                          | `0.8.0+`                                                                                                                |
| ------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------- |
| `LoggingHook::new(\|ev: LoggingEvent\| ...)`     | `LoggingHook::with_sink(\|ev: &LoggingEvent<'_>\| ...)` (or `LoggingHook::new()` for `tracing`)                         |
| `TelemetryHook::new(\|ev: TelemetryEvent\| ...)` | `TelemetryHook::with_sink(\|ev: &TelemetryEvent<'_>\| ...)` (or `TelemetryHook::new()` for `tracing`)                   |
| `ev.evaluation_context` on `TelemetryEvent`      | Removed for PII safety; use `ev.context_id` (populated only from flag `"contextId"` metadata)                           |
| `ev.value` always emitted on `TelemetryEvent`    | Opt-in via `TelemetryHook::with_sink(...).with_emit_value(true)` (`ev.value_json: Option<&str>`)                        |
| _(none)_                                         | `.also_emit_tracing(true)` on both `LoggingHook` and `TelemetryHook`; `.with_evaluation_context(true)` on `LoggingHook` |
