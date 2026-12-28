# cloudflare/flagship Go SDK

[![Go Reference](https://pkg.go.dev/badge/github.com/cloudflare/flagship/sdks/go.svg)](https://pkg.go.dev/github.com/cloudflare/flagship/sdks/go)
[![license](https://img.shields.io/github/license/cloudflare/flagship)](LICENSE)

[OpenFeature](https://openfeature.dev)-compliant provider SDK for Cloudflare Flagship in Go server applications.

> The Go SDK supports HTTP mode only. The Cloudflare Workers binding mode is exclusive to the TypeScript SDK.

## Installation

```sh
go get github.com/cloudflare/flagship/sdks/go
```

## Quick Start

```go
package main

import (
	"context"
	"log"
	"time"

	flagship "github.com/cloudflare/flagship/sdks/go"
	"github.com/open-feature/go-sdk/openfeature"
)

func main() {
	ctx := context.Background()

	provider, err := flagship.NewProvider(flagship.Options{
		AppID:     "your-app-id",
		AccountID: "your-account-id",
		AuthToken: "your-token",
		CacheTTL:  30 * time.Second, // cache evaluations per context for 30s (off by default)
	})
	if err != nil {
		log.Fatal(err)
	}

	if err := openfeature.SetProviderAndWait(provider); err != nil {
		log.Fatal(err)
	}
	defer openfeature.Shutdown()

	client := openfeature.NewDefaultClient()
	evalCtx := openfeature.NewEvaluationContext("user-123", map[string]any{
		"plan": "premium",
	})

	enabled, err := client.BooleanValue(ctx, "dark-mode", false, evalCtx)
	if err != nil {
		log.Fatal(err)
	}

	log.Println("dark-mode:", enabled)
}
```

## Configuration

`flagship.NewProvider` and `flagship.NewClient` accept either `AppID` plus `AccountID` or a full `Endpoint` URL.

```go
provider, err := flagship.NewProvider(flagship.Options{
	AppID:     "your-app-id",
	AccountID: "your-account-id",

	// Endpoint: "http://localhost:8787/client/v4/accounts/acct/flagship/apps/app/evaluate",
	// BaseURL:  "http://localhost:8787",

	AuthToken: "your-token",
	Headers: http.Header{
		"X-Custom": []string{"value"},
	},
	HeadersFactory: func(ctx context.Context) (http.Header, error) {
		return http.Header{"Authorization": []string{"Bearer rotated-token"}}, nil
	},

	Timeout:      5 * time.Second,
	Retries:      1,
	RetryDelay:   time.Second,
	CacheTTL:     30 * time.Second,
	CacheMaxSize: 1000,

	Logging: true,
})
```

| Option                | Description                                                                    |
| --------------------- | ------------------------------------------------------------------------------ |
| `AppID`               | Flagship app ID. Mutually exclusive with `Endpoint`.                           |
| `AccountID`           | Required with `AppID`.                                                         |
| `BaseURL`             | Base URL override used with `AppID`; defaults to `https://api.cloudflare.com`. |
| `Endpoint`            | Full absolute evaluation endpoint URL.                                         |
| `AuthToken`           | Adds `Authorization: Bearer <token>` to each request.                          |
| `Headers`             | Static headers. Explicit `Authorization` overrides `AuthToken`.                |
| `HeadersFactory`      | Dynamic per-request headers. Values override `Headers` and `AuthToken`.        |
| `HTTPClient`          | Custom HTTP client.                                                            |
| `Timeout`             | Per-attempt timeout; defaults to 5 seconds.                                    |
| `Retries`             | Retry attempts on transient errors; defaults to 1 and is capped at 10.         |
| `DisableRetries`      | Disables retries when set to true.                                             |
| `RetryDelay`          | Delay between retries; defaults to 1 second and is capped at 30 seconds.       |
| `CacheTTL`            | Cache TTL; enables response caching when greater than 0.                       |
| `CacheMaxSize`        | Maximum cached entries; defaults to 1000 when `CacheTTL` is set.               |
| `LocalEvaluation`     | Downloads definitions once and evaluates flags in-process; off by default.     |
| `RefreshInterval`     | Background definitions refresh period in local mode; defaults to 30s.          |
| `ConfigurationEvents` | Opt in to OFREP SSE configuration notifications; off by default.               |
| `Logging`             | Enables provider debug/error logs; off by default.                             |
| `Logger`              | Optional `slog`-compatible logger.                                             |
| `Hooks`               | Provider-level OpenFeature hooks.                                              |

## Local Evaluation

When `LocalEvaluation` is enabled, the provider downloads the app's flag definitions once during `Init` / `SetProviderAndWait`, evaluates flags in-process with no network call per evaluation, and refreshes definitions in the background on `RefreshInterval` (default 30s).

```go
provider, err := flagship.NewProvider(flagship.Options{
	AppID:           "your-app-id",
	AccountID:       "your-account-id", // required — used as the rollout hash seed
	AuthToken:       "your-read-token", // needs app **read** permission (not evaluate)
	LocalEvaluation: true,
	RefreshInterval: 30 * time.Second,
})
```

Requirements and constraints:

- `AccountID` is always required in local mode (including when `Endpoint` is used).
- The auth token needs app **read** permission, not `evaluate`.
- `Endpoint`, when set, must end in `/evaluate` so the definitions URL can be derived.
- Incompatible with `CacheTTL` — there is nothing to cache per evaluation.
- Local evaluations do **not** appear in server-side analytics.
- Init fails (and puts the OpenFeature provider in `ERROR`) if the first definitions fetch fails. Later refresh failures keep the last good snapshot.

See `examples/local` for a full program.

## Configuration Events

Set `ConfigurationEvents: true` to listen for configuration changes in either local or HTTP evaluation mode. The provider obtains a short-lived stream URL through an authenticated definitions (local mode) or bulk evaluation (HTTP mode) request. The stream carries **notification hints only**: the provider refreshes definitions or bulk evaluation before emitting an OpenFeature configuration-changed event. Local mode keeps its configured `RefreshInterval`; enabling SSE does not disable polling.

```go
provider, err := flagship.NewProvider(flagship.Options{
    AppID:               "your-app-id",
    AccountID:           "your-account-id",
    AuthToken:           "your-read-token",
    LocalEvaluation:     true,
    ConfigurationEvents: true,
})
```

The token needs app read permission for stream discovery. In HTTP mode, `Endpoint` must end in `/evaluate` so the bulk evaluation URL can be derived. Each reconnect obtains a new stream URL and performs an unconditional refresh; one connection is not guaranteed to last forever. If the refresh for an event fails, for example with a `503` while the server cannot confirm the announced version yet, the provider reports `PROVIDER_STALE` and retries that refresh with backoff until it succeeds or a later event replaces it. Call `Shutdown` to stop the background subscriber. Do not log or share stream URLs: until they expire, their credentials grant access to the app's stream.

## Static-Context Provider

`ClientProvider` is an [OFREP static-context provider](https://github.com/open-feature/protocol/blob/main/guideline/static-context-provider.md) for one evaluation context, such as a single user in a CLI or desktop application. Initialization evaluates every flag with one bulk request, and evaluations read only that cache.

```go
provider, err := flagship.NewClientProvider(flagship.ClientProviderOptions{
    AppID:     "your-app-id",
    AccountID: "your-account-id",
    AuthToken: "your-token",
})
if err != nil {
    log.Fatal(err)
}
openfeature.SetEvaluationContext(openfeature.NewEvaluationContext("user-123", nil))
if err := openfeature.SetProviderAndWait(provider); err != nil {
    log.Fatal(err)
}

// When the user changes, update the provider and the OpenFeature context together.
next := openfeature.NewEvaluationContext("user-456", nil)
if err := provider.Identify(ctx, next); err != nil {
    log.Fatal(err)
}
openfeature.SetEvaluationContext(next)
```

The OpenFeature Go SDK doesn't notify providers when the evaluation context changes, so call `Identify` yourself. An evaluation whose non-empty context differs from the provider's context returns `INVALID_CONTEXT` instead of another context's cached values.

| `ChangeDetection`              | Behavior                                                                          |
| ------------------------------ | --------------------------------------------------------------------------------- |
| `ChangeDetectionSSE` (default) | Connects to every event stream the server advertises and refreshes when notified. |
| `ChangeDetectionPolling`       | Ignores event streams and refreshes every `PollInterval`.                         |
| `ChangeDetectionNone`          | Refreshes only on initialization and `Identify`.                                  |

`PollInterval` defaults to `0`, which disables timer polling, as [OFREP ADR-0010](https://github.com/open-feature/protocol/blob/main/service/adrs/0010-disable-default-polling-for-static-context-providers.md) specifies. In SSE mode, a positive interval polls only while no stream is connected. Change events forward `etag` and `lastModified` to the refresh request; other refreshes revalidate with the stored response `ETag`. A `429` pauses requests until its `Retry-After` time, and a `401` or `403` emits a `PROVIDER_FATAL` error and stops background refreshes.

If your application has an inactive state, call `Pause` when it becomes inactive and `Resume` when it becomes active. Streams close after the inactivity delay (`InactivityDelay`, else the server's `inactivityDelaySec`, else 120 seconds); `Resume` then refetches unconditionally and reconnects.

To use any OFREP-compatible server, set `OFREPBaseURL` (the URL up to, but not including, `/ofrep`) and `Headers` instead of `AppID` or `Endpoint`. The default request timeout is 10 seconds.

## Response Caching

The provider can cache evaluations to avoid a network round-trip for repeated flag/context pairs. Caching is **off by default** and enabled by setting `CacheTTL`:

```go
provider, err := flagship.NewProvider(flagship.Options{
	AppID:        "your-app-id",
	AccountID:    "your-account-id",
	AuthToken:    "your-token",
	CacheTTL:     30 * time.Second, // values may be up to this stale
	CacheMaxSize: 1000,             // LRU-evicted beyond this many entries
})
```

Each entry is keyed by flag key, flag type, and the full evaluation context, so distinct contexts never share a value. Cache hits resolve with `reason == openfeature.CachedReason`. Disabled flags, errors, and type mismatches are never cached. Because freshness is TTL-based, a flag change in Flagship takes effect after the entry expires.

The cache is per-provider instance, guarded by a mutex for concurrent use, and cleared on `Shutdown`.

## Evaluation Context

Primitive-only context is sent as URL query parameters. Context containing maps, slices, arrays, or `nil` uses a JSON POST request. Nested values are preserved recursively, and `time.Time` values are converted to RFC3339Nano strings. Unsupported map keys, structs, cyclic values, and non-finite numbers return `INVALID_CONTEXT` before transport.

## Flag Types

All OpenFeature server-side flag types are supported:

```go
enabled, _ := client.BooleanValue(ctx, "new-checkout", false, evalCtx)
variant, _ := client.StringValue(ctx, "homepage-hero", "control", evalCtx)
rate, _ := client.FloatValue(ctx, "sample-rate", 0.1, evalCtx)
limit, _ := client.IntValue(ctx, "upload-limit", 10, evalCtx)
config, _ := client.ObjectValue(ctx, "ui-config", map[string]any{"theme": "light"}, evalCtx)
```

Use `*ValueDetails` methods when you need reason, variant, metadata, or error codes.

## Error Handling

Provider resolution methods return the default value plus an OpenFeature resolution error when evaluation fails. The lower-level `FlagshipClient` returns `*flagship.Error` with a typed `Code`, HTTP `StatusCode`, and wrapped cause when available.

| Error code           | Cause                                                                |
| -------------------- | -------------------------------------------------------------------- |
| `FLAG_NOT_FOUND`     | Flag key does not exist (HTTP 404 or missing from local definitions) |
| `BAD_REQUEST`        | Evaluation request was invalid (HTTP 400)                            |
| `INVALID_CONTEXT`    | Evaluation context contains unsupported value types                  |
| `NETWORK_ERROR`      | Network request failed                                               |
| `TIMEOUT_ERROR`      | Request timed out                                                    |
| `PARSE_ERROR`        | API response or local flag definition was invalid                    |
| `PROVIDER_NOT_READY` | Local evaluation used before init or after shutdown                  |
| `GENERAL`            | Any other transient or unexpected failure                            |

400 and 404 responses are never retried. Other failures are retried up to `Retries` times unless `DisableRetries` is set.

## Development

```sh
gofmt -w .
go vet ./...
go test ./...
```

## License

[Apache-2.0](../../LICENSE)
