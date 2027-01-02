---
'@cloudflare/flagship': patch
'@cloudflare/flagship-python': patch
---

Evaluate the requested flag when the evaluation context has an attribute named `flagKey`. In GET requests, the attribute replaced the flag key, so the SDK returned the value of a different flag.
