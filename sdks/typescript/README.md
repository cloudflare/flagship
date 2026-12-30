# @cloudflare/flagship

[![npm version](https://img.shields.io/npm/v/@cloudflare/flagship.svg)](https://www.npmjs.com/package/@cloudflare/flagship)
[![npm downloads](https://img.shields.io/npm/dm/@cloudflare/flagship.svg)](https://www.npmjs.com/package/@cloudflare/flagship)
[![license](https://img.shields.io/npm/l/@cloudflare/flagship.svg)](https://github.com/cloudflare/flagship/blob/main/LICENSE)

[OpenFeature](https://openfeature.dev)-compliant provider SDK for [Flagship](https://github.com/cloudflare/flagship), Cloudflare's globally distributed, low-latency feature flag platform.

Server-side (Node.js, Cloudflare Workers) and client-side (browser) support via isolated sub-path exports. Tree-shakeable — importing `@cloudflare/flagship/server` never loads `@openfeature/web-sdk` and vice versa.

## Install

**Server-side** (Node.js, Cloudflare Workers):

```bash
npm install @cloudflare/flagship @openfeature/server-sdk
```

**Client-side** (browser):

```bash
npm install @cloudflare/flagship @openfeature/web-sdk
```

## Quick start — server

```typescript
import { OpenFeature } from '@openfeature/server-sdk';
import { FlagshipServerProvider } from '@cloudflare/flagship/server';

await OpenFeature.setProviderAndWait(
  new FlagshipServerProvider({ appId: 'your-app-id', accountId: 'your-account-id', authToken: 'your-token' }),
);

const client = OpenFeature.getClient();
const enabled = await client.getBooleanValue('dark-mode', false, { userId: 'user-123' });
```

## Quick start — Cloudflare Workers

The recommended approach for Cloudflare Workers. Uses a wrangler binding — no HTTP overhead, no auth tokens needed.

Configure in `wrangler.json`:

```jsonc
{
  "flagship": [{ "binding": "FLAGS", "app_id": "<your-app-id>" }]
}
```

```typescript
import { OpenFeature } from '@openfeature/server-sdk';
import { FlagshipServerProvider } from '@cloudflare/flagship/server';
import type { FlagshipBinding } from '@cloudflare/flagship/server';

export default {
  async fetch(request: Request, env: { FLAGS: FlagshipBinding }): Promise<Response> {
    await OpenFeature.setProviderAndWait(new FlagshipServerProvider({ binding: env.FLAGS }));

    const client = OpenFeature.getClient();
    const darkMode = await client.getBooleanValue('dark-mode', false, {
      targetingKey: new URL(request.url).searchParams.get('userId') ?? 'anonymous',
    });

    return Response.json({ darkMode });
  },
};
```

## Quick start — HTTP

For Workers without a Flagship binding, or non-Workers server environments:

```typescript
import { OpenFeature } from '@openfeature/server-sdk';
import { FlagshipServerProvider } from '@cloudflare/flagship/server';

let initialized = false;

export default {
  async fetch(request: Request): Promise<Response> {
    if (!initialized) {
      await OpenFeature.setProviderAndWait(
        new FlagshipServerProvider({ appId: 'your-app-id', accountId: 'your-account-id', authToken: 'your-token' }),
      );
      initialized = true;
    }

    const client = OpenFeature.getClient();
    const darkMode = await client.getBooleanValue('dark-mode', false, {
      userId: new URL(request.url).searchParams.get('userId') ?? 'anonymous',
    });

    return Response.json({ darkMode });
  },
};
```

## Structured evaluation context

Binding and HTTP modes support nested objects, arrays, and `null` in evaluation context. Dates are recursively converted to ISO-8601 strings.

```typescript
const checkout = await client.getStringValue('checkout-flow', 'control', {
  targetingKey: 'user-123',
  profile: { account: { plan: 'enterprise' } },
  tags: ['beta', 'internal'],
});
```

Primitive-only HTTP context keeps using GET query parameters. Structured context, including `null`, uses the JSON POST endpoint; in browsers this adds a CORS preflight request. Only strings, numbers, booleans, `null`, dates, arrays, and plain objects are supported. Anything else, including cyclic values, resolves with `INVALID_CONTEXT` without making a binding or HTTP call.

## Caching

The server provider can cache evaluations to avoid a network round-trip (HTTP mode) or binding call (binding mode) for repeated flag/context pairs. Caching is **off by default** and enabled by setting `cacheTtl`:

```typescript
new FlagshipServerProvider({
  appId: 'your-app-id',
  accountId: 'your-account-id',
  cacheTtl: 30_000, // ms — enables caching; values may be up to this stale
  cacheMaxSize: 1000, // max cached entries, LRU-evicted (default: 1000)
});
```

Each entry is keyed by flag key, type, and the **full evaluation context**, so distinct contexts never share a value. Cache hits resolve with `reason: 'CACHED'`. Disabled flags and errors are never cached. Because freshness is TTL-based, a flag change in Flagship takes effect after the entry expires.

## Local evaluation

Server providers can download flag definitions once and evaluate flags in-process with no network call per evaluation. Definitions refresh lazily in the background (stale-while-revalidate on evaluate).

```typescript
await OpenFeature.setProviderAndWait(
  new FlagshipServerProvider({
    appId: 'your-app-id',
    accountId: 'your-account-id', // required — used as the rollout hash seed
    authToken: 'your-read-token', // needs app **read** permission, not evaluate
    localEvaluation: true,
    refreshInterval: 30_000, // ms between background refreshes (default 30s)
  }),
);
```

Notes:

- Incompatible with `binding` mode and with `cacheTtl` (there is nothing to cache).
- `accountId` is always required in local mode, including when `endpoint` is used.
- With `endpoint`, the URL path must end in `/evaluate` so `/definitions` can be derived.
- Local evaluations do **not** appear in server-side analytics.
- A condition with `case_sensitive: false` compares `equals`, `not_equals`, `contains`, `starts_with`, `ends_with`, `in`, `not_in`, `has` and `not_has` case-insensitively, but only between two strings; array operators decide this element by element. Other pairs are still converted to strings and compared without case folding, so `1` matches `"1"`, but `true` does not match `"TRUE"`. Matching uses `toLowerCase()`, not full Unicode case folding, so `STRASSE` does not match `straße`. Other conditions in the same rule, including siblings in the same AND/OR group, are unaffected. Ordering operators and rollout bucketing ignore it, and a rule-level `case_sensitive` has no effect. Absent or `true` means case-sensitive.
- See [`examples/server-local.ts`](./examples/server-local.ts).

## Quick start — browser

Keep your Flagship credential in your application backend, not in browser code. This example assumes your backend proxies the evaluation routes under `/api/flagship`. To evaluate public flags without a backend, pass only `accountId` and `appId`; see [Change detection](#change-detection).

```typescript
import { OpenFeature } from '@openfeature/web-sdk';
import { FlagshipClientProvider } from '@cloudflare/flagship/web';

await OpenFeature.setProviderAndWait(
  new FlagshipClientProvider({
    endpoint: '/api/flagship/evaluate',
  }),
);

await OpenFeature.setContext({ userId: 'user-123', plan: 'premium' });

const client = OpenFeature.getClient();
const darkMode = client.getBooleanValue('dark-mode', false);
```

### Broker browser SSE stream URLs

Use the low-level client on your backend to request evaluations and a fresh stream URL for an approved browser origin:

```typescript
import { FlagshipClient } from '@cloudflare/flagship/server';

const flagship = new FlagshipClient({
  appId: APP_ID,
  accountId: ACCOUNT_ID,
  authToken: FLAGSHIP_TOKEN,
});
const response = await flagship.evaluateAllResponse(context, undefined, {
  browserOrigin: 'https://app.example.com',
});
```

Replace `APP_ID`, `ACCOUNT_ID`, and `FLAGSHIP_TOKEN` with your server-side configuration. Supply the authenticated user's evaluation `context`. Validate the browser origin against your application's policy; do not blindly forward an untrusted value.

Return the evaluations and advertised `eventStreams` to the browser, preserving the response ETag for subsequent revalidation. The browser connects directly to the advertised SSE URL, whose credentials are short-lived. Evaluation refreshes and fresh stream URLs still go through your backend; forward version hints and request a fresh stream URL after disconnection.

`browserOrigin` is supported per request by `evaluateAllResponse`, `fetchBulk`, and `fetchDefinitionsResponse`. It sets `Origin` and requests SSE discovery without sending `If-None-Match`, so a `304` cannot suppress a fresh stream URL. It does not change client defaults or the server provider's own connections. Use canonical HTTPS origins; loopback HTTP origins are accepted for local development, subject to server policy. Browsers set their own Origin header and must not use this backend option.

## Change detection

`FlagshipClientProvider` is an [OFREP static-context provider](https://github.com/open-feature/protocol/blob/main/guideline/static-context-provider.md): it evaluates every flag for the current context in one bulk request and resolves flags from that cache. It learns about configuration changes from server-sent event streams ([OFREP ADR-0008](https://github.com/open-feature/protocol/blob/main/service/adrs/0008-sse-for-bulk-evaluation-changes.md)) and can poll while there is no working stream. Polling is opt-in ([OFREP ADR-0010](https://github.com/open-feature/protocol/blob/main/service/adrs/0010-disable-default-polling-for-static-context-providers.md)): set `streamFallback: 'polling'` or a polling interval.

Whenever the provider polls, its credentials decide the endpoint. The access mode is fixed when the provider is constructed:

| Configuration                                                                                               | Access mode       | Requests go to                             | Flags             |
| ----------------------------------------------------------------------------------------------------------- | ----------------- | ------------------------------------------ | ----------------- |
| `accountId` + `appId` with `authToken`, or an `Authorization` header in `headers` or `fetchOptions.headers` | `'authenticated'` | The authenticated endpoint                 | All               |
| `accountId` + `appId` with none of those                                                                    | `'public'`        | The public endpoint, with no credentials   | Public only       |
| `public: true` on the client provider, with any URL                                                         | `'public'`        | The URL as given, or the public endpoint   | Public flags only |
| `ofrepBaseUrl`, `endpoint`, or a custom `fetch`                                                             | `'proxied'`       | The URL as given; behaves as authenticated | As the proxy      |

Only `public: true` overrides this, and no combination of options is rejected because of the access mode.

| Option                 | Values                         | Default                                                     | Meaning                                                                                                                                                                         |
| ---------------------- | ------------------------------ | ----------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `changeDetection`      | `'sse'`, `'polling'`, `'none'` | `'sse'`                                                     | `'sse'`: use streams, and the stream fallback while there's no working stream. `'polling'`: poll, never open a stream. `'none'`: no background work.                            |
| `pollInterval`         | Milliseconds                   | Unset                                                       | Interval for `'polling'`. When unset, `'polling'` uses `fallbackPollInterval`. With `'sse'` it turns the fallback on, and is its interval when `fallbackPollInterval` is unset. |
| `streamFallback`       | `'polling'`, `'none'`          | `'polling'` when either interval is set, otherwise `'none'` | What an `'sse'` provider does while it has no working stream: poll, or wait.                                                                                                    |
| `fallbackPollInterval` | Milliseconds                   | `60_000` with credentials or a proxy, `30_000` without them | Interval while the stream fallback is active. Setting it turns the fallback on.                                                                                                 |

Intervals under 5 seconds are raised to 5 seconds, and no wait is longer than about 24.8 days, the longest a timer accepts. Every poll is spread by ±10% and sends `If-None-Match`, so an unchanged configuration usually costs a `304`. The exception is a fallback poll with credentials or through a proxy on an account that has event streams: that poll also asks for a stream, and the server answers it with a full response so that it can carry a fresh stream URL. When a poll finds changes, the provider updates its cache and then emits `PROVIDER_CONFIGURATION_CHANGED` with the changed keys in `flagsChanged`.

### No credentials: public flags

```typescript
import { OpenFeature, ProviderEvents } from '@openfeature/web-sdk';
import { FlagshipClientProvider } from '@cloudflare/flagship/web';

await OpenFeature.setProviderAndWait(new FlagshipClientProvider({ accountId, appId, streamFallback: 'polling' }));
OpenFeature.addHandler(ProviderEvents.ConfigurationChanged, ({ flagsChanged }) => render(flagsChanged));
```

Without credentials the provider evaluates public flags only, straight from the browser. Streams need credentials, so polling is the only way to see changes: `streamFallback: 'polling'` polls every 30 seconds. Without it, or an interval, the provider evaluates at initialization and on context changes and makes no background requests. A flag that isn't public resolves to the caller's default with `FLAG_NOT_FOUND`. Use `fallbackPollInterval` to change the interval.

A public flag exposes its evaluated value and metadata to anyone, never its targeting rules. Mark a flag public only if that is acceptable.

Public requests are rate limited per IP address, so visitors behind one NAT or CDN share a limit. Use an interval of 30 seconds or more on pages with many visitors.

Nothing is fatal in public mode. While the provider polls, nothing needs a page reload:

| Response                                   | Provider status                         | What the provider does                                                                     |
| ------------------------------------------ | --------------------------------------- | ------------------------------------------------------------------------------------------ |
| `429`, or `503` with `Retry-After`         | `PROVIDER_STALE`                        | Keeps serving the cache and waits for `Retry-After`. `PROVIDER_READY` on the next success. |
| `503` without `Retry-After`, network error | `PROVIDER_STALE`                        | Backs off from the polling interval up to 5 minutes.                                       |
| `401` (the app has no public flags)        | `PROVIDER_ERROR`                        | Clears the cache and polls at 5 times the interval, at least every 2 minutes.              |
| `400` (invalid context)                    | `PROVIDER_ERROR` with the server's text | Sends nothing more until the context changes.                                              |

The wait after a `Retry-After` is never shorter than the server asked for; it is spread upwards by up to 10% so that clients don't all return at once.

After the page stays hidden for `inactivityDelaySec` (default 120 seconds), polling pauses. That includes a page that is already hidden when the provider initializes, such as a tab opened in the background. When the page becomes visible again, the provider refetches unconditionally and resumes.

### Credentials: streams with an optional polling fallback

```typescript
new FlagshipClientProvider({ accountId, appId, authToken }); // streams only
new FlagshipClientProvider({ accountId, appId, authToken, streamFallback: 'polling' }); // poll every 60 s while no stream works
new FlagshipClientProvider({ accountId, appId, authToken, fallbackPollInterval: 120_000 }); // the same, every 120 s
```

The provider connects to every event stream the server advertises. By default it waits for a stream and never polls: if the server advertises none, it sees changes only when it evaluates again, for example when the page becomes visible. With the fallback on, it polls the authenticated endpoint when:

- the server advertises no stream, or the stream endpoint answers `429`: at once;
- a stream fails or can't reconnect twice in a row: after the second failure, so a single drop that reconnects never starts polling.

Each fallback poll also asks for a stream, and streams keep reconnecting between polls. When a stream opens, polling stops. An authenticated provider never polls the public endpoint. During the fallback a `429`, a `503` or a network error reports `PROVIDER_STALE` as above, and a `401` or `403` is fatal.

`fallbackPollInterval` sets how often the provider polls, not every request it makes. While an advertised stream keeps failing, the provider retries it with a backoff of 0.5 to 30 seconds, and each retry first refetches the flags to get a fresh stream URL.

If `initialize()` or a context change fails for another reason than a `401` or `403`, the provider reports `PROVIDER_ERROR` and retries at the fallback interval, backing off up to 5 minutes; the first success emits `PROVIDER_READY` and connects the advertised streams. Without the fallback it doesn't retry.

The standard `EventSource` doesn't report the status of a failed connection, so in browsers a `429` from the stream endpoint is treated like any other failure and starts the fallback after the second one.

When a change event arrives, the provider refreshes its cache before it emits `PROVIDER_CONFIGURATION_CHANGED`. It forwards the event's `etag` and `lastModified` as the `flagConfigEtag` and `flagConfigLastModified` query parameters. After the page stays hidden for the stream's inactivity delay, the provider closes the stream; when the page becomes visible again, it refetches unconditionally and reconnects.

### Polling instead of streams

```typescript
new FlagshipClientProvider({ accountId, appId, authToken, changeDetection: 'polling', pollInterval: 30_000 }); // every flag
new FlagshipClientProvider({ accountId, appId, changeDetection: 'polling', pollInterval: 30_000 }); // public flags only
```

For code that can't hold a long-lived connection. The provider never opens a stream, and `streamFallback` doesn't apply.

`FlagshipServerProvider` asks the server on every evaluation, so it has nothing to poll. Without credentials it evaluates public flags through the public endpoint.

### Browser with a backend proxy

```typescript
new FlagshipClientProvider({ ofrepBaseUrl: '/api/flagship' });
```

A relative `ofrepBaseUrl` or `endpoint` resolves against the page origin, so it needs a browser; elsewhere, pass an absolute URL.

To evaluate private flags in a browser, keep the token on your backend and forward `/api/flagship/ofrep/v1/...` to `https://api.cloudflare.com/client/v4/accounts/{accountId}/flagship/apps/{appId}/ofrep/v1/...` with it. The provider can't see whether the proxy adds credentials, so it behaves as authenticated: it streams when a response advertises a stream, and, with the fallback on, polls the same URL every `fallbackPollInterval` while there's none. The browser connects to the stream host directly, so the proxy holds no long-lived connections.

A minimal proxy for a `fetch`-style server:

```typescript
const upstreamBase = `https://api.cloudflare.com/client/v4/accounts/${ACCOUNT_ID}/flagship/apps/${APP_ID}`;

export async function flagshipProxy(request: Request): Promise<Response> {
  // Authorize the signed-in user before forwarding.
  const url = new URL(request.url);
  const headers = new Headers({ Authorization: `Bearer ${FLAGSHIP_TOKEN}` });
  for (const name of ['Content-Type', 'If-None-Match', 'Flagship-Event-Stream', 'Origin']) {
    const value = request.headers.get(name);
    if (value) headers.set(name, value);
  }
  const upstream = await fetch(upstreamBase + url.pathname.replace(/^\/api\/flagship/, '') + url.search, {
    method: request.method,
    headers,
    body: request.method === 'POST' ? await request.text() : undefined,
  });
  const responseHeaders = new Headers({ 'Cache-Control': 'no-store' });
  for (const name of ['Content-Type', 'ETag', 'Retry-After']) {
    const value = upstream.headers.get(name);
    if (value) responseHeaders.set(name, value);
  }
  return new Response(upstream.body, { status: upstream.status, headers: responseHeaders });
}
```

| The proxy must                                                                      | Otherwise                                              |
| ----------------------------------------------------------------------------------- | ------------------------------------------------------ |
| Forward the `Flagship-Event-Stream` request header                                  | No stream is advertised; only polling sees changes     |
| Forward the browser's `Origin` header                                               | No stream is advertised for browser requests           |
| Forward `If-None-Match`, and return `ETag` and `304` unchanged                      | Every poll returns a full body                         |
| Forward the query string, including `flagConfigEtag`                                | A refetch after a change can return a previous version |
| Return the response body unchanged, including `eventStreams` and `metadata.version` | No stream, or refetch hints that don't match           |
| Not cache responses that contain `eventStreams`, which carry a short-lived token    | Clients get expired stream URLs                        |
| Keep the token server-side, and authorize the browser user before forwarding        | Anyone who can reach the proxy can evaluate every flag |

If no response advertises a stream, the provider polls if the fallback is on and, with `logging: true`, warns once.

#### Use a custom public URL

If `ofrepBaseUrl` or `endpoint` serves an app's public routes, set `public: true`:

```typescript
new FlagshipClientProvider({
  ofrepBaseUrl: 'https://flags.example.com/apps/app-abc123/public',
  public: true,
  fallbackPollInterval: 30_000,
});
```

The provider keeps your URL and otherwise behaves as it does without credentials: it sends no credentials or custom headers, doesn't ask for an event stream, and treats a `401` as an app without public flags instead of a fatal error.

To use any other OFREP-compatible server, pass its `ofrepBaseUrl` and `headers`. The client provider's default request timeout is 10 seconds. Instead of forwarding `Origin`, a backend can also broker stream URLs itself, as described in [Broker browser SSE stream URLs](#broker-browser-sse-stream-urls).

### What each setup sees

| Setup                                         | Private flags | Public flags | Latency of a change                       |
| --------------------------------------------- | ------------- | ------------ | ----------------------------------------- |
| Credentials, streams                          | Yes           | Yes          | About 1 s                                 |
| Credentials, streams, fallback active         | Yes           | Yes          | Up to `fallbackPollInterval`              |
| Credentials, polling                          | Yes           | Yes          | Up to `pollInterval`                      |
| No credentials, polling                       | No            | Yes          | Up to the polling interval (30 s default) |
| Browser with a backend proxy, streams         | Yes           | Yes          | About 1 s                                 |
| Browser with a backend proxy, fallback active | Yes           | Yes          | Up to `fallbackPollInterval`              |

### Checking the current state

```typescript
const { access, mode, fallback, reason, since } = provider.changeDetection;
// { access: 'authenticated', mode: 'polling', fallback: true, reason: 'stream unavailable', since: Date }
```

`access` is `'authenticated'`, `'public'` or `'proxied'`; `mode` is `'stream'`, `'polling'` or `'none'`. `mode` is `'stream'` from the moment the provider connects to an advertised stream, and `'none'` after the server rejects its credentials. `fallback` is true while polling stands in for a stream, including without credentials (`reason: 'no credentials'`). Use it to show "live" or "refreshing every 60 s", or to spot a provider that is in public mode by mistake. `TelemetryHook` records `access` and `changeDetectionMode` on its events when it is created with `{ provider }`.

With `logging: true`, the provider logs once when it starts in public mode, once when real-time updates are lost and once when they resume. Polls are logged only when they fail.

After a change event, the provider refetches until the server answers, waiting up to 30 seconds between attempts. If the change was already replaced, it applies the later version. If the server still returns the version from before the change, the provider retries up to five times and then waits for the next event.

Event stream URLs can carry credentials such as short-lived tokens. Don't log or store them.

Local-evaluation server providers emit `PROVIDER_CONFIGURATION_CHANGED` after a changed definitions snapshot has been applied. Binding providers can lazily invalidate cached evaluations when the platform binding exposes `getConfigurationVersion()`.

## Features

| Feature               | Description                                                                     |
| --------------------- | ------------------------------------------------------------------------------- |
| OpenFeature compliant | Implements the CNCF OpenFeature specification                                   |
| Workers binding       | Native wrangler binding support — zero HTTP overhead, no auth tokens            |
| Server + client       | Async per-request (server) and sync cache-based (browser) providers             |
| Server providers      | `FlagshipServerProvider` works via HTTP, local evaluation, or wrangler binding  |
| Local evaluation      | In-process evaluation from downloaded definitions (`localEvaluation: true`)     |
| All flag types        | Boolean, string, number, and object (JSON)                                      |
| Authentication        | `authToken` option adds `Authorization: Bearer` to every request (HTTP only)    |
| Change detection      | Event streams with an opt-in polling fallback; public flags need no credentials |
| Logging               | `logging` option surfaces fetch errors and cache misses (off by default)        |
| Response caching      | Opt-in per-context TTL + LRU cache via `cacheTtl` (off by default)              |
| Retries + timeouts    | Configurable retry logic with `AbortController`-based timeouts (HTTP only)      |
| Custom transport      | Inject `fetch` per client or per call — no global mutation (HTTP only)          |
| Cancellation          | Caller `AbortSignal` aborts the in-flight request, never retried (HTTP only)    |
| Hooks                 | Built-in `LoggingHook` and `TelemetryHook`                                      |
| Tree-shakeable        | Server and client bundles are fully isolated                                    |
| TypeScript            | Strict types throughout                                                         |

## Packages

| Export                        | Description                      | Peer dependency           |
| ----------------------------- | -------------------------------- | ------------------------- |
| `@cloudflare/flagship`        | Core client, types, errors       | None                      |
| `@cloudflare/flagship/server` | `FlagshipServerProvider` + hooks | `@openfeature/server-sdk` |
| `@cloudflare/flagship/web`    | `FlagshipClientProvider`         | `@openfeature/web-sdk`    |

## Documentation

- [API reference](./API.md)
- [OpenFeature specification](https://openfeature.dev/specification/)
- [Examples](./examples/)

## Development

```bash
pnpm install         # install dependencies
pnpm run dev         # watch mode
pnpm run test        # run tests
pnpm run build       # build for distribution
```

## Contributing

Contributions are welcome. Please open an issue first to discuss what you'd like to change. See the [repository](https://github.com/cloudflare/flagship) for more details.

## License

[Apache-2.0](../../LICENSE)
