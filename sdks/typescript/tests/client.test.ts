import { describe, it, expect, beforeEach, vi } from 'vitest';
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

describe('FlagshipClient public evaluations', () => {
	const publicUrl = 'https://api.cloudflare.com/client/v4/accounts/acct-1/flagship/apps/app-1/public/evaluate';
	const okBody = { flagKey: 'f', value: true, variant: 'on', reason: 'TARGETING_MATCH', metadata: { a: 1 } };
	const transportFor = (response: () => Response) => vi.fn(async (..._args: Parameters<typeof fetch>) => response());
	const headersOf = (transport: { mock: { calls: Array<Array<any>> } }, call = 0) => new Headers(transport.mock.calls[call][1]?.headers);

	describe('URL building', () => {
		it('uses the default base URL with appId and accountId', async () => {
			const transport = transportFor(() => Response.json(okBody));
			await new FlagshipClient({ appId: 'app-1', accountId: 'acct-1', publicEvaluations: true, fetch: transport }).evaluate('f', {});

			expect(transport.mock.calls[0][0]).toBe(`${publicUrl}?flagKey=f`);
		});

		it('escapes appId and accountId', async () => {
			const transport = transportFor(() => Response.json(okBody));
			await new FlagshipClient({ appId: 'a/b c', accountId: 'x?y', publicEvaluations: true, fetch: transport }).evaluate('f', {});

			expect(transport.mock.calls[0][0]).toBe(
				'https://api.cloudflare.com/client/v4/accounts/x%3Fy/flagship/apps/a%2Fb%20c/public/evaluate?flagKey=f',
			);
		});

		it('lets baseUrl override the base and strips trailing slashes', async () => {
			const transport = transportFor(() => Response.json(okBody));
			await new FlagshipClient({
				appId: 'app-1',
				accountId: 'acct-1',
				baseUrl: 'http://localhost:8787//',
				publicEvaluations: true,
				fetch: transport,
			}).evaluate('f', {});

			expect(transport.mock.calls[0][0]).toBe(
				'http://localhost:8787/client/v4/accounts/acct-1/flagship/apps/app-1/public/evaluate?flagKey=f',
			);
		});

		it('uses a custom endpoint as given when it ends in /public/evaluate', async () => {
			const transport = transportFor(() => Response.json(okBody));
			await new FlagshipClient({
				endpoint: 'https://proxy.example.com/v1/a/apps/b/public/evaluate/',
				publicEvaluations: true,
				fetch: transport,
			}).evaluate('f', {});

			expect(transport.mock.calls[0][0]).toBe('https://proxy.example.com/v1/a/apps/b/public/evaluate/?flagKey=f');
		});

		it.each(['https://api.example.com/v1/a/apps/b/evaluate', 'https://api.example.com/public/evaluate/x'])(
			'rejects a custom endpoint %s that does not end in /public/evaluate',
			(endpoint) => {
				expect(() => new FlagshipClient({ endpoint, publicEvaluations: true })).toThrow('must end in "/public/evaluate"');
			},
		);

		it('keeps private URLs unchanged when the option is unset', async () => {
			const transport = transportFor(() => Response.json(okBody));
			await new FlagshipClient({ appId: 'app-1', accountId: 'acct-1', fetch: transport }).evaluate('f', {});

			expect(transport.mock.calls[0][0]).toBe(
				'https://api.cloudflare.com/client/v4/accounts/acct-1/flagship/apps/app-1/evaluate?flagKey=f',
			);
			expect(transport.mock.calls[0][1]?.credentials).toBeUndefined();
		});

		it('derives the OFREP bulk URL from the public evaluate URL', async () => {
			const transport = transportFor(() => Response.json({ flags: [] }));
			await new FlagshipClient({ appId: 'app-1', accountId: 'acct-1', publicEvaluations: true, fetch: transport }).evaluateAll({});

			expect(transport.mock.calls[0][0]).toBe(
				'https://api.cloudflare.com/client/v4/accounts/acct-1/flagship/apps/app-1/public/ofrep/v1/evaluate/flags',
			);
		});

		it('does not derive a definitions endpoint', async () => {
			const transport = transportFor(() => Response.json({ flags: {} }));
			const client = new FlagshipClient({ appId: 'app-1', accountId: 'acct-1', publicEvaluations: true, fetch: transport });

			await expect(client.fetchDefinitions()).rejects.toThrow(/definitions endpoint is not configured/);
			expect(transport).not.toHaveBeenCalled();
		});
	});

	describe('credentials', () => {
		it('rejects authToken together with publicEvaluations', () => {
			expect(() => new FlagshipClient({ appId: 'a', accountId: 'b', publicEvaluations: true, authToken: 'secret' })).toThrow(
				'"authToken" cannot be used with "publicEvaluations"',
			);
		});

		it('sends no Authorization header and omits credentials by default', async () => {
			const transport = transportFor(() => Response.json(okBody));
			await new FlagshipClient({ appId: 'app-1', accountId: 'acct-1', publicEvaluations: true, fetch: transport }).evaluate('f', {});

			expect(headersOf(transport).has('Authorization')).toBe(false);
			expect(transport.mock.calls[0][1]?.credentials).toBe('omit');
		});

		it.each([
			['plain object', { authorization: 'Bearer leaked', 'X-Custom': 'keep' }],
			['Headers instance', new Headers({ Authorization: 'Bearer leaked', 'X-Custom': 'keep' })],
			[
				'tuple array',
				[
					['AUTHORIZATION', 'Bearer leaked'],
					['X-Custom', 'keep'],
				] as Array<[string, string]>,
			],
		])('drops an Authorization header from fetchOptions (%s) and keeps other headers', async (_name, headers) => {
			const transport = vi.fn(async (url: string) => Response.json(url.includes('/ofrep/') ? { flags: [] } : okBody));
			const client = new FlagshipClient({
				appId: 'app-1',
				accountId: 'acct-1',
				publicEvaluations: true,
				fetchOptions: { headers },
				fetch: transport,
			});

			await client.evaluate('f', {});
			await client.evaluate('f', { nested: { a: 1 } });
			await client.evaluateAll({});

			for (let call = 0; call < 3; call++) {
				expect(headersOf(transport, call).has('Authorization')).toBe(false);
				expect(headersOf(transport, call).get('X-Custom')).toBe('keep');
			}
		});

		it('lets an explicit credentials value in fetchOptions win', async () => {
			const transport = transportFor(() => Response.json(okBody));
			await new FlagshipClient({
				appId: 'app-1',
				accountId: 'acct-1',
				publicEvaluations: true,
				fetchOptions: { credentials: 'include' },
				fetch: transport,
			}).evaluate('f', {});

			expect(transport.mock.calls[0][1]?.credentials).toBe('include');
		});

		it('defaults credentials to omit when fetchOptions.credentials is explicitly undefined', async () => {
			const transport = transportFor(() => Response.json(okBody));
			await new FlagshipClient({
				appId: 'app-1',
				accountId: 'acct-1',
				publicEvaluations: true,
				fetchOptions: { credentials: undefined },
				fetch: transport,
			}).evaluate('f', {});

			expect(transport.mock.calls[0][1]?.credentials).toBe('omit');
		});
	});

	describe('requests', () => {
		it('sends structured context as a text/plain POST with a JSON payload to the public route', async () => {
			const transport = transportFor(() => Response.json(okBody));
			await new FlagshipClient({ appId: 'app-1', accountId: 'acct-1', publicEvaluations: true, fetch: transport }).evaluate('f', {
				targetingKey: 'u',
				nested: { a: 1 },
			});

			const [url, init] = transport.mock.calls[0];
			expect(url).toBe(publicUrl);
			expect(init?.method).toBe('POST');
			expect(new Headers(init?.headers).get('Content-Type')).toBe('text/plain;charset=UTF-8');
			expect(JSON.parse(init?.body as string)).toMatchObject({ flagKey: 'f' });
		});

		it('keeps a user-supplied Content-Type for structured context POSTs in public mode', async () => {
			const transport = transportFor(() => Response.json(okBody));
			await new FlagshipClient({
				appId: 'app-1',
				accountId: 'acct-1',
				publicEvaluations: true,
				fetchOptions: { headers: { 'content-type': 'application/json' } },
				fetch: transport,
			}).evaluate('f', { targetingKey: 'u', nested: { a: 1 } });

			expect(headersOf(transport).get('Content-Type')).toBe('application/json');
		});

		it('sends the bulk body as text/plain with a JSON payload', async () => {
			const transport = transportFor(() => Response.json({ flags: [] }));
			await new FlagshipClient({ appId: 'app-1', accountId: 'acct-1', publicEvaluations: true, fetch: transport }).evaluateAll({
				targetingKey: 'u',
			});

			const init = transport.mock.calls[0][1];
			expect(init?.method).toBe('POST');
			expect(new Headers(init?.headers).get('Content-Type')).toBe('text/plain;charset=UTF-8');
			expect(JSON.parse(init?.body as string)).toEqual({ context: { targetingKey: 'u' } });
		});

		it('keeps a user-supplied Content-Type for the bulk body', async () => {
			const transport = transportFor(() => Response.json({ flags: [] }));
			await new FlagshipClient({
				appId: 'app-1',
				accountId: 'acct-1',
				publicEvaluations: true,
				fetchOptions: { headers: { 'content-type': 'application/json' } },
				fetch: transport,
			}).evaluateAll({});

			expect(headersOf(transport).get('Content-Type')).toBe('application/json');
		});

		it('keeps application/json for the bulk body when the option is unset', async () => {
			const transport = transportFor(() => Response.json({ flags: [] }));
			await new FlagshipClient({ appId: 'app-1', accountId: 'acct-1', fetch: transport }).evaluateAll({});

			expect(headersOf(transport).get('Content-Type')).toBe('application/json');
		});

		it('parses a 200 response identically to the authenticated route', async () => {
			const body = { ...okBody };
			const publicClient = new FlagshipClient({
				appId: 'a',
				accountId: 'b',
				publicEvaluations: true,
				fetch: transportFor(() => Response.json(body)),
			});
			const privateClient = new FlagshipClient({ appId: 'a', accountId: 'b', fetch: transportFor(() => Response.json(body)) });

			expect(await publicClient.evaluate('f', {})).toEqual(await privateClient.evaluate('f', {}));
			expect(await publicClient.evaluate('f', {})).toEqual(body);
		});
	});

	describe('errors', () => {
		const make = (response: () => Response, retries = 3) => {
			const transport = transportFor(response);
			const client = new FlagshipClient({ appId: 'a', accountId: 'b', publicEvaluations: true, fetch: transport, retries, retryDelay: 0 });
			return { transport, client };
		};

		it('does not retry a 401 and exposes it as a non-retryable error', async () => {
			const { transport, client } = make(() => Response.json({ success: false, error: 'Unauthorized' }, { status: 401 }));

			const error = await client.evaluate('f', {}).catch((error_) => error_);

			expect(transport).toHaveBeenCalledTimes(1);
			expect(error).toBeInstanceOf(FlagshipError);
			expect(error.retryable).toBe(false);
			expect(error.message).toBe('HTTP 401: Unauthorized');
			expect((error.cause as Response).status).toBe(401);
			expect(error.errorCode).toBeUndefined();
		});

		it('does not retry a bulk 401 with an OFREP-shaped body', async () => {
			const { transport, client } = make(() => Response.json({ errorCode: 'GENERAL', errorDetails: 'Unauthorized' }, { status: 401 }));

			await expect(client.evaluateAll({})).rejects.toMatchObject({ retryable: false, message: 'HTTP 401: Unauthorized' });
			expect(transport).toHaveBeenCalledTimes(1);
		});

		it.each([400, 413])('does not retry a %i', async (status) => {
			const { transport, client } = make(() =>
				Response.json({ success: false, error: 'bad request', errorCode: 'INVALID_CONTEXT' }, { status }),
			);

			await expect(client.evaluate('f', {})).rejects.toMatchObject({ retryable: false, errorCode: 'INVALID_CONTEXT' });
			expect(transport).toHaveBeenCalledTimes(1);
		});

		it('retries a 429 per the existing rules and ignores Retry-After', async () => {
			vi.useFakeTimers();
			try {
				const { transport, client } = make(
					() =>
						Response.json(
							{ success: false, error: 'Too many requests', errorCode: 'GENERAL' },
							{ status: 429, headers: { 'Retry-After': '60' } },
						),
					2,
				);
				const settled = client.evaluate('f', {}).catch((error_) => error_);

				// retryDelay is 0, so a 60s Retry-After must not be waited for.
				await vi.advanceTimersByTimeAsync(1000);
				const error = await settled;

				expect(transport).toHaveBeenCalledTimes(3);
				expect(error).toMatchObject({ retryable: true, errorCode: 'GENERAL', message: 'HTTP 429: Too many requests' });
			} finally {
				vi.useRealTimers();
			}
		});

		it('retries a bulk 429 with an evaluate-style body and ignores Retry-After', async () => {
			vi.useFakeTimers();
			try {
				const { transport, client } = make(
					() =>
						Response.json(
							{ success: false, error: 'Too many requests', errorCode: 'GENERAL' },
							{ status: 429, headers: { 'Retry-After': '60' } },
						),
					2,
				);
				const settled = client.evaluateAll({}).catch((error_) => error_);

				// retryDelay is 0, so a 60s Retry-After must not be waited for.
				await vi.advanceTimersByTimeAsync(1000);
				const error = await settled;

				expect(transport).toHaveBeenCalledTimes(3);
				expect(error).toMatchObject({ retryable: true, errorCode: 'GENERAL', message: 'HTTP 429: Too many requests' });
			} finally {
				vi.useRealTimers();
			}
		});

		it('reads error and errorCode from a bulk 503 with an evaluate-style body', async () => {
			const { transport, client } = make(
				() => Response.json({ success: false, error: 'Rate limiter unavailable', errorCode: 'GENERAL' }, { status: 503 }),
				0,
			);

			const error = await client.evaluateAll({}).catch((error_) => error_);

			expect(transport).toHaveBeenCalledTimes(1);
			expect(error).toMatchObject({
				retryable: true,
				errorCode: 'GENERAL',
				message: 'HTTP 503: Rate limiter unavailable',
			});
		});
	});
});
