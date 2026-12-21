---
'@cloudflare/flagship': patch
'@cloudflare/flagship-python': patch
'@cloudflare/flagship-go': patch
'@cloudflare/flagship-rust': patch
---

Update SDK dependencies. The TypeScript SDK updates `lru-cache`. The Python SDK refreshes its locked dependencies. The Go SDK updates `github.com/open-feature/go-sdk` to 1.20.1. The Rust SDK requires `serde` 1.0.230, `serde_json` 1.0.157, and `tokio` 1.55.0 or later and refreshes its locked dependencies.
