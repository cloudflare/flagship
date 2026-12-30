import { FLAGSHIP_DEFAULT_BASE_URL } from './types.js';
import type { FlagshipAccessMode, FlagshipProviderOptions } from './types.js';

/** Polling intervals below this are raised to it. */
export const MIN_POLL_INTERVAL_MS = 5000;
/** Default stream-fallback polling interval with credentials or through a proxy. */
export const DEFAULT_FALLBACK_POLL_INTERVAL_MS = 60_000;
/** Default polling interval without credentials. */
export const DEFAULT_PUBLIC_POLL_INTERVAL_MS = 30_000;

export const PUBLIC_FLAG_NOT_FOUND_MESSAGE =
	'Flag not found, or not public. This provider has no credentials, so it can only evaluate public flags.';

/**
 * Derives the access mode from configuration. It is fixed for the lifetime of a provider.
 *
 * - `public: true`: `'public'`, whichever URL is configured.
 * - `endpoint`, `ofrepBaseUrl` or a custom `fetch`: `'proxied'`. The URL is used as given,
 *   because a backend proxy or service binding may add credentials the SDK cannot see.
 * - `appId` + `accountId` with `authToken` or an `Authorization` header: `'authenticated'`.
 * - `appId` + `accountId` with neither: `'public'`.
 */
export function resolveAccessMode(
	options: FlagshipProviderOptions & { ofrepBaseUrl?: string; headers?: Record<string, string>; public?: boolean },
): FlagshipAccessMode {
	if (options.public) {
		return 'public';
	}
	if (options.endpoint || options.ofrepBaseUrl !== undefined || options.fetch) {
		return 'proxied';
	}
	if (options.authToken || hasAuthorization(options.headers) || hasAuthorization(options.fetchOptions?.headers)) {
		return 'authenticated';
	}
	return 'public';
}

function hasAuthorization(headers: HeadersInit | undefined): boolean {
	return headers !== undefined && new Headers(headers).has('Authorization');
}

/**
 * Rewrites `appId` + `accountId` options to the public evaluation routes:
 * `…/apps/{appId}/public/evaluate` and `…/apps/{appId}/public/ofrep/v1/evaluate/flags`.
 *
 * Public routes take no credentials and, in browsers, allow only the `Content-Type` and
 * `If-None-Match` request headers. Configured headers are therefore dropped, request bodies
 * are sent as `text/plain` so they need no CORS preflight, and cookies are omitted by default.
 * An explicit `endpoint` is kept, with the same request settings. Options without an `endpoint` or
 * both `appId` and `accountId` are returned unchanged, so the client reports the missing field.
 */
export function toPublicOptions<T extends FlagshipProviderOptions>(options: T): T {
	const { appId, accountId, baseUrl } = options;
	let endpoint = options.endpoint;
	if (appId) {
		if (!accountId || endpoint) {
			return options;
		}
		const base = (baseUrl || FLAGSHIP_DEFAULT_BASE_URL).replace(/\/+$/, '');
		endpoint = `${base}/client/v4/accounts/${encodeURIComponent(accountId)}/flagship/apps/${encodeURIComponent(appId)}/public/evaluate`;
	}
	if (!endpoint) {
		return options;
	}
	return {
		...options,
		appId: undefined,
		baseUrl: undefined,
		authToken: undefined,
		endpoint,
		fetchOptions: {
			...options.fetchOptions,
			credentials: options.fetchOptions?.credentials ?? 'omit',
			headers: { 'Content-Type': 'text/plain;charset=UTF-8' },
		},
	};
}

/** True when public mode will drop request headers the caller configured. */
export function hasCustomHeaders(options: FlagshipProviderOptions & { headers?: Record<string, string> }): boolean {
	return [...new Headers(options.headers).keys(), ...new Headers(options.fetchOptions?.headers).keys()].length > 0;
}

/**
 * Normalizes a polling interval option. Unset, non-finite and non-positive values resolve to
 * `undefined`; values under the minimum are raised to it and reported through `onRaised`.
 */
export function resolvePollInterval(value: number | undefined, onRaised: () => void): number | undefined {
	if (value === undefined || !Number.isFinite(value) || value <= 0) {
		return undefined;
	}
	if (value < MIN_POLL_INTERVAL_MS) {
		onRaised();
		return MIN_POLL_INTERVAL_MS;
	}
	return value;
}

/** Spreads a delay by ±10% so clients that started together do not poll together. */
export function withJitter(delay: number): number {
	return delay * (0.9 + Math.random() * 0.2);
}

/** The longest delay a timer accepts. Longer ones overflow a 32-bit integer and fire at once. */
export const MAX_TIMER_DELAY_MS = 2 ** 31 - 1;

/** Bounds a delay to what `setTimeout` accepts, so a very long wait never becomes an immediate one. */
export function clampTimerDelay(delay: number): number {
	return Number.isFinite(delay) ? Math.min(Math.max(delay, 0), MAX_TIMER_DELAY_MS) : MAX_TIMER_DELAY_MS;
}

/**
 * Spreads a server-requested wait upwards by up to 10%, so clients that were given the
 * same `Retry-After` do not all return at the same instant. Never earlier than asked.
 */
export function withRetryAfterJitter(wait: number): number {
	return wait * (1 + Math.random() * 0.1);
}

/** Formats milliseconds as seconds for log and event messages, e.g. `30 s`. */
export function formatSeconds(ms: number): string {
	return `${Math.round(ms / 100) / 10} s`;
}
