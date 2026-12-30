import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import type { Logger } from '@openfeature/web-sdk';
import { ErrorCode, ProviderEvents, ProviderStatus } from '@openfeature/web-sdk';
import { FlagshipClientProvider } from '../src/client-provider.js';
import type { FlagshipBulkEvaluationResult, FlagshipClientProviderOptions, FlagshipEventStream } from '../src/types.js';

const noopLogger: Logger = { debug: () => {}, info: () => {}, warn: () => {}, error: () => {} };

const accountId = 'acct-1';
const appId = 'app-1';
const authToken = 'secret-token';
const APP_URL = 'https://api.cloudflare.com/client/v4/accounts/acct-1/flagship/apps/app-1';
const AUTHENTICATED_BULK_URL = `${APP_URL}/ofrep/v1/evaluate/flags`;
const PUBLIC_BULK_URL = `${APP_URL}/public/ofrep/v1/evaluate/flags`;
const PUBLIC_MODE_LOG =
	'[Flagship] No credentials configured: evaluating public flags only, and polling for changes every 30 s instead of streaming. ' +
	'Pass authToken to evaluate every flag and stream changes.';
const PUBLIC_FLAG_NOT_FOUND = 'Flag not found, or not public. This provider has no credentials, so it can only evaluate public flags.';
const NO_PUBLIC_FLAGS =
	"This app has no public flags, or doesn't exist. Mark a flag public, check accountId and appId, or pass authToken to evaluate private flags.";

const SECOND = 1000;
const MINUTE = 60 * SECOND;

interface RecordedRequest {
	url: string;
	headers: Headers;
	body: unknown;
	credentials: RequestCredentials | undefined;
}

/** A fake Flagship HTTP API. `reply` answers every request; requests are recorded in order. */
class FakeApi {
	requests: Array<RecordedRequest> = [];
	reply: (request: RecordedRequest) => Response = () => ok([]);

	readonly fetch = vi.fn(async (input: string | URL | Request, init?: RequestInit): Promise<Response> => {
		const request: RecordedRequest = {
			url: typeof input === 'object' && 'url' in input ? input.url : String(input),
			headers: new Headers(init?.headers),
			body: typeof init?.body === 'string' ? JSON.parse(init.body) : undefined,
			credentials: init?.credentials,
		};
		this.requests.push(request);
		return this.reply(request);
	});

	/** Background polls are conditional; discovery and context loads are not. */
	get polls(): Array<RecordedRequest> {
		return this.requests.filter((request) => request.headers.has('If-None-Match'));
	}

	get last(): RecordedRequest {
		return this.requests.at(-1)!;
	}
}

const flag = (key: string, value: unknown = true, reason = 'STATIC'): FlagshipBulkEvaluationResult => ({
	key,
	value,
	reason,
	variant: String(value),
});

const stream = (ticket: string): Array<FlagshipEventStream> => [{ type: 'sse', url: `https://events.example.com/${ticket}` }];

function ok(
	flags: Array<FlagshipBulkEvaluationResult>,
	extra: { etag?: string; version?: string; eventStreams?: Array<FlagshipEventStream> } = {},
): Response {
	return new Response(JSON.stringify({ flags, metadata: { version: extra.version ?? 'v1' }, eventStreams: extra.eventStreams }), {
		status: 200,
		headers: { 'Content-Type': 'application/json', ETag: extra.etag ?? '"e1"' },
	});
}

const notModified = (): Response => new Response(null, { status: 304 });

function failure(status: number, headers: Record<string, string> = {}, errorDetails?: string): Response {
	return new Response(errorDetails === undefined ? null : JSON.stringify({ errorCode: 'INVALID_CONTEXT', errorDetails }), {
		status,
		headers,
	});
}

/** Answers conditional requests with `304` and everything else with `response()`. */
const unchanged =
	(response: () => Response) =>
	(request: RecordedRequest): Response =>
		request.headers.has('If-None-Match') ? notModified() : response();

class FakeEventSource {
	static instances: Array<FakeEventSource> = [];
	closed = false;
	private readonly listeners = new Map<string, Array<(event: Event | MessageEvent) => void>>();
	constructor(readonly url: string | URL) {
		FakeEventSource.instances.push(this);
	}
	static get open(): Array<FakeEventSource> {
		return FakeEventSource.instances.filter((source) => !source.closed);
	}
	addEventListener(type: string, listener: EventListenerOrEventListenerObject): void {
		const callback = typeof listener === 'function' ? listener : (event: Event) => listener.handleEvent(event);
		const listeners = this.listeners.get(type) ?? [];
		listeners.push(callback);
		this.listeners.set(type, listeners);
	}
	close(): void {
		this.closed = true;
	}
	emit(type: string, data?: string, status?: number): void {
		const event = type === 'message' ? new MessageEvent(type, { data }) : new Event(type);
		if (status !== undefined) {
			Object.assign(event, { status });
		}
		for (const listener of this.listeners.get(type) ?? []) {
			listener(event);
		}
	}
}
const es = FakeEventSource as unknown as typeof EventSource;

/** How streams created from now on behave 10 ms after they are constructed. */
let streamBehaviour: 'idle' | 'open' | 'fail' | 'full' = 'idle';
class ScriptedEventSource extends FakeEventSource {
	constructor(url: string | URL) {
		super(url);
		const behaviour = streamBehaviour;
		setTimeout(() => {
			if (behaviour === 'open') {
				this.emit('open');
			} else if (behaviour === 'fail') {
				this.emit('error', undefined, 503);
			} else if (behaviour === 'full') {
				this.emit('error', undefined, 429);
			}
		}, 10);
	}
}
const scripted = ScriptedEventSource as unknown as typeof EventSource;

class FakeDocument {
	visibilityState: 'visible' | 'hidden' = 'visible';
	private readonly listeners = new Set<() => void>();
	addEventListener(_type: string, listener: () => void): void {
		this.listeners.add(listener);
	}
	removeEventListener(_type: string, listener: () => void): void {
		this.listeners.delete(listener);
	}
	set(state: 'visible' | 'hidden'): void {
		this.visibilityState = state;
		for (const listener of this.listeners) {
			listener();
		}
	}
}

describe('change detection', () => {
	let api: FakeApi;
	let providers: Array<FlagshipClientProvider>;
	let logs: { debug: ReturnType<typeof vi.fn>; info: ReturnType<typeof vi.fn>; warn: ReturnType<typeof vi.fn> };

	/**
	 * Creates a provider that talks to the fake API, with the opt-in stream fallback on.
	 * `retries: 0` keeps one request per attempt.
	 */
	const create = (options: FlagshipClientProviderOptions): FlagshipClientProvider => {
		const provider = new FlagshipClientProvider({ retries: 0, streamFallback: 'polling', ...options });
		providers.push(provider);
		return provider;
	};
	const publicProvider = (options: FlagshipClientProviderOptions = {}) => create({ accountId, appId, ...options });
	const authenticatedProvider = (options: FlagshipClientProviderOptions = {}) => create({ accountId, appId, authToken, ...options });

	const events = (provider: FlagshipClientProvider) => {
		const handlers = { changed: vi.fn(), stale: vi.fn(), ready: vi.fn(), error: vi.fn() };
		provider.events.addHandler(ProviderEvents.ConfigurationChanged, handlers.changed);
		provider.events.addHandler(ProviderEvents.Stale, handlers.stale);
		provider.events.addHandler(ProviderEvents.Ready, handlers.ready);
		provider.events.addHandler(ProviderEvents.Error, handlers.error);
		return handlers;
	};
	const value = (provider: FlagshipClientProvider, key: string) => provider.resolveBooleanEvaluation(key, false, {}, noopLogger);
	const messages = (spy: ReturnType<typeof vi.fn>): Array<string> => spy.mock.calls.map(([message]) => String(message));

	beforeEach(() => {
		vi.useFakeTimers();
		// Removes the ±10% jitter (and the reconnect jitter) so timers land on exact times.
		vi.spyOn(Math, 'random').mockReturnValue(0.5);
		api = new FakeApi();
		vi.stubGlobal('fetch', api.fetch);
		providers = [];
		FakeEventSource.instances = [];
		streamBehaviour = 'idle';
		logs = {
			debug: vi.spyOn(console, 'debug').mockImplementation(() => undefined) as ReturnType<typeof vi.fn>,
			info: vi.spyOn(console, 'info').mockImplementation(() => undefined) as ReturnType<typeof vi.fn>,
			warn: vi.spyOn(console, 'warn').mockImplementation(() => undefined) as ReturnType<typeof vi.fn>,
		};
	});

	afterEach(async () => {
		for (const provider of providers) {
			await provider.onClose();
		}
		vi.useRealTimers();
		vi.unstubAllGlobals();
		vi.restoreAllMocks();
	});

	describe('access mode', () => {
		it('sends every request to the public endpoint without credentials when only accountId and appId are set', async () => {
			const provider = publicProvider({ logging: true });
			await provider.initialize({ targetingKey: 'user-1' });
			await vi.advanceTimersByTimeAsync(2 * MINUTE);
			await provider.onContextChange({}, { targetingKey: 'user-2' });

			expect(api.requests.length).toBeGreaterThan(3);
			for (const request of api.requests) {
				expect(request.url).toBe(PUBLIC_BULK_URL);
				expect(request.headers.has('Authorization')).toBe(false);
				expect(request.headers.has('Flagship-Event-Stream')).toBe(false);
				// A text/plain body needs no CORS preflight; the server parses it as JSON.
				expect(request.headers.get('Content-Type')).toBe('text/plain;charset=UTF-8');
				expect(request.credentials).toBe('omit');
			}
			expect(api.requests[0].body).toEqual({ context: { targetingKey: 'user-1' } });
			expect(provider.changeDetection.access).toBe('public');
			expect(messages(logs.info).filter((message) => message === PUBLIC_MODE_LOG)).toHaveLength(1);
		});

		it('sends only the headers the public endpoint allows, dropping configured ones', async () => {
			const provider = publicProvider({ headers: { 'X-Team': 'web' }, fetchOptions: { headers: { 'X-Trace': '1' } } });
			await provider.initialize({});
			await vi.advanceTimersByTimeAsync(30 * SECOND);

			expect(api.requests).toHaveLength(2);
			expect([...api.requests[0].headers.keys()]).toEqual(['content-type']);
			expect([...api.requests[1].headers.keys()].sort()).toEqual(['content-type', 'if-none-match']);
		});

		it('honours baseUrl and encodes the identifiers in the public URL', async () => {
			await create({ accountId: 'acct&id', appId: 'app/id', baseUrl: 'http://localhost:8787/' }).initialize({});

			expect(api.last.url).toBe('http://localhost:8787/client/v4/accounts/acct%26id/flagship/apps/app%2Fid/public/ofrep/v1/evaluate/flags');
		});

		it('keeps the SDK silent about public mode unless logging is enabled', async () => {
			await publicProvider().initialize({});

			expect(logs.info).not.toHaveBeenCalled();
			expect(logs.warn).not.toHaveBeenCalled();
		});

		it.each<[string, FlagshipClientProviderOptions, string]>([
			['authToken', { authToken }, `Bearer ${authToken}`],
			['an Authorization header in headers', { headers: { Authorization: 'Bearer from-headers' } }, 'Bearer from-headers'],
			[
				'an Authorization header in fetchOptions.headers',
				{ fetchOptions: { headers: { authorization: 'Bearer from-fetch-options' } } },
				'Bearer from-fetch-options',
			],
		])('selects the authenticated endpoint with %s', async (_name, credentials, authorization) => {
			const provider = create({ accountId, appId, logging: true, ...credentials });
			await provider.initialize({});

			expect(api.last.url).toBe(AUTHENTICATED_BULK_URL);
			expect(api.last.headers.get('Authorization')).toBe(authorization);
			expect(api.last.headers.get('Content-Type')).toBe('application/json');
			expect(provider.changeDetection.access).toBe('authenticated');
			expect(messages(logs.info)).not.toContain(PUBLIC_MODE_LOG);
		});

		it.each<[string, FlagshipClientProviderOptions, string]>([
			[
				'ofrepBaseUrl',
				{ ofrepBaseUrl: 'https://app.example.com/api/flagship' },
				'https://app.example.com/api/flagship/ofrep/v1/evaluate/flags',
			],
			['endpoint', { endpoint: 'https://app.example.com/flags/evaluate' }, 'https://app.example.com/flags/ofrep/v1/evaluate/flags'],
			['a public base URL in ofrepBaseUrl', { ofrepBaseUrl: `${APP_URL}/public` }, PUBLIC_BULK_URL],
		])('uses %s as given and reports proxied access', async (_name, options, url) => {
			const provider = create({ logging: true, ...options });
			await provider.initialize({});

			expect(api.last.url).toBe(url);
			expect(api.last.headers.has('Authorization')).toBe(false);
			expect(provider.changeDetection.access).toBe('proxied');
			expect(messages(logs.info)).not.toContain(PUBLIC_MODE_LOG);
		});

		it('treats a custom fetch as a proxy that may add credentials, keeping the authenticated URL', async () => {
			const transport = vi.fn(async () => ok([flag('private')]));
			const provider = create({ accountId, appId, fetch: transport });
			await provider.initialize({});

			expect(transport).toHaveBeenCalledWith(AUTHENTICATED_BULK_URL, expect.anything());
			expect(api.requests).toHaveLength(0);
			expect(provider.changeDetection.access).toBe('proxied');
		});

		it('constructs with every option combination in every access mode', () => {
			const access: Array<FlagshipClientProviderOptions> = [
				{ accountId, appId },
				{ accountId, appId, authToken },
				{ accountId, appId, headers: { Authorization: 'Bearer token' } },
				{ ofrepBaseUrl: 'https://app.example.com/api/flagship' },
				{ endpoint: 'https://app.example.com/flags/evaluate' },
				{ accountId, appId, fetch: api.fetch },
			];
			let constructed = 0;
			for (const base of access) {
				for (const changeDetection of ['sse', 'polling', 'none', undefined] as const) {
					for (const streamFallback of ['polling', 'none', undefined] as const) {
						for (const pollInterval of [undefined, 0, 1000, 30_000]) {
							for (const fallbackPollInterval of [undefined, 0, 1000, 120_000]) {
								for (const eventSource of [undefined, es]) {
									const options = { ...base, changeDetection, streamFallback, pollInterval, fallbackPollInterval, eventSource };
									expect(() => new FlagshipClientProvider(options)).not.toThrow();
									constructed += 1;
								}
							}
						}
					}
				}
			}
			expect(constructed).toBe(6 * 4 * 3 * 4 * 4 * 2);
		});

		it('raises intervals under 5 s to 5 s with one warning each', async () => {
			const provider = publicProvider({ changeDetection: 'polling', pollInterval: 1000, fallbackPollInterval: 10, logging: true });
			await provider.initialize({});

			await vi.advanceTimersByTimeAsync(4999);
			expect(api.requests).toHaveLength(1);
			await vi.advanceTimersByTimeAsync(1);
			expect(api.requests).toHaveLength(2);
			await vi.advanceTimersByTimeAsync(5000);
			expect(api.requests).toHaveLength(3);
			expect(messages(logs.warn)).toEqual([
				'[Flagship] pollInterval is below the 5 s minimum and was raised to 5000 ms',
				'[Flagship] fallbackPollInterval is below the 5 s minimum and was raised to 5000 ms',
			]);
		});

		describe('stream fallback default', () => {
			/** Unlike `create`, leaves `streamFallback` to the provider. */
			const plain = (options: FlagshipClientProviderOptions): FlagshipClientProvider => {
				const provider = new FlagshipClientProvider({ retries: 0, accountId, appId, ...options });
				providers.push(provider);
				return provider;
			};

			it.each([
				['without credentials', {}, 'no credentials'],
				['with credentials', { authToken, eventSource: es }, 'no event stream advertised'],
			])('makes no background requests %s', async (_name, options, reason) => {
				const provider = plain(options);
				await provider.initialize({});
				await vi.advanceTimersByTimeAsync(30 * MINUTE);

				expect(api.requests).toHaveLength(1);
				expect(provider.changeDetection).toMatchObject({ mode: 'none', fallback: false, reason });
			});

			it.each([
				['streamFallback without credentials', { streamFallback: 'polling' as const }, 30],
				['streamFallback with credentials', { authToken, streamFallback: 'polling' as const }, 60],
				['fallbackPollInterval', { authToken, fallbackPollInterval: 20 * SECOND }, 20],
				['pollInterval', { authToken, pollInterval: 20 * SECOND }, 20],
				['pollInterval, with fallbackPollInterval as the interval', { pollInterval: 20 * SECOND, fallbackPollInterval: 40 * SECOND }, 40],
			])('polls when %s is set', async (_name, options, seconds) => {
				const provider = plain(options);
				await provider.initialize({});
				expect(provider.changeDetection).toMatchObject({ mode: 'polling', fallback: true });
				await vi.advanceTimersByTimeAsync((seconds - 1) * SECOND);
				expect(api.requests).toHaveLength(1);
				await vi.advanceTimersByTimeAsync(SECOND);

				expect(api.requests).toHaveLength(2);
				expect(api.last.url).toBe(api.requests[0].url);
			});

			it("does not poll with an interval and streamFallback: 'none'", async () => {
				const provider = plain({ authToken, pollInterval: 20 * SECOND, fallbackPollInterval: 20 * SECOND, streamFallback: 'none' });
				await provider.initialize({});
				await vi.advanceTimersByTimeAsync(30 * MINUTE);

				expect(api.requests).toHaveLength(1);
			});

			it("polls with changeDetection: 'polling' and no other option", async () => {
				const provider = plain({ authToken, changeDetection: 'polling' });
				await provider.initialize({});
				await vi.advanceTimersByTimeAsync(MINUTE);

				expect(api.requests).toHaveLength(2);
				expect(provider.changeDetection).toMatchObject({ mode: 'polling', fallback: false });
			});
		});

		it("ignores pollInterval with changeDetection: 'none', with a debug log", async () => {
			const provider = publicProvider({ changeDetection: 'none', pollInterval: 5000, logging: true });
			await provider.initialize({});
			await vi.advanceTimersByTimeAsync(MINUTE);

			expect(api.requests).toHaveLength(1);
			expect(messages(logs.debug)).toContain("[Flagship] pollInterval is ignored with changeDetection: 'none'");
		});

		it('spreads polls by ±10%', async () => {
			vi.mocked(Math.random).mockReturnValue(0);
			const early = publicProvider();
			await early.initialize({});
			await vi.advanceTimersByTimeAsync(27 * SECOND - 1);
			expect(api.requests).toHaveLength(1);
			await vi.advanceTimersByTimeAsync(1);
			expect(api.requests).toHaveLength(2);
			await early.onClose();

			api.requests = [];
			vi.mocked(Math.random).mockReturnValue(0.9999);
			const late = publicProvider();
			await late.initialize({});
			await vi.advanceTimersByTimeAsync(32 * SECOND);
			expect(api.requests).toHaveLength(1);
			await vi.advanceTimersByTimeAsync(SECOND);
			expect(api.requests).toHaveLength(2);
		});
	});

	describe('case 1: no credentials', () => {
		it('opens no stream, polls the public endpoint every 30 s and reports one change after the cache is updated', async () => {
			// Even a response that advertises a stream must not open one without credentials.
			api.reply = () => ok([flag('banner', false)], { eventStreams: stream('t1') });
			const provider = publicProvider({ eventSource: es });
			const { changed } = events(provider);
			const seen: Array<unknown> = [];
			provider.events.addHandler(ProviderEvents.ConfigurationChanged, () => seen.push(value(provider, 'banner').value));
			await provider.initialize({});
			expect(provider.status).toBe(ProviderStatus.READY);
			expect(api.requests).toHaveLength(1);
			expect(api.requests[0].headers.has('If-None-Match')).toBe(false);

			// The flag changes just after initialization; the next poll is within 32 s.
			api.reply = (request) =>
				request.headers.get('If-None-Match') === '"e2"' ? notModified() : ok([flag('banner', true)], { etag: '"e2"', version: 'v2' });
			await vi.advanceTimersByTimeAsync(29 * SECOND);
			expect(api.requests).toHaveLength(1);
			await vi.advanceTimersByTimeAsync(3 * SECOND);

			expect(api.requests).toHaveLength(2);
			expect(api.requests[1].url).toBe(PUBLIC_BULK_URL);
			expect(api.requests[1].headers.get('If-None-Match')).toBe('"e1"');
			expect(changed).toHaveBeenCalledTimes(1);
			expect(changed).toHaveBeenCalledWith(expect.objectContaining({ flagsChanged: ['banner'] }));
			expect(seen).toEqual([true]);

			await vi.advanceTimersByTimeAsync(5 * MINUTE);
			expect(api.requests).toHaveLength(12);
			expect(changed).toHaveBeenCalledTimes(1);
			expect(FakeEventSource.instances).toHaveLength(0);
			expect(provider.changeDetection).toMatchObject({ access: 'public', mode: 'polling', fallback: true, reason: 'no credentials' });
		});

		it("makes no background requests with streamFallback: 'none'", async () => {
			const provider = publicProvider({ streamFallback: 'none', logging: true });
			await provider.initialize({});
			await vi.advanceTimersByTimeAsync(30 * MINUTE);

			expect(api.requests).toHaveLength(1);
			expect(provider.changeDetection).toMatchObject({ access: 'public', mode: 'none', fallback: false, reason: 'no credentials' });
			expect(messages(logs.info)).toEqual([
				'[Flagship] No credentials configured: evaluating public flags only, and not checking for changes in the background. ' +
					'Pass authToken to evaluate every flag and stream changes.',
			]);
		});

		it('fires nothing when a poll returns 304', async () => {
			api.reply = unchanged(() => ok([flag('banner')]));
			const provider = publicProvider();
			await provider.initialize({});
			const { changed, stale, ready, error } = events(provider);
			await vi.advanceTimersByTimeAsync(2 * MINUTE);

			expect(api.polls).toHaveLength(4);
			for (const handler of [changed, stale, ready, error]) {
				expect(handler).not.toHaveBeenCalled();
			}
			expect(value(provider, 'banner')).toMatchObject({ value: true, reason: 'STATIC' });
		});

		it('updates the cache without an event when a 200 carries no evaluated change', async () => {
			api.reply = () => ok([flag('banner')]);
			const provider = publicProvider();
			const { changed } = events(provider);
			await provider.initialize({});

			api.reply = () => ok([flag('banner')], { etag: '"e2"', version: 'v2' });
			await vi.advanceTimersByTimeAsync(30 * SECOND);
			api.reply = () => notModified();
			await vi.advanceTimersByTimeAsync(30 * SECOND);

			expect(changed).not.toHaveBeenCalled();
			expect(api.last.headers.get('If-None-Match')).toBe('"e2"');
		});

		it('serves cached values with the reason the server returned', async () => {
			api.reply = () => ok([flag('static', true, 'STATIC'), flag('targeted', true, 'TARGETING_MATCH')]);
			const provider = publicProvider();
			await provider.initialize({});

			expect(value(provider, 'static')).toMatchObject({ value: true, reason: 'STATIC', variant: 'true' });
			expect(value(provider, 'targeted')).toMatchObject({ value: true, reason: 'TARGETING_MATCH' });
		});

		it('resolves a private flag to the default with FLAG_NOT_FOUND and the public-mode message', async () => {
			api.reply = () => ok([flag('public-flag')]);
			const provider = publicProvider();
			await provider.initialize({});

			expect(provider.resolveStringEvaluation('private-flag', 'fallback', {}, noopLogger)).toEqual({
				value: 'fallback',
				reason: 'ERROR',
				errorCode: ErrorCode.FLAG_NOT_FOUND,
				errorMessage: PUBLIC_FLAG_NOT_FOUND,
			});
		});

		it('refetches unconditionally for a new context', async () => {
			api.reply = () => ok([flag('banner')]);
			const provider = publicProvider();
			await provider.initialize({ targetingKey: 'a' });
			await provider.onContextChange({ targetingKey: 'a' }, { targetingKey: 'b' });

			expect(api.requests).toHaveLength(2);
			expect(api.last.headers.has('If-None-Match')).toBe(false);
			expect(api.last.body).toEqual({ context: { targetingKey: 'b' } });

			await vi.advanceTimersByTimeAsync(30 * SECOND);
			expect(api.last.body).toEqual({ context: { targetingKey: 'b' } });
			expect(api.last.headers.get('If-None-Match')).toBe('"e1"');
		});

		describe('hidden tab', () => {
			let doc: FakeDocument;
			beforeEach(() => {
				doc = new FakeDocument();
				vi.stubGlobal('document', doc);
			});

			it('pauses polling after the inactivity delay and refetches unconditionally on return', async () => {
				api.reply = unchanged(() => ok([flag('banner', false)]));
				const provider = publicProvider();
				const { changed } = events(provider);
				await provider.initialize({});

				doc.set('hidden');
				// Still polling until the 120 s inactivity delay passes.
				await vi.advanceTimersByTimeAsync(2 * MINUTE - 1);
				expect(api.requests).toHaveLength(4);
				await vi.advanceTimersByTimeAsync(30 * MINUTE);
				expect(api.requests).toHaveLength(4);

				api.reply = (request) => (request.headers.has('If-None-Match') ? notModified() : ok([flag('banner', true)], { etag: '"e2"' }));
				doc.set('visible');
				await vi.advanceTimersByTimeAsync(0);
				expect(api.requests).toHaveLength(5);
				expect(api.last.headers.has('If-None-Match')).toBe(false);
				expect(changed).toHaveBeenCalledWith(expect.objectContaining({ flagsChanged: ['banner'] }));
				expect(value(provider, 'banner').value).toBe(true);

				// Polling resumes from the refetch.
				await vi.advanceTimersByTimeAsync(30 * SECOND);
				expect(api.requests).toHaveLength(6);
				expect(api.last.headers.get('If-None-Match')).toBe('"e2"');
			});

			it('uses inactivityDelaySec as the delay', async () => {
				api.reply = unchanged(() => ok([]));
				const provider = publicProvider({ inactivityDelaySec: 40 });
				await provider.initialize({});

				doc.set('hidden');
				await vi.advanceTimersByTimeAsync(10 * MINUTE);

				// One poll at 30 s, then the pause at 40 s.
				expect(api.requests).toHaveLength(2);
			});

			it('keeps polling through a short absence and only revalidates on return', async () => {
				api.reply = unchanged(() => ok([]));
				const provider = publicProvider();
				await provider.initialize({});

				doc.set('hidden');
				await vi.advanceTimersByTimeAsync(45 * SECOND);
				expect(api.requests).toHaveLength(2);
				doc.set('visible');
				await vi.advanceTimersByTimeAsync(0);

				expect(api.requests).toHaveLength(3);
				expect(api.last.headers.get('If-None-Match')).toBe('"e1"');
				await vi.advanceTimersByTimeAsync(15 * SECOND);
				expect(api.requests).toHaveLength(4);
			});
		});

		describe('failures', () => {
			it('goes STALE on a 429, waits for Retry-After and returns to READY', async () => {
				api.reply = () => ok([flag('banner')]);
				const provider = publicProvider();
				await provider.initialize({});
				const { stale, ready, error } = events(provider);

				api.reply = () => failure(429, { 'Retry-After': '90' });
				await vi.advanceTimersByTimeAsync(30 * SECOND);
				expect(provider.status).toBe(ProviderStatus.STALE);
				expect(stale).toHaveBeenCalledTimes(1);
				expect(stale).toHaveBeenCalledWith(expect.objectContaining({ message: 'Rate limited; retrying in 90 s' }));
				expect(value(provider, 'banner').value).toBe(true);

				api.reply = () => notModified();
				// Never earlier than the server asked, and spread upwards by up to 10% (5% here).
				await vi.advanceTimersByTimeAsync(94.5 * SECOND - 1);
				expect(api.requests).toHaveLength(2);
				await vi.advanceTimersByTimeAsync(1);
				expect(api.requests).toHaveLength(3);
				expect(provider.status).toBe(ProviderStatus.READY);
				expect(ready).toHaveBeenCalledTimes(1);
				expect(error).not.toHaveBeenCalled();

				// Back to the normal interval.
				await vi.advanceTimersByTimeAsync(30 * SECOND);
				expect(api.requests).toHaveLength(4);
			});

			it('names the kill switch on a 503 with Retry-After and waits for it', async () => {
				api.reply = () => ok([flag('banner')]);
				const provider = publicProvider();
				await provider.initialize({});
				const { stale, ready } = events(provider);

				api.reply = () => failure(503, { 'Retry-After': '120' });
				await vi.advanceTimersByTimeAsync(30 * SECOND);
				expect(provider.status).toBe(ProviderStatus.STALE);
				expect(stale).toHaveBeenCalledWith(
					expect.objectContaining({ message: 'Public evaluation is disabled for this app; retrying in 120 s' }),
				);

				api.reply = () => ok([flag('banner')]);
				await vi.advanceTimersByTimeAsync(126 * SECOND - 1);
				expect(api.requests).toHaveLength(2);
				await vi.advanceTimersByTimeAsync(1);
				expect(api.requests).toHaveLength(3);
				expect(provider.status).toBe(ProviderStatus.READY);
				expect(ready).toHaveBeenCalledTimes(1);
			});

			it.each<[string, () => Response]>([
				['a 503 without Retry-After', () => failure(503)],
				[
					'a network error',
					() => {
						throw new TypeError('fetch failed');
					},
				],
			])('goes STALE on %s and backs off from the interval up to 5 minutes', async (_name, fail) => {
				api.reply = () => ok([flag('banner')]);
				const provider = publicProvider();
				await provider.initialize({});
				const { stale, ready } = events(provider);

				api.reply = fail;
				const waits: Array<number> = [];
				let previous = Date.now();
				api.fetch.mockClear();
				for (let attempt = 0; attempt < 7; attempt++) {
					const before = api.fetch.mock.calls.length;
					while (api.fetch.mock.calls.length === before) {
						await vi.advanceTimersByTimeAsync(SECOND);
					}
					waits.push(Math.round((Date.now() - previous) / SECOND));
					previous = Date.now();
				}
				expect(waits).toEqual([30, 30, 60, 120, 240, 300, 300]);
				expect(provider.status).toBe(ProviderStatus.STALE);
				expect(stale).toHaveBeenCalledTimes(1);
				expect(value(provider, 'banner').value).toBe(true);

				// A success resets the backoff.
				api.reply = unchanged(() => ok([flag('banner')]));
				await vi.advanceTimersByTimeAsync(5 * MINUTE);
				expect(provider.status).toBe(ProviderStatus.READY);
				expect(ready).toHaveBeenCalledTimes(1);
				const recovered = api.requests.length;
				await vi.advanceTimersByTimeAsync(30 * SECOND);
				expect(api.requests).toHaveLength(recovered + 1);
			});

			it('reports a non-fatal error for an app with no public flags and picks up a flag made public later', async () => {
				api.reply = () => failure(401);
				const provider = publicProvider();
				const { ready, changed, error } = events(provider);

				const initialization = provider.initialize({});
				await expect(initialization).rejects.toThrow(NO_PUBLIC_FLAGS);
				await expect(initialization).rejects.not.toMatchObject({ code: ErrorCode.PROVIDER_FATAL });
				expect(provider.status).toBe(ProviderStatus.ERROR);
				expect(value(provider, 'banner')).toMatchObject({ value: false, errorCode: ErrorCode.FLAG_NOT_FOUND });

				// Polls at 5× the interval (150 s here), and a repeated 401 reports nothing new.
				await vi.advanceTimersByTimeAsync(150 * SECOND - 1);
				expect(api.requests).toHaveLength(1);
				await vi.advanceTimersByTimeAsync(1);
				expect(api.requests).toHaveLength(2);
				expect(error).not.toHaveBeenCalled();

				api.reply = () => ok([flag('banner')]);
				await vi.advanceTimersByTimeAsync(150 * SECOND);
				expect(provider.status).toBe(ProviderStatus.READY);
				expect(ready).toHaveBeenCalledTimes(1);
				expect(changed).toHaveBeenCalledWith(expect.objectContaining({ flagsChanged: ['banner'] }));
				expect(value(provider, 'banner').value).toBe(true);

				// The normal interval applies again.
				await vi.advanceTimersByTimeAsync(30 * SECOND);
				expect(api.requests).toHaveLength(4);
			});

			it('polls no faster than every 2 minutes while an app has no public flags', async () => {
				api.reply = () => failure(401);
				const provider = publicProvider({ fallbackPollInterval: 10_000 });
				await expect(provider.initialize({})).rejects.toThrow(NO_PUBLIC_FLAGS);

				await vi.advanceTimersByTimeAsync(2 * MINUTE - 1);
				expect(api.requests).toHaveLength(1);
				await vi.advanceTimersByTimeAsync(1);
				expect(api.requests).toHaveLength(2);
			});

			it('clears the cache when the last public flag is withdrawn after a success', async () => {
				api.reply = () => ok([flag('banner')]);
				const provider = publicProvider();
				await provider.initialize({});
				const { error, ready } = events(provider);

				api.reply = () => failure(401);
				await vi.advanceTimersByTimeAsync(30 * SECOND);
				expect(provider.status).toBe(ProviderStatus.ERROR);
				expect(error).toHaveBeenCalledTimes(1);
				expect(error).toHaveBeenCalledWith(expect.objectContaining({ message: 'No public flags remain' }));
				expect(error).not.toHaveBeenCalledWith(expect.objectContaining({ errorCode: ErrorCode.PROVIDER_FATAL }));
				expect(value(provider, 'banner')).toMatchObject({
					value: false,
					errorCode: ErrorCode.FLAG_NOT_FOUND,
					errorMessage: PUBLIC_FLAG_NOT_FOUND,
				});

				// Keeps polling at the slow interval, with no stale ETag, and recovers.
				await vi.advanceTimersByTimeAsync(150 * SECOND);
				expect(api.requests).toHaveLength(3);
				expect(api.last.headers.has('If-None-Match')).toBe(false);
				expect(error).toHaveBeenCalledTimes(1);
				api.reply = () => ok([flag('banner')]);
				await vi.advanceTimersByTimeAsync(150 * SECOND);
				expect(provider.status).toBe(ProviderStatus.READY);
				expect(ready).toHaveBeenCalledTimes(1);
				expect(value(provider, 'banner').value).toBe(true);
			});

			it('reports an invalid context at initialization and does not retry until the context changes', async () => {
				api.reply = () => failure(400, {}, 'targetingKey must be a string');
				const provider = publicProvider();
				await expect(provider.initialize({ targetingKey: 'bad' })).rejects.toThrow('targetingKey must be a string');
				expect(provider.status).toBe(ProviderStatus.ERROR);

				await vi.advanceTimersByTimeAsync(30 * MINUTE);
				expect(api.requests).toHaveLength(1);

				api.reply = unchanged(() => ok([flag('banner')]));
				await provider.onContextChange({ targetingKey: 'bad' }, { targetingKey: 'good' });
				expect(provider.status).toBe(ProviderStatus.READY);
				await vi.advanceTimersByTimeAsync(30 * SECOND);
				expect(api.requests).toHaveLength(3);
			});

			it('reports an invalid context from a poll with the server message and stops polling', async () => {
				api.reply = () => ok([flag('banner')]);
				const provider = publicProvider();
				const { error } = events(provider);
				await provider.initialize({});

				api.reply = () => failure(400, {}, 'context is too large');
				await vi.advanceTimersByTimeAsync(30 * SECOND);
				expect(provider.status).toBe(ProviderStatus.ERROR);
				expect(error).toHaveBeenCalledTimes(1);
				expect(error).toHaveBeenCalledWith(expect.objectContaining({ message: expect.stringContaining('context is too large') }));

				await vi.advanceTimersByTimeAsync(30 * MINUTE);
				expect(api.requests).toHaveLength(2);
			});

			it.each([401, 403, 500])('never becomes FATAL on a %i, at initialization or afterwards', async (status) => {
				api.reply = () => failure(status);
				const failing = publicProvider();
				const first = events(failing);
				await expect(failing.initialize({})).rejects.not.toMatchObject({ code: ErrorCode.PROVIDER_FATAL });
				expect(failing.status).toBe(ProviderStatus.ERROR);
				await vi.advanceTimersByTimeAsync(10 * MINUTE);
				expect(failing.status).toBe(ProviderStatus.ERROR);
				expect(api.requests.length).toBeGreaterThan(1);

				// It recovers without a restart.
				api.reply = () => ok([flag('banner')]);
				await vi.advanceTimersByTimeAsync(10 * MINUTE);
				expect(failing.status).toBe(ProviderStatus.READY);
				expect(first.ready).toHaveBeenCalledTimes(1);

				api.reply = () => failure(status);
				await vi.advanceTimersByTimeAsync(10 * MINUTE);
				expect(failing.status).not.toBe(ProviderStatus.FATAL);
				expect(first.error).not.toHaveBeenCalledWith(expect.objectContaining({ errorCode: ErrorCode.PROVIDER_FATAL }));
				expect(first.stale).not.toHaveBeenCalledWith(expect.objectContaining({ errorCode: ErrorCode.PROVIDER_FATAL }));
			});
		});
	});

	describe('case 2: fallback while streams are unavailable', () => {
		const withStream = (ticket = 't1') => ok([flag('private'), flag('public')], { eventStreams: stream(ticket) });
		const withoutStream = () => ok([flag('private'), flag('public')]);

		it('polls the authenticated endpoint at once when the response advertises no stream', async () => {
			api.reply = unchanged(withoutStream);
			const provider = authenticatedProvider({ eventSource: es, logging: true });
			await provider.initialize({});

			expect(provider.changeDetection).toMatchObject({
				access: 'authenticated',
				mode: 'polling',
				fallback: true,
				reason: 'no event stream advertised',
			});
			await vi.advanceTimersByTimeAsync(MINUTE - 1);
			expect(api.requests).toHaveLength(1);
			await vi.advanceTimersByTimeAsync(1);
			expect(api.requests).toHaveLength(2);
			expect(api.last.url).toBe(AUTHENTICATED_BULK_URL);
			expect(api.last.headers.get('Authorization')).toBe(`Bearer ${authToken}`);
			expect(api.last.headers.get('If-None-Match')).toBe('"e1"');
			// Every fallback poll doubles as stream discovery.
			expect(api.last.headers.get('Flagship-Event-Stream')).toBe('sse');

			await vi.advanceTimersByTimeAsync(9 * MINUTE);
			expect(api.requests).toHaveLength(11);
			// One log when the fallback starts, none per poll.
			expect(messages(logs.warn)).toEqual([
				'[Flagship] Real-time updates are unavailable (no event stream advertised). Polling every 60 s until they resume.',
			]);
			expect(messages(logs.info)).toEqual([]);
		});

		it('falls back at once when the stream endpoint answers 429', async () => {
			api.reply = unchanged(() => withStream());
			streamBehaviour = 'full';
			const provider = authenticatedProvider({ eventSource: scripted, logging: true });
			await provider.initialize({});
			expect(provider.changeDetection).toMatchObject({ mode: 'stream', fallback: false });

			await vi.advanceTimersByTimeAsync(10);

			expect(provider.changeDetection).toMatchObject({ mode: 'polling', fallback: true, reason: 'stream capacity reached' });
			expect(messages(logs.warn)).toContain(
				'[Flagship] Real-time updates are unavailable (stream capacity reached). Polling every 60 s until they resume.',
			);
			await vi.advanceTimersByTimeAsync(3 * MINUTE);
			expect(api.polls).toHaveLength(3);
			expect(messages(logs.warn).filter((message) => message.includes('Real-time updates are unavailable'))).toHaveLength(1);
		});

		it('starts polling after the second consecutive stream failure and sees private and public changes', async () => {
			api.reply = unchanged(() => withStream());
			streamBehaviour = 'fail';
			const provider = authenticatedProvider({ eventSource: scripted, logging: true });
			const { changed, stale } = events(provider);
			await provider.initialize({});

			// First failure: reconnect at once, no fallback yet.
			await vi.advanceTimersByTimeAsync(10);
			expect(provider.changeDetection.fallback).toBe(false);
			expect(FakeEventSource.instances).toHaveLength(2);
			// Second failure in a row.
			await vi.advanceTimersByTimeAsync(10);
			expect(provider.changeDetection).toMatchObject({ mode: 'polling', fallback: true, reason: 'stream unavailable' });

			api.reply = (request) =>
				request.headers.get('If-None-Match') === '"e2"'
					? notModified()
					: ok([flag('private', false), flag('public', false)], { etag: '"e2"', version: 'v2', eventStreams: stream('t2') });
			await vi.advanceTimersByTimeAsync(MINUTE);

			expect(changed).toHaveBeenCalledWith(expect.objectContaining({ flagsChanged: ['private', 'public'] }));
			expect(value(provider, 'private').value).toBe(false);
			expect(api.polls.length).toBeGreaterThanOrEqual(1);
			// Polls keep the cache current, so the outage is reported once, not on every failed reconnect.
			await vi.advanceTimersByTimeAsync(10 * MINUTE);
			expect(stale).toHaveBeenCalledTimes(1);
			expect(provider.status).toBe(ProviderStatus.READY);
			expect(api.polls.length).toBeGreaterThanOrEqual(10);
			expect(messages(logs.warn).filter((message) => message.includes('Real-time updates are unavailable'))).toEqual([
				'[Flagship] Real-time updates are unavailable (stream unavailable). Polling every 60 s until they resume.',
			]);
			// No request during fallback goes to the public endpoint.
			for (const request of api.requests) {
				expect(request.url).toBe(AUTHENTICATED_BULK_URL);
				expect(request.headers.get('Authorization')).toBe(`Bearer ${authToken}`);
			}
		});

		it('keeps retrying streams between polls and stops polling once one opens', async () => {
			api.reply = unchanged(() => withStream());
			streamBehaviour = 'fail';
			const provider = authenticatedProvider({ eventSource: scripted, logging: true });
			await provider.initialize({});
			await vi.advanceTimersByTimeAsync(5 * MINUTE);
			expect(provider.changeDetection.fallback).toBe(true);
			const attempts = FakeEventSource.instances.length;
			expect(attempts).toBeGreaterThan(5);

			streamBehaviour = 'open';
			await vi.advanceTimersByTimeAsync(MINUTE);

			expect(provider.changeDetection).toMatchObject({ access: 'authenticated', mode: 'stream', fallback: false });
			expect(provider.changeDetection.reason).toBeUndefined();
			expect(messages(logs.info)).toEqual(['[Flagship] Real-time updates resumed.']);
			expect(FakeEventSource.open).toHaveLength(1);
			const settled = api.requests.length;
			await vi.advanceTimersByTimeAsync(30 * MINUTE);
			expect(api.requests).toHaveLength(settled);
		});

		it('connects at once when a fallback poll carries eventStreams, then stops polling', async () => {
			api.reply = unchanged(withoutStream);
			const provider = authenticatedProvider({ eventSource: es, logging: true });
			await provider.initialize({});
			await vi.advanceTimersByTimeAsync(MINUTE);
			expect(api.requests).toHaveLength(2);
			expect(FakeEventSource.instances).toHaveLength(0);

			api.reply = () => ok([flag('private'), flag('public')], { eventStreams: stream('t1') });
			await vi.advanceTimersByTimeAsync(MINUTE);
			expect(api.requests).toHaveLength(3);
			expect(FakeEventSource.instances.map((source) => String(source.url))).toEqual(['https://events.example.com/t1']);

			FakeEventSource.instances[0].emit('open');
			expect(provider.changeDetection).toMatchObject({ mode: 'stream', fallback: false });
			await vi.advanceTimersByTimeAsync(30 * MINUTE);
			expect(api.requests).toHaveLength(3);
			expect(messages(logs.info)).toEqual(['[Flagship] Real-time updates resumed.']);
		});

		it('never starts polling for a stream that drops once and reconnects at once', async () => {
			api.reply = () => withStream();
			const provider = authenticatedProvider({ eventSource: es, logging: true });
			await provider.initialize({});
			FakeEventSource.instances[0].emit('open');

			FakeEventSource.instances[0].emit('error');
			await vi.advanceTimersByTimeAsync(0);
			expect(FakeEventSource.instances).toHaveLength(2);
			FakeEventSource.instances[1].emit('open');
			await vi.advanceTimersByTimeAsync(30 * MINUTE);

			// The initial load and the reconnect's discovery; no poll.
			expect(api.requests).toHaveLength(2);
			expect(api.polls).toHaveLength(0);
			expect(provider.changeDetection).toMatchObject({ mode: 'stream', fallback: false });
			expect(messages(logs.warn).filter((message) => message.includes('Real-time updates'))).toEqual([]);
			expect(messages(logs.info)).toEqual([]);
		});

		it('counts failures per outage: a drop after a recovered stream is a first failure again', async () => {
			api.reply = () => withStream();
			const provider = authenticatedProvider({ eventSource: es });
			await provider.initialize({});
			for (let round = 0; round < 5; round++) {
				FakeEventSource.instances[round].emit('open');
				await vi.advanceTimersByTimeAsync(10 * SECOND);
				FakeEventSource.instances[round].emit('error');
				await vi.advanceTimersByTimeAsync(0);
			}

			expect(FakeEventSource.instances).toHaveLength(6);
			expect(provider.changeDetection.fallback).toBe(false);
		});

		it("waits for streams without polling with streamFallback: 'none'", async () => {
			api.reply = withoutStream;
			const provider = authenticatedProvider({ eventSource: es, streamFallback: 'none', logging: true });
			await provider.initialize({});
			await vi.advanceTimersByTimeAsync(30 * MINUTE);

			expect(api.requests).toHaveLength(1);
			expect(provider.changeDetection).toMatchObject({ mode: 'none', fallback: false, reason: 'no event stream advertised' });
			expect(messages(logs.warn)).toEqual([
				'[Flagship] Real-time updates are unavailable (no event stream advertised). Waiting for them to resume.',
			]);
		});

		it("keeps reconnecting, reporting staleness and not polling during a stream outage with streamFallback: 'none'", async () => {
			api.reply = () => withStream();
			streamBehaviour = 'fail';
			const provider = authenticatedProvider({ eventSource: scripted, streamFallback: 'none' });
			await provider.initialize({});
			const { stale, ready } = events(provider);
			await vi.advanceTimersByTimeAsync(5 * MINUTE);

			expect(api.polls).toHaveLength(0);
			expect(FakeEventSource.instances.length).toBeGreaterThan(5);
			// Rediscovery succeeds on every attempt, but only an open stream ends the outage.
			expect(stale).toHaveBeenCalledTimes(1);
			expect(ready).not.toHaveBeenCalled();
			expect(provider.status).toBe(ProviderStatus.STALE);
			expect(provider.changeDetection).toMatchObject({ mode: 'none', fallback: false, reason: 'stream unavailable' });

			streamBehaviour = 'open';
			await vi.advanceTimersByTimeAsync(MINUTE);
			expect(ready).toHaveBeenCalledTimes(1);
			expect(provider.status).toBe(ProviderStatus.READY);
			expect(provider.changeDetection).toMatchObject({ mode: 'stream' });
		});

		it('backs off when streams open and close at once', async () => {
			api.reply = () => withStream();
			const provider = authenticatedProvider({ eventSource: es });
			await provider.initialize({});
			for (let elapsed = 0; elapsed < MINUTE; elapsed += 100) {
				const source = FakeEventSource.open.at(-1);
				source?.emit('open');
				source?.emit('error');
				await vi.advanceTimersByTimeAsync(100);
			}

			// 0.5 s doubling to 30 s, give or take jitter: about eight attempts, not hundreds.
			expect(api.requests.length).toBeGreaterThan(4);
			expect(api.requests.length).toBeLessThan(12);
		});

		describe('context changes with an open stream', () => {
			/** Like the real API: a stream is advertised only to a request that asks for one. */
			const advertise =
				(ticket: () => string, version = () => 'v1') =>
				(request: RecordedRequest) =>
					ok([], {
						version: version(),
						eventStreams: request.headers.get('Flagship-Event-Stream') === 'sse' ? stream(ticket()) : undefined,
					});

			it('keeps the stream when the new context is given the same one', async () => {
				api.reply = advertise(() => 'shared');
				const provider = authenticatedProvider({ eventSource: es });
				await provider.initialize({ targetingKey: 'a' });
				FakeEventSource.instances[0].emit('open');

				await provider.onContextChange({ targetingKey: 'a' }, { targetingKey: 'b' });

				expect(api.last.headers.get('Flagship-Event-Stream')).toBe('sse');
				expect(FakeEventSource.instances).toHaveLength(1);
				expect(FakeEventSource.open).toHaveLength(1);
				expect(provider.changeDetection).toMatchObject({ mode: 'stream', fallback: false });
			});

			it('moves to a new ticket and still confirms a change the old stream announced', async () => {
				let ticket = 0;
				let version = 'v1';
				api.reply = advertise(
					() => `t${++ticket}`,
					() => version,
				);
				const provider = authenticatedProvider({ eventSource: es });
				await provider.initialize({ targetingKey: 'a' });
				FakeEventSource.instances[0].emit('open');
				FakeEventSource.instances[0].emit('message', JSON.stringify({ type: 'refetchEvaluation', etag: 'v2' }));
				await vi.advanceTimersByTimeAsync(100);

				await provider.onContextChange({ targetingKey: 'a' }, { targetingKey: 'b' });
				expect(FakeEventSource.instances.map((source) => source.closed)).toEqual([true, false]);
				FakeEventSource.instances[1].emit('open');
				expect(provider.changeDetection).toMatchObject({ mode: 'stream', fallback: false });

				version = 'v2';
				const before = api.requests.length;
				await vi.advanceTimersByTimeAsync(MINUTE);
				expect(api.requests.length).toBeGreaterThan(before);
				expect(api.last.url).toContain('flagConfigEtag=v2');
			});
		});

		it.each([
			['a response without metadata.version', () => new Response(JSON.stringify({ flags: [] }), { headers: { ETag: '"other"' } })],
			['a response whose ETag matches the event', () => ok([], { version: 'v12', etag: 'W/"abc123"' })],
		])('refetches once for an event confirmed by %s', async (_name, reply) => {
			api.reply = () => withStream();
			const provider = authenticatedProvider({ eventSource: es });
			await provider.initialize({});
			FakeEventSource.instances[0].emit('open');
			api.reply = reply;
			FakeEventSource.instances[0].emit('message', JSON.stringify({ type: 'refetchEvaluation', etag: '"abc123"' }));
			await vi.advanceTimersByTimeAsync(MINUTE);

			expect(api.requests).toHaveLength(2);
		});

		it('polls at fallbackPollInterval', async () => {
			api.reply = unchanged(withoutStream);
			const provider = authenticatedProvider({ eventSource: es, fallbackPollInterval: 120_000, pollInterval: 5000 });
			await provider.initialize({});

			await vi.advanceTimersByTimeAsync(2 * MINUTE - 1);
			expect(api.requests).toHaveLength(1);
			await vi.advanceTimersByTimeAsync(1);
			expect(api.requests).toHaveLength(2);
		});

		it('falls back when the runtime has no EventSource', async () => {
			vi.stubGlobal('EventSource', undefined);
			api.reply = unchanged(() => withStream());
			const provider = authenticatedProvider();
			await provider.initialize({});
			await vi.advanceTimersByTimeAsync(MINUTE);

			expect(api.polls).toHaveLength(1);
			expect(api.last.headers.has('Flagship-Event-Stream')).toBe(false);
			expect(provider.changeDetection).toMatchObject({ mode: 'polling', fallback: true, reason: 'no EventSource implementation' });
		});

		it('falls back after a context change whose response stops advertising a stream', async () => {
			api.reply = () => withStream();
			const provider = authenticatedProvider({ eventSource: es });
			await provider.initialize({ targetingKey: 'a' });
			FakeEventSource.instances[0].emit('open');

			api.reply = unchanged(withoutStream);
			await provider.onContextChange({ targetingKey: 'a' }, { targetingKey: 'b' });
			expect(FakeEventSource.open).toHaveLength(0);
			expect(provider.changeDetection).toMatchObject({ mode: 'polling', fallback: true });
			await vi.advanceTimersByTimeAsync(MINUTE);
			expect(api.polls).toHaveLength(1);
		});

		describe('poll failures', () => {
			it.each([429, 503])('goes STALE on a %i, honours Retry-After and recovers', async (status) => {
				api.reply = withoutStream;
				const provider = authenticatedProvider({ eventSource: es });
				await provider.initialize({});
				const { stale, ready } = events(provider);

				api.reply = () => failure(status, { 'Retry-After': '300' });
				await vi.advanceTimersByTimeAsync(MINUTE);
				expect(provider.status).toBe(ProviderStatus.STALE);
				expect(stale).toHaveBeenCalledWith(
					expect.objectContaining({
						message: status === 429 ? 'Rate limited; retrying in 300 s' : 'Service unavailable; retrying in 300 s',
					}),
				);
				expect(value(provider, 'private').value).toBe(true);

				api.reply = () => notModified();
				await vi.advanceTimersByTimeAsync(315 * SECOND - 1);
				expect(api.requests).toHaveLength(2);
				await vi.advanceTimersByTimeAsync(1);
				expect(api.requests).toHaveLength(3);
				expect(provider.status).toBe(ProviderStatus.READY);
				expect(ready).toHaveBeenCalledTimes(1);
			});

			it('backs off on network errors and recovers', async () => {
				api.reply = withoutStream;
				const provider = authenticatedProvider({ eventSource: es });
				const { stale } = events(provider);
				await provider.initialize({});

				api.reply = () => {
					throw new TypeError('fetch failed');
				};
				// Polls at 1, 2, 4 and 8 minutes: the wait doubles after the second failure.
				await vi.advanceTimersByTimeAsync(8 * MINUTE);
				expect(api.requests).toHaveLength(5);
				expect(stale).toHaveBeenCalledTimes(1);
				expect(provider.status).toBe(ProviderStatus.STALE);

				api.reply = () => notModified();
				await vi.advanceTimersByTimeAsync(5 * MINUTE);
				expect(provider.status).toBe(ProviderStatus.READY);
			});

			it.each([401, 403])('is fatal on a %i, as without the fallback', async (status) => {
				api.reply = withoutStream;
				const provider = authenticatedProvider({ eventSource: es });
				const { error } = events(provider);
				await provider.initialize({});

				api.reply = () => failure(status);
				await vi.advanceTimersByTimeAsync(30 * MINUTE);

				expect(provider.status).toBe(ProviderStatus.FATAL);
				expect(error).toHaveBeenCalledWith(expect.objectContaining({ errorCode: ErrorCode.PROVIDER_FATAL }));
				expect(api.requests).toHaveLength(2);
				expect(provider.changeDetection).toMatchObject({ mode: 'none', fallback: false, reason: 'credentials rejected' });
			});
		});
	});

	describe('case 3: polling instead of streams', () => {
		it('polls the authenticated endpoint every pollInterval with credentials and never opens a stream', async () => {
			api.reply = unchanged(() => ok([flag('private')], { eventStreams: stream('t1') }));
			const provider = authenticatedProvider({ changeDetection: 'polling', pollInterval: 30_000, eventSource: es });
			const { changed } = events(provider);
			await provider.initialize({});
			expect(provider.changeDetection).toMatchObject({ access: 'authenticated', mode: 'polling', fallback: false });
			expect(provider.changeDetection.reason).toBeUndefined();

			await vi.advanceTimersByTimeAsync(30 * SECOND);
			api.reply = (request) =>
				request.headers.get('If-None-Match') === '"e2"' ? notModified() : ok([flag('private', false)], { etag: '"e2"' });
			await vi.advanceTimersByTimeAsync(5 * MINUTE);

			expect(api.requests).toHaveLength(12);
			for (const request of api.requests) {
				expect(request.url).toBe(AUTHENTICATED_BULK_URL);
				expect(request.headers.get('Authorization')).toBe(`Bearer ${authToken}`);
				expect(request.headers.has('Flagship-Event-Stream')).toBe(false);
			}
			expect(changed).toHaveBeenCalledTimes(1);
			expect(changed).toHaveBeenCalledWith(expect.objectContaining({ flagsChanged: ['private'] }));
			expect(FakeEventSource.instances).toHaveLength(0);
		});

		it('polls the public endpoint every pollInterval without credentials and never opens a stream', async () => {
			api.reply = unchanged(() => ok([flag('banner')], { eventStreams: stream('t1') }));
			const provider = publicProvider({ changeDetection: 'polling', pollInterval: 10_000, eventSource: es });
			await provider.initialize({});
			await vi.advanceTimersByTimeAsync(MINUTE);

			expect(api.requests).toHaveLength(7);
			for (const request of api.requests) {
				expect(request.url).toBe(PUBLIC_BULK_URL);
				expect(request.headers.has('Authorization')).toBe(false);
			}
			expect(FakeEventSource.instances).toHaveLength(0);
			expect(provider.changeDetection).toMatchObject({ access: 'public', mode: 'polling', fallback: false });
		});

		it('uses the fallback interval when pollInterval is unset', async () => {
			api.reply = unchanged(() => ok([]));
			const anonymous = publicProvider({ changeDetection: 'polling' });
			await anonymous.initialize({});
			await vi.advanceTimersByTimeAsync(30 * SECOND);
			expect(api.requests).toHaveLength(2);
			await anonymous.onClose();

			api.requests = [];
			const authenticated = authenticatedProvider({ changeDetection: 'polling' });
			await authenticated.initialize({});
			await vi.advanceTimersByTimeAsync(59 * SECOND);
			expect(api.requests).toHaveLength(1);
			await vi.advanceTimersByTimeAsync(SECOND);
			expect(api.requests).toHaveLength(2);
		});

		it('handles public failures as in case 1 outside a browser', async () => {
			api.reply = () => failure(401);
			const provider = publicProvider({ changeDetection: 'polling', pollInterval: 60_000 });
			await expect(provider.initialize({})).rejects.toThrow(NO_PUBLIC_FLAGS);

			api.reply = () => ok([flag('banner')]);
			await vi.advanceTimersByTimeAsync(5 * MINUTE);
			expect(provider.status).toBe(ProviderStatus.READY);
			expect(api.requests).toHaveLength(2);
		});

		it("makes no background requests with changeDetection: 'none' in either access mode", async () => {
			const anonymous = publicProvider({ changeDetection: 'none', pollInterval: 5000 });
			const authenticated = authenticatedProvider({ changeDetection: 'none', pollInterval: 5000, eventSource: es });
			await anonymous.initialize({});
			await authenticated.initialize({});
			await vi.advanceTimersByTimeAsync(30 * MINUTE);

			expect(api.requests).toHaveLength(2);
			expect(anonymous.changeDetection).toMatchObject({ access: 'public', mode: 'none', fallback: false });
			expect(authenticated.changeDetection).toMatchObject({ access: 'authenticated', mode: 'none', fallback: false });
		});
	});

	describe('case 4: browser with a backend proxy', () => {
		const ofrepBaseUrl = 'https://app.example.com/api/flagship';
		const PROXY_BULK_URL = `${ofrepBaseUrl}/ofrep/v1/evaluate/flags`;

		it('streams through a proxy that forwards discovery, connecting to the stream host directly', async () => {
			api.reply = () => ok([flag('private', false)], { eventStreams: stream('bound-to-origin') });
			const provider = create({ ofrepBaseUrl, eventSource: es, logging: true });
			const { changed } = events(provider);
			await provider.initialize({});

			expect(api.requests[0].url).toBe(PROXY_BULK_URL);
			expect(api.requests[0].headers.get('Flagship-Event-Stream')).toBe('sse');
			expect(api.requests[0].headers.has('Authorization')).toBe(false);
			expect(FakeEventSource.instances.map((source) => String(source.url))).toEqual(['https://events.example.com/bound-to-origin']);
			FakeEventSource.instances[0].emit('open');
			expect(provider.changeDetection).toMatchObject({ access: 'proxied', mode: 'stream', fallback: false });

			// A private flag changes: the refetch goes through the proxy with the event's etag.
			api.reply = () => ok([flag('private', true)], { etag: '"e2"', version: 'v2' });
			FakeEventSource.instances[0].emit('message', JSON.stringify({ type: 'refetchEvaluation', etag: 'v2' }));
			await vi.advanceTimersByTimeAsync(2 * SECOND);

			expect(api.requests).toHaveLength(2);
			expect(api.last.url).toBe(`${PROXY_BULK_URL}?flagConfigEtag=v2`);
			expect(changed).toHaveBeenCalledWith(expect.objectContaining({ flagsChanged: ['private'] }));
			expect(value(provider, 'private').value).toBe(true);

			await vi.advanceTimersByTimeAsync(30 * MINUTE);
			expect(api.requests).toHaveLength(2);
			expect(logs.warn).not.toHaveBeenCalled();
			expect(logs.info).not.toHaveBeenCalled();
		});

		it('polls the proxy every 60 s and warns once when it drops the stream discovery', async () => {
			api.reply = unchanged(() => ok([flag('private')]));
			const provider = create({ ofrepBaseUrl, eventSource: es, logging: true });
			await provider.initialize({});
			await vi.advanceTimersByTimeAsync(10 * MINUTE);

			expect(api.requests).toHaveLength(11);
			for (const request of api.requests) {
				expect(request.url).toBe(PROXY_BULK_URL);
				expect(request.headers.get('Flagship-Event-Stream')).toBe('sse');
			}
			expect(provider.changeDetection).toMatchObject({
				access: 'proxied',
				mode: 'polling',
				fallback: true,
				reason: 'no event stream advertised',
			});
			expect(messages(logs.warn)).toEqual([
				'[Flagship] The response from ofrepBaseUrl advertised no event stream, so changes are polled every 60 s. ' +
					'If this is a proxy, forward the Flagship-Event-Stream and Origin headers and return the body unchanged.',
			]);
			// Never the public-mode message, even though the browser holds no credentials.
			expect(logs.info).not.toHaveBeenCalled();
		});

		it('polls through the proxy, never the public endpoint, while streams are blocked', async () => {
			api.reply = unchanged(() => ok([flag('private')], { eventStreams: stream('t1') }));
			streamBehaviour = 'fail';
			const provider = create({ ofrepBaseUrl, eventSource: scripted });
			await provider.initialize({});
			await vi.advanceTimersByTimeAsync(10 * MINUTE);

			expect(provider.changeDetection).toMatchObject({ access: 'proxied', mode: 'polling', fallback: true, reason: 'stream unavailable' });
			expect(api.polls.length).toBeGreaterThanOrEqual(9);
			for (const request of api.requests) {
				expect(request.url).toBe(PROXY_BULK_URL);
				expect(request.url).not.toContain('/public/');
			}
		});

		it('polls a public base URL every 60 s, or at fallbackPollInterval', async () => {
			api.reply = unchanged(() => ok([flag('banner')]));
			const slow = create({ ofrepBaseUrl: `${APP_URL}/public`, eventSource: es });
			await slow.initialize({});
			await vi.advanceTimersByTimeAsync(MINUTE);
			expect(api.requests).toHaveLength(2);
			expect(api.last.url).toBe(PUBLIC_BULK_URL);
			await slow.onClose();

			api.requests = [];
			const fast = create({ ofrepBaseUrl: `${APP_URL}/public`, eventSource: es, fallbackPollInterval: 30_000 });
			await fast.initialize({});
			await vi.advanceTimersByTimeAsync(MINUTE);
			expect(api.requests).toHaveLength(3);
		});
	});

	describe('keeping change detection alive', () => {
		const withStream = (ticket = 't1') => ok([flag('private'), flag('public')], { eventStreams: stream(ticket) });
		const withoutStream = () => ok([flag('private'), flag('public')]);
		/** A response the test settles by hand, for requests that must overlap something else. */
		const pending = () => {
			let resolve!: (response: Response) => void;
			let reject!: (error: unknown) => void;
			const promise = new Promise<Response>((res, rej) => {
				resolve = res;
				reject = rej;
			});
			return { promise, resolve, reject };
		};

		describe('after a load fails with credentials or a proxy', () => {
			it('retries a failed initialization at the fallback interval, then streams', async () => {
				api.reply = () => failure(503);
				const provider = authenticatedProvider({ eventSource: es });
				const { ready } = events(provider);
				await expect(provider.initialize({})).rejects.toThrow('HTTP 503');

				expect(provider.status).toBe(ProviderStatus.ERROR);
				expect(provider.changeDetection).toMatchObject({ mode: 'polling', fallback: true, reason: 'evaluation failed' });

				api.reply = () => withStream();
				await vi.advanceTimersByTimeAsync(MINUTE - 1);
				expect(api.requests).toHaveLength(1);
				await vi.advanceTimersByTimeAsync(1);
				expect(api.requests).toHaveLength(2);
				expect(api.last.headers.get('Flagship-Event-Stream')).toBe('sse');
				expect(provider.status).toBe(ProviderStatus.READY);
				expect(ready).toHaveBeenCalledTimes(1);
				expect(value(provider, 'private').value).toBe(true);

				FakeEventSource.instances[0].emit('open');
				expect(provider.changeDetection).toMatchObject({ mode: 'stream', fallback: false });
				await vi.advanceTimersByTimeAsync(30 * MINUTE);
				expect(api.requests).toHaveLength(2);
			});

			it('backs off while the retries keep failing', async () => {
				api.reply = () => {
					throw new TypeError('fetch failed');
				};
				const provider = authenticatedProvider({ eventSource: es });
				await expect(provider.initialize({})).rejects.toThrow('Network error');

				// Retries at 1, 3, 7 and 12 minutes: the wait doubles up to five minutes.
				await vi.advanceTimersByTimeAsync(12 * MINUTE);
				expect(api.requests).toHaveLength(5);
				expect(provider.status).toBe(ProviderStatus.ERROR);
			});

			it('recovers from a context change made inside a Retry-After window', async () => {
				api.reply = unchanged(withoutStream);
				const provider = authenticatedProvider({ eventSource: es });
				await provider.initialize({});
				const { ready } = events(provider);

				api.reply = () => failure(429, { 'Retry-After': '300' });
				await vi.advanceTimersByTimeAsync(MINUTE);
				expect(api.requests).toHaveLength(2);

				// The server asked for silence, so the load fails without a request and the cache is gone.
				api.reply = withoutStream;
				await expect(provider.onContextChange({}, { targetingKey: 'user-2' })).rejects.toThrow(/rate limited/);
				expect(api.requests).toHaveLength(2);
				expect(provider.status).toBe(ProviderStatus.ERROR);
				expect(value(provider, 'private').errorCode).toBe(ErrorCode.FLAG_NOT_FOUND);
				expect(provider.changeDetection).toMatchObject({ mode: 'polling', fallback: true });

				await vi.advanceTimersByTimeAsync(5 * MINUTE);
				expect(api.requests).toHaveLength(2);
				await vi.advanceTimersByTimeAsync(15 * SECOND);
				expect(api.requests).toHaveLength(3);
				expect(api.last.body).toEqual({ context: { targetingKey: 'user-2' } });
				expect(api.last.headers.has('If-None-Match')).toBe(false);
				expect(provider.status).toBe(ProviderStatus.READY);
				expect(ready).toHaveBeenCalledTimes(1);
				expect(value(provider, 'private').value).toBe(true);

				// The fallback carries on from there.
				await vi.advanceTimersByTimeAsync(MINUTE);
				expect(api.requests).toHaveLength(4);
			});

			it("keeps polling after a failed context change with changeDetection: 'polling'", async () => {
				api.reply = unchanged(withoutStream);
				const provider = authenticatedProvider({ changeDetection: 'polling', pollInterval: 30 * SECOND });
				await provider.initialize({});
				const { ready } = events(provider);

				api.reply = () => failure(503);
				await expect(provider.onContextChange({}, { targetingKey: 'user-2' })).rejects.toThrow('HTTP 503');
				expect(provider.status).toBe(ProviderStatus.ERROR);
				expect(provider.changeDetection).toMatchObject({ mode: 'polling', fallback: false });

				api.reply = withoutStream;
				await vi.advanceTimersByTimeAsync(30 * SECOND);
				expect(api.requests).toHaveLength(3);
				expect(provider.status).toBe(ProviderStatus.READY);
				expect(ready).toHaveBeenCalledTimes(1);
				expect(value(provider, 'private').value).toBe(true);

				await vi.advanceTimersByTimeAsync(MINUTE);
				expect(api.requests).toHaveLength(5);
			});

			it('retries through a proxy, never the public endpoint', async () => {
				api.reply = () => failure(503);
				const provider = create({ ofrepBaseUrl: 'https://app.example.com/api/flagship', eventSource: es });
				await expect(provider.initialize({})).rejects.toThrow('HTTP 503');

				api.reply = withoutStream;
				await vi.advanceTimersByTimeAsync(MINUTE);
				expect(provider.status).toBe(ProviderStatus.READY);
				expect(api.requests.map((request) => request.url)).toEqual([
					'https://app.example.com/api/flagship/ofrep/v1/evaluate/flags',
					'https://app.example.com/api/flagship/ofrep/v1/evaluate/flags',
				]);
			});

			it.each([401, 403])('stays fatal on a %i and reports that nothing is detected', async (status) => {
				api.reply = () => failure(status);
				const provider = authenticatedProvider({ eventSource: es });
				await expect(provider.initialize({})).rejects.toThrow(`HTTP ${status}`);

				expect(provider.status).toBe(ProviderStatus.FATAL);
				expect(provider.changeDetection).toMatchObject({ mode: 'none', fallback: false, reason: 'credentials rejected' });
				api.reply = withoutStream;
				await vi.advanceTimersByTimeAsync(30 * MINUTE);
				expect(api.requests).toHaveLength(1);
			});

			it("does not retry with streamFallback: 'none', and says so", async () => {
				api.reply = () => failure(503);
				const provider = authenticatedProvider({ eventSource: es, streamFallback: 'none' });
				await expect(provider.initialize({})).rejects.toThrow('HTTP 503');

				expect(provider.changeDetection).toMatchObject({ mode: 'none', fallback: false, reason: 'evaluation failed' });
				api.reply = withoutStream;
				await vi.advanceTimersByTimeAsync(30 * MINUTE);
				expect(api.requests).toHaveLength(1);
			});
		});

		it('recovers when a stream opens while a fallback poll that then fails is in flight', async () => {
			api.reply = unchanged(withoutStream);
			const provider = authenticatedProvider({ eventSource: es });
			await provider.initialize({});
			const { stale, ready } = events(provider);

			// A poll discovers a stream, which has not opened yet, so the fallback continues.
			api.reply = () => withStream();
			await vi.advanceTimersByTimeAsync(MINUTE);
			expect(FakeEventSource.instances).toHaveLength(1);

			const poll = pending();
			api.fetch.mockImplementationOnce(() => poll.promise);
			await vi.advanceTimersByTimeAsync(MINUTE);
			FakeEventSource.instances[0].emit('open');
			expect(provider.changeDetection).toMatchObject({ mode: 'stream', fallback: false });
			poll.reject(new TypeError('fetch failed'));
			await vi.advanceTimersByTimeAsync(0);
			expect(provider.status).toBe(ProviderStatus.STALE);
			expect(stale).toHaveBeenCalledTimes(1);

			// The stream ended the fallback, so the failed poll is repeated until one succeeds.
			api.reply = unchanged(() => withStream());
			const before = api.requests.length;
			await vi.advanceTimersByTimeAsync(MINUTE);
			expect(api.requests).toHaveLength(before + 1);
			expect(provider.status).toBe(ProviderStatus.READY);
			expect(ready).toHaveBeenCalledTimes(1);

			await vi.advanceTimersByTimeAsync(30 * MINUTE);
			expect(api.requests).toHaveLength(before + 1);
			expect(FakeEventSource.open).toHaveLength(1);
		});

		describe('timer bounds', () => {
			const MAX_TIMER_DELAY = 2 ** 31 - 1;
			const longestTimer = (spy: { mock: { calls: Array<Array<unknown>> } }): number =>
				Math.max(...spy.mock.calls.map(([, delay]) => (typeof delay === 'number' ? delay : 0)));

			it.each([Number.MAX_SAFE_INTEGER, 2 ** 31, 3_000_000_000])(
				'never sets a timer longer than a timer accepts (%d ms)',
				async (interval) => {
					api.reply = unchanged(() => ok([]));
					const timers = vi.spyOn(globalThis, 'setTimeout');
					const provider = publicProvider({ fallbackPollInterval: interval });
					await provider.initialize({});

					expect(longestTimer(timers)).toBe(MAX_TIMER_DELAY);
					await vi.advanceTimersByTimeAsync(60 * MINUTE);
					expect(api.requests).toHaveLength(1);
				},
			);

			it('bounds the slow poll of an app without public flags', async () => {
				api.reply = () => failure(401);
				const timers = vi.spyOn(globalThis, 'setTimeout');
				const provider = publicProvider({ fallbackPollInterval: 1_000_000_000 });
				await expect(provider.initialize({})).rejects.toThrow(NO_PUBLIC_FLAGS);

				expect(longestTimer(timers)).toBe(MAX_TIMER_DELAY);
				await vi.advanceTimersByTimeAsync(60 * MINUTE);
				expect(api.requests).toHaveLength(1);
			});

			it('bounds a Retry-After date far in the future', async () => {
				vi.setSystemTime(new Date('2030-01-01T00:00:00Z'));
				api.reply = unchanged(() => ok([]));
				const provider = publicProvider();
				await provider.initialize({});

				const timers = vi.spyOn(globalThis, 'setTimeout');
				api.reply = () => failure(429, { 'Retry-After': 'Wed, 01 Jan 2031 00:00:00 GMT' });
				await vi.advanceTimersByTimeAsync(30 * SECOND);
				expect(api.requests).toHaveLength(2);

				expect(longestTimer(timers)).toBe(MAX_TIMER_DELAY);
				await vi.advanceTimersByTimeAsync(60 * MINUTE);
				expect(api.requests).toHaveLength(2);
			});
		});

		describe('page visibility', () => {
			let doc: FakeDocument;
			beforeEach(() => {
				doc = new FakeDocument();
				vi.stubGlobal('document', doc);
			});

			it('pauses polling on a page that was already hidden when the provider initialized', async () => {
				api.reply = unchanged(() => ok([flag('banner', false)]));
				doc.visibilityState = 'hidden';
				const provider = publicProvider();
				await provider.initialize({});

				// Polls at 30, 60 and 90 s, then the 120 s inactivity delay pauses them.
				await vi.advanceTimersByTimeAsync(30 * MINUTE);
				expect(api.requests).toHaveLength(4);

				api.reply = (request) => (request.headers.has('If-None-Match') ? notModified() : ok([flag('banner', true)], { etag: '"e2"' }));
				doc.set('visible');
				await vi.advanceTimersByTimeAsync(0);
				expect(api.requests).toHaveLength(5);
				expect(api.last.headers.has('If-None-Match')).toBe(false);
				expect(value(provider, 'banner').value).toBe(true);
				await vi.advanceTimersByTimeAsync(30 * SECOND);
				expect(api.requests).toHaveLength(6);
			});

			it('pauses again when it is closed and initialized on a hidden page', async () => {
				api.reply = unchanged(() => ok([]));
				const provider = publicProvider();
				await provider.initialize({});
				doc.set('hidden');
				await provider.onClose();

				api.requests = [];
				await provider.initialize({});
				await vi.advanceTimersByTimeAsync(30 * MINUTE);
				expect(api.requests).toHaveLength(4);
			});

			it('pauses and resumes the fallback of a provider with credentials', async () => {
				api.reply = unchanged(withoutStream);
				const provider = authenticatedProvider({ eventSource: es });
				await provider.initialize({});

				doc.set('hidden');
				// Polls at 60 s; the 120 s inactivity delay pauses the next one.
				await vi.advanceTimersByTimeAsync(30 * MINUTE);
				expect(api.requests).toHaveLength(2);

				doc.set('visible');
				await vi.advanceTimersByTimeAsync(0);
				expect(api.requests).toHaveLength(3);
				expect(api.last.url).toBe(AUTHENTICATED_BULK_URL);
				expect(api.last.headers.has('If-None-Match')).toBe(false);
				await vi.advanceTimersByTimeAsync(MINUTE);
				expect(api.requests).toHaveLength(4);
			});

			it("makes no request on return to the page without credentials and with streamFallback: 'none'", async () => {
				api.reply = unchanged(() => ok([flag('banner')]));
				const provider = publicProvider({ streamFallback: 'none' });
				await provider.initialize({});

				for (let visit = 0; visit < 5; visit++) {
					doc.set('hidden');
					await vi.advanceTimersByTimeAsync(10 * MINUTE);
					doc.set('visible');
					await vi.advanceTimersByTimeAsync(MINUTE);
				}
				expect(api.requests).toHaveLength(1);
				expect(provider.status).toBe(ProviderStatus.READY);
			});

			it('does not let a slow, older response replace a newer one', async () => {
				api.reply = unchanged(() => ok([flag('banner', false)]));
				const provider = publicProvider();
				const { changed } = events(provider);
				await provider.initialize({});
				doc.set('hidden');
				await vi.advanceTimersByTimeAsync(10 * MINUTE);

				// Returning after a pause refetches unconditionally; this response is slow.
				const slow = pending();
				api.fetch.mockImplementationOnce(() => slow.promise);
				doc.set('visible');
				await vi.advanceTimersByTimeAsync(0);

				// A second, quick return revalidates and gets the current configuration first.
				api.reply = () => ok([flag('banner', true)], { etag: '"e3"', version: 'v3' });
				doc.set('hidden');
				doc.set('visible');
				await vi.advanceTimersByTimeAsync(0);
				expect(value(provider, 'banner').value).toBe(true);
				expect(changed).toHaveBeenCalledTimes(1);

				slow.resolve(ok([flag('banner', false)], { etag: '"e2"', version: 'v2' }));
				await vi.advanceTimersByTimeAsync(0);
				expect(value(provider, 'banner').value).toBe(true);
				expect(changed).toHaveBeenCalledTimes(1);

				// The next poll validates against the response that was kept.
				await vi.advanceTimersByTimeAsync(30 * SECOND);
				expect(api.last.headers.get('If-None-Match')).toBe('"e3"');
			});
		});

		describe('relative proxy URLs', () => {
			it('resolves a relative ofrepBaseUrl against the page origin', async () => {
				vi.stubGlobal('window', { location: { origin: 'https://app.example.com' } });
				api.reply = unchanged(withoutStream);
				const provider = create({ ofrepBaseUrl: '/api/flagship', eventSource: es });
				await provider.initialize({});

				expect(provider.changeDetection.access).toBe('proxied');
				expect(api.requests[0].url).toBe('https://app.example.com/api/flagship/ofrep/v1/evaluate/flags');
				await vi.advanceTimersByTimeAsync(MINUTE);
				expect(api.last.url).toBe('https://app.example.com/api/flagship/ofrep/v1/evaluate/flags');
			});

			it('says why a relative ofrepBaseUrl cannot be used without a page origin', () => {
				vi.stubGlobal('window', undefined);
				expect(() => create({ ofrepBaseUrl: '/api/flagship' })).toThrow(
					'Flagship: relative ofrepBaseUrl "/api/flagship" requires a browser context with window.location.origin',
				);
			});

			it('still rejects a base URL that is neither absolute nor relative to the origin', () => {
				vi.stubGlobal('window', { location: { origin: 'https://app.example.com' } });
				expect(() => create({ ofrepBaseUrl: 'api/flagship' })).toThrow('Flagship: invalid ofrepBaseUrl: api/flagship');
			});
		});

		it.each<[string, FlagshipClientProviderOptions]>([
			['endpoint', { endpoint: 'https://app.example.com/api/flagship/evaluate' }],
			['the custom fetch', { accountId, appId, authToken, fetch: (...args: Parameters<typeof fetch>) => fetch(...args) }],
		])('names %s in the warning when a proxied response advertises no stream', async (source, options) => {
			api.reply = unchanged(withoutStream);
			const provider = create({ ...options, eventSource: es, logging: true });
			await provider.initialize({});

			expect(provider.changeDetection).toMatchObject({ access: 'proxied', mode: 'polling', fallback: true });
			expect(messages(logs.warn)).toEqual([
				`[Flagship] The response from ${source} advertised no event stream, so changes are polled every 60 s. ` +
					'If this is a proxy, forward the Flagship-Event-Stream and Origin headers and return the body unchanged.',
			]);
		});
	});

	describe('provider.changeDetection', () => {
		it('reports the state before initialization and after close', async () => {
			const provider = authenticatedProvider({ eventSource: es });
			expect(provider.changeDetection).toMatchObject({ access: 'authenticated', mode: 'none', fallback: false, reason: 'not initialized' });

			api.reply = () => ok([], { eventStreams: stream('t1') });
			await provider.initialize({});
			expect(provider.changeDetection).toMatchObject({ mode: 'stream', fallback: false });
			await provider.onClose();
			expect(provider.changeDetection).toMatchObject({ mode: 'none', reason: 'not initialized' });
		});

		it('updates since only when the state changes, and returns a copy', async () => {
			vi.setSystemTime(new Date('2030-01-01T00:00:00Z'));
			api.reply = unchanged(() => ok([]));
			const provider = authenticatedProvider({ eventSource: es });
			const created = provider.changeDetection.since;
			expect(created).toEqual(new Date('2030-01-01T00:00:00Z'));

			await vi.advanceTimersByTimeAsync(10 * SECOND);
			await provider.initialize({});
			const fallback = provider.changeDetection;
			expect(fallback.since).toEqual(new Date('2030-01-01T00:00:10Z'));

			await vi.advanceTimersByTimeAsync(10 * MINUTE);
			expect(provider.changeDetection.since).toEqual(fallback.since);
			fallback.since.setFullYear(1999);
			fallback.mode = 'none';
			expect(provider.changeDetection).toMatchObject({ mode: 'polling', since: new Date('2030-01-01T00:00:10Z') });
		});
	});
});
