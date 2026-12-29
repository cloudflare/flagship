---
'@cloudflare/flagship-go': minor
---

Treat a `429` response whose `Retry-After` is longer than `RetryDelay` as final. Such a response, for example when an account has reached a usage limit, is no longer retried: the evaluation resolves to the default value immediately with error code `GENERAL`, reason `ERROR` and the server's message (prefixed with the numeric `code` from the response body when there is one). Until the `Retry-After` time passes, evaluations return the same error without sending a request, and requests resume afterwards. `Retry-After` may be delta-seconds or an HTTP date and is capped at 24 hours. A `429` with a missing, unparsable or short `Retry-After` is retried as before. `Error` gains a `RetryAfter` field set on these failures.
