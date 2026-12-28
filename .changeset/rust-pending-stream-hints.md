---
'@cloudflare/flagship-rust': patch
---

`FlagshipClientProvider`: keep a change event pending while its refresh fails, for example with a `503` from a server that cannot confirm the announced version yet. The refresh is now retried with backoff until it succeeds instead of being dropped after five retries, a newer event replaces the pending one right away, and a pending event is forwarded with the refresh that follows a reconnect.
