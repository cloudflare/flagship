# cloudflare-flagship

[![PyPI version](https://img.shields.io/pypi/v/cloudflare-flagship.svg)](https://pypi.org/project/cloudflare-flagship/)
[![Python versions](https://img.shields.io/pypi/pyversions/cloudflare-flagship.svg)](https://pypi.org/project/cloudflare-flagship/)
[![license](https://img.shields.io/pypi/l/cloudflare-flagship.svg)](https://github.com/cloudflare/flagship/blob/main/LICENSE)

Flagship is a globally distributed, low-latency feature flag platform built entirely on Cloudflare. This package is the Python SDK — an [OpenFeature](https://openfeature.dev)-compliant provider for evaluating feature flags from Python server environments.

> **Note:** The Python SDK supports HTTP mode only. The Cloudflare Workers binding mode (`env.FLAGS`) is exclusive to the TypeScript SDK and is not available in Python.

## Installation

```sh
# uv
uv add cloudflare-flagship

# pip
pip install cloudflare-flagship
```

## Quick start

```python
from openfeature import api
from openfeature.evaluation_context import EvaluationContext
from flagship import FlagshipServerProvider

api.set_provider(
    FlagshipServerProvider(
        app_id="your-app-id",
        account_id="your-account-id",
        auth_token="your-token",
    )
)

client = api.get_client()
enabled = client.get_boolean_value(
    "dark-mode",
    False,
    EvaluationContext(targeting_key="user-123", attributes={"plan": "premium"}),
)
```

See [`examples/server.py`](examples/server.py) for a full synchronous example and [`examples/async_server.py`](examples/async_server.py) for async usage with `asyncio`.

## Flag types

All four OpenFeature flag types are supported. Python's OpenFeature SDK splits the TypeScript `number` type into `integer` and `float`.

```python
enabled = client.get_boolean_value("new-checkout", False, context)
variant = client.get_string_value("homepage-hero", "control", context)
limit   = client.get_integer_value("upload-limit", 10, context)
rate    = client.get_float_value("sample-rate", 0.1, context)
config  = client.get_object_value("ui-config", {"theme": "light"}, context)
```

Use the `*_details` variants when you need the full resolution result:

```python
details = client.get_boolean_details("my-flag", False, context)

print(details.value)          # resolved value (or default on error)
print(details.reason)         # STATIC | TARGETING_MATCH | SPLIT | DEFAULT | DISABLED | ERROR
print(details.variant)        # variation key, e.g. "on", "off", "v2"
print(details.error_code)     # set on error, e.g. FLAG_NOT_FOUND, TYPE_MISMATCH
print(details.error_message)
```

## Configuration

`FlagshipServerProvider` accepts either `app_id` + `account_id` (recommended) or a full `endpoint` URL — not both.

```python
FlagshipServerProvider(
    # Option A (recommended)
    app_id="your-app-id",
    account_id="your-account-id",

    # Option B: full URL (mutually exclusive with app_id)
    # endpoint="http://localhost:8787/v1/acct/apps/app-id/evaluate",

    # Static bearer token
    auth_token="your-token",

    # Dynamic credentials — called once per request, takes precedence over auth_token
    # headers_factory=lambda: {"Authorization": f"Bearer {get_token()}"},

    # Override the base URL for local dev
    # base_url="http://localhost:8787",

    timeout=5.0,      # seconds (default: 5.0)
    retries=1,        # retry attempts on transient errors, capped at 10 (default: 1)
    retry_delay=1.0,  # seconds between retries, capped at 30.0 (default: 1.0)
    logging=False,    # set True to enable SDK debug output (default: False)

    # Response caching — opt-in, off by default (see "Caching")
    # cache_ttl=30.0,      # seconds; enables caching when set
    # cache_max_size=1000, # max cached entries, LRU-evicted (default: 1000)

    # Local evaluation — download definitions once, evaluate in-process (see "Local evaluation")
    # local_evaluation=True,
    # refresh_interval=30.0,  # seconds between background definition refreshes
)
```

| Option              | Type                           | Default                      | Description                                                         |
| ------------------- | ------------------------------ | ---------------------------- | ------------------------------------------------------------------- |
| `app_id`            | `str`                          | —                            | Flagship app ID (mutually exclusive with `endpoint`)                |
| `account_id`        | `str`                          | —                            | Required with `app_id`; always required when `local_evaluation`     |
| `base_url`          | `str`                          | `https://api.cloudflare.com` | Base URL override (only used with `app_id`)                         |
| `endpoint`          | `str`                          | —                            | Full evaluation URL (mutually exclusive with `app_id`)              |
| `auth_token`        | `str`                          | —                            | Bearer token added to every request. Without credentials the provider evaluates public flags only (see "Change detection") |
| `headers_factory`   | `Callable[[], dict[str, str]]` | —                            | Called per request; takes precedence over `auth_token`              |
| `timeout`           | `float`                        | `5.0`                        | Request timeout in seconds                                          |
| `retries`           | `int`                          | `1`                          | Retry attempts on transient errors; capped at `10`                  |
| `retry_delay`       | `float`                        | `1.0`                        | Delay between retries in seconds; capped at `30.0`                  |
| `logging`           | `bool`                         | `False`                      | Enable SDK-level debug output via the `flagship` logger. Access-mode and change-detection notices are always logged |
| `cache_ttl`         | `float`                        | —                            | Cache TTL in seconds; enables caching when set                      |
| `cache_max_size`    | `int`                          | `1000`                       | Maximum cached entries; least-recently-used is evicted              |
| `local_evaluation`  | `bool`                         | `False`                      | Evaluate flags in-process from downloaded definitions               |
| `refresh_interval`  | `float`                        | `30.0`                       | Seconds between background definition refreshes (local mode only)   |
| `configuration_events` | `bool`                     | `False`                      | Opt in to OFREP SSE configuration notifications                      |

## Caching

The provider can cache evaluations to avoid a network round-trip for repeated flag/context pairs. Caching is **off by default** and enabled by setting `cache_ttl` (seconds):

```python
FlagshipServerProvider(
    app_id="your-app-id",
    account_id="your-account-id",
    cache_ttl=30.0,        # cached values may be up to 30s stale
    cache_max_size=1000,   # LRU eviction beyond this many entries
)
```

Each entry is keyed by flag key, type, and the **full evaluation context**, so distinct contexts never share a value. Cache hits resolve with `reason == Reason.CACHED`. Disabled flags and errors are never cached. Because freshness is TTL-based, a flag change in Flagship takes effect after the entry expires.

The cache is shared by the sync and async APIs and guarded by a lock for thread-safe sync use.

## Local evaluation

Server providers can download flag definitions once and evaluate flags in-process with no network call per evaluation. Definitions refresh in the background on a daemon thread.

```python
api.set_provider_and_wait(
    FlagshipServerProvider(
        app_id="your-app-id",
        account_id="your-account-id",  # required — used as the rollout hash seed
        auth_token="your-read-token",  # needs app **read** permission, not evaluate
        local_evaluation=True,
        refresh_interval=30.0,         # seconds between background refreshes (default 30s)
    )
)
```

| Option              | Type    | Default | Description                                                          |
| ------------------- | ------- | ------- | -------------------------------------------------------------------- |
| `local_evaluation`  | `bool`  | `False` | Enable in-process evaluation from downloaded definitions             |
| `refresh_interval`  | `float` | `30.0`  | Seconds between background definition refreshes                      |

Notes:

- Incompatible with `cache_ttl` (there is nothing to cache).
- `account_id` is always required in local mode, including when `endpoint` is used.
- With `endpoint`, the URL path must end in `/evaluate` so `/definitions` can be derived.
- A definitions refresh that fails after the first load, including with `401`, `403` or `404`, keeps the last good definitions and reports `STALE`. The next successful refresh reports `READY`.
- Local evaluations do **not** appear in server-side analytics.
- A condition with boolean `case_sensitive: false` compares `equals`, `not_equals`, `contains`, `starts_with`, `ends_with`, `in`, `not_in`, `has` and `not_has` case-insensitively, but only between two strings; array operators decide this element by element. Other pairs are still converted to strings and compared without case folding, so `1` matches `"1"`, but `True` does not match `"TRUE"`. An absent field, or any value other than `False`, means case-sensitive.
- The field lives on individual non-logical conditions, including those inside nested AND/OR `clauses`. Other conditions in the same rule are unaffected, a rule-level `case_sensitive` is ignored, and ordering operators and rollout bucketing never use it.
- Case-insensitive matching lowercases both sides with Python `str.lower()`, the closest locale-independent equivalent of JavaScript `toLowerCase()`, with no full case folding, so `STRASSE` does not match `straße`.
- Use `set_provider_and_wait` (or call `provider.initialize` yourself) so the first definitions fetch completes before evaluating flags.
- See [`examples/local_evaluation.py`](examples/local_evaluation.py).

**Context size limits:** the data plane enforces request-size limits on the network hop. Local evaluation does not re-implement those limits; very large contexts that the HTTP API would reject are still evaluated in-process. This is a known difference.

## Configuration events

Set `configuration_events=True` to subscribe to OFREP SSE notifications in local or HTTP evaluation mode. The provider discovers a short-lived stream URL through an authenticated definitions (local) or bulk evaluation (HTTP) request, then refreshes the normal endpoint before emitting an OpenFeature configuration-changed event. Existing local definitions polling remains enabled.

```python
provider = FlagshipServerProvider(
    app_id="your-app-id",
    account_id="your-account-id",
    auth_token="your-read-token",
    local_evaluation=True,
    configuration_events=True,
)
```

Stream discovery requires app read permission; a custom HTTP-mode `endpoint` must end in `/evaluate`. The provider obtains a fresh ticket and refreshes unconditionally on reconnect. With local evaluation, it keeps serving the last good definitions and reports `STALE` when the stream drops or is refused, until a refresh succeeds. Call `shutdown()` (or `shutdown_async()`) to stop the background subscriber. Stream URLs contain sensitive tickets; do not log or share them.

## Static-context provider

`FlagshipClientProvider` is an [OFREP static-context provider](https://github.com/open-feature/protocol/blob/main/guideline/static-context-provider.md) for one evaluation context, such as a single user in a desktop or CLI application. `initialize` evaluates every flag with one bulk request, and resolutions read only that cache.

```python
from openfeature import api
from openfeature.evaluation_context import EvaluationContext
from flagship import FlagshipClientProvider

provider = FlagshipClientProvider(
    app_id="your-app-id",
    account_id="your-account-id",
    auth_token="your-token",
    context=EvaluationContext(targeting_key="user-123"),
)
api.set_provider(provider)

# When the user changes, update the provider and the OpenFeature context together.
context = EvaluationContext(targeting_key="user-456")
provider.identify(context)
api.set_evaluation_context(context)
```

The OpenFeature Python SDK doesn't notify providers when the evaluation context changes, so call `identify()` yourself. A resolution whose non-empty context differs from the provider's context raises `INVALID_CONTEXT` instead of returning another context's cached values.

By default the provider streams changes. Set `stream_fallback="polling"` or a polling interval to poll while no stream is available. See [Change detection](#change-detection) for the options, for running without credentials, and for running behind a backend proxy.

Change events forward `etag` and `lastModified` to the refresh request; other refreshes revalidate with the stored response `ETag`. When the refresh for a change event keeps failing with `5xx` or network errors, the provider stays `STALE`, keeps the event, and retries it with backoff until the server answers or a newer event replaces it. `FlagshipServerProvider` with `configuration_events` does the same.

A successful response settles an event when its `metadata.version` or its `ETag` matches the event's `etag`, when its `metadata.version` differs from the version that was in use when the event arrived, or when it has no `metadata.version`. A different version is enough because a newer change can replace the announced one before it is fetched, and Flagship answers such a request only with the announced version or a later one. A response that still has the version in use can come from a cache that is behind, so the provider asks a few more times and then accepts it.

If your application has an inactive state, call `pause()` when it becomes inactive and `resume()` when it becomes active. Streams close after the inactivity delay (`inactivity_delay`, else the server's `inactivityDelaySec`, else 120 seconds); `resume()` then refetches unconditionally and reconnects. Without a stream, `resume()` revalidates the cache.

To use any OFREP-compatible server, pass `ofrep_base_url` (the URL up to, but not including, `/ofrep`) and `headers` instead of `app_id` or `endpoint`. The default request timeout is 10 seconds. Call `shutdown()` to stop background threads and close connections; `initialize()` starts the provider again.

## Change detection

Flagship pushes configuration changes over server-sent event streams, but only to authenticated clients. `FlagshipClientProvider` can poll while there is no working stream. Polling is opt-in ([OFREP ADR-0010](https://github.com/open-feature/protocol/blob/main/service/adrs/0010-disable-default-polling-for-static-context-providers.md)): set `stream_fallback="polling"` or a polling interval.

### Access mode

The provider picks its access mode once, at construction. It decides which endpoint every request uses, including polls.

| Configuration | Access mode | What it evaluates |
| --- | --- | --- |
| `app_id` + `account_id` with credentials: `auth_token`, an `Authorization` entry in `headers`, or a `headers_factory` | `authenticated` | Every flag |
| `app_id` + `account_id` with none of those | `public` | Only flags marked public, through the app's public routes, with no `Authorization` header |
| `public=True` on `FlagshipClientProvider` | `public` | Only public flags. Overrides the other rows. The URL is used as given, or the public routes with `app_id` + `account_id`, with no `Authorization` header |
| `ofrep_base_url` or `endpoint`, with or without credentials | `proxied` | Whatever the URL serves. The URL is used as given and treated as authenticated, because a proxy behind it may add credentials the SDK can't see |

A `headers_factory` counts as credentials without being called. `base_url` only changes the host: with `app_id` + `account_id` the rules above still apply.

Public mode is never silent. The provider logs once at `INFO` through the `flagship` logger (*"No credentials configured: evaluating public flags only, and not refreshing in the background. Pass auth_token to evaluate every flag and stream changes."*) and reports the mode in `provider.change_detection`. A flag that isn't public resolves to the default with `FLAG_NOT_FOUND` and the message *"Flag not found, or not public. This provider has no credentials, so it can only evaluate public flags."*

A flag is public when it is marked `public: true` through the management API, which needs flag write permission. Making a flag public exposes its evaluated value and metadata to anyone, never its rules.

### Options

Every option means the same in every access mode, and no combination is rejected because of the access mode.

| Option | Values | Default | Meaning |
| --- | --- | --- | --- |
| `public` | `True`, `False` | `False` | Selects public access for any URL. See [Public URLs](#public-urls). |
| `change_detection` | `"sse"`, `"polling"`, `"none"` | `"sse"` | `"sse"`: use streams, and the stream fallback while there is no working stream. `"polling"`: poll every `poll_interval`, never open a stream. `"none"`: refresh only on `initialize()` and `identify()`. |
| `poll_interval` | Seconds | `fallback_poll_interval` | Interval for `change_detection="polling"`. With `"sse"` it turns the fallback on, and is its interval when `fallback_poll_interval` is unset. |
| `stream_fallback` | `"polling"`, `"none"` | `"polling"` when either interval is set, otherwise `"none"` | What an `"sse"` provider does while it has no working stream: poll, or wait. |
| `fallback_poll_interval` | Seconds | `60.0`, or `30.0` without credentials | Interval while the stream fallback is active. Setting it turns the fallback on. |

Both intervals have a 5 second minimum; lower values are raised to it with a warning, and `0` means unset. Each poll is sent with `If-None-Match`, at the interval ±10%. A changed response updates the cache first and then emits `PROVIDER_CONFIGURATION_CHANGED` with `flags_changed` listing the keys whose evaluation changed; an unchanged one emits nothing.

### No credentials

```python
from openfeature import api
from openfeature.event import ProviderEvent
from flagship import FlagshipClientProvider

api.set_provider(FlagshipClientProvider(app_id="your-app-id", account_id="your-account-id", stream_fallback="polling"))
api.add_handler(ProviderEvent.PROVIDER_CONFIGURATION_CHANGED, lambda details: print(details.flags_changed))
```

No token. There is no stream to open, so polling is the only way to see changes: with `stream_fallback="polling"` the provider polls the public flags every `fallback_poll_interval` (30 seconds) from the start. Without it, or an interval, the provider evaluates on `initialize()` and `identify()` and makes no background requests. While the provider polls:

| Response | Provider state | What the provider does |
| --- | --- | --- |
| `429` | `STALE`, *"Rate limited; retrying in N s"* | Keeps serving the cache and waits `Retry-After` before the next poll. `READY` on the next success. |
| `503` with `Retry-After` | `STALE`, *"Public evaluation is disabled for this app; retrying in N s"* | Same as `429`. |
| `503` without `Retry-After`, network error, timeout | `STALE` | Backs off exponentially from the polling interval up to 5 minutes; resets on success. |
| `401` at initialization | `ERROR` (not fatal): the app has no public flags, or doesn't exist | `initialize()` raises, evaluations return defaults with `FLAG_NOT_FOUND`, and the provider keeps polling at 5× the interval (at least 2 minutes), so a flag made public later is picked up without a restart. |
| `401` after a success | `ERROR` (not fatal), *"No public flags remain"* | Clears the cache and polls as above. |
| `400` | `ERROR` with the server's message | No retry until `identify()` supplies another context. |

Nothing is fatal in public mode. Because `initialize()` raises for an app with no public flags, `api.set_provider_and_wait()` raises too; use `api.set_provider()` if your application should start anyway.

Public requests are rate limited per IP address, so everything behind one NAT or proxy shares a limit. Keep the interval at 30 seconds or more for anything with many instances.

### Public URLs

```python
FlagshipClientProvider(ofrep_base_url="https://flags.example.com/public", public=True, stream_fallback="polling")
```

Set `public=True` when `ofrep_base_url` or `endpoint` is a public URL, such as a public route on your own domain. The provider can't tell one from a proxy that adds credentials. It uses the URL as given and behaves as in [No credentials](#no-credentials): it doesn't request a stream, a `401` clears the cache without being fatal, and the default interval is 30 seconds. `auth_token` and any `Authorization` header, including one from a `headers_factory`, are not sent. Other headers are.

### With credentials: optional fallback while streams are unavailable

```python
FlagshipClientProvider(app_id=APP_ID, account_id=ACCOUNT_ID, auth_token=TOKEN)                                 # streams only
FlagshipClientProvider(app_id=APP_ID, account_id=ACCOUNT_ID, auth_token=TOKEN, fallback_poll_interval=120.0)   # fallback polls every 120 s
FlagshipClientProvider(app_id=APP_ID, account_id=ACCOUNT_ID, auth_token=TOKEN, stream_fallback="polling")      # fallback polls every 60 s
```

By default the provider waits for a stream and never polls. With the fallback on, it has no working stream, and polls the authenticated endpoint instead, when:

- a bulk response advertises no event stream, or a stream connection is refused with `429` (the fallback starts at once);
- a stream connection fails in any other way, or a reconnect fails, twice in a row. A single dropped connection that reconnects at once never starts polling.

The provider logs once at `WARNING` when the fallback starts, naming the reason (*"Real-time updates are unavailable (stream capacity reached). Polling every 60 s until they resume."*), and once at `INFO` when streams resume. Every poll also asks for streams, and the provider connects as soon as a response advertises one. When a stream opens, polling stops.

`fallback_poll_interval` sets the cadence of the fallback polls, not of every request. While streams are advertised but can't be reached, the provider also keeps retrying the connection with its own backoff (0.5 to 30 seconds), and each retry starts with an unconditional bulk request for a fresh stream URL. A poll that asks for streams is answered in full when the account has streams enabled, because the response carries a new stream URL; it is a `304` only when no stream is on offer, as in public mode or behind a proxy that drops the stream header. A change event the server couldn't confirm before streams went away is carried by the next polls until it is answered.

Poll failures are handled as in the table above, except that `401` and `403` are fatal. If `initialize()` or `identify()` fails for a reason that may pass, such as a `503` or a network error, it raises and the provider keeps polling: the first success makes it `READY` and connects the advertised streams. The same applies to `change_detection="polling"`; without polling, call `initialize()` or `identify()` again. An authenticated provider never polls the public endpoint.

Without the fallback the provider only waits: it is `STALE` while a stream is down, sees nothing until streams return, and reports `READY` once a stream is connected again.

### Polling instead of streams

```python
FlagshipClientProvider(app_id=APP_ID, account_id=ACCOUNT_ID, auth_token=TOKEN, change_detection="polling", poll_interval=30.0)  # every flag
FlagshipClientProvider(app_id=APP_ID, account_id=ACCOUNT_ID, change_detection="polling", poll_interval=30.0)                    # public flags only
```

For code that can't or shouldn't hold a long-lived connection. The provider polls every `poll_interval` and never opens a stream; `stream_fallback` doesn't apply. Credentials decide what is polled, and failures are handled as in the matching section above.

`FlagshipServerProvider` takes the evaluation context per request, so without credentials each evaluation calls the public single-flag endpoint and there is nothing to poll: `configuration_events` is ignored. `local_evaluation` needs credentials, because flag definitions have no public route; without them the provider still constructs, and `initialize()` raises.

### Behind a backend proxy

```python
FlagshipClientProvider(ofrep_base_url="https://app.example.com/api/flagship")
```

For applications that need private flags but shouldn't hold a Flagship credential. Your backend keeps the token, forwards `/api/flagship/ofrep/v1/...` to `https://api.cloudflare.com/client/v4/accounts/{account_id}/flagship/apps/{app_id}/ofrep/v1/...`, and adds the `Authorization` header. A minimal proxy with Starlette and httpx:

```python
import httpx
from starlette.applications import Starlette
from starlette.responses import Response
from starlette.routing import Route

UPSTREAM = f"https://api.cloudflare.com/client/v4/accounts/{ACCOUNT_ID}/flagship/apps/{APP_ID}"
FORWARD = ("content-type", "if-none-match", "flagship-event-stream", "origin")
upstream = httpx.AsyncClient()

async def flagship(request):
    # Authorize the caller here before forwarding anything.
    headers = {name: request.headers[name] for name in FORWARD if name in request.headers}
    headers["authorization"] = f"Bearer {TOKEN}"
    response = await upstream.post(
        f"{UPSTREAM}/ofrep/v1/{request.path_params['path']}",
        params=request.query_params,
        content=await request.body(),
        headers=headers,
    )
    passed = {name: response.headers[name] for name in ("content-type", "etag", "retry-after") if name in response.headers}
    passed["cache-control"] = "no-store"
    return Response(response.content, status_code=response.status_code, headers=passed)

app = Starlette(routes=[Route("/api/flagship/ofrep/v1/{path:path}", flagship, methods=["POST"])])
```

The provider can't see whether the proxy adds credentials, so an explicit URL behaves as authenticated unless you set [`public=True`](#public-urls): it asks for streams, connects straight to the stream URL (the proxy isn't in that path), refetches through the proxy when notified, and, with the fallback on, polls the same URL every `fallback_poll_interval` (60 seconds) while there is no working stream.

| The proxy must | Otherwise |
| --- | --- |
| Forward the `Flagship-Event-Stream` request header | No stream is advertised; only polling sees changes |
| Forward the caller's `Origin` header, if it sends one | No stream is advertised for browser requests |
| Forward `If-None-Match`, and return `ETag` and `304` unchanged | Every poll returns a full body |
| Forward the query string, including `flagConfigEtag` | A refetch after a change can return a cached previous version |
| Return the response body unchanged, including `eventStreams` and `metadata.version` | No stream, or refetch hints that don't match |
| Not cache responses that contain `eventStreams` (they carry a short-lived token) | Clients get expired stream URLs |
| Keep the token server-side, and authorize the caller before forwarding | Anyone who can reach the proxy can evaluate every flag |

If no response from the URL advertises a stream, the provider logs once at `WARNING` (*"The response from ofrep_base_url advertised no event stream, so changes are polled every 60 s. If this is a proxy, forward the Flagship-Event-Stream and Origin headers and return the body unchanged."*, or *"changes are not picked up"* without the fallback). That is also what happens when the URL is an app's public base URL (`.../apps/{app_id}/public`): set [`public=True`](#public-urls) for it instead. Even without that option, a `401` from a URL with that path means the app has no public flags: it is not fatal and the provider keeps polling. A proxied provider never logs the public-mode message.

### What each setup sees

| Setup | Private flags | Public flags | Latency of a change |
| --- | --- | --- | --- |
| Credentials, streams | Yes | Yes | About 1 s |
| Credentials, streams, fallback active | Yes | Yes | Up to `fallback_poll_interval` |
| Credentials, polling | Yes | Yes | Up to `poll_interval` |
| No credentials, polling | No | Yes | Up to the polling interval (30 s default) |
| Behind a backend proxy, streams | Yes | Yes | About 1 s |
| Behind a backend proxy, fallback active | Yes | Yes | Up to `fallback_poll_interval` |

### Checking the current mode

`provider.change_detection` is a read-only `ChangeDetectionStatus`:

```python
status = provider.change_detection
status.access    # "authenticated", "public" or "proxied"
status.mode      # "stream", "polling" or "none"
status.fallback  # True while polling stands in for a stream
status.reason    # why there is no stream, e.g. "no credentials", "no event stream advertised"
status.since     # datetime (UTC) of the last change of mode, fallback or reason
```

Use it to show "live" or "refreshing every 60 s", or to spot a provider that is in public mode by mistake. `mode` is `"stream"` from the moment a response advertises streams, including a brief reconnect. Before `initialize()`, after an `initialize()` that failed and left nothing running, and after `shutdown()`, it is `"none"` with the reason `"not initialized"`; after the server rejects the credentials it is `"none"` with `"authorization failed"`. `FlagshipServerProvider` has the same property: `"stream"` while a configuration event stream is connected, `"polling"` while local definitions are refreshed only by the timer (`"none"` with `"not initialized"` before `initialize()` and after `shutdown()`), and `"none"` for HTTP evaluation, which asks the server on every call. `TelemetryHook` records `access` and `change_detection_mode` on every event; it finds the provider through the evaluating client's domain, or takes it from `TelemetryHook(on_event, provider=...)`.

## Evaluation context

Primitive-only context is sent as URL query parameters. Context containing nested values or `None` uses a JSON POST request.

| Type                         | Serialisation                                      |
| ---------------------------- | -------------------------------------------------- |
| `str`, `int`, `float`        | Preserved; primitive-only context uses GET         |
| `bool`                       | `"true"` or `"false"` in GET query parameters     |
| `datetime`                   | Recursively converted to ISO 8601                  |
| `dict`, `list`, tuple, `None` | Preserved recursively in a JSON POST body          |
| Unsupported or cyclic values | Rejected before transport with `InvalidContextError` |

## Async

The async API mirrors the sync API — just `await` the `*_async` variants:

```python
enabled = await client.get_boolean_value_async("dark-mode", False, context)
details = await client.get_boolean_details_async("dark-mode", False, context)

# Evaluate multiple flags concurrently
import asyncio
dark_mode, beta_access = await asyncio.gather(
    client.get_boolean_value_async("dark-mode", False, context),
    client.get_boolean_value_async("beta-access", False, context),
)
```

When shutting down in an async context, use `shutdown_async()` to properly close the HTTP client:

```python
await api.shutdown_async()
```

## Error handling

The provider never throws from a resolution method. On error the OpenFeature SDK returns the default value with an `error_code` and `error_message`.

| Error code        | Cause                                                          |
| ----------------- | -------------------------------------------------------------- |
| `FLAG_NOT_FOUND`  | Flag key does not exist (HTTP 404), or the flag is not public and the provider has no credentials |
| `TYPE_MISMATCH`   | The flag's resolved type does not match the requested type     |
| `INVALID_CONTEXT` | The evaluation context contains unsupported or cyclic values  |
| `PARSE_ERROR`     | The API response was not a valid evaluation response           |
| `GENERAL`         | Network error, timeout, or any other transient failure         |

404 and 400 responses are never retried. All other failures are retried up to `retries` times. Without credentials, a `429` or a `503` with `Retry-After` from the public route is not retried either, and evaluations fail without a request until the `Retry-After` time has passed.

## Hooks

```python
from flagship import LoggingHook, TelemetryHook

# Logs evaluation lifecycle events via the flagship logger (INFO level)
api.add_hooks([LoggingHook()])

# Emits a TelemetryEvent after every evaluation
api.add_hooks([TelemetryHook(lambda event: analytics.track("flag_evaluated", event))])
```

`TelemetryEvent` fields: `type`, `flag_key`, `timestamp`, `duration_ms`, `value`, `reason`, `variant`, `error_code`, `error_message`, `context`, `hints`, `access`, `change_detection_mode`. The last two come from the `change_detection` status of the provider registered for the evaluating client's domain (or of the provider passed as `TelemetryHook(on_event, provider=...)`), so you can graph how often clients run in public mode or in a polling fallback.

## Provider events

```python
from openfeature.event import ProviderEvent

api.add_handler(ProviderEvent.PROVIDER_READY, lambda _: print("ready"))
```

In HTTP mode, initialization does not perform network I/O — flag evaluation requests happen only when resolving flags. In local evaluation mode, `initialize` blocks on the first definitions fetch; failure puts the provider in `ERROR`.

## Development

```sh
uv sync --group dev        # install dependencies
uv run pytest              # run tests
uv run ty check            # type check
uv build                   # build wheel and sdist
```

## License

[Apache-2.0](LICENSE)
