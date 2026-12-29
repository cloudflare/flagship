---
"@cloudflare/flagship-python": minor
---

Add polling as an alternative and a fallback to event streams, and a public access mode for providers without credentials.

- **Access mode**, fixed at construction: `app_id` + `account_id` with credentials (`auth_token`, an `Authorization` header, or a `headers_factory`) is `authenticated`; without credentials it is `public`, and every request goes to the app's public routes with no `Authorization` header, evaluating only flags marked public; `endpoint` and `ofrep_base_url` are `proxied`, used as given and treated as authenticated. `FlagshipClient` accepts static `headers` and exposes `access`.
- **`FlagshipClientProvider`**: `change_detection="sse"` now falls back to polling while there is no working stream. New `stream_fallback` (`"polling"` or `"none"`) and `fallback_poll_interval` (60 seconds, or 30 seconds without credentials). `poll_interval` now applies only to `change_detection="polling"`, defaults to `fallback_poll_interval`, and no longer starts a timer in `"sse"` mode. Both intervals have a 5 second minimum. `0` means unset for both. Polls honor `Retry-After` on `429` and `503`, back off up to 5 minutes on other failures, and report only evaluations that changed.
- **Public mode**: nothing is fatal. An app with no public flags is a non-fatal error and keeps being polled, so a flag made public later is picked up without a restart. A flag that isn't public resolves to the default with `FLAG_NOT_FOUND`. An explicit URL that points at an app's public routes treats a `401` the same way.
- **`FlagshipServerProvider`** without credentials evaluates through the public single-flag endpoint. `configuration_events` is ignored there, and `local_evaluation` fails at `initialize()` because flag definitions have no public route. A `429` or a `503` with `Retry-After` from that endpoint is not retried, and evaluations wait out the `Retry-After` time.
- **Observability**: both providers expose a read-only `change_detection` status (`access`, `mode`, `fallback`, `reason`, `since`), log once when real-time updates are lost and when they resume, and `TelemetryHook` records `access` and `change_detection_mode`.
