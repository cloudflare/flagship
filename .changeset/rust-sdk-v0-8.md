---
'@cloudflare/flagship-rust': minor
---

Redesigned `cloudflare-flagship` Rust SDK replacing the `0.7.x` `open-feature` 0.3 wrapper:

- Built-in OpenFeature v0.9.0 runtime (`OpenFeature` and `StaticOpenFeature`) with multi-domain routing, provider hot-swapping, lifecycle events, hook lifecycles, and disabled-flag caller-default semantics.
- High-level `FlagshipClient` (server remote & local) and `FlagshipStaticClient` (client-side OFREP bulk + real-time SSE streams, `set_context`, and `pause`/`resume`).
- Wait-free local evaluation engine (`cloudflare_flagship::eval`) backed by `arc-swap` with 100% parity against `spec/local-evaluation/cases.json`; compiles runtime-free (`serde`, `serde_json`, and `ryu-js` only) with `default-features = false`, while the networked SDK lives behind the default-enabled `client` feature.
- Transport & hook ergonomics: `.http_client_builder(...)` / `.http_client(...)`, explicit `.endpoint(...)` / `builder_for_endpoint(...)`, remote-mode `TimeoutPolicy::Disabled`, zero-allocation borrowed `LoggingHook::with_sink` & `TelemetryHook::with_sink`, and full embedded changelog (`cloudflare_flagship::changelog`).
- Sends a `Flagship-SDK` header with the SDK and its version, for example `rust/0.8.0`.
