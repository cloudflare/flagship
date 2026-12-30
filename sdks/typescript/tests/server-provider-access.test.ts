import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import type { HookContext, Logger } from '@openfeature/server-sdk';
import { ErrorCode, ProviderEvents } from '@openfeature/server-sdk';
import { TelemetryHook } from '../src/hooks/telemetry-hook.js';
import type { TelemetryEvent } from '../src/hooks/telemetry-hook.js';
import { FlagshipClientProvider } from '../src/client-provider.js';
import { FlagshipServerProvider } from '../src/server-provider.js';
import type { FlagshipBinding, FlagshipServerProviderOptions } from '../src/types.js';

const noopLogger: Logger = { debug: () => {}, info: () => {}, warn: () => {}, error: () => {} };
const accountId = 'acct-1';
const appId = 'app-1';
const authToken = 'secret-token';
const APP_URL = 'https://api.cloudflare.com/client/v4/accounts/acct-1/flagship/apps/app-1';
const PUBLIC_FLAG_NOT_FOUND = 'Flag not found, or not public. This provider has no credentials, so it can only evaluate public flags.';

interface RecordedRequest {
	url: string;
	method: string;
	headers: Headers;
	body: unknown;
	credentials: RequestCredentials | undefined;
}

const evaluation = (flagKey: string, value: unknown = true): Response =>
	new Response(JSON.stringify({ flagKey, value, variant: 'on', reason: 'STATIC' }), { status: 200 });

class FakeEventSource {
	static instances: Array<FakeEventSource> = [];
	closed = false;
	private readonly listeners = new Map<string, Array<(event: Event) => void>>();
	constructor(readonly url: string | URL) {
		FakeEventSource.instances.push(this);
	}
	addEventListener(type: string, listener: (event: Event) => void): void {
		this.listeners.set(type, [...(this.listeners.get(type) ?? []), listener]);
	}
	close(): void {
		this.closed = true;
	}
	emit(type: string, status?: number): void {
		const event = Object.assign(new Event(type), status === undefined ? {} : { status });
		for (const listener of this.listeners.get(type) ?? []) {
			listener(event);
		}
	}
}
const es = FakeEventSource as unknown as typeof EventSource;

describe('FlagshipServerProvider access mode', () => {
	let requests: Array<RecordedRequest>;
	let reply: (request: RecordedRequest) => Response;
	let info: ReturnType<typeof vi.fn>;
	let warn: ReturnType<typeof vi.fn>;

	const create = (options: FlagshipServerProviderOptions) => new FlagshipServerProvider({ retries: 0, ...options });

	beforeEach(() => {
		requests = [];
		reply = (request) => evaluation(new URL(request.url).searchParams.get('flagKey') ?? 'flag');
		FakeEventSource.instances = [];
		vi.stubGlobal(
			'fetch',
			vi.fn(async (input: string | URL, init?: RequestInit) => {
				const request: RecordedRequest = {
					url: String(input),
					method: init?.method ?? 'GET',
					headers: new Headers(init?.headers),
					body: typeof init?.body === 'string' ? JSON.parse(init.body) : undefined,
					credentials: init?.credentials,
				};
				requests.push(request);
				return reply(request);
			}),
		);
		info = vi.spyOn(console, 'info').mockImplementation(() => undefined) as ReturnType<typeof vi.fn>;
		warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined) as ReturnType<typeof vi.fn>;
		vi.spyOn(console, 'debug').mockImplementation(() => undefined);
	});

	afterEach(() => {
		vi.useRealTimers();
		vi.unstubAllGlobals();
		vi.restoreAllMocks();
	});

	describe('without credentials', () => {
		it('evaluates through the public single-flag endpoint with no credentials', async () => {
			const provider = create({ accountId, appId });
			await provider.initialize();

			const result = await provider.resolveBooleanEvaluation('banner', false, { targetingKey: 'user-1' }, noopLogger);

			expect(result).toMatchObject({ value: true, reason: 'STATIC', variant: 'on' });
			expect(requests).toHaveLength(1);
			expect(requests[0].url).toBe(`${APP_URL}/public/evaluate?flagKey=banner&targetingKey=user-1`);
			expect(requests[0].method).toBe('GET');
			expect(requests[0].headers.has('Authorization')).toBe(false);
			expect(requests[0].credentials).toBe('omit');
			expect(provider.changeDetection).toMatchObject({ access: 'public', mode: 'none', fallback: false, reason: 'no credentials' });
		});

		it('sends structured context as a text/plain body, which needs no CORS preflight', async () => {
			reply = () => evaluation('banner');
			const provider = create({ accountId, appId, fetchOptions: { headers: { 'X-Trace': '1' } } });

			await provider.resolveBooleanEvaluation('banner', false, { targetingKey: 'user-1', team: { id: 7 } }, noopLogger);

			expect(requests[0].url).toBe(`${APP_URL}/public/evaluate`);
			expect(requests[0].method).toBe('POST');
			expect([...requests[0].headers.keys()]).toEqual(['content-type']);
			expect(requests[0].headers.get('Content-Type')).toBe('text/plain;charset=UTF-8');
			expect(requests[0].body).toEqual({ flagKey: 'banner', context: { targetingKey: 'user-1', team: { id: 7 } } });
		});

		it.each([401, 404])('returns FLAG_NOT_FOUND with the public-mode message for a private flag (%i)', async (status) => {
			reply = () => new Response(null, { status });
			const provider = create({ accountId, appId });

			const result = await provider.resolveStringEvaluation('private-flag', 'fallback', {}, noopLogger);

			expect(result).toEqual({
				value: 'fallback',
				reason: 'ERROR',
				errorCode: ErrorCode.FLAG_NOT_FOUND,
				errorMessage: PUBLIC_FLAG_NOT_FOUND,
			});
		});

		it('keeps other failures distinct from a missing flag', async () => {
			reply = () => new Response(null, { status: 503 });
			const provider = create({ accountId, appId });

			const result = await provider.resolveBooleanEvaluation('banner', false, {}, noopLogger);

			expect(result).toMatchObject({ value: false, errorCode: ErrorCode.GENERAL });
		});

		it('ignores change detection options: there is nothing to poll', async () => {
			vi.useFakeTimers();
			// These options exist only on the client provider; plain JavaScript callers can still pass them.
			const options = { accountId, appId, changeDetection: 'polling', pollInterval: 5000, streamFallback: 'polling' };
			const provider = create(options);
			await provider.initialize();
			await vi.advanceTimersByTimeAsync(60 * 60 * 1000);

			expect(requests).toHaveLength(0);
			expect(provider.changeDetection.mode).toBe('none');
			await provider.onClose();
		});

		it('evaluates remotely instead of failing when localEvaluation has no credentials to fetch definitions', async () => {
			const provider = create({ accountId, appId, localEvaluation: true, logging: true });
			await provider.initialize();
			expect(requests).toHaveLength(0);

			const result = await provider.resolveBooleanEvaluation('banner', false, {}, noopLogger);

			expect(result.value).toBe(true);
			expect(requests.map((request) => request.url)).toEqual([`${APP_URL}/public/evaluate?flagKey=banner`]);
			expect(warn).toHaveBeenCalledWith(expect.stringContaining('localEvaluation needs credentials'));
		});

		it('opens no stream for configurationEvents, and does not require an EventSource', async () => {
			vi.stubGlobal('EventSource', undefined);
			const provider = create({ accountId, appId, configurationEvents: true });
			await provider.initialize();

			expect(requests).toHaveLength(0);
			expect(FakeEventSource.instances).toHaveLength(0);
		});

		it('logs the public-mode message once, only when logging is enabled', () => {
			create({ accountId, appId });
			expect(info).not.toHaveBeenCalled();

			create({ accountId, appId, logging: true });
			expect(info).toHaveBeenCalledTimes(1);
			expect(info).toHaveBeenCalledWith(
				'[Flagship] No credentials configured: evaluating public flags only, with one request per evaluation. ' +
					'Pass authToken to evaluate every flag.',
			);
		});

		it('still reports configuration mistakes that have nothing to do with access mode', () => {
			expect(() => create({ appId })).toThrow('"accountId" is required when using "appId"');
			expect(() => create({ accountId, appId, localEvaluation: true, refreshInterval: 0 })).toThrow(/refreshInterval/);
		});
	});

	describe('with credentials or a custom endpoint', () => {
		it.each<[string, FlagshipServerProviderOptions, string]>([
			['authToken', { accountId, appId, authToken }, `Bearer ${authToken}`],
			[
				'an Authorization header',
				{ accountId, appId, fetchOptions: { headers: { Authorization: 'Bearer from-headers' } } },
				'Bearer from-headers',
			],
		])('uses the authenticated endpoint with %s', async (_name, options, authorization) => {
			const provider = create({ ...options, logging: true });

			await provider.resolveBooleanEvaluation('private-flag', false, {}, noopLogger);

			expect(requests[0].url).toBe(`${APP_URL}/evaluate?flagKey=private-flag`);
			expect(requests[0].headers.get('Authorization')).toBe(authorization);
			expect(provider.changeDetection).toMatchObject({ access: 'authenticated', mode: 'none', fallback: false });
			expect(info).not.toHaveBeenCalled();
		});

		it('keeps a 401 distinct from a missing flag when credentials were sent', async () => {
			reply = () => new Response(null, { status: 401 });
			const provider = create({ accountId, appId, authToken });

			const result = await provider.resolveBooleanEvaluation('flag', false, {}, noopLogger);

			expect(result.errorCode).toBe(ErrorCode.GENERAL);
			expect(result.errorMessage).not.toBe(PUBLIC_FLAG_NOT_FOUND);
		});

		it('uses an endpoint as given and reports proxied access', async () => {
			const provider = create({ endpoint: 'https://flags.example.com/evaluate' });

			await provider.resolveBooleanEvaluation('flag', false, {}, noopLogger);

			expect(requests[0].url).toBe('https://flags.example.com/evaluate?flagKey=flag');
			expect(provider.changeDetection.access).toBe('proxied');
		});

		it('treats a custom fetch as a proxy and keeps the authenticated URL', async () => {
			const transport = vi.fn(async () => evaluation('flag'));
			const provider = create({ accountId, appId, fetch: transport });

			await provider.resolveBooleanEvaluation('flag', false, {}, noopLogger);

			expect(transport).toHaveBeenCalledWith(`${APP_URL}/evaluate?flagKey=flag`, expect.anything());
			expect(provider.changeDetection.access).toBe('proxied');
		});

		it('reports a binding as authenticated', () => {
			const provider = new FlagshipServerProvider({ binding: {} as FlagshipBinding });

			expect(provider.changeDetection).toMatchObject({ access: 'authenticated', mode: 'none', fallback: false });
		});
	});

	describe('changeDetection with configuration events', () => {
		const bulk = (eventStreams?: Array<{ type: string; url: string }>): Response =>
			new Response(JSON.stringify({ flags: [], metadata: { version: 'v1' }, eventStreams }), { status: 200 });
		const definitions = (eventStreams?: Array<{ type: string; url: string }>): Response =>
			new Response(JSON.stringify({ flags: {}, metadata: { version: 'v1' }, eventStreams }), { status: 200, headers: { ETag: '"d1"' } });
		const streams = [{ type: 'sse', url: 'https://events.example.com/t1' }];

		it('reports a stream, then its loss after the second consecutive failure, then its return', async () => {
			vi.useFakeTimers();
			reply = () => bulk(streams);
			const provider = create({ accountId, appId, authToken, configurationEvents: true, eventSource: es, logging: true });
			await provider.initialize();
			FakeEventSource.instances[0].emit('open');
			expect(provider.changeDetection).toMatchObject({ access: 'authenticated', mode: 'stream', fallback: false });

			FakeEventSource.instances[0].emit('error');
			await vi.advanceTimersByTimeAsync(0);
			expect(provider.changeDetection.mode).toBe('stream');
			FakeEventSource.instances[1].emit('error');
			expect(provider.changeDetection).toMatchObject({ mode: 'none', fallback: false, reason: 'stream unavailable' });
			expect(warn).toHaveBeenCalledWith(expect.stringContaining('Real-time updates are unavailable (stream unavailable)'));

			await vi.advanceTimersByTimeAsync(60_000);
			FakeEventSource.instances.at(-1)!.emit('open');
			expect(provider.changeDetection).toMatchObject({ mode: 'stream', fallback: false });
			expect(provider.changeDetection.reason).toBeUndefined();
			expect(info).toHaveBeenCalledWith('[Flagship] Real-time updates resumed.');
			await provider.onClose();
		});

		it('reports a full stream endpoint at once', async () => {
			reply = () => bulk(streams);
			const provider = create({ accountId, appId, authToken, configurationEvents: true, eventSource: es });
			await provider.initialize();

			FakeEventSource.instances[0].emit('error', 429);

			expect(provider.changeDetection).toMatchObject({ mode: 'none', reason: 'stream capacity reached' });
			await provider.onClose();
		});

		it.each([
			['remote evaluation stays STALE until a stream opens', {}, () => bulk(streams), 0, 1],
			['local evaluation is READY again once refreshes stand in', { localEvaluation: true }, () => definitions(streams), 1, 1],
		])('does not flap during a stream outage: %s', async (_name, options, response, readyDuring, readyAfter) => {
			vi.useFakeTimers();
			reply = response;
			const provider = create({ accountId, appId, authToken, configurationEvents: true, eventSource: es, ...options });
			const stale = vi.fn();
			const ready = vi.fn();
			provider.events.addHandler(ProviderEvents.Stale, stale);
			provider.events.addHandler(ProviderEvents.Ready, ready);
			await provider.initialize();
			for (let failures = 0; failures < 4; failures++) {
				FakeEventSource.instances.at(-1)!.emit('error');
				await vi.advanceTimersByTimeAsync(40_000);
			}
			expect(FakeEventSource.instances).toHaveLength(5);
			expect(stale).toHaveBeenCalledTimes(1);
			expect(ready).toHaveBeenCalledTimes(readyDuring);

			FakeEventSource.instances.at(-1)!.emit('open');
			expect(ready).toHaveBeenCalledTimes(readyAfter);
			await provider.onClose();
			vi.useRealTimers();
		});

		it('reports that the periodic definitions refresh stands in for a stream that is not advertised', async () => {
			reply = () => definitions();
			const local = create({ accountId, appId, authToken, localEvaluation: true, configurationEvents: true, eventSource: es });
			await local.initialize();
			expect(local.changeDetection).toMatchObject({ mode: 'polling', fallback: true, reason: 'no event stream advertised' });
			await local.onClose();

			reply = () => definitions(streams);
			const streamed = create({ accountId, appId, authToken, localEvaluation: true, configurationEvents: true, eventSource: es });
			await streamed.initialize();
			expect(streamed.changeDetection).toMatchObject({ mode: 'stream', fallback: false });
			await streamed.onClose();

			const plain = create({ accountId, appId, authToken, localEvaluation: true });
			await plain.initialize();
			expect(plain.changeDetection).toMatchObject({ access: 'authenticated', mode: 'polling', fallback: false });
			expect(plain.changeDetection.reason).toBeUndefined();
			await plain.onClose();
		});
	});

	describe('TelemetryHook', () => {
		const hookContext = { flagKey: 'banner', context: {} } as unknown as HookContext;
		const details = { flagKey: 'banner', flagMetadata: {}, value: true };

		it('records access and changeDetectionMode from the provider on evaluation and error events', async () => {
			vi.useFakeTimers();
			vi.stubGlobal('fetch', async () => new Response(JSON.stringify({ flags: [] }), { status: 200 }));
			const provider = new FlagshipClientProvider({ accountId, appId, authToken, eventSource: es, streamFallback: 'polling' });
			const events: Array<TelemetryEvent> = [];
			const hook = new TelemetryHook((event) => events.push(event), { provider });
			await provider.initialize({});

			hook.before(hookContext);
			hook.after(hookContext, details);
			hook.before(hookContext);
			hook.error(hookContext, new Error('boom'));

			expect(events).toHaveLength(2);
			for (const event of events) {
				// No stream was advertised, so this client runs on the polling fallback.
				expect(event).toMatchObject({ access: 'authenticated', changeDetectionMode: 'polling' });
			}
			await provider.onClose();
		});

		it('reads the state at evaluation time', () => {
			const provider = create({ accountId, appId });
			const events: Array<TelemetryEvent> = [];
			const hook = new TelemetryHook((event) => events.push(event), { provider });

			hook.before(hookContext);
			hook.after(hookContext, details);

			expect(events[0]).toMatchObject({ access: 'public', changeDetectionMode: 'none' });
		});

		it('omits both fields without a provider', () => {
			const events: Array<TelemetryEvent> = [];
			const hook = new TelemetryHook((event) => events.push(event));

			hook.before(hookContext);
			hook.after(hookContext, details);

			expect(events[0]).not.toHaveProperty('access');
			expect(events[0]).not.toHaveProperty('changeDetectionMode');
		});
	});
});
