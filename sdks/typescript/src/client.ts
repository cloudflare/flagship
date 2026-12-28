import type { EvaluationContext } from '@openfeature/core';
import { buildEvaluationUrl, normalizeEvaluationContext } from './context.js';
import { FlagshipError, FlagshipErrorCode, FLAGSHIP_DEFAULT_BASE_URL } from './types.js';
import type {
	FlagshipBulkEvaluationResponse,
	FlagshipBulkEvaluationResult,
	FlagshipDefinitionsResponse,
	FlagshipEvaluationResponse,
	FlagshipEventStreamRequestOptions,
	FlagshipProviderOptions,
	FlagshipRequestOptions,
} from './types.js';

interface ResolvedOptions {
	endpoint: string;
	/** Definitions URL used by local evaluation. `undefined` when not derived. */
	definitionsEndpoint: string | undefined;
	bulkEndpoint: string | undefined;
	fetchOptions: RequestInit;
	signal: AbortSignal | undefined;
	fetch: typeof globalThis.fetch | undefined;
	timeout: number;
	retries: number;
	retryDelay: number;
}

/** @internal */
export interface BulkFetchOptions extends FlagshipEventStreamRequestOptions {
	ifNoneMatch?: string;
	flagConfigEtag?: string;
	flagConfigLastModified?: number | string;
	requestEventStream?: boolean;
}

interface EvaluationRequest {
	url: string;
	init: RequestInit;
}

/**
 * Non-2xx statuses that represent a transient condition. Everything else in
 * the 4xx range is treated as a definitive answer and never retried.
 */
const RETRYABLE_STATUSES = new Set([408, 425, 429]);
const noop = (): void => {};

export class FlagshipClient {
	private readonly options: ResolvedOptions;

	constructor(options: FlagshipProviderOptions) {
		const fetchOptions = buildFetchOptions(options);
		const endpoint = resolveEndpoint(options);
		this.options = {
			endpoint,
			definitionsEndpoint: tryResolveDefinitionsEndpoint(options),
			bulkEndpoint: resolveBulkEndpoint(endpoint),
			fetchOptions,
			signal: fetchOptions.signal ?? undefined,
			fetch: options.fetch,
			timeout: options.timeout || 5000,
			retries: Math.min(options.retries !== undefined ? options.retries : 1, 10),
			retryDelay: Math.min(options.retryDelay !== undefined ? options.retryDelay : 1000, 30_000),
		};
	}

	/**
	 * Evaluate a flag with the given context.
	 *
	 * Primitive-only context uses query parameters. Structured context uses a JSON
	 * request body. Unsupported or cyclic values throw `FlagshipErrorCode.INVALID_CONTEXT`.
	 *
	 * `options.fetch` overrides the transport for this call, and
	 * `options.signal` cancels the in-flight HTTP request — aborting rejects
	 * with `FlagshipErrorCode.ABORTED` and is never retried.
	 */
	async evaluate(flagKey: string, context: EvaluationContext, options?: FlagshipRequestOptions): Promise<FlagshipEvaluationResponse> {
		const normalized = normalizeEvaluationContext(context);
		const request = normalized.requiresPost
			? buildPostRequest(this.options.endpoint, { flagKey, context: normalized.context }, this.options.fetchOptions)
			: {
					url: buildEvaluationUrl(this.options.endpoint, flagKey, normalized.context),
					init: this.options.fetchOptions,
				};
		const signals = [options?.signal, this.options.signal].filter((signal): signal is AbortSignal => Boolean(signal));
		const transport = options?.fetch ?? this.options.fetch ?? globalThis.fetch.bind(globalThis);

		return this.fetchWithRetry(request, this.options.retries, transport, signals, parseEvaluationResponse);
	}

	/**
	 * Evaluate every flag in the app for one context with a single OFREP bulk request.
	 *
	 * Per-flag failures are returned as items with an `errorCode`; request-level
	 * failures throw like `evaluate`.
	 *
	 * @internal
	 */
	async evaluateAll(context: EvaluationContext, options?: FlagshipRequestOptions): Promise<Array<FlagshipBulkEvaluationResult>> {
		return (await this.evaluateAllResponse(context, undefined, options)).flags;
	}

	async evaluateAllResponse(
		context: EvaluationContext,
		flagConfigEtag?: string,
		options?: FlagshipEventStreamRequestOptions,
		requestEventStream = false,
	): Promise<FlagshipBulkEvaluationResponse> {
		const endpoint = this.options.bulkEndpoint;
		if (!endpoint) {
			throw new Error('Flagship: bulk evaluation requires an endpoint ending in /evaluate, or appId and accountId.');
		}
		const url = new URL(endpoint);
		if (flagConfigEtag) {
			url.searchParams.set('flagConfigEtag', flagConfigEtag);
		}
		const request = buildPostRequest(
			url.toString(),
			{ context: normalizeEvaluationContext(context).context },
			withEventStreamCapability(this.options.fetchOptions, requestEventStream, options?.browserOrigin),
		);
		const signals = [options?.signal, this.options.signal].filter((signal): signal is AbortSignal => Boolean(signal));
		const transport = options?.fetch ?? this.options.fetch ?? globalThis.fetch.bind(globalThis);
		return this.fetchWithRetry(request, this.options.retries, transport, signals, parseBulkResponse);
	}

	/**
	 * Evaluates every flag for one context, optionally as a conditional request.
	 *
	 * `ifNoneMatch` sends the stored bulk response `ETag` and resolves to
	 * `'not-modified'` on a `304`. `flagConfigEtag` and `flagConfigLastModified`
	 * carry metadata from a change event and are sent as query parameters, as
	 * OFREP specifies. A `429`, and a `503` with a `Retry-After` header, are not
	 * retried here, so callers can honor the header; read it with `retryAfterMs`.
	 *
	 * @internal
	 */
	async fetchBulk(context: EvaluationContext, request: BulkFetchOptions = {}): Promise<FlagshipBulkEvaluationResponse | 'not-modified'> {
		const endpoint = this.options.bulkEndpoint;
		if (!endpoint) {
			throw new Error('Flagship: bulk evaluation requires an endpoint ending in /evaluate, or appId and accountId.');
		}
		const url = new URL(endpoint);
		if (request.flagConfigEtag) {
			url.searchParams.set('flagConfigEtag', request.flagConfigEtag);
		}
		if (request.flagConfigLastModified !== undefined) {
			url.searchParams.set('flagConfigLastModified', String(request.flagConfigLastModified));
		}
		const init = withEventStreamCapability(this.options.fetchOptions, request.requestEventStream ?? false, request.browserOrigin);
		const headers = new Headers(init.headers);
		if (request.ifNoneMatch && request.browserOrigin === undefined) {
			headers.set('If-None-Match', request.ifNoneMatch);
		}
		const built = buildPostRequest(url.toString(), { context: normalizeEvaluationContext(context).context }, { ...init, headers });
		const signals = [request.signal, this.options.signal].filter((signal): signal is AbortSignal => Boolean(signal));
		const transport = request.fetch ?? this.options.fetch ?? globalThis.fetch.bind(globalThis);
		return this.fetchWithRetry(built, this.options.retries, transport, signals, parseConditionalBulkResponse);
	}

	/**
	 * Fetch the app's flag definitions for local evaluation.
	 *
	 * Sends `If-None-Match` when `etag` is provided. A `304` response yields
	 * `'not-modified'`; a `200` yields the parsed flags map and the new ETag.
	 *
	 * @internal
	 */
	async fetchDefinitions(
		etag?: string,
		options?: FlagshipRequestOptions,
	): Promise<{ etag: string; flags: Record<string, unknown> } | 'not-modified'> {
		const response = await this.fetchDefinitionsResponse(etag, undefined, options);
		return response === 'not-modified' ? response : { etag: response.etag, flags: response.flags };
	}

	async fetchDefinitionsResponse(
		etag?: string,
		flagConfigEtag?: string,
		options?: FlagshipEventStreamRequestOptions,
		requestEventStream = false,
	): Promise<FlagshipDefinitionsResponse | 'not-modified'> {
		const endpoint = this.options.definitionsEndpoint;
		if (!endpoint) {
			// Configuration problem, not an evaluation failure — mirror the constructor's plain Errors.
			throw new Error('Flagship: definitions endpoint is not configured. Provide appId+accountId, or an endpoint ending in /evaluate.');
		}
		const url = new URL(endpoint);
		if (flagConfigEtag) {
			url.searchParams.set('flagConfigEtag', flagConfigEtag);
		}
		const requestOptions = withEventStreamCapability(this.options.fetchOptions, requestEventStream, options?.browserOrigin);
		const headers = new Headers(requestOptions.headers);
		if (etag && options?.browserOrigin === undefined) {
			headers.set('If-None-Match', etag);
		}
		const request: EvaluationRequest = {
			url: url.toString(),
			init: { ...requestOptions, method: 'GET', headers },
		};
		const signals = [options?.signal, this.options.signal].filter((signal): signal is AbortSignal => Boolean(signal));
		const transport = options?.fetch ?? this.options.fetch ?? globalThis.fetch.bind(globalThis);
		return this.fetchWithRetry(request, this.options.retries, transport, signals, parseDefinitionsResponse);
	}

	/**
	 * Fetch with retry logic. Only retries failures marked as retryable —
	 * terminal responses (400, 401, 403, 404, …) and caller aborts are
	 * propagated immediately.
	 */
	private async fetchWithRetry<T>(
		request: EvaluationRequest,
		retriesLeft: number,
		transport: typeof globalThis.fetch,
		signals: Array<AbortSignal>,
		parse: (response: Response) => Promise<T>,
	): Promise<T> {
		try {
			return await this.fetchWithTimeout(request, this.options.timeout, transport, signals, parse);
		} catch (error) {
			if (error instanceof FlagshipError && !error.retryable) {
				throw error;
			}

			if (retriesLeft > 0) {
				discardResponse(error);
				await waitForRetry(this.options.retryDelay, signals);
				return this.fetchWithRetry(request, retriesLeft - 1, transport, signals, parse);
			}

			throw error;
		}
	}

	/**
	 * Issues a single request against the resolved transport, aborting it when
	 * the timeout elapses or when any caller-supplied signal fires.
	 */
	private async fetchWithTimeout<T>(
		request: EvaluationRequest,
		timeout: number,
		transport: typeof globalThis.fetch,
		signals: Array<AbortSignal>,
		parse: (response: Response) => Promise<T>,
	): Promise<T> {
		const alreadyAborted = signals.find((signal) => signal.aborted);
		if (alreadyAborted) {
			throw abortedError(alreadyAborted.reason);
		}

		const timeoutController = new AbortController();
		let timedOut = false;
		const timeoutId = setTimeout(() => {
			timedOut = true;
			timeoutController.abort();
		}, timeout);
		const merged = mergeSignals([timeoutController.signal, ...signals]);

		try {
			const response = await transport(request.url, {
				...request.init,
				signal: merged.signal,
			});

			return await parse(response);
		} catch (error) {
			if (error instanceof FlagshipError) {
				throw error;
			}

			const abortedBy = signals.find((signal) => signal.aborted);
			if (abortedBy) {
				throw abortedError(abortedBy.reason ?? error);
			}

			if (timedOut || (error instanceof Error && error.name === 'AbortError')) {
				throw new FlagshipError(`Request timeout after ${timeout}ms`, FlagshipErrorCode.TIMEOUT_ERROR, error, true);
			}

			throw new FlagshipError(`Network error: ${String(error)}`, FlagshipErrorCode.NETWORK_ERROR, error, true);
		} finally {
			clearTimeout(timeoutId);
			merged.dispose();
		}
	}
}

function withEventStreamCapability(options: RequestInit, enabled: boolean, browserOrigin?: string): RequestInit {
	if (browserOrigin !== undefined) {
		let valid = false;
		try {
			const url = new URL(browserOrigin);
			valid =
				url.origin === browserOrigin &&
				(url.protocol === 'https:' || (url.protocol === 'http:' && (url.hostname === 'localhost' || url.hostname === '127.0.0.1')));
		} catch {
			// Invalid configuration must fail before sending an authenticated request.
		}
		if (!valid) {
			throw new Error('Flagship: browserOrigin must be a canonical HTTPS origin or a loopback HTTP origin.');
		}
	}
	if (!enabled && browserOrigin === undefined) {
		return options;
	}
	const headers = new Headers(options.headers);
	headers.set('Flagship-Event-Stream', 'sse');
	if (browserOrigin !== undefined) {
		headers.set('Origin', browserOrigin);
		headers.delete('If-None-Match');
	}
	return { ...options, headers };
}

async function parseEvaluationResponse(response: Response): Promise<FlagshipEvaluationResponse> {
	if (!response.ok) {
		throw await httpError(response);
	}

	const data = await response.json();

	if (!data || typeof data !== 'object' || !('flagKey' in data) || !('value' in data)) {
		throw new FlagshipError('Invalid response format from Flagship API', FlagshipErrorCode.PARSE_ERROR, undefined, true);
	}

	return data as FlagshipEvaluationResponse;
}

async function parseBulkResponse(response: Response): Promise<FlagshipBulkEvaluationResponse> {
	if (!response.ok) {
		throw await httpError(response);
	}

	const data: unknown = await response.json();
	if (!data || typeof data !== 'object' || !('flags' in data) || !Array.isArray(data.flags)) {
		throw new FlagshipError('Invalid bulk evaluation response from Flagship API', FlagshipErrorCode.PARSE_ERROR, undefined, true);
	}

	return { ...(data as Omit<FlagshipBulkEvaluationResponse, 'etag'>), etag: response.headers.get('etag') ?? undefined };
}

async function parseConditionalBulkResponse(response: Response): Promise<FlagshipBulkEvaluationResponse | 'not-modified'> {
	if (response.status === 304) {
		return 'not-modified';
	}
	// Not retried here, so the caller can wait for the time the server asked for.
	if (response.status === 429 || (response.status === 503 && response.headers.get('retry-after'))) {
		const error = await httpError(response);
		throw new FlagshipError(error.message, error.code, response, false, error.errorCode);
	}
	return parseBulkResponse(response);
}

/**
 * Milliseconds until a `429` or `503` response allows another request, from its
 * `Retry-After` header (delay in seconds or an HTTP date). `undefined` when
 * `error` is not such a response or the header is absent or invalid.
 *
 * @internal
 */
export function retryAfterMs(error: unknown, now = Date.now()): number | undefined {
	const response = error instanceof FlagshipError ? (error.cause as { status?: unknown; headers?: unknown } | undefined) : undefined;
	if (
		(response?.status !== 429 && response?.status !== 503) ||
		typeof response.headers !== 'object' ||
		response.headers === null ||
		!('get' in response.headers) ||
		typeof response.headers.get !== 'function'
	) {
		return undefined;
	}
	const header: unknown = response.headers.get('retry-after');
	const value = typeof header === 'string' ? header.trim() : undefined;
	if (!value) {
		return undefined;
	}
	if (/^\d+$/.test(value)) {
		return Number(value) * 1000;
	}
	const date = Date.parse(value);
	return Number.isNaN(date) ? undefined : Math.max(0, date - now);
}

async function parseDefinitionsResponse(response: Response): Promise<FlagshipDefinitionsResponse | 'not-modified'> {
	if (response.status === 304) {
		return 'not-modified';
	}

	if (!response.ok) {
		throw await httpError(response);
	}

	const data: unknown = await response.json();
	if (
		!data ||
		typeof data !== 'object' ||
		!('flags' in data) ||
		typeof data.flags !== 'object' ||
		data.flags === null ||
		Array.isArray(data.flags)
	) {
		throw new FlagshipError('Invalid definitions response from Flagship API', FlagshipErrorCode.PARSE_ERROR, undefined, true);
	}

	const envelope = data as Omit<FlagshipDefinitionsResponse, 'etag'>;
	return { ...envelope, etag: response.headers.get('etag') ?? '' };
}

/** HTTP status of the response behind `error`, when it is an HTTP failure. */
export function httpStatus(error: unknown): number | undefined {
	const status = error instanceof FlagshipError ? (error.cause as { status?: unknown } | undefined)?.status : undefined;
	return typeof status === 'number' ? status : undefined;
}

export function isAuthFailure(error: unknown): boolean {
	const status = httpStatus(error);
	return status === 401 || status === 403;
}

async function httpError(response: Response): Promise<FlagshipError> {
	const { message, errorCode } = await readErrorBody(response);
	return new FlagshipError(
		`HTTP ${response.status}: ${message ?? response.statusText}`,
		FlagshipErrorCode.NETWORK_ERROR,
		response,
		isRetryableStatus(response.status),
		errorCode,
	);
}

function isRecord(value: unknown): value is Record<string, unknown> {
	return value !== null && typeof value === 'object' && !Array.isArray(value);
}

async function readErrorBody(response: Response): Promise<{ message?: string; errorCode?: string }> {
	try {
		const body: unknown = await response.json();
		if (!isRecord(body)) {
			return {};
		}
		const errors = Array.isArray(body.errors) ? (body.errors[0] as { message?: unknown } | undefined) : undefined;
		const message = [body.errorMessage, body.errorDetails, body.error, errors?.message].find((value) => typeof value === 'string');
		return {
			message,
			errorCode: typeof body.errorCode === 'string' ? body.errorCode : undefined,
		};
	} catch {
		return {};
	}
}

function buildPostRequest(url: string, body: object, fetchOptions: RequestInit): EvaluationRequest {
	const headers = new Headers(fetchOptions.headers);
	if (!headers.has('Content-Type')) {
		headers.set('Content-Type', 'application/json');
	}
	return {
		url,
		init: {
			...fetchOptions,
			method: 'POST',
			headers,
			body: JSON.stringify(body),
		},
	};
}

function resolveBulkEndpoint(endpoint: string): string | undefined {
	const url = new URL(endpoint);
	const path = url.pathname.replace(/\/+$/, '');
	if (!path.endsWith('/evaluate')) {
		return undefined;
	}
	url.pathname = `${path.slice(0, -'/evaluate'.length)}/ofrep/v1/evaluate/flags`;
	return url.toString();
}

function abortedError(cause: unknown): FlagshipError {
	return new FlagshipError('Request aborted by caller', FlagshipErrorCode.ABORTED, cause, false);
}

function discardResponse(error: unknown): void {
	if (!(error instanceof FlagshipError) || typeof error.cause !== 'object' || error.cause === null || !('body' in error.cause)) {
		return;
	}
	const body = error.cause.body;
	if (typeof body !== 'object' || body === null || !('cancel' in body) || typeof body.cancel !== 'function') {
		return;
	}

	try {
		void Promise.resolve(body.cancel()).catch(noop);
	} catch {
		// Response body cancellation is best effort.
	}
}

function waitForRetry(delay: number, signals: Array<AbortSignal>): Promise<void> {
	const alreadyAborted = signals.find((signal) => signal.aborted);
	if (alreadyAborted) {
		return Promise.reject(abortedError(alreadyAborted.reason));
	}
	if (signals.length === 0) {
		return new Promise((resolve) => {
			setTimeout(resolve, delay);
		});
	}

	const merged = mergeSignals(signals);
	return new Promise((resolve, reject) => {
		const cleanup = (): void => {
			clearTimeout(timeoutId);
			merged.signal.removeEventListener('abort', onAbort);
			merged.dispose();
		};
		const onAbort = (): void => {
			cleanup();
			reject(abortedError(merged.signal.reason));
		};
		const timeoutId = setTimeout(() => {
			cleanup();
			resolve();
		}, delay);
		merged.signal.addEventListener('abort', onAbort, { once: true });
		if (merged.signal.aborted) {
			onAbort();
		}
	});
}

/** 408, 425, 429 and any 5xx are transient; every other non-2xx is definitive. */
function isRetryableStatus(status: number): boolean {
	return status >= 500 || RETRYABLE_STATUSES.has(status);
}

/**
 * Combines signals into one. Prefers `AbortSignal.any` where available and
 * falls back to a manually linked `AbortController` on older runtimes. The
 * fallback matches `AbortSignal.any` for inputs that are already aborted.
 *
 * @internal Exported for tests; not part of the package's public API.
 */
export function mergeSignals(signals: Array<AbortSignal>): { signal: AbortSignal; dispose: () => void } {
	if (signals.length === 1) {
		return { signal: signals[0], dispose: noop };
	}

	if (typeof AbortSignal.any === 'function') {
		return { signal: AbortSignal.any(signals), dispose: noop };
	}

	const controller = new AbortController();
	const alreadyAborted = signals.find((signal) => signal.aborted);
	if (alreadyAborted) {
		controller.abort(alreadyAborted.reason);
		return { signal: controller.signal, dispose: noop };
	}

	const onAbort = (event: Event): void => controller.abort((event.target as AbortSignal).reason);

	for (const signal of signals) {
		signal.addEventListener('abort', onAbort);
	}

	return {
		signal: controller.signal,
		dispose: () => {
			for (const signal of signals) {
				signal.removeEventListener('abort', onAbort);
			}
		},
	};
}

/**
 * Merge `authToken` and `fetchOptions` into a single `RequestInit`.
 *
 * Precedence for the `Authorization` header (highest → lowest):
 * 1. An explicit `Authorization` value inside `fetchOptions.headers`
 * 2. A value derived from `authToken`
 *
 * All other `fetchOptions` fields are spread as-is.
 */
function buildFetchOptions(options: FlagshipProviderOptions): RequestInit {
	const { authToken, fetchOptions = {} } = options;

	if (!authToken) {
		return fetchOptions;
	}

	const existingHeaders = new Headers(fetchOptions.headers);

	// Only inject the Authorization header when the caller hasn't already
	// provided one explicitly — their value takes precedence.
	if (!existingHeaders.has('Authorization')) {
		existingHeaders.set('Authorization', `Bearer ${authToken}`);
	}

	return {
		...fetchOptions,
		headers: existingHeaders,
	};
}

function resolveEndpoint(options: FlagshipProviderOptions): string {
	const { appId, endpoint, baseUrl, accountId } = options;

	if (appId && endpoint) {
		throw new Error('Flagship: provide either "appId" or "endpoint", not both');
	}

	if (!appId && !endpoint) {
		throw new Error('Flagship: either "appId" or "endpoint" is required');
	}

	if (endpoint) {
		try {
			return new URL(endpoint).toString();
		} catch {
			throw new Error(`Flagship: invalid endpoint URL: ${endpoint}`);
		}
	}

	if (!accountId) {
		throw new Error('Flagship: "accountId" is required when using "appId"');
	}

	const base = (baseUrl || FLAGSHIP_DEFAULT_BASE_URL).replace(/\/+$/, '');
	const resolved = `${base}/client/v4/accounts/${encodeURIComponent(accountId)}/flagship/apps/${encodeURIComponent(appId!)}/evaluate`;

	try {
		return new URL(resolved).toString();
	} catch {
		throw new Error(`Flagship: resolved endpoint is not a valid URL: ${resolved}`);
	}
}

/**
 * Derive the definitions URL from provider options.
 * - With `appId`: `…/apps/{appId}/definitions`
 * - With `endpoint`: replace a trailing `/evaluate` with `/definitions`
 *
 * Returns `undefined` when the endpoint cannot be derived (caller decides whether that's fatal).
 */
function tryResolveDefinitionsEndpoint(options: FlagshipProviderOptions): string | undefined {
	try {
		return resolveDefinitionsEndpoint(options);
	} catch {
		return undefined;
	}
}

/**
 * @internal Exported for tests and the server provider constructor validation.
 */
export function resolveDefinitionsEndpoint(options: FlagshipProviderOptions): string {
	const { appId, endpoint, baseUrl, accountId } = options;

	if (appId && endpoint) {
		throw new Error('Flagship: provide either "appId" or "endpoint", not both');
	}

	if (endpoint) {
		let url: URL;
		try {
			url = new URL(endpoint);
		} catch {
			throw new Error(`Flagship: invalid endpoint URL: ${endpoint}`);
		}
		// Strip trailing slashes from the path, then require it ends with /evaluate.
		const path = url.pathname.replace(/\/+$/, '');
		if (!path.endsWith('/evaluate')) {
			throw new Error(
				'Flagship: when localEvaluation is enabled with "endpoint", the URL path must end in "/evaluate" so the definitions URL can be derived',
			);
		}
		url.pathname = `${path.slice(0, -'/evaluate'.length)}/definitions`;
		return url.toString();
	}

	if (!appId) {
		throw new Error('Flagship: either "appId" or "endpoint" is required');
	}

	if (!accountId) {
		throw new Error('Flagship: "accountId" is required when using "appId"');
	}

	const base = (baseUrl || FLAGSHIP_DEFAULT_BASE_URL).replace(/\/+$/, '');
	const resolved = `${base}/client/v4/accounts/${encodeURIComponent(accountId)}/flagship/apps/${encodeURIComponent(appId)}/definitions`;

	try {
		return new URL(resolved).toString();
	} catch {
		throw new Error(`Flagship: resolved definitions endpoint is not a valid URL: ${resolved}`);
	}
}
