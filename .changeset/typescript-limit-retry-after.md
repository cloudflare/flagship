---
'@cloudflare/flagship': minor
---

Treat a `429` response whose `Retry-After` is longer than `retryDelay` as final. Such a response, for example when an account has reached a usage limit, is no longer retried: the evaluation resolves to the default value immediately with error code `GENERAL`, reason `ERROR` and the server's message (prefixed with the numeric `code` from the response body when there is one). Until the `Retry-After` time passes, `evaluate` and bulk evaluation fail with the same error without sending a request, and requests resume afterwards. `Retry-After` may be delta-seconds or an HTTP date and is capped at 24 hours. A `429` with a missing, unparsable or short `Retry-After` is retried as before. `FlagshipError` gains an optional `retryAfter` field, in milliseconds, set on these failures.
