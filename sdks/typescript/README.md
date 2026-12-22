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
- See [`examples/server-local.ts`](./examples/server-local.ts).

## Quick start — browser

Keep your Flagship credential in your application backend, not in browser code. This example assumes your backend proxies the evaluation routes under `/api/flagship` and brokers SSE stream URLs.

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

### Change detection

`FlagshipClientProvider` is an [OFREP static-context provider](https://github.com/open-feature/protocol/blob/main/guideline/static-context-provider.md): it evaluates every flag for the current context in one bulk request and resolves flags from that cache. It detects configuration changes as [OFREP ADR-0008](https://github.com/open-feature/protocol/blob/main/service/adrs/0008-sse-for-bulk-evaluation-changes.md) and [ADR-0010](https://github.com/open-feature/protocol/blob/main/service/adrs/0010-disable-default-polling-for-static-context-providers.md) describe:

| `changeDetection` | Behavior                                                                                                         |
| ----------------- | ---------------------------------------------------------------------------------------------------------------- |
| `'sse'` (default) | Connects to every event stream the server advertises. Without a stream, refreshes when the page becomes visible. |
| `'polling'`       | Ignores event streams. Refreshes every `pollInterval` milliseconds and when the page becomes visible.            |
| `'none'`          | Refreshes only on `initialize()` and context changes.                                                            |

`pollInterval` defaults to `0`, which disables timer polling. In `'sse'` mode, a positive `pollInterval` polls only while no stream is connected.

When a change event arrives, the provider refreshes its cache before it emits `PROVIDER_CONFIGURATION_CHANGED`. It forwards the event's `etag` and `lastModified` as the `flagConfigEtag` and `flagConfigLastModified` query parameters, and revalidates other refreshes with the stored response `ETag`. After the page stays hidden for the stream's inactivity delay (`inactivityDelaySec`, default 120 seconds), the provider closes the stream; when the page becomes visible again, it refetches unconditionally and reconnects. A `429` response pauses requests until its `Retry-After` time, and a `401` or `403` moves the provider to `FATAL`.

To use any OFREP-compatible server, pass `ofrepBaseUrl` (the URL up to, but not including, `/ofrep`) and `headers` instead of `appId` or `endpoint`. The provider's default request timeout is 10 seconds.

Event stream URLs can carry credentials such as short-lived tokens. Don't log or store them.

Local-evaluation server providers emit `PROVIDER_CONFIGURATION_CHANGED` after a changed definitions snapshot has been applied. Binding providers can lazily invalidate cached evaluations when the platform binding exposes `getConfigurationVersion()`.

## Features

| Feature               | Description                                                                    |
| --------------------- | ------------------------------------------------------------------------------ |
| OpenFeature compliant | Implements the CNCF OpenFeature specification                                  |
| Workers binding       | Native wrangler binding support — zero HTTP overhead, no auth tokens           |
| Server + client       | Async per-request (server) and sync cache-based (browser) providers            |
| Server providers      | `FlagshipServerProvider` works via HTTP, local evaluation, or wrangler binding |
| Local evaluation      | In-process evaluation from downloaded definitions (`localEvaluation: true`)    |
| All flag types        | Boolean, string, number, and object (JSON)                                     |
| Authentication        | `authToken` option adds `Authorization: Bearer` to every request (HTTP only)   |
| Logging               | `logging` option surfaces fetch errors and cache misses (off by default)       |
| Response caching      | Opt-in per-context TTL + LRU cache via `cacheTtl` (off by default)             |
| Retries + timeouts    | Configurable retry logic with `AbortController`-based timeouts (HTTP only)     |
| Custom transport      | Inject `fetch` per client or per call — no global mutation (HTTP only)         |
| Cancellation          | Caller `AbortSignal` aborts the in-flight request, never retried (HTTP only)   |
| Hooks                 | Built-in `LoggingHook` and `TelemetryHook`                                     |
| Tree-shakeable        | Server and client bundles are fully isolated                                   |
| TypeScript            | Strict types throughout                                                        |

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
