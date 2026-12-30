---
"@cloudflare/flagship-python": patch
---

Keep a configuration-change event whose refresh the server cannot confirm yet. When the hinted refresh still fails with `5xx` or network errors after its retries, `FlagshipClientProvider` and `FlagshipServerProvider` (with `configuration_events`) now stay `STALE`, keep the event, and retry it with backoff until the server answers or a newer event replaces it, instead of dropping it until the next flag change. Unhinted refreshes no longer report `READY` while an event is unconfirmed, and the server provider's response cache is cleared. A successful response with a version other than the one in use when the event arrived settles the event, because a newer change can replace the announced one before it is fetched.
