import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Logger } from '@openfeature/server-sdk';
import { ProviderEvents } from '@openfeature/server-sdk';
import { ProviderStatus } from '@openfeature/web-sdk';
import { FlagshipClientProvider } from '../src/client-provider.js';
import { FlagshipServerProvider } from '../src/server-provider.js';
import type { FlagshipClientProviderOptions } from '../src/types.js';

const logger: Logger = { debug: () => {}, info: () => {}, warn: () => {}, error: () => {} };
const credentials = { accountId: 'acct-1', appId: 'app-1', authToken: 'token' };
const SECOND = 1000;
const MINUTE = 60 * SECOND;

interface Exchange {
	url: URL;
	headers: Headers;
	context: { targetingKey?: string } | undefined;
	respond: (response: Response) => void;
}

class FakeEventSource {
	static instances: Array<FakeEventSource> = [];
	closed = false;
	private readonly listeners = new Map<string, Array<(event: Event) => void>>();
	constructor(readonly url: string | URL) {
		FakeEventSource.instances.push(this);
	}
	static get open(): Array<FakeEventSource> {
		return FakeEventSource.instances.filter((source) => !source.closed);
	}
	addEventListener(type: string, listener: (event: Event) => void): void {
		this.listeners.set(type, [...(this.listeners.get(type) ?? []), listener]);
	}
	close(): void {
		this.closed = true;
	}
	emit(type: string, init: MessageEventInit = {}): void {
		for (const listener of this.listeners.get(type) ?? []) {
			listener(new MessageEvent(type, init));
		}
	}
	announce(etag: string): void {
		this.emit('message', { data: JSON.stringify({ type: 'refetchEvaluation', etag }) });
	}
}
const eventSource = FakeEventSource as unknown as typeof EventSource;

let tickets = 0;

/** A bulk response whose `banner` flag names its configuration version. */
const bulk = (version: string): Response =>
	Response.json(
		{
			flags: [{ key: 'banner', value: version, reason: 'STATIC', variant: version }],
			metadata: { version },
			eventStreams: [{ type: 'sse', url: `https://events.example.com/${++tickets}` }],
		},
		{ headers: { ETag: `"response-${version}"` } },
	);

/** A definitions response with one flag per version. */
const definitions = (version: string): Response =>
	Response.json(
		{
			flags: {
				banner: { key: 'banner', enabled: true, default_variation: 'on', variations: { on: version }, rules: [] },
			},
			metadata: { version },
			eventStreams: [{ type: 'sse', url: `https://events.example.com/${++tickets}` }],
		},
		{ headers: { ETag: `"${version}"` } },
	);

const unavailable = (): Response => new Response(null, { status: 503 });

describe('ordering of change events, refetches and evaluations', () => {
	let exchanges: Array<Exchange>;
	/** Answers a request at once, or returns `undefined` to leave it to `exchange.respond`. */
	let reply: (exchange: Exchange) => Response | undefined;

	const hint = (exchange: Exchange) => exchange.url.searchParams.get('flagConfigEtag');
	const hinted = (version: string) => exchanges.filter((exchange) => hint(exchange) === version);
	const settle = (ms = 0) => vi.advanceTimersByTimeAsync(ms);

	const client = (options: FlagshipClientProviderOptions = {}) =>
		new FlagshipClientProvider({ ...credentials, retries: 0, eventSource, ...options });
	const server = (options: { cacheTtl?: number; localEvaluation?: boolean } = {}) =>
		new FlagshipServerProvider({
			...credentials,
			retries: 0,
			configurationEvents: true,
			eventSource,
			...options,
		});
	const banner = (provider: FlagshipClientProvider) => provider.resolveStringEvaluation('banner', 'default', {}, logger).value;

	beforeEach(() => {
		vi.useFakeTimers();
		vi.spyOn(Math, 'random').mockReturnValue(0.5);
		FakeEventSource.instances = [];
		exchanges = [];
		reply = () => bulk('v1');
		vi.stubGlobal('fetch', (input: string | URL, init?: RequestInit) => {
			return new Promise<Response>((resolve) => {
				const exchange: Exchange = {
					url: new URL(String(input)),
					headers: new Headers(init?.headers),
					context: typeof init?.body === 'string' ? JSON.parse(init.body).context : undefined,
					respond: resolve,
				};
				exchanges.push(exchange);
				const response = reply(exchange);
				if (response) {
					resolve(response);
				}
			});
		});
	});

	afterEach(() => {
		vi.useRealTimers();
		vi.unstubAllGlobals();
		vi.restoreAllMocks();
	});

	describe('client provider', () => {
		it('ignores the failure of a refetch that a newer event superseded', async () => {
			const provider = client();
			const stale = vi.fn();
			provider.events.addHandler(ProviderEvents.Stale, stale);
			await provider.initialize({});
			const [source] = FakeEventSource.open;

			reply = (exchange) => (hint(exchange) === 'v3' ? bulk('v3') : undefined);
			source.announce('v2');
			await settle(50);
			source.announce('v3');
			await settle(50);
			expect(banner(provider)).toBe('v3');

			// Any later request for v2 would find a cached v2 snapshot.
			reply = (exchange) => bulk(hint(exchange) ?? 'v3');
			hinted('v2')[0].respond(unavailable());
			await settle(5 * MINUTE);

			expect(hinted('v2')).toHaveLength(1);
			expect(banner(provider)).toBe('v3');
			expect(stale).not.toHaveBeenCalled();
			await provider.onClose();
		});

		it('refetches a change until the server answers, with capped backoff', async () => {
			const provider = client();
			await provider.initialize({});
			let available = false;
			reply = (exchange) => (available ? bulk(hint(exchange) ?? 'v1') : unavailable());

			FakeEventSource.open[0].announce('v2');
			await settle(50 + 61 * SECOND);
			expect(provider.status).toBe(ProviderStatus.STALE);
			// The event itself, then retries after 1, 2, 4, 8, 16 and 30 seconds.
			expect(hinted('v2')).toHaveLength(7);
			await settle(5 * MINUTE);
			expect(hinted('v2')).toHaveLength(17);

			available = true;
			await settle(30 * SECOND);
			expect(banner(provider)).toBe('v2');
			expect(provider.status).toBe(ProviderStatus.READY);
			await settle(5 * MINUTE);
			expect(hinted('v2')).toHaveLength(18);
			await provider.onClose();
		});

		it('stops refetching an unanswered change when it is closed', async () => {
			const provider = client();
			await provider.initialize({});
			reply = unavailable;
			FakeEventSource.open[0].announce('v2');
			await settle(5 * SECOND);
			await provider.onClose();
			const requests = exchanges.length;

			await settle(5 * MINUTE);

			expect(exchanges).toHaveLength(requests);
		});

		it('refetches an unanswered change over a replacement stream', async () => {
			const provider = client();
			await provider.initialize({});
			reply = (exchange) => (hint(exchange) ? unavailable() : bulk('v1'));
			FakeEventSource.open[0].announce('v2');
			await settle(50);

			reply = (exchange) => bulk(hint(exchange) ?? 'v1');
			FakeEventSource.open[0].emit('error');
			await settle();

			expect(FakeEventSource.open).toHaveLength(1);
			expect(banner(provider)).toBe('v2');
			await provider.onClose();
		});

		it('applies a later version than the announced one and does not ask for the announced one again', async () => {
			const provider = client();
			await provider.initialize({});
			reply = () => bulk('v3');

			FakeEventSource.open[0].announce('v2');
			await settle(5 * MINUTE);

			expect(banner(provider)).toBe('v3');
			expect(hinted('v2')).toHaveLength(1);
			await provider.onClose();
		});

		it('retries a bounded number of times while the server still serves the previous version', async () => {
			const provider = client();
			await provider.initialize({});

			FakeEventSource.open[0].announce('v2');
			await settle(10 * MINUTE);

			expect(hinted('v2')).toHaveLength(6);
			await provider.onClose();
		});

		it("does not let a previous context's poll cancel the current context's polls", async () => {
			const provider = client({ changeDetection: 'polling', pollInterval: 5 * SECOND });
			await provider.initialize({ targetingKey: 'a' });
			reply = () => undefined;
			await settle(5 * SECOND);
			const oldPoll = exchanges.at(-1)!;
			expect(oldPoll.context).toEqual({ targetingKey: 'a' });

			reply = () => bulk('v1');
			await provider.onContextChange({ targetingKey: 'a' }, { targetingKey: 'b' });
			oldPoll.respond(bulk('v1'));
			await settle();
			exchanges = [];
			await settle(MINUTE);

			expect(exchanges).toHaveLength(12);
			expect(exchanges.every((exchange) => exchange.context?.targetingKey === 'b')).toBe(true);
			await provider.onClose();
		});
	});

	describe('client provider with an explicit public URL', () => {
		const url = 'https://example.com/apps/app/public';

		it.each<[string, FlagshipClientProviderOptions]>([
			['ofrepBaseUrl', { ofrepBaseUrl: url }],
			['endpoint', { endpoint: `${url}/evaluate` }],
		])('uses the public request settings with %s', async (_option, options) => {
			const provider = new FlagshipClientProvider({
				...options,
				public: true,
				authToken: 'token',
				headers: { 'X-Team': 'web' },
				retries: 0,
				eventSource,
			});
			await provider.initialize({ targetingKey: 'user-1' });

			expect(exchanges).toHaveLength(1);
			expect(exchanges[0].url.toString()).toBe(`${url}/ofrep/v1/evaluate/flags`);
			expect([...exchanges[0].headers]).toEqual([['content-type', 'text/plain;charset=UTF-8']]);
			expect(FakeEventSource.instances).toHaveLength(0);
			expect(provider.changeDetection.access).toBe('public');
			await provider.onClose();
		});

		it('clears the cache on a 401 and picks up a flag that becomes public later', async () => {
			const provider = client({ ...noApp, ofrepBaseUrl: url, public: true, fallbackPollInterval: 5 * SECOND });
			await provider.initialize({});
			expect(banner(provider)).toBe('v1');

			reply = () => new Response(null, { status: 401 });
			await settle(5 * SECOND);
			expect(banner(provider)).toBe('default');
			expect(provider.status).toBe(ProviderStatus.ERROR);

			reply = () => bulk('v2');
			await settle(5 * MINUTE);
			expect(banner(provider)).toBe('v2');
			expect(provider.status).toBe(ProviderStatus.READY);
			await provider.onClose();
		});

		it('still treats other custom URLs as proxied', async () => {
			const provider = client({ ...noApp, ofrepBaseUrl: url });
			await provider.initialize({});

			expect(provider.changeDetection.access).toBe('proxied');
			expect(exchanges[0].headers.get('Flagship-Event-Stream')).toBe('sse');
			await provider.onClose();
		});

		it('uses the public routes of an app despite configured credentials', async () => {
			const provider = client({ public: true });
			await provider.initialize({});

			expect(exchanges[0].url.pathname).toBe('/client/v4/accounts/acct-1/flagship/apps/app-1/public/ofrep/v1/evaluate/flags');
			expect(exchanges[0].headers.has('Authorization')).toBe(false);
			await provider.onClose();
		});
	});

	describe('server provider', () => {
		const isBulk = (exchange: Exchange) => exchange.url.pathname.endsWith('/ofrep/v1/evaluate/flags');
		const evaluation = (value: string) => Response.json({ flagKey: 'banner', value, variant: value, reason: 'STATIC' });
		const evaluate = (provider: FlagshipServerProvider) => provider.resolveStringEvaluation('banner', 'default', {}, logger);

		it('does not cache an evaluation that started before an invalidation', async () => {
			reply = (exchange) => (isBulk(exchange) ? bulk(hint(exchange) ?? 'v1') : undefined);
			const provider = server({ cacheTtl: MINUTE });
			await provider.initialize();
			const slow = evaluate(provider);
			await settle();
			const request = exchanges.at(-1)!;

			FakeEventSource.open[0].announce('v2');
			await settle(50);
			request.respond(evaluation('v1'));
			expect((await slow).value).toBe('v1');

			reply = () => evaluation('v2');
			expect(await evaluate(provider)).toMatchObject({ value: 'v2', reason: 'STATIC' });
			expect(await evaluate(provider)).toMatchObject({ value: 'v2', reason: 'CACHED' });
			await provider.onClose();
		});

		it('reports a change that was first answered by a retry', async () => {
			const provider = server();
			const changed = vi.fn();
			provider.events.addHandler(ProviderEvents.ConfigurationChanged, changed);
			await provider.initialize();
			reply = unavailable;
			FakeEventSource.open[0].announce('v2');
			await settle(50);
			expect(changed).not.toHaveBeenCalled();

			reply = () => bulk('v2');
			await settle(MINUTE);

			expect(changed).toHaveBeenCalledTimes(1);
			await provider.onClose();
		});

		it.each([true, false])('uses only the newest session after a second initialize (local evaluation: %s)', async (localEvaluation) => {
			const answer = localEvaluation ? definitions : bulk;
			reply = (exchange) => answer(hint(exchange) ?? 'v1');
			const provider = server({ localEvaluation });
			const changed = vi.fn();
			provider.events.addHandler(ProviderEvents.ConfigurationChanged, changed);
			await provider.initialize();
			await provider.initialize();
			expect(FakeEventSource.open).toHaveLength(1);

			FakeEventSource.open[0].announce('v2');
			await settle(50);

			expect(changed).toHaveBeenCalledTimes(1);
			expect(hinted('v2')).toHaveLength(1);
			await provider.onClose();
		});

		it('does not replace newer definitions with a delayed response', async () => {
			reply = () => definitions('v1');
			const provider = server({ localEvaluation: true });
			await provider.initialize();
			const [source] = FakeEventSource.open;

			reply = (exchange) => (hint(exchange) === 'v3' ? definitions('v3') : undefined);
			source.announce('v2');
			await settle(50);
			source.announce('v3');
			await settle(50);
			hinted('v2')[0].respond(definitions('v2'));
			await settle();

			expect((await evaluate(provider)).value).toBe('v3');
			await provider.onClose();
		});
	});
});

const noApp = { accountId: undefined, appId: undefined, authToken: undefined };
