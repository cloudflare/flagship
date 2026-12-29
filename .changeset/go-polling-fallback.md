---
'@cloudflare/flagship-go': minor
---

Add opt-in polling as an alternative and fallback to event streams, and evaluation without credentials.

- **Access mode.** `AppID` plus `AccountID` without `AuthToken`, an `Authorization` header, or a `HeadersFactory` now selects public access: requests go to the public endpoint with no credentials and see only flags marked public. `Endpoint`, `OFREPBaseURL`, or an `HTTPClient` without credentials select proxied access, which uses the URL as given and behaves as authenticated. No option combination is rejected because of the access mode.
- **Stream fallback.** With `StreamFallback: flagship.StreamFallbackPolling`, a `ClientProvider` with `ChangeDetectionSSE` polls every `FallbackPollInterval` (60 seconds, or 30 seconds without credentials) while it has no working stream, and stops when a stream opens. The fallback is off by default; setting `FallbackPollInterval` or `PollInterval` also turns it on, unless `StreamFallback` is `StreamFallbackNone`. Without credentials there is never a stream, so polling is the only change detection.
- **Polling.** `PollInterval` and `FallbackPollInterval` have a 5-second minimum. Polls have ±10% jitter, honor `Retry-After` on `429` and `503`, and back off exponentially up to 5 minutes after other failures. A `400` stops polling until `Identify`. A poll emits `PROVIDER_CONFIGURATION_CHANGED` only when a flag's evaluation changed.
- **No public flags.** Without credentials a `401` is never fatal: the provider reports an error, serves `FLAG_NOT_FOUND`, and, if it polls, keeps polling so a flag made public later is picked up without a restart.
- **Failed `Init` or `Identify`.** After a `429`, a `5xx`, a network error, or a timeout the call still returns an error, but polling or streaming, if in use, keeps running and the provider reports `PROVIDER_READY` once an evaluation succeeds.
- **`ServerProvider` without credentials** evaluates through the public single-flag endpoint. A flag that is private or missing resolves to `FLAG_NOT_FOUND`, and a `429` or `503` is not retried within the evaluation. `LocalEvaluation` and `ConfigurationEvents` are ignored with a warning, because flag definitions and event streams are never public.
- **Observability.** `ChangeDetection()` on both providers reports the access mode, the current mode (`stream`, `polling`, or `none`), whether polling is a fallback, the reason, and since when. `FlagshipClient.Access()` reports the access mode.
