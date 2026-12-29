import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { FlagshipClient, mergeSignals } from '../src/client.js';
import { FlagshipError, FlagshipErrorCode } from '../src/types.js';

// Mock fetch globally
global.fetch = vi.fn();

describe('FlagshipClient', () => {
	beforeEach(() => {
		vi.clearAllMocks();
	});

	describe('constructor', () => {
		it('should create client with endpoint', () => {
			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
			});
			expect(client).toBeInstanceOf(FlagshipClient);
		});

		it('should create client with appId and accountId', () => {
			const client = new FlagshipClient({
				appId: 'app-abc123',
				accountId: 'my-account',
			});
			expect(client).toBeInstanceOf(FlagshipClient);
		});

		it('should create client with appId, accountId, and custom baseUrl', () => {
			const client = new FlagshipClient({
				appId: 'app-abc123',
				accountId: 'my-account',
				baseUrl: 'http://localhost:8787',
			});
			expect(client).toBeInstanceOf(FlagshipClient);
		});

		it('should throw if neither appId nor endpoint is provided', () => {
			expect(() => new FlagshipClient({})).toThrow('either "appId" or "endpoint" is required');
		});

		it('should throw if both appId and endpoint are provided', () => {
			expect(
				() =>
					new FlagshipClient({
						appId: 'app-abc123',
						accountId: 'my-account',
						endpoint: 'https://api.example.com/evaluate',
					}),
			).toThrow('provide either "appId" or "endpoint", not both');
		});

		it('should throw if appId is provided without accountId', () => {
			expect(
				() =>
					new FlagshipClient({
						appId: 'app-abc123',
					}),
			).toThrow('"accountId" is required when using "appId"');
		});

		it('should throw if endpoint is empty string', () => {
			expect(() => new FlagshipClient({ endpoint: '' })).toThrow('either "appId" or "endpoint" is required');
		});

		it('should throw if endpoint is invalid URL', () => {
			expect(() => new FlagshipClient({ endpoint: 'not-a-url' })).toThrow('invalid endpoint URL');
		});

		it('should accept custom timeout and retries', () => {
			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				timeout: 10_000,
				retries: 3,
			});
			expect(client).toBeInstanceOf(FlagshipClient);
		});
	});

	describe('evaluate', () => {
		it('should successfully evaluate a flag', async () => {
			const mockResponse = {
				flagKey: 'my-flag',
				value: true,
			};

			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => mockResponse,
			});

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
			});

			const result = await client.evaluate('my-flag', {
				targetingKey: 'user-123',
			});

			expect(result).toEqual(mockResponse);
			expect(global.fetch).toHaveBeenCalledTimes(1);
		});

		it('should include context in query parameters', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
			});

			await client.evaluate('my-flag', {
				targetingKey: 'user-123',
				email: 'user@example.com',
				age: 25,
			});

			const callArgs = (global.fetch as any).mock.calls[0];
			const url = new URL(callArgs[0]);

			expect(url.searchParams.get('flagKey')).toBe('my-flag');
			expect(url.searchParams.get('targetingKey')).toBe('user-123');
			expect(url.searchParams.get('email')).toBe('user@example.com');
			expect(url.searchParams.get('age')).toBe('25');
		});

		it('should send structured context as a JSON POST request', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});
			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				authToken: 'secret',
				fetchOptions: { headers: { 'X-Custom-Header': 'custom' } },
			});
			const context = {
				targetingKey: 'user-123',
				profile: { account: { plan: 'enterprise' } },
				tags: ['beta', 42, true, null],
			};

			await client.evaluate('my-flag', context);

			const [url, init] = (global.fetch as any).mock.calls[0];
			expect(url).toBe('https://api.example.com/evaluate');
			expect(init.method).toBe('POST');
			const headers = new Headers(init.headers);
			expect(headers.get('Content-Type')).toBe('application/json');
			expect(headers.get('Authorization')).toBe('Bearer secret');
			expect(headers.get('X-Custom-Header')).toBe('custom');
			expect(JSON.parse(init.body)).toEqual({ flagKey: 'my-flag', context });
		});

		it('should reject cyclic context before making a request', async () => {
			const client = new FlagshipClient({ endpoint: 'https://api.example.com/evaluate' });
			const profile: Record<string, unknown> = {};
			profile.self = profile;

			await expect(client.evaluate('my-flag', { profile } as any)).rejects.toMatchObject({
				code: FlagshipErrorCode.INVALID_CONTEXT,
			});
			expect(global.fetch).not.toHaveBeenCalled();
		});

		it('should throw FlagshipError on 404', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: false,
				status: 404,
				statusText: 'Not Found',
			});

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
			});

			await expect(client.evaluate('my-flag', {})).rejects.toThrow(FlagshipError);
			await expect(client.evaluate('my-flag', {})).rejects.toMatchObject({
				code: FlagshipErrorCode.NETWORK_ERROR,
			});
		});

		it('should throw FlagshipError on 500', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: false,
				status: 500,
				statusText: 'Internal Server Error',
			});

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				retries: 0, // Disable retries for this test
			});

			await expect(client.evaluate('my-flag', {})).rejects.toThrow(FlagshipError);
		});

		it('should throw FlagshipError on invalid response format', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ invalid: 'response' }),
			});

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
			});

			await expect(client.evaluate('my-flag', {})).rejects.toThrow(FlagshipError);
			// The client catches PARSE_ERROR but re-throws as NETWORK_ERROR in the outer catch
			// This is expected behavior - the inner error is a PARSE_ERROR but wrapped
			const error = await client.evaluate('my-flag', {}).catch((error_) => error_);
			expect(error).toBeInstanceOf(FlagshipError);
			// The underlying cause has PARSE_ERROR, but it gets wrapped
		});

		it('should retry on network errors', async () => {
			// First call fails, second succeeds
			(global.fetch as any).mockRejectedValueOnce(new Error('Network error')).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				retries: 1,
			});

			const result = await client.evaluate('my-flag', {});

			expect(result.value).toBe(true);
			expect(global.fetch).toHaveBeenCalledTimes(2);
		});

		it('should reuse the same structured context body across retries', async () => {
			(global.fetch as any).mockRejectedValueOnce(new Error('Network error')).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});
			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				retries: 1,
				retryDelay: 0,
			});

			await client.evaluate('my-flag', { profile: { plan: 'enterprise' } });

			expect(global.fetch).toHaveBeenCalledTimes(2);
			expect((global.fetch as any).mock.calls[0][1].body).toBe((global.fetch as any).mock.calls[1][1].body);
		});

		it('should not retry on 404', { timeout: 10_000 }, async () => {
			// Reset mock to ensure clean state
			vi.clearAllMocks();

			// Create a mock Response object that will pass instanceof check
			const mockResponse = new Response(null, { status: 404, statusText: 'Not Found' });
			Object.defineProperty(mockResponse, 'ok', { value: false });

			(global.fetch as any).mockResolvedValue(mockResponse);

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				retries: 3,
			});

			try {
				await client.evaluate('my-flag', {});
			} catch {
				// Expected to throw
			}

			// Should only be called once despite retries being enabled
			expect(global.fetch).toHaveBeenCalledTimes(1);
		});

		it('should handle timeout', { timeout: 10_000 }, async () => {
			// Mock a fetch that simulates an abort
			(global.fetch as any).mockImplementation(() => {
				const error = new Error('The operation was aborted');
				error.name = 'AbortError';
				return Promise.reject(error);
			});

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				timeout: 100, // 100ms timeout
				retries: 0,
			});

			const error = await client.evaluate('my-flag', {}).catch((error_) => error_);
			expect(error).toBeInstanceOf(FlagshipError);
			expect(error.code).toBe(FlagshipErrorCode.TIMEOUT_ERROR);
		});

		it('should pass custom fetch options', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				fetchOptions: {
					headers: {
						'X-Custom-Header': 'test-value',
					},
				},
			});

			await client.evaluate('my-flag', {});

			const callArgs = (global.fetch as any).mock.calls[0];
			expect(callArgs[1].headers).toEqual({
				'X-Custom-Header': 'test-value',
			});
		});

		it('should send Authorization header when authToken is provided', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				authToken: 'my-secret-token',
			});

			await client.evaluate('my-flag', {});

			const callArgs = (global.fetch as any).mock.calls[0];
			const headers: Headers = callArgs[1].headers;
			expect(headers.get('Authorization')).toBe('Bearer my-secret-token');
		});

		it('should not override an explicit Authorization header with token', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				authToken: 'token-from-token-option',
				fetchOptions: {
					headers: {
						Authorization: 'Bearer token-from-fetch-options',
					},
				},
			});

			await client.evaluate('my-flag', {});

			const callArgs = (global.fetch as any).mock.calls[0];
			const headers: Headers = callArgs[1].headers;
			// fetchOptions.headers takes precedence over authToken
			expect(headers.get('Authorization')).toBe('Bearer token-from-fetch-options');
		});

		it('should preserve other fetchOptions headers alongside authToken', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				authToken: 'my-secret-token',
				fetchOptions: {
					headers: {
						'X-Custom-Header': 'custom-value',
					},
				},
			});

			await client.evaluate('my-flag', {});

			const callArgs = (global.fetch as any).mock.calls[0];
			const headers: Headers = callArgs[1].headers;
			expect(headers.get('Authorization')).toBe('Bearer my-secret-token');
			expect(headers.get('X-Custom-Header')).toBe('custom-value');
		});

		it('should not add Authorization header when authToken is not set', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
			});

			await client.evaluate('my-flag', {});

			const callArgs = (global.fetch as any).mock.calls[0];
			// No Authorization header expected
			const fetchInit: RequestInit = callArgs[1];
			const hasAuthHeader =
				fetchInit.headers instanceof Headers
					? fetchInit.headers.has('Authorization')
					: Object.prototype.hasOwnProperty.call(fetchInit.headers ?? {}, 'Authorization');
			expect(hasAuthHeader).toBe(false);
		});

		it('should throw PARSE_ERROR when response is missing required fields', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ invalid: 'response' }),
			});

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				retries: 0,
			});

			const error = await client.evaluate('my-flag', {}).catch((error_) => error_);
			expect(error).toBeInstanceOf(FlagshipError);
			expect(error.code).toBe(FlagshipErrorCode.PARSE_ERROR);
		});

		it('should not retry on 400', { timeout: 5000 }, async () => {
			vi.clearAllMocks();
			const mockResponse = new Response(null, { status: 400, statusText: 'Bad Request' });
			(global.fetch as any).mockResolvedValue(mockResponse);

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				retries: 3,
			});

			await client.evaluate('my-flag', {}).catch(() => {});
			expect(global.fetch).toHaveBeenCalledTimes(1);
		});

		it('should retry on 500 and succeed on second attempt', async () => {
			(global.fetch as any)
				.mockResolvedValueOnce({ ok: false, status: 500, statusText: 'Server Error' })
				.mockResolvedValueOnce({ ok: true, json: async () => ({ flagKey: 'my-flag', value: true }) });

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				retries: 1,
				retryDelay: 0,
			});

			const result = await client.evaluate('my-flag', {});
			expect(result.value).toBe(true);
			expect(global.fetch).toHaveBeenCalledTimes(2);
		});

		it('should exhaust all retries on repeated failures', async () => {
			(global.fetch as any).mockRejectedValue(new Error('flaky'));

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				retries: 2,
				retryDelay: 0,
			});

			await client.evaluate('my-flag', {}).catch(() => {});
			expect(global.fetch).toHaveBeenCalledTimes(3);
		});

		it('uses configured retryDelay between attempts', async () => {
			vi.useFakeTimers();

			(global.fetch as any)
				.mockRejectedValueOnce(new Error('flaky'))
				.mockResolvedValueOnce({ ok: true, json: async () => ({ flagKey: 'my-flag', value: true }) });

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				retries: 1,
				retryDelay: 500,
			});

			const setTimeoutSpy = vi.spyOn(globalThis, 'setTimeout');

			const evaluatePromise = client.evaluate('my-flag', {});
			await vi.runAllTimersAsync();
			await evaluatePromise;

			const retryDelayCall = setTimeoutSpy.mock.calls.find((call) => call[1] === 500);
			expect(retryDelayCall).toBeDefined();

			vi.useRealTimers();
		});

		it('aborts while waiting to retry', async () => {
			const transport = vi.fn(async () => {
				throw new Error('flaky');
			});
			const controller = new AbortController();
			const setTimeoutSpy = vi.spyOn(globalThis, 'setTimeout');
			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				fetch: transport,
				retries: 1,
				retryDelay: 10_000,
			});

			const pending = client.evaluate('my-flag', {}, { signal: controller.signal });
			await vi.waitFor(() => expect(setTimeoutSpy.mock.calls.some((call) => call[1] === 10_000)).toBe(true));
			controller.abort('cancelled');

			const error = await pending.catch((error_) => error_);
			expect(error.code).toBe(FlagshipErrorCode.ABORTED);
			expect(error.cause).toBe('cancelled');
			expect(transport).toHaveBeenCalledTimes(1);
		});

		it('cancels a retryable response body before retrying', async () => {
			const cancel = vi.fn();
			const retryableResponse = { ok: false, status: 500, statusText: 'Server Error', body: { cancel } };
			const transport = vi
				.fn()
				.mockResolvedValueOnce(retryableResponse)
				.mockResolvedValueOnce({ ok: true, json: async () => ({ flagKey: 'my-flag', value: true }) });
			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				fetch: transport,
				retries: 1,
				retryDelay: 0,
			});

			await client.evaluate('my-flag', {});

			expect(cancel).toHaveBeenCalledTimes(1);
			expect(transport).toHaveBeenCalledTimes(2);
		});

		it('uses default baseUrl when only appId and accountId provided', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});

			const client = new FlagshipClient({ appId: 'app-1', accountId: 'acct-1' });
			await client.evaluate('my-flag', {});

			const calledUrl: string = (global.fetch as any).mock.calls[0][0];
			expect(calledUrl).toContain('api.cloudflare.com');
			expect(calledUrl).toContain('acct-1');
			expect(calledUrl).toContain('app-1');
		});

		it('strips trailing slash from baseUrl', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});

			const client = new FlagshipClient({ appId: 'app-1', accountId: 'acct-1', baseUrl: 'http://localhost:8787/' });
			await client.evaluate('my-flag', {});

			const calledUrl: string = (global.fetch as any).mock.calls[0][0];
			expect(calledUrl).not.toContain('//client');
			expect(calledUrl).toContain('/client/v4/accounts/acct-1/flagship/apps/app-1/evaluate');
		});

		it('encodes special characters in appId and accountId', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});

			const client = new FlagshipClient({ appId: 'app/id', accountId: 'acct&id', baseUrl: 'http://localhost:8787' });
			await client.evaluate('my-flag', {});

			const calledUrl: string = (global.fetch as any).mock.calls[0][0];
			expect(calledUrl).toContain('app%2Fid');
			expect(calledUrl).toContain('acct%26id');
		});

		it('wraps non-Error rejection in NETWORK_ERROR', async () => {
			(global.fetch as any).mockRejectedValueOnce('some string error');

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				retries: 0,
			});

			const error = await client.evaluate('my-flag', {}).catch((error_) => error_);
			expect(error).toBeInstanceOf(FlagshipError);
			expect(error.code).toBe(FlagshipErrorCode.NETWORK_ERROR);
		});

		it('retries: 0 calls fetch exactly once on failure', async () => {
			(global.fetch as any).mockResolvedValueOnce({ ok: false, status: 500, statusText: 'Error' });

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				retries: 0,
			});

			await client.evaluate('my-flag', {}).catch(() => {});
			expect(global.fetch).toHaveBeenCalledTimes(1);
		});
	});

	describe('evaluateAll', () => {
		const bulkUrl = 'https://api.example.com/v1/acct/apps/app/ofrep/v1/evaluate/flags';
		const client = (retries = 0) =>
			new FlagshipClient({ endpoint: 'https://api.example.com/v1/acct/apps/app/evaluate', authToken: 'token', retries });

		it('posts the context to the OFREP bulk endpoint and returns the flag results', async () => {
			const flags = [
				{ key: 'a', value: true, reason: 'STATIC', variant: 'on' },
				{ key: 'b', errorCode: 'PARSE_ERROR', errorDetails: 'bad config' },
			];
			(global.fetch as any).mockResolvedValueOnce(Response.json({ flags }));

			const result = await client().evaluateAll({ targetingKey: 'user-1', nested: { plan: 'pro' } });

			expect(result).toEqual(flags);
			const [url, init] = (global.fetch as any).mock.calls[0];
			expect(url).toBe(bulkUrl);
			expect(init.method).toBe('POST');
			expect(init.headers.get('Authorization')).toBe('Bearer token');
			expect(JSON.parse(init.body)).toEqual({ context: { targetingKey: 'user-1', nested: { plan: 'pro' } } });
		});

		it('derives the bulk endpoint from appId and accountId', async () => {
			(global.fetch as any).mockResolvedValueOnce(Response.json({ flags: [] }));

			await new FlagshipClient({ appId: 'app-1', accountId: 'acct-1', baseUrl: 'http://localhost:8787' }).evaluateAll({});

			expect((global.fetch as any).mock.calls[0][0]).toBe(
				'http://localhost:8787/client/v4/accounts/acct-1/flagship/apps/app-1/ofrep/v1/evaluate/flags',
			);
		});

		it('throws when the endpoint does not end in /evaluate', async () => {
			await expect(new FlagshipClient({ endpoint: 'https://api.example.com/flags' }).evaluateAll({})).rejects.toThrow(
				/bulk evaluation requires/,
			);
			expect(global.fetch).not.toHaveBeenCalled();
		});

		it('rejects an unexpected response shape with PARSE_ERROR', async () => {
			(global.fetch as any).mockResolvedValueOnce(Response.json({ flags: {} }));

			await expect(client().evaluateAll({})).rejects.toMatchObject({ code: FlagshipErrorCode.PARSE_ERROR });
		});

		it('surfaces the OpenFeature error code of a failed request', async () => {
			(global.fetch as any).mockResolvedValueOnce(Response.json({ errorCode: 'INVALID_CONTEXT', errorDetails: 'bad' }, { status: 400 }));

			await expect(client().evaluateAll({})).rejects.toMatchObject({
				code: FlagshipErrorCode.NETWORK_ERROR,
				errorCode: 'INVALID_CONTEXT',
				message: 'HTTP 400: bad',
			});
		});
	});

	describe('injectable transport', () => {
		const okResponse = () => ({ ok: true, json: async () => ({ flagKey: 'my-flag', value: true }) }) as unknown as Response;

		it('uses the client-level fetch instead of the global one', async () => {
			const transport = vi.fn(async () => okResponse());

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				fetch: transport,
			});

			const result = await client.evaluate('my-flag', { targetingKey: 'user-1' });

			expect(result.value).toBe(true);
			expect(transport).toHaveBeenCalledTimes(1);
			expect(global.fetch).not.toHaveBeenCalled();
		});

		it('lets a per-call fetch override the client-level one', async () => {
			const clientTransport = vi.fn(async () => okResponse());
			const callTransport = vi.fn(async () => okResponse());

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				fetch: clientTransport,
			});

			await client.evaluate('my-flag', {}, { fetch: callTransport });

			expect(callTransport).toHaveBeenCalledTimes(1);
			expect(clientTransport).not.toHaveBeenCalled();
		});

		it('never reassigns globalThis.fetch, observed while a call is in flight', async () => {
			const ambient = globalThis.fetch;
			let globalDuringCall: typeof globalThis.fetch | undefined;

			const transport = vi.fn(async () => {
				globalDuringCall = globalThis.fetch;
				return okResponse();
			});

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				fetch: transport,
			});

			await client.evaluate('my-flag', {});

			expect(globalDuringCall).toBe(ambient);
			expect(globalThis.fetch).toBe(ambient);
		});

		it('serves unrelated traffic with the ambient transport during an evaluation', async () => {
			(global.fetch as any).mockResolvedValue(okResponse());

			const transport = vi.fn(async () => {
				await globalThis.fetch('https://unrelated.example/ping');
				return okResponse();
			});

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				fetch: transport,
			});

			await client.evaluate('my-flag', {});

			expect(transport).toHaveBeenCalledTimes(1);
			expect(global.fetch).toHaveBeenCalledTimes(1);
			expect((global.fetch as any).mock.calls[0][0]).toBe('https://unrelated.example/ping');
		});

		it('resolves globalThis.fetch at call time when no transport is configured', async () => {
			const client = new FlagshipClient({ endpoint: 'https://api.example.com/evaluate' });

			const original = globalThis.fetch;
			const lateInstalled = vi.fn(async () => okResponse());
			globalThis.fetch = lateInstalled;

			try {
				await client.evaluate('my-flag', {});
				expect(lateInstalled).toHaveBeenCalledTimes(1);
			} finally {
				globalThis.fetch = original;
			}
		});
	});

	describe('abort signal', () => {
		/** Transport that only settles when the signal it was handed aborts. */
		function pendingTransport() {
			const seen: Array<AbortSignal | undefined> = [];
			const fetchImpl = vi.fn((_url: any, init?: RequestInit) => {
				const signal = init?.signal ?? undefined;
				seen.push(signal);
				return new Promise<Response>((_resolve, reject) => {
					const fail = () => {
						const error = new Error('The operation was aborted');
						error.name = 'AbortError';
						reject(error);
					};
					if (signal?.aborted) {
						fail();
					} else {
						signal?.addEventListener('abort', fail);
					}
				});
			});
			return { fetchImpl: fetchImpl as unknown as typeof globalThis.fetch, calls: fetchImpl, seen };
		}

		it('aborts the underlying request when the caller signal fires', async () => {
			const { fetchImpl, seen } = pendingTransport();
			const controller = new AbortController();

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				fetch: fetchImpl,
				retries: 0,
			});

			const pending = client.evaluate('my-flag', {}, { signal: controller.signal });
			controller.abort();

			const error = await pending.catch((error_) => error_);

			expect(seen[0]?.aborted).toBe(true);
			expect(error).toBeInstanceOf(FlagshipError);
			expect(error.code).toBe(FlagshipErrorCode.ABORTED);
			expect(error.retryable).toBe(false);
		});

		it('does not retry a caller abort', async () => {
			const { fetchImpl, calls } = pendingTransport();
			const controller = new AbortController();

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				fetch: fetchImpl,
				retries: 3,
				retryDelay: 0,
			});

			const pending = client.evaluate('my-flag', {}, { signal: controller.signal });
			controller.abort();
			const error = await pending.catch((error_) => error_);

			expect(error.code).toBe(FlagshipErrorCode.ABORTED);
			expect(calls).toHaveBeenCalledTimes(1);
		});

		it('still retries a timeout abort', async () => {
			const { fetchImpl, calls } = pendingTransport();

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				fetch: fetchImpl,
				timeout: 10,
				retries: 1,
				retryDelay: 0,
			});

			const error = await client.evaluate('my-flag', {}).catch((error_) => error_);

			expect(error.code).toBe(FlagshipErrorCode.TIMEOUT_ERROR);
			expect(error.retryable).toBe(true);
			expect(calls).toHaveBeenCalledTimes(2);
		});

		it('short-circuits an already-aborted signal without issuing a request', async () => {
			const { fetchImpl, calls } = pendingTransport();

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				fetch: fetchImpl,
				retries: 3,
				retryDelay: 0,
			});

			const error = await client.evaluate('my-flag', {}, { signal: AbortSignal.abort('gone') }).catch((error_) => error_);

			expect(error).toBeInstanceOf(FlagshipError);
			expect(error.code).toBe(FlagshipErrorCode.ABORTED);
			expect(error.cause).toBe('gone');
			expect(calls).not.toHaveBeenCalled();
		});

		it('honours a signal supplied through fetchOptions', async () => {
			const { fetchImpl, seen } = pendingTransport();
			const controller = new AbortController();

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				fetch: fetchImpl,
				fetchOptions: { signal: controller.signal },
				retries: 0,
			});

			const pending = client.evaluate('my-flag', {});
			controller.abort();
			const error = await pending.catch((error_) => error_);

			expect(seen[0]?.aborted).toBe(true);
			expect(error.code).toBe(FlagshipErrorCode.ABORTED);
		});

		it('aborts when either the fetchOptions signal or the per-call signal fires', async () => {
			const fetchOptionsController = new AbortController();
			const { fetchImpl, seen } = pendingTransport();

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				fetch: fetchImpl,
				fetchOptions: { signal: fetchOptionsController.signal },
				retries: 0,
			});

			// Per-call signal aborts.
			const callController = new AbortController();
			const first = client.evaluate('my-flag', {}, { signal: callController.signal });
			callController.abort();
			expect((await first.catch((error) => error)).code).toBe(FlagshipErrorCode.ABORTED);
			expect(seen[0]?.aborted).toBe(true);

			// fetchOptions signal aborts.
			const second = client.evaluate('my-flag', {}, { signal: new AbortController().signal });
			fetchOptionsController.abort();
			expect((await second.catch((error) => error)).code).toBe(FlagshipErrorCode.ABORTED);
			expect(seen[1]?.aborted).toBe(true);
		});

		it('falls back to a linked controller on runtimes without AbortSignal.any', async () => {
			const { fetchImpl, seen } = pendingTransport();
			const original = AbortSignal.any;
			(AbortSignal as any).any = undefined;

			try {
				const controller = new AbortController();
				const client = new FlagshipClient({
					endpoint: 'https://api.example.com/evaluate',
					fetch: fetchImpl,
					retries: 0,
				});

				const pending = client.evaluate('my-flag', {}, { signal: controller.signal });
				controller.abort();
				const error = await pending.catch((error_) => error_);

				expect(seen[0]).not.toBe(controller.signal);
				expect(seen[0]?.aborted).toBe(true);
				expect(error.code).toBe(FlagshipErrorCode.ABORTED);
			} finally {
				(AbortSignal as any).any = original;
			}
		});

		it('leaves the timeout signal intact when no caller signal is supplied', async () => {
			const { fetchImpl, seen } = pendingTransport();

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				fetch: fetchImpl,
				timeout: 10,
				retries: 0,
			});

			const error = await client.evaluate('my-flag', {}).catch((error_) => error_);

			expect(seen[0]).toBeInstanceOf(AbortSignal);
			expect(seen[0]?.aborted).toBe(true);
			expect(error.code).toBe(FlagshipErrorCode.TIMEOUT_ERROR);
		});
	});

	describe('429 with Retry-After', () => {
		const START = Date.parse('2030-01-01T00:00:00Z');
		const LIMIT_BODY = { success: false, error: 'Account usage limit reached', errorCode: 'GENERAL', code: 10_057 };
		const OK_BODY = { flagKey: 'my-flag', value: true, variant: 'on', reason: 'DEFAULT' };

		function limited(retryAfter: string | undefined, body: unknown = LIMIT_BODY): Response {
			return new Response(JSON.stringify(body), {
				status: 429,
				statusText: 'Too Many Requests',
				headers: retryAfter === undefined ? {} : { 'Retry-After': retryAfter },
			});
		}

		function clientFor(transport: typeof globalThis.fetch, retryDelay = 1000) {
			return new FlagshipClient({ endpoint: 'https://api.example.com/evaluate', fetch: transport, retries: 1, retryDelay });
		}

		beforeEach(() => {
			// Only the clock is faked, so zero-delay retries still run on real timers.
			vi.useFakeTimers({ toFake: ['Date'] });
			vi.setSystemTime(START);
		});

		afterEach(() => {
			vi.useRealTimers();
		});

		it('does not retry when Retry-After is longer than retryDelay', async () => {
			const transport = vi.fn(async () => limited('3600'));

			const error = await clientFor(transport)
				.evaluate('my-flag', {})
				.catch((error_) => error_);

			expect(transport).toHaveBeenCalledTimes(1);
			expect(error).toBeInstanceOf(FlagshipError);
			expect(error.code).toBe(FlagshipErrorCode.NETWORK_ERROR);
			expect(error.retryable).toBe(false);
			expect(error.retryAfter).toBe(3_600_000);
			expect(error.errorCode).toBe('GENERAL');
			expect((error.cause as Response).status).toBe(429);
		});

		it('still retries when Retry-After is at or below retryDelay', async () => {
			vi.useFakeTimers();
			vi.setSystemTime(START);
			const transport = vi.fn(async () => limited('1'));

			const pending = clientFor(transport)
				.evaluate('my-flag', {})
				.catch((error_) => error_);
			await vi.advanceTimersByTimeAsync(1000);
			const error = await pending;

			expect(transport).toHaveBeenCalledTimes(2);
			expect(error.retryable).toBe(true);
			expect(error.retryAfter).toBeUndefined();
			expect(error.message).toBe('HTTP 429: Account usage limit reached');
		});

		it.each([
			['missing', undefined],
			['empty', ''],
			['unparsable', 'soon'],
			['negative', '-5'],
			['fractional', '3600.5'],
			['a date without GMT', '2030-01-01T02:00:00Z'],
			['a date in the past', 'Mon, 31 Dec 2029 23:00:00 GMT'],
		])('keeps retrying when Retry-After is %s', async (_label, header) => {
			const transport = vi.fn(async () => limited(header));
			const client = clientFor(transport, 0);

			const error = await client.evaluate('my-flag', {}).catch((error_) => error_);
			await client.evaluate('my-flag', {}).catch(() => {});

			expect(error.retryable).toBe(true);
			expect(error.retryAfter).toBeUndefined();
			expect(error.message).toBe('HTTP 429: Account usage limit reached');
			// Two attempts per call, and the second call was not skipped.
			expect(transport).toHaveBeenCalledTimes(4);
		});

		it('skips requests until Retry-After passes, then resumes', async () => {
			const transport = vi.fn<typeof globalThis.fetch>().mockResolvedValueOnce(limited('3600')).mockResolvedValue(Response.json(OK_BODY));
			const client = clientFor(transport);

			const first = await client.evaluate('my-flag', {}).catch((error_) => error_);

			vi.setSystemTime(START + 3_599_000);
			const skipped = await client.evaluate('other-flag', { targetingKey: 'user-1' }).catch((error_) => error_);
			const skippedBulk = await client.evaluateAll({}).catch((error_) => error_);

			expect(transport).toHaveBeenCalledTimes(1);
			expect(skipped).toBe(first);
			expect(skippedBulk).toBe(first);

			vi.setSystemTime(START + 3_600_000);
			await expect(client.evaluate('my-flag', {})).resolves.toEqual(OK_BODY);
			expect(transport).toHaveBeenCalledTimes(2);
		});

		it('skips evaluations after a limited bulk request', async () => {
			const transport = vi.fn(async () =>
				limited('3600', { errorCode: 'GENERAL', errorDetails: 'Account usage limit reached', code: 10_057 }),
			);
			const client = clientFor(transport);

			const first = await client.evaluateAll({}).catch((error_) => error_);
			const skipped = await client.evaluate('my-flag', {}).catch((error_) => error_);

			expect(transport).toHaveBeenCalledTimes(1);
			expect(first.message).toBe('10057: Account usage limit reached');
			expect(skipped).toBe(first);
		});

		it.each([
			['prefixes the numeric code', LIMIT_BODY, '10057: Account usage limit reached'],
			[
				'does not repeat a code the message starts with',
				{ error: '10057: Account usage limit reached', errorCode: 'GENERAL', code: 10_057 },
				'10057: Account usage limit reached',
			],
			[
				'passes the message through without a code',
				{ error: 'Account usage limit reached', errorCode: 'GENERAL' },
				'Account usage limit reached',
			],
			['reads errorDetails', { errorDetails: 'Account usage limit reached', errorCode: 'GENERAL' }, 'Account usage limit reached'],
			['falls back to the status without a message', { code: 10_057 }, 'HTTP 429: Too Many Requests'],
		])('%s', async (_label, body, expected) => {
			const transport = vi.fn(async () => limited('3600', body));

			const error = await clientFor(transport)
				.evaluate('my-flag', {})
				.catch((error_) => error_);

			expect(error.message).toBe(expected);
		});

		it('accepts an HTTP date', async () => {
			const transport = vi
				.fn<typeof globalThis.fetch>()
				.mockResolvedValueOnce(limited('Tue, 01 Jan 2030 02:00:00 GMT'))
				.mockResolvedValue(Response.json(OK_BODY));
			const client = clientFor(transport);

			const error = await client.evaluate('my-flag', {}).catch((error_) => error_);
			expect(error.retryable).toBe(false);
			expect(error.retryAfter).toBe(7_200_000);

			vi.setSystemTime(START + 7_199_000);
			await expect(client.evaluate('my-flag', {})).rejects.toBe(error);
			expect(transport).toHaveBeenCalledTimes(1);

			vi.setSystemTime(START + 7_200_000);
			await expect(client.evaluate('my-flag', {})).resolves.toEqual(OK_BODY);
			expect(transport).toHaveBeenCalledTimes(2);
		});

		it('caps Retry-After at 24 hours', async () => {
			const transport = vi
				.fn<typeof globalThis.fetch>()
				.mockResolvedValueOnce(limited('99999999999'))
				.mockResolvedValue(Response.json(OK_BODY));
			const client = clientFor(transport);

			const error = await client.evaluate('my-flag', {}).catch((error_) => error_);
			expect(error.retryAfter).toBe(86_400_000);

			vi.setSystemTime(START + 86_400_000);
			await expect(client.evaluate('my-flag', {})).resolves.toEqual(OK_BODY);
		});

		it('leaves other statuses with Retry-After unchanged', async () => {
			const transport = vi.fn(
				async () => new Response(JSON.stringify({ error: 'unavailable' }), { status: 503, headers: { 'Retry-After': '3600' } }),
			);
			const client = clientFor(transport, 0);

			const error = await client.evaluate('my-flag', {}).catch((error_) => error_);
			await client.evaluate('my-flag', {}).catch(() => {});

			expect(error.retryable).toBe(true);
			expect(error.retryAfter).toBeUndefined();
			expect(error.message).toBe('HTTP 503: unavailable');
			expect(transport).toHaveBeenCalledTimes(4);
		});

		it('does not pause evaluations when a definitions request is limited', async () => {
			const transport = vi.fn<typeof globalThis.fetch>().mockResolvedValueOnce(limited('3600')).mockResolvedValue(Response.json(OK_BODY));
			const client = clientFor(transport);

			const error = await client.fetchDefinitions().catch((error_) => error_);
			expect(error.retryable).toBe(false);
			expect(transport).toHaveBeenCalledTimes(1);

			await expect(client.evaluate('my-flag', {})).resolves.toEqual(OK_BODY);
			expect(transport).toHaveBeenCalledTimes(2);
		});
	});

	describe('retryable classification', () => {
		function statusTransport(status: number) {
			return vi.fn(async () => new Response(null, { status, statusText: `Status ${status}` }));
		}

		it.each([408, 425, 429, 500, 503])('treats %i as retryable', async (status) => {
			const transport = statusTransport(status);

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				fetch: transport,
				retries: 1,
				retryDelay: 0,
			});

			const error = await client.evaluate('my-flag', {}).catch((error_) => error_);

			expect(error.code).toBe(FlagshipErrorCode.NETWORK_ERROR);
			expect(error.retryable).toBe(true);
			expect(error.cause).toBeInstanceOf(Response);
			expect(transport).toHaveBeenCalledTimes(2);
		});

		it.each([400, 401, 403, 404, 422])('treats %i as terminal', async (status) => {
			const transport = statusTransport(status);

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				fetch: transport,
				retries: 3,
				retryDelay: 0,
			});

			const error = await client.evaluate('my-flag', {}).catch((error_) => error_);

			expect(error.code).toBe(FlagshipErrorCode.NETWORK_ERROR);
			expect(error.retryable).toBe(false);
			expect((error.cause as Response).status).toBe(status);
			expect(transport).toHaveBeenCalledTimes(1);
		});

		it('marks transport failures as retryable', async () => {
			const transport = vi.fn(async () => {
				throw new Error('connection refused');
			});

			const client = new FlagshipClient({
				endpoint: 'https://api.example.com/evaluate',
				fetch: transport,
				retries: 0,
			});

			const error = await client.evaluate('my-flag', {}).catch((error_) => error_);

			expect(error.code).toBe(FlagshipErrorCode.NETWORK_ERROR);
			expect(error.retryable).toBe(true);
		});
	});

	describe('mergeSignals', () => {
		const withoutAbortSignalAny = (run: () => void): void => {
			const original = AbortSignal.any;
			(AbortSignal as any).any = undefined;
			try {
				run();
			} finally {
				(AbortSignal as any).any = original;
			}
		};

		it.each([
			['first', 0],
			['last', 1],
		])('aborts immediately when the %s input is already aborted', (_position, index) => {
			const signals = [new AbortController().signal, new AbortController().signal];
			const aborted = AbortSignal.abort('gone');
			signals[index] = aborted;

			expect(AbortSignal.any(signals).aborted).toBe(true);
			withoutAbortSignalAny(() => {
				const merged = mergeSignals(signals);
				expect(merged.signal.aborted).toBe(true);
				expect(merged.signal.reason).toBe('gone');
				merged.dispose();
			});
		});

		it('reports the first aborted reason when several inputs are aborted', () => {
			const signals = [AbortSignal.abort('first'), AbortSignal.abort('second')];

			expect(AbortSignal.any(signals).reason).toBe('first');
			withoutAbortSignalAny(() => {
				expect(mergeSignals(signals).signal.reason).toBe('first');
			});
		});

		it('propagates a later abort and stops listening after dispose', () => {
			withoutAbortSignalAny(() => {
				const controller = new AbortController();
				const other = new AbortController();
				const merged = mergeSignals([controller.signal, other.signal]);

				expect(merged.signal.aborted).toBe(false);
				controller.abort('later');
				expect(merged.signal.aborted).toBe(true);
				expect(merged.signal.reason).toBe('later');

				merged.dispose();
				const disposed = mergeSignals([other.signal, new AbortController().signal]);
				disposed.dispose();
				other.abort('ignored');
				expect(disposed.signal.aborted).toBe(false);
			});
		});
	});
});
