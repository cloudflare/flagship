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

`flagship.NewProvider` and `flagship.NewClient` accept either `AppID` plus `AccountID` or a full `Endpoint` URL. Credentials are optional: without them the SDK evaluates only flags marked public. See [Change detection](#change-detection).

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
- A condition with `case_sensitive: false` compares `equals`, `not_equals`, `contains`, `starts_with`, `ends_with`, `in`, `not_in`, `has` and `not_has` case-insensitively, but only between two strings; array operators decide this element by element. Other pairs are still converted to strings and compared without case folding, so `1` matches `"1"`, but `true` does not match `"TRUE"`. Both sides are lowercased the way JavaScript `toLowerCase()` does, not with full case folding, so `STRASSE` does not match `straße`. Other conditions in the same rule, including siblings in the same AND/OR group, are unaffected. Ordering operators and rollout bucketing ignore it, and a rule-level `case_sensitive` has no effect. Absent or `true` means case-sensitive.
- Init fails (and puts the OpenFeature provider in `ERROR`) if the first definitions fetch fails. Later refresh failures, including a `401`, `403`, or `404`, keep the last good snapshot and report `PROVIDER_STALE`; `PROVIDER_READY` follows the next successful refresh.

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

The token needs app read permission for stream discovery. In HTTP mode, `Endpoint` must end in `/evaluate` so the bulk evaluation URL can be derived. Each reconnect obtains a new stream URL and performs an unconditional refresh; one connection is not guaranteed to last forever. If the refresh for an event fails, for example with a `503` while the server cannot confirm the announced version yet, the provider reports `PROVIDER_STALE` and retries that refresh with backoff until it succeeds or a later event replaces it. See [When a change event is settled](#when-a-change-event-is-settled). While the stream itself is down, the provider reports `PROVIDER_STALE` once; local mode reports `PROVIDER_READY` again after the next successful `RefreshInterval` poll. Call `Shutdown` to stop the background subscriber. Do not log or share stream URLs: until they expire, their credentials grant access to the app's stream.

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

With `ChangeDetectionSSE`, `StreamFallback: flagship.StreamFallbackPolling` or a polling interval makes the provider poll every `FallbackPollInterval` while it has no working stream, and stop when a stream opens. Without either, it waits for a stream. See [Change detection](#change-detection) for the fallback, polling, and what a provider without credentials sees. Polling is off unless you ask for it, as [OFREP ADR-0010](https://github.com/open-feature/protocol/blob/main/service/adrs/0010-disable-default-polling-for-static-context-providers.md) specifies. Choosing `ChangeDetectionPolling` is enough: `PollInterval` then defaults to `FallbackPollInterval`. Change events forward `etag` and `lastModified` to the refresh request; other refreshes revalidate with the stored response `ETag`. A `429` pauses requests until its `Retry-After` time. With credentials, a `401` or `403` emits a `PROVIDER_FATAL` error and stops background refreshes.

If your application has an inactive state, call `Pause` when it becomes inactive and `Resume` when it becomes active. Streams close after the inactivity delay (`InactivityDelay`, else the server's `inactivityDelaySec`, else 120 seconds); `Resume` then refetches unconditionally and reconnects.

To use any OFREP-compatible server, set `OFREPBaseURL` (the URL up to, but not including, `/ofrep`) and `Headers` instead of `AppID` or `Endpoint`. If the URL is public, also set `Public: true`. The default request timeout is 10 seconds.

### When a change event is settled

A change event announces a configuration version, and the provider refetches until a response answers it. This applies to `ClientProvider` and to `ServerProvider` with `ConfigurationEvents`:

| Response to the refetch                                           | What the provider does                                                                            |
| ----------------------------------------------------------------- | ------------------------------------------------------------------------------------------------- |
| The announced version, or no `metadata.version`                   | Applies it. The event is settled.                                                                 |
| A version that differs from the one in use when the event arrived | Applies it. The event is settled, because the configuration has moved past the announced version. |
| The version in use when the event arrived                         | Retries a limited number of times, because the response may come from a stale cache.              |
| `503`, another `5xx`, or a network error                          | Keeps the event pending, reports `PROVIDER_STALE`, and retries with backoff.                      |

This relies on the server answering a refetch for an event with the announced version or a later one, and with `503` when it can't, as Flagship does.

## Change detection

A provider learns about flag changes over an event stream, by polling, or not at all. Which endpoint it talks to depends only on its **access mode**, which is fixed when the provider is constructed:

| Options                                                                                               | Access mode     | What it means                                                                                                                 |
| ----------------------------------------------------------------------------------------------------- | --------------- | ----------------------------------------------------------------------------------------------------------------------------- |
| `AppID` + `AccountID` with `AuthToken`, an `Authorization` header in `Headers`, or a `HeadersFactory` | `authenticated` | Every flag is visible. Event streams are available.                                                                           |
| `Public: true` on a `ClientProvider`                                                                  | `public`        | Overrides the other rows. The URL is used as given, or the public routes with `AppID` + `AccountID`. No credentials are sent. |
| `AppID` + `AccountID` with none of those                                                              | `public`        | Requests go to the public endpoint with no credentials. Only flags marked public are visible, and there are no streams.       |
| `Endpoint`, `OFREPBaseURL`, or an `HTTPClient` without credentials                                    | `proxied`       | The URL is used as given, because a proxy or transport may add credentials. The provider behaves as authenticated.            |

No combination of options is rejected because of the access mode. The provider can't tell a public URL from a proxy that adds credentials, so a public `Endpoint` or `OFREPBaseURL` needs [`Public: true`](#public-urls). A `HeadersFactory` counts as credentials without being called. An `Authorization` header with an empty value, such as one built from an unset environment variable, does not count and is not sent.

`ClientProvider` has these options:

| Option                 | Values                                                                | Default                                                                             | Meaning                                                                                                |
| ---------------------- | --------------------------------------------------------------------- | ----------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| `ChangeDetection`      | `ChangeDetectionSSE`, `ChangeDetectionPolling`, `ChangeDetectionNone` | `ChangeDetectionSSE`                                                                | Streams with the stream fallback, polling every `PollInterval`, or no background refresh.              |
| `Public`               | `bool`                                                                | `false`                                                                             | Selects public access for any URL. See [Public URLs](#public-urls).                                    |
| `PollInterval`         | `time.Duration`                                                       | `FallbackPollInterval`                                                              | Interval for `ChangeDetectionPolling`. Values below 5 seconds are raised to 5 seconds with a warning.  |
| `StreamFallback`       | `StreamFallbackPolling`, `StreamFallbackNone`                         | `StreamFallbackPolling` when either interval is set, otherwise `StreamFallbackNone` | What `ChangeDetectionSSE` does while it has no working stream: poll, or wait.                          |
| `FallbackPollInterval` | `time.Duration`                                                       | 60 seconds; 30 seconds without credentials                                          | Interval while the stream fallback is active. Setting it turns the fallback on. Same 5-second minimum. |

Every poll sends `If-None-Match`, and each interval has ±10% jitter. An unchanged poll is a `304`, except while a poll doubles as stream discovery (see [Fallback while streams are unavailable](#fallback-while-streams-are-unavailable)). The cache is updated before `PROVIDER_CONFIGURATION_CHANGED` fires with the keys whose evaluation changed. With `ChangeDetectionSSE`, a `PollInterval` turns the fallback on and is used as `FallbackPollInterval` when the latter is unset, as it was before `FallbackPollInterval` existed, and ignored otherwise.

### No credentials

```go
provider, err := flagship.NewClientProvider(flagship.ClientProviderOptions{
    AppID:          "your-app-id",
    AccountID:      "your-account-id",
    StreamFallback: flagship.StreamFallbackPolling,
})
```

Streams need credentials, so polling is the only way to see changes: with `StreamFallbackPolling` the provider polls the public endpoint every `FallbackPollInterval` (30 seconds) from the start. Without it, or an interval, the provider evaluates on `Init` and `Identify` and makes no background requests. It logs which applies once at construction.

A flag that isn't public resolves to the default value with `FLAG_NOT_FOUND`. A flag becomes public when it is marked public in Flagship, which exposes its evaluated value and metadata, never its rules.

| Response                                            | Event                          | What the provider does                                                                                                                                                                         |
| --------------------------------------------------- | ------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `429`, or `503` with `Retry-After`                  | `PROVIDER_STALE`               | Keeps serving the cache and waits for `Retry-After`. `PROVIDER_READY` on the next success.                                                                                                     |
| `503` without `Retry-After`, network error, timeout | `PROVIDER_STALE`               | Backs off exponentially from the polling interval, up to 5 minutes.                                                                                                                            |
| `401` at initialization                             | Non-fatal initialization error | The app has no public flags, or doesn't exist. Evaluations return `FLAG_NOT_FOUND`. Polls at 5× the interval (at least 2 minutes), so a flag made public later is picked up without a restart. |
| `401` after a success                               | `PROVIDER_ERROR`               | Clears the cache, because its flags are no longer public, and keeps polling as above.                                                                                                          |
| `400`                                               | `PROVIDER_ERROR`               | Stops polling until `Identify` supplies another context, or `Resume` finds the context accepted.                                                                                               |

If `Init` or `Identify` itself fails with a `429`, a `503`, another `5xx`, a network error, or a timeout, the call returns the error and evaluations return `PROVIDER_NOT_READY`, but a provider that polls keeps polling as in the table and reports `PROVIDER_READY` once an evaluation succeeds. The same holds with credentials whenever polling or streams are in use, so a provider never needs a restart to recover from a passing failure.

A provider without credentials never reports `PROVIDER_FATAL`. Clients behind one NAT or CDN share the public endpoint's per-address rate limit, so keep the interval at 30 seconds or more for applications with many users.

### Fallback while streams are unavailable

```go
// Poll every 60 seconds while there is no stream.
flagship.ClientProviderOptions{AppID: appID, AccountID: accountID, AuthToken: token, StreamFallback: flagship.StreamFallbackPolling}

// The same, every 2 minutes.
flagship.ClientProviderOptions{AppID: appID, AccountID: accountID, AuthToken: token, FallbackPollInterval: 2 * time.Minute}

// Wait for streams without polling (the default).
flagship.ClientProviderOptions{AppID: appID, AccountID: accountID, AuthToken: token}
```

With the fallback on, a provider with credentials and `ChangeDetectionSSE` polls the authenticated endpoint every `FallbackPollInterval` (60 seconds) while it has no working stream. It never polls the public endpoint. The fallback starts at once when the server advertises no stream or a stream connection returns `429`, and after the second consecutive failed connection otherwise, so one dropped connection that reconnects straight away never polls.

During the fallback every poll also asks for a stream, and when a stream opens, polling stops. With the fallback off, a provider whose stream is down stays `PROVIDER_STALE` until a stream connects. The provider logs once when the fallback starts and once when streams resume, however often `Identify` is called in between. Failed polls report `PROVIDER_STALE`, honor `Retry-After`, back off, and recover; a `401` or `403` is fatal.

`FallbackPollInterval` is not the only source of requests while a stream is advertised but can't be held open (a full stream, or a stream host that is down):

- A poll that asks for a stream gets a full response with a fresh stream URL instead of a `304`, and the provider tries that URL at once. So each poll costs a full evaluation and one stream connection attempt.
- The stream also reconnects on its own backoff (0.5 to 30 seconds), and each attempt starts with an unconditional evaluation to get a fresh stream URL.

`StreamFallbackNone` turns off the polls, not the stream's own reconnects, so a provider waiting for a stream that was advertised still sends an evaluation request before each attempt. When no stream is advertised at all, polls are the only requests and an unchanged poll is a `304`; with `StreamFallbackNone` there are then no background requests.

### Polling instead of streams

```go
// Every flag, polled.
flagship.ClientProviderOptions{AppID: appID, AccountID: accountID, AuthToken: token, ChangeDetection: flagship.ChangeDetectionPolling, PollInterval: 30 * time.Second}

// Public flags only, polled.
flagship.ClientProviderOptions{AppID: appID, AccountID: accountID, ChangeDetection: flagship.ChangeDetectionPolling, PollInterval: 30 * time.Second}
```

The provider polls every `PollInterval` and never opens a stream. Without a `PollInterval` it uses `FallbackPollInterval`: 60 seconds, or 30 seconds without credentials. Credentials decide what is polled.

`ServerProvider` receives its context with each evaluation, so there is nothing to poll. Without credentials every evaluation calls the public single-flag endpoint and is current. That endpoint gives the same answer for a flag that isn't public, a flag that doesn't exist, and an app with no public flags, and all three resolve to the default value with `FLAG_NOT_FOUND`. A `429` or `503` from it is not retried within the evaluation, and while its `Retry-After` lasts (up to 5 minutes) evaluations return the default value without sending a request. `LocalEvaluation` and `ConfigurationEvents` need credentials, because flag definitions and event streams are never public. Without credentials they are ignored with a warning, and flags are evaluated through the public endpoint.

### Public URLs

```go
provider, err := flagship.NewClientProvider(flagship.ClientProviderOptions{
    OFREPBaseURL:   "https://flags.example.com/public",
    Public:         true,
    StreamFallback: flagship.StreamFallbackPolling,
})
```

Set `Public: true` when `OFREPBaseURL` or `Endpoint` is a public URL, such as a public route on your own domain. The provider uses the URL as given and behaves as in [No credentials](#no-credentials): it doesn't request a stream, a `401` clears the cache without being fatal and polling continues, and intervals default to 30 seconds. `AuthToken` and any `Authorization` header, including one from a `HeadersFactory`, are not sent. Other headers are.

### Through a proxy

```go
provider, err := flagship.NewClientProvider(flagship.ClientProviderOptions{
    OFREPBaseURL: "https://app.example.com/api/flagship",
})
```

A backend that holds the credential can forward `<OFREPBaseURL>/ofrep/v1/...` to `https://api.cloudflare.com/client/v4/accounts/<account-id>/flagship/apps/<app-id>/ofrep/v1/...` and add its token. The SDK can't see whether a proxy adds credentials, so `OFREPBaseURL`, `Endpoint`, and an `HTTPClient` without credentials select proxied access unless `Public` is set: streams when a response advertises them, and, with the fallback on, polling the same URL every `FallbackPollInterval` (60 seconds) otherwise. The provider connects to the advertised stream URL directly, not through the proxy. If the URL forwards to a public route without adding credentials, set [`Public: true`](#public-urls) instead; otherwise a `401`, which there means that the app has no public flags, is fatal.

The provider can only stream if the proxy passes stream discovery through. If no response advertises a stream, the provider logs one warning, and sees changes only if the fallback is on.

| The proxy must                                                                        | Otherwise                                                     |
| ------------------------------------------------------------------------------------- | ------------------------------------------------------------- |
| Forward the `Flagship-Event-Stream` request header                                    | No stream is advertised; only polling sees changes            |
| Forward the `Origin` header of browser clients                                        | No stream is advertised for browser requests                  |
| Forward `If-None-Match`, and return `ETag` and `304` unchanged                        | Every poll returns a full body                                |
| Forward the query string, including `flagConfigEtag`                                  | A refetch after a change can return a cached previous version |
| Return the response body unchanged, including `eventStreams` and `metadata.version`   | No stream, or refetch hints that don't match                  |
| Not cache responses that contain `eventStreams`, which carry a short-lived credential | Clients get expired stream URLs                               |
| Keep the token on the server, and authorize the caller before forwarding              | Anyone who can reach the proxy can evaluate every flag        |

### What each setup sees

| Setup                                 | Private flags | Public flags | Latency of a change                                |
| ------------------------------------- | ------------- | ------------ | -------------------------------------------------- |
| Credentials, streams                  | Yes           | Yes          | About 1 second                                     |
| Credentials, streams, fallback active | Yes           | Yes          | Up to `FallbackPollInterval`                       |
| Credentials, polling                  | Yes           | Yes          | Up to `PollInterval`                               |
| No credentials, polling               | No            | Yes          | Up to the polling interval (30 seconds by default) |
| Through a proxy, streams              | Yes           | Yes          | About 1 second                                     |
| Through a proxy, fallback active      | Yes           | Yes          | Up to `FallbackPollInterval`                       |

### Checking the current mode

`ChangeDetection()` on either provider reports the access mode and how changes are seen right now, so an application can show "live" or "refreshing every 60 s" and spot a provider that is in public mode by mistake:

```go
status := provider.ChangeDetection()
// status.Access   flagship.AccessAuthenticated, AccessPublic, or AccessProxied
// status.Mode     flagship.ChangeDetectionModeStream, ChangeDetectionModePolling, or ChangeDetectionModeNone
// status.Fallback true while polling stands in for a stream, including without credentials
// status.Reason   for example "no credentials", "stream capacity reached", or "evaluation context rejected"
// status.Since    when the mode last changed
```

`Mode` is `stream` from the moment a response advertises a stream, before the connection opens. If the connection fails, the status changes when the fallback starts: at once for a `429`, and after the second failed attempt otherwise.

Public mode, lost and resumed real-time updates, and raised intervals are each logged once to `Logger` (`slog.Default()` when unset), whether or not `Logging` is enabled. Polls are logged only when they fail and `Logging` is enabled.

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

Each entry is keyed by flag key, flag type, and the full evaluation context, so distinct contexts never share a value. Cache hits resolve with `reason == openfeature.CachedReason`. Disabled flags, errors, and type mismatches are never cached. Because freshness is TTL-based, a flag change in Flagship takes effect after the entry expires. With `ConfigurationEvents`, a change also clears the cache, and an evaluation that was in flight at that moment is returned but not cached.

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
