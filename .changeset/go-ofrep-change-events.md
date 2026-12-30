---
'@cloudflare/flagship-go': minor
---

Consume OFREP configuration-change events. `ServerProvider` gains opt-in `ConfigurationEvents` for local and HTTP evaluation, refreshing state before emitting `PROVIDER_CONFIGURATION_CHANGED`. A new `ClientProvider` follows the OFREP static-context provider guideline: it caches one bulk evaluation per context, connects to every advertised event stream (ADR-0008), forwards event `etag` and `lastModified`, revalidates with the response `ETag`, honors `Retry-After`, and keeps timer polling opt-in (ADR-0010). With local evaluation, a definitions refresh that fails, including with a `401`, `403`, or `404`, keeps the last good definitions and now also reports `PROVIDER_STALE`. Use `Identify` for context changes, which reports `PROVIDER_READY` if the provider was stale or in error, and `Pause`/`Resume` for inactivity.
