---
'@cloudflare/flagship-go': patch
---

Keep a configuration-change event pending while its refetch fails. When the refetch for an event returned `503` (the server could not confirm the announced version yet) and the retries ran out, `ClientProvider` dropped the event until the next change, and `ServerProvider` reconnected and accepted an unhinted refetch as fresh. Both providers now stay `STALE`, retry the hinted refetch with backoff until it succeeds, carry the hint on the reconnect refetch if the stream drops, and let a later event supersede the pending one.
