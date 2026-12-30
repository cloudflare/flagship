/// <reference types="@cloudflare/workers-types" />

/** Default base URL for the Flagship API. */
export const FLAGSHIP_DEFAULT_BASE_URL = 'https://api.cloudflare.com';

/**
 * Configuration options for Flagship providers.
 *
 * Provide either `appId` + `accountId` (recommended) or `endpoint` (for full control).
 *
 * @example Using appId + accountId (recommended)
 * { appId: 'app-abc123', accountId: 'your-account-id', authToken: 'your-token' }
 *
 * @example Using appId with custom base URL for local dev
 * { appId: 'app-abc123', accountId: 'your-account-id', baseUrl: 'http://localhost:8787' }
 *
 * @example Using endpoint for full control
 * { endpoint: 'http://localhost:8787/v1/my-account/apps/app-abc123/evaluate' }
 */
export interface FlagshipProviderOptions {
	/**
	 * Your Flagship app ID. The SDK constructs the evaluation URL automatically.
	 * Mutually exclusive with `endpoint`.
	 */
	appId?: string;

	/**
	 * Base URL for the Flagship API. Only used with `appId`.
	 * @default 'https://api.cloudflare.com'
	 */
	baseUrl?: string;

	/**
	 * Account ID for multi-tenant routing. Required when using `appId`.
	 */
	accountId?: string;

	/**
	 * Evaluation endpoint. Mutually exclusive with `appId`.
	 * Accepts an absolute URL or a root-relative path. Relative paths are
	 * only supported by `FlagshipClientProvider` and are resolved against
	 * `window.location.origin`.
	 */
	endpoint?: string;

	/**
	 * Enable SDK-level logging. When `false` (the default), the SDK produces no
	 * console output of its own — all internal `debug`, `warn`, and `error` calls
	 * are suppressed. Set to `true` to surface evaluation debug info and errors in
	 * the console, which can be helpful during development or debugging.
	 *
	 * Note: this only controls logs emitted directly by the Flagship SDK.
	 * OpenFeature's own framework-level logs are controlled separately via
	 * `OpenFeature.setLogger(...)`.
	 *
	 * @default false
	 */
	logging?: boolean;

	/**
	 * Bearer token for authenticating requests to the Flagship API.
	 * When set, an `Authorization: Bearer <token>` header is automatically
	 * added to every request.
	 *
	 * If you also supply an `Authorization` header via `fetchOptions.headers`,
	 * the explicit header takes precedence and `authToken` is ignored for
	 * that header slot.
	 *
	 * A provider given `appId` and `accountId` with neither `authToken` nor an
	 * `Authorization` header has no credentials: it evaluates through the public
	 * endpoint, which serves only flags marked public, and sends no configured
	 * headers. This does not apply with `endpoint` or a custom `fetch`, which are
	 * used as given.
	 *
	 * @example
	 * { appId: 'app-abc123', accountId: 'my-account', authToken: 'my-secret-token' }
	 */
	authToken?: string;

	/**
	 * Custom fetch options applied to every request (e.g. custom headers).
	 * Headers provided here are merged with any headers derived from other
	 * options (e.g. `authToken`), with values in `fetchOptions.headers`
	 * taking precedence.
	 *
	 * A `signal` provided here is merged with the request timeout and with any
	 * per-call signal — it is never dropped.
	 */
	fetchOptions?: RequestInit;

	/**
	 * Custom `fetch` implementation used for every request. Defaults to
	 * `globalThis.fetch`, resolved at call time so a host that installs a
	 * polyfill after construction still works. The SDK never assigns to
	 * `globalThis.fetch`.
	 *
	 * Useful for routing evaluations through a Cloudflare Workers service
	 * binding, or for stubbing the transport in tests without touching globals.
	 *
	 * @example
	 * { appId: 'app-abc123', accountId: 'my-account', fetch: env.FLAGS_SERVICE.fetch.bind(env.FLAGS_SERVICE) }
	 */
	fetch?: typeof globalThis.fetch;

	/**
	 * Request timeout in milliseconds.
	 * @default 5000
	 */
	timeout?: number;

	/**
	 * Number of retry attempts on transient errors. Capped at 10.
	 *
	 * Only retryable failures are retried — see `FlagshipError.retryable`.
	 * Terminal responses (e.g. 400, 401, 403, 404) and caller aborts are
	 * propagated immediately.
	 * @default 1
	 */
	retries?: number;

	/**
	 * Fixed delay in milliseconds between retry attempts. Capped at 30 000.
	 * @default 1000
	 */
	retryDelay?: number;
}

/**
 * Per-call options accepted by `FlagshipClient.evaluate`.
 *
 * Both fields are optional and additive — omitting them preserves the
 * client-level configuration exactly.
 */
export interface FlagshipRequestOptions {
	/**
	 * Overrides the client-level `fetch` for this call only.
	 */
	fetch?: typeof globalThis.fetch;

	/**
	 * Caller cancellation signal. Aborting it aborts the underlying HTTP
	 * request, not just the pending promise. The signal is merged with the
	 * request timeout and with `fetchOptions.signal`, so whichever fires first
	 * wins.
	 *
	 * A caller abort rejects with `FlagshipErrorCode.ABORTED` and is never
	 * retried. An already-aborted signal rejects without issuing a request.
	 */
	signal?: AbortSignal;
}

/** Per-request options for a backend that brokers browser SSE stream URLs. */
export interface FlagshipEventStreamRequestOptions extends FlagshipRequestOptions {
	/**
	 * Validated browser origin to bind a fresh SSE stream URL to.
	 *
	 * Backend use only: browsers set their own Origin header. Supplying this
	 * option requests a stream descriptor and disables conditional revalidation
	 * for this call, so an unchanged configuration can still yield a fresh stream URL.
	 * Use a canonical HTTPS origin, or a loopback HTTP origin for local development.
	 * Validate this against your application's origin policy; do not blindly
	 * forward an untrusted value.
	 */
	browserOrigin?: string;
}

/**
 * Configuration options for `FlagshipClientProvider` (browser / static-context environments).
 */
export interface FlagshipClientProviderOptions extends FlagshipProviderOptions {
	/**
	 * @deprecated Ignored. The provider evaluates every flag in a single request
	 * during `initialize()` and on every `onContextChange()`.
	 */
	prefetchFlags?: Array<string>;
	/**
	 * Base URL of any OFREP-compatible flag management system, up to but not
	 * including the `/ofrep` path segment. Mutually exclusive with `appId` and
	 * `endpoint`.
	 *
	 * @example 'https://flags.example.com'
	 */
	ofrepBaseUrl?: string;
	/**
	 * Set to `true` when `ofrepBaseUrl` or `endpoint` serves an app's public routes. The provider then
	 * behaves as it does with `appId` and `accountId` but no credentials: it sends no credentials or
	 * custom headers, never asks for an event stream, and treats a `401` as an app without public
	 * flags. Without it, a custom URL is treated as a proxy that may add credentials.
	 *
	 * @default false
	 */
	public?: boolean;
	/**
	 * Headers sent with every OFREP request, such as `Authorization`. Headers in
	 * `fetchOptions.headers` take precedence.
	 */
	headers?: Record<string, string>;
	/**
	 * Milliseconds between polls with `changeDetection: 'polling'`. Each poll
	 * re-evaluates every flag for the current context and emits
	 * `PROVIDER_CONFIGURATION_CHANGED` when results change. Values under 5000 are
	 * raised to 5000. When unset, `'polling'` uses `fallbackPollInterval`.
	 *
	 * With `changeDetection: 'sse'`, setting it turns the stream fallback on, and
	 * it is the fallback's interval when `fallbackPollInterval` is unset.
	 */
	pollInterval?: number;
	/**
	 * How the provider detects configuration changes after initialization.
	 *
	 * - `'sse'` (default): connect to event streams advertised by the server and
	 *   refresh when notified. While no stream is working, fall back as
	 *   `streamFallback` says. Without credentials there is never a stream, so
	 *   the fallback is always active.
	 * - `'polling'`: never open a stream; poll every `pollInterval` milliseconds.
	 * - `'none'`: refresh only on `initialize()` and context changes.
	 *
	 * With credentials every poll goes to the authenticated endpoint; without,
	 * to the public endpoint, which returns public flags only.
	 *
	 * @default 'sse'
	 */
	changeDetection?: 'sse' | 'polling' | 'none';
	/**
	 * What a `changeDetection: 'sse'` provider does while it has no working
	 * event stream: `'polling'` re-evaluates every `fallbackPollInterval`
	 * milliseconds until a stream opens; `'none'` waits for a stream. Without
	 * credentials there is never a stream, so `'none'` makes no background requests.
	 *
	 * @default 'polling' when `fallbackPollInterval` or `pollInterval` is set, otherwise 'none'
	 */
	streamFallback?: 'polling' | 'none';
	/**
	 * Milliseconds between polls while the stream fallback is active. Setting it
	 * turns the fallback on, unless `streamFallback` is `'none'`. Values under
	 * 5000 are raised to 5000.
	 *
	 * @default 60_000 with credentials or a custom endpoint, 30_000 without credentials
	 */
	fallbackPollInterval?: number;
	/** `EventSource` implementation. Defaults to `globalThis.EventSource`. */
	eventSource?: typeof EventSource;
	/**
	 * Seconds a hidden page keeps its event stream open before closing it.
	 * Overrides the server's `inactivityDelaySec`; the default is 120.
	 */
	inactivityDelaySec?: number;
}

/**
 * Which endpoint a provider talks to, derived once from its configuration.
 *
 * - `'authenticated'`: `appId` + `accountId` with `authToken` or an `Authorization` header. Every flag.
 * - `'public'`: `appId` + `accountId` without credentials, or `public: true`. Public flags only, no event streams.
 * - `'proxied'`: `endpoint`, `ofrepBaseUrl` or a custom `fetch`. The URL is used as given and the
 *   provider behaves as authenticated, because a proxy may add credentials the SDK cannot see.
 */
export type FlagshipAccessMode = 'authenticated' | 'public' | 'proxied';

/** How a provider currently learns about configuration changes. See `provider.changeDetection`. */
export interface FlagshipChangeDetectionStatus {
	access: FlagshipAccessMode;
	/** `'stream'`: an event stream; `'polling'`: periodic refreshes; `'none'`: no background refresh. */
	mode: 'stream' | 'polling' | 'none';
	/** True while polling stands in for an event stream, including the always-on fallback without credentials. */
	fallback: boolean;
	/** Why there is no event stream, e.g. `'no credentials'` or `'no event stream advertised'`. */
	reason?: string;
	/** When the provider entered this state. */
	since: Date;
}

export interface FlagshipEventStream {
	type: string;
	url?: string;
	endpoint?: { origin?: string; requestUri: string };
	inactivityDelaySec?: number;
}

export interface FlagshipBulkEvaluationResponse {
	flags: Array<FlagshipBulkEvaluationResult>;
	eventStreams?: Array<FlagshipEventStream>;
	metadata?: { version?: string };
	etag?: string;
}

export interface FlagshipDefinitionsResponse {
	// Definitions are validated as EvalFlag objects at the local-evaluation boundary.
	// oxlint-disable-next-line quality/no-unsafe-dictionary-type
	flags: Record<string, unknown>;
	etag: string;
	eventStreams?: Array<FlagshipEventStream>;
	metadata?: { version?: string };
}

/**
 * One entry of a bulk evaluation response. A failed flag carries `errorCode`
 * and `errorDetails`; a disabled flag omits `value` and `variant`.
 */
export interface FlagshipBulkEvaluationResult {
	key: string;
	value?: unknown;
	variant?: string;
	reason?: string;
	metadata?: Record<string, string | number | boolean>;
	errorCode?: string;
	errorDetails?: string;
}

/**
 * A single entry in the client provider's in-memory flag cache.
 */
export type CachedFlag = Omit<FlagshipBulkEvaluationResult, 'key'>;

/**
 * Shape of a successful response from the Flagship evaluation API.
 * Mirrors the data-plane's `EvaluateResult` contract exactly — every field
 * except `metadata` is always present on a 200 response.
 */
export interface FlagshipEvaluationResponse {
	flagKey: string;
	value: unknown;
	/** The variation key that was served (e.g. `'on'`, `'off'`, `'v2'`). */
	variant: string;
	/**
	 * Why this value was returned:
	 * - `STATIC`          — the flag is enabled and has no rules; the default variation was served
	 * - `TARGETING_MATCH` — a rule matched the evaluation context
	 * - `SPLIT`           — a percentage rollout rule matched
	 * - `DEFAULT`         — no rule matched; the default variation was served
	 * - `DISABLED`        — the flag is disabled
	 */
	reason: 'STATIC' | 'TARGETING_MATCH' | 'DEFAULT' | 'DISABLED' | 'SPLIT';
	/** Flag metadata configured in Flagship. Omitted when the flag has none. */
	metadata?: Record<string, string | number | boolean>;
}

// ---------------------------------------------------------------------------
// Flagship Wrangler Binding types
//
// Re-exported from @cloudflare/workers-types so consumers don't need to
// install the full workers-types package just for typing `env.FLAGS`.
// ---------------------------------------------------------------------------

/**
 * Shape of the Flagship wrangler binding exposed on `env` in Cloudflare Workers.
 *
 * This is an alias for the `Flagship` class from `@cloudflare/workers-types`.
 * The binding communicates directly with the Flagship service via workerd RPC —
 * no HTTP overhead, no auth tokens required. Configure it in `wrangler.json`:
 *
 * ```jsonc
 * {
 *   "flagship": [
 *     { "binding": "FLAGS", "app_id": "<your-app-id>" }
 *   ]
 * }
 * ```
 */
export type FlagshipBinding = Flagship & {
	getConfigurationVersion?(): Promise<string | null>;
};

/**
 * Evaluation details returned by the Flagship binding's `*Details` methods.
 * Contains the resolved value along with metadata about why that value was
 * chosen.
 *
 * This is an alias for the `FlagshipEvaluationDetails` interface from
 * `@cloudflare/workers-types`.
 */
export type FlagshipBindingEvaluationDetails<T> = FlagshipEvaluationDetails<T>;

/**
 * Configuration for `FlagshipServerProvider` when using a wrangler binding.
 *
 * In this mode the provider delegates all evaluations to the Flagship binding
 * on `env`, bypassing HTTP entirely. No `appId`, `accountId`, or `authToken`
 * is required — the binding handles authentication and routing.
 *
 * @example
 * ```typescript
 * new FlagshipServerProvider({ binding: env.FLAGS })
 * ```
 */
export interface FlagshipBindingProviderOptions {
	/** The Flagship binding from the Worker's `env` object. */
	binding: FlagshipBinding;

	/**
	 * Enable SDK-level logging.
	 * @default false
	 */
	logging?: boolean;

	configurationVersionCheckInterval?: number;
}

/**
 * Opt-in server-side response cache options. Caching is disabled unless
 * `cacheTtl` is set to a positive value. A cache entry is keyed by flag key,
 * expected type, and the full evaluation context, so distinct contexts never
 * share a cached value. Eviction is TTL-based with an LRU bound on size.
 */
export interface FlagshipCacheOptions {
	/**
	 * Time-to-live for cached evaluations, in milliseconds. Enables caching when
	 * greater than `0`. Cached values may be up to this stale before a fresh
	 * evaluation is performed.
	 * @default undefined (caching disabled)
	 */
	cacheTtl?: number;

	/**
	 * Maximum number of cached entries. The least-recently-used entry is evicted
	 * once the limit is exceeded. Only used when `cacheTtl` is set.
	 * @default 1000
	 */
	cacheMaxSize?: number;
}

/**
 * Local in-process evaluation options for `FlagshipServerProvider`.
 *
 * When enabled, the provider downloads flag definitions once at initialize,
 * evaluates flags in-process, and refreshes definitions in the background
 * (lazy stale-while-revalidate on evaluate).
 *
 * Requires a token with app **read** permission (not evaluate). Local mode is
 * incompatible with `binding` and with `cacheTtl`.
 */
export interface FlagshipLocalEvaluationOptions {
	/**
	 * Enable local in-process evaluation.
	 * @default false
	 */
	localEvaluation?: boolean;

	/**
	 * Minimum interval between background definition refreshes, in milliseconds.
	 * Refresh is lazy (triggered on evaluate) rather than a background timer,
	 * so it works in both Node and Cloudflare Workers.
	 * @default 30_000
	 */
	refreshInterval?: number;
	configurationEvents?: boolean;
	eventSource?: typeof EventSource;
	inactivityDelaySec?: number;
}

/**
 * Options accepted by `FlagshipServerProvider`.
 *
 * Provide **either** HTTP configuration (`appId`/`endpoint` + credentials) **or**
 * a wrangler `binding` — never both. The provider detects which mode to use
 * based on the presence of the `binding` field. Caching options apply to both
 * modes. Local evaluation options apply only to HTTP mode.
 */
export type FlagshipServerProviderOptions = (FlagshipProviderOptions | FlagshipBindingProviderOptions) &
	FlagshipCacheOptions &
	FlagshipLocalEvaluationOptions;

/**
 * Type guard: returns `true` when the options use binding mode.
 */
export function isBindingOptions(options: FlagshipServerProviderOptions): options is FlagshipBindingProviderOptions {
	return 'binding' in options && options.binding !== null && options.binding !== undefined;
}

// ---------------------------------------------------------------------------
// Error types
// ---------------------------------------------------------------------------

/**
 * Internal error codes produced by `FlagshipClient`.
 * These are mapped to OpenFeature `ErrorCode` values by the providers.
 */
export enum FlagshipErrorCode {
	/** HTTP or fetch-level failure (non-2xx status, connection refused, etc.) */
	NETWORK_ERROR = 'NETWORK_ERROR',
	/** The request was aborted because the configured timeout elapsed. */
	TIMEOUT_ERROR = 'TIMEOUT_ERROR',
	/** The request was aborted through a caller-supplied `AbortSignal`. */
	ABORTED = 'ABORTED',
	/** The response body was not a valid evaluation response. */
	PARSE_ERROR = 'PARSE_ERROR',
	/** The evaluation context contained complex values that cannot be serialized to query parameters. */
	INVALID_CONTEXT = 'INVALID_CONTEXT',
}

/**
 * Error thrown by `FlagshipClient` for all abnormal conditions.
 * Carries a `code` for programmatic handling and an optional `cause` which
 * is the underlying `Response` object for HTTP errors, allowing callers to
 * inspect the status code (e.g. to distinguish 404 → `FLAG_NOT_FOUND`).
 *
 * `retryable` tells callers whether the failure was transient. The SDK uses it
 * to decide whether to retry; consumers can use it to distinguish
 * "ask again later" (`true` — 408, 425, 429, 5xx, timeouts, connection
 * failures) from a definitive answer (`false` — 400, 401, 403, 404, other
 * terminal 4xx, caller aborts, unserializable context). Only a non-retryable
 * failure is safe to treat as authoritative and cache.
 */
export class FlagshipError extends Error {
	constructor(
		message: string,
		public code: FlagshipErrorCode,
		public cause?: unknown,
		public readonly retryable: boolean = false,
		public readonly errorCode?: string,
	) {
		super(message);
		this.name = 'FlagshipError';
		// Restore the prototype chain so `instanceof FlagshipError` works correctly
		// in environments that compile TypeScript to ES5.
		Object.setPrototypeOf(this, new.target.prototype);
	}
}
