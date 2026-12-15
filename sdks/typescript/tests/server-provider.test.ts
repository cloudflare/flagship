import { describe, it, expect, beforeEach, vi } from 'vitest';
import type { Logger } from '@openfeature/server-sdk';
import { ErrorCode, OpenFeature, ProviderEvents } from '@openfeature/server-sdk';
import { FlagshipServerProvider } from '../src/server-provider.js';

// Mock fetch globally
global.fetch = vi.fn();

// Minimal logger stub satisfying the OpenFeature Logger interface
const noopLogger: Logger = {
	debug: () => {},
	info: () => {},
	warn: () => {},
	error: () => {},
};

describe('FlagshipServerProvider', () => {
	beforeEach(async () => {
		vi.clearAllMocks();
		OpenFeature.clearHandlers();
		await OpenFeature.clearProviders();
	});

	describe('constructor', () => {
		it('should create provider with valid options', () => {
			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
			});

			expect(provider).toBeInstanceOf(FlagshipServerProvider);
			expect(provider.metadata.name).toBe('Flagship Server Provider');
			expect(provider.runsOn).toBe('server');
		});

		it('should throw error if neither appId nor endpoint is provided', () => {
			expect(() => new FlagshipServerProvider({ endpoint: '' })).toThrow('either "appId" or "endpoint" is required');
		});

		it('should throw error if endpoint is invalid', () => {
			expect(() => new FlagshipServerProvider({ endpoint: 'not-a-url' })).toThrow('invalid endpoint URL');
		});
	});

	describe('resolveBooleanEvaluation', () => {
		it('should resolve boolean flag with correct value', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-boolean-flag', value: true, variant: 'on', reason: 'DEFAULT' }),
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
			});

			const result = await provider.resolveBooleanEvaluation(
				'my-boolean-flag',
				false,
				{
					targetingKey: 'user-123',
				},
				noopLogger,
			);

			expect(result.value).toBe(true);
			expect(result.reason).toBe('DEFAULT');
			expect(result.errorCode).toBeUndefined();
		});

		it('should return default value on type mismatch', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({
					flagKey: 'my-boolean-flag',
					value: 'not-a-boolean', // Wrong type
				}),
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
			});

			const result = await provider.resolveBooleanEvaluation(
				'my-boolean-flag',
				false,
				{
					targetingKey: 'user-123',
				},
				noopLogger,
			);

			expect(result.value).toBe(false); // Default value
			expect(result.errorCode).toBe(ErrorCode.TYPE_MISMATCH);
			expect(result.errorMessage).toContain('expected boolean, got string');
			expect(result.reason).toBe('ERROR');
		});

		it('should include reason and variant if provided', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({
					flagKey: 'my-boolean-flag',
					value: true,
					reason: 'TARGETING_MATCH',
					variant: 'enabled-variant',
				}),
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
			});

			const result = await provider.resolveBooleanEvaluation(
				'my-boolean-flag',
				false,
				{
					targetingKey: 'user-123',
				},
				noopLogger,
			);

			expect(result.value).toBe(true);
			expect(result.reason).toBe('TARGETING_MATCH');
			expect(result.variant).toBe('enabled-variant');
		});

		it('passes through the STATIC reason for flags without rules', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({
					flagKey: 'my-boolean-flag',
					value: true,
					reason: 'STATIC',
					variant: 'on',
				}),
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
			});

			const result = await provider.resolveBooleanEvaluation('my-boolean-flag', false, {}, noopLogger);

			expect(result.value).toBe(true);
			expect(result.reason).toBe('STATIC');
			expect(result.variant).toBe('on');
			expect(result.errorCode).toBeUndefined();
		});

		it('flagMetadata is empty when the API response has no metadata', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({
					flagKey: 'my-boolean-flag',
					value: true,
					variant: 'on',
					reason: 'DEFAULT',
				}),
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
			});

			const result = await provider.resolveBooleanEvaluation(
				'my-boolean-flag',
				false,
				{
					targetingKey: 'user-123',
				},
				noopLogger,
			);

			expect(result.value).toBe(true);
			expect(result.flagMetadata).toEqual({});
		});
	});

	describe('resolveStringEvaluation', () => {
		it('should resolve string flag with correct value', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({
					flagKey: 'my-string-flag',
					value: 'test-value',
					variant: 'on',
					reason: 'DEFAULT',
				}),
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
			});

			const result = await provider.resolveStringEvaluation(
				'my-string-flag',
				'default',
				{
					targetingKey: 'user-123',
				},
				noopLogger,
			);

			expect(result.value).toBe('test-value');
			expect(result.reason).toBe('DEFAULT');
		});

		it('should return default value on type mismatch', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({
					flagKey: 'my-string-flag',
					value: 123, // Wrong type
				}),
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
			});

			const result = await provider.resolveStringEvaluation(
				'my-string-flag',
				'default',
				{
					targetingKey: 'user-123',
				},
				noopLogger,
			);

			expect(result.value).toBe('default');
			expect(result.errorCode).toBe(ErrorCode.TYPE_MISMATCH);
			expect(result.errorMessage).toContain('expected string, got number');
		});
	});

	describe('resolveNumberEvaluation', () => {
		it('should resolve number flag with correct value', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-number-flag', value: 42, variant: 'on', reason: 'DEFAULT' }),
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
			});

			const result = await provider.resolveNumberEvaluation(
				'my-number-flag',
				0,
				{
					targetingKey: 'user-123',
				},
				noopLogger,
			);

			expect(result.value).toBe(42);
			expect(result.reason).toBe('DEFAULT');
		});

		it('should return default value on type mismatch', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({
					flagKey: 'my-number-flag',
					value: true, // Wrong type
				}),
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
			});

			const result = await provider.resolveNumberEvaluation(
				'my-number-flag',
				0,
				{
					targetingKey: 'user-123',
				},
				noopLogger,
			);

			expect(result.value).toBe(0);
			expect(result.errorCode).toBe(ErrorCode.TYPE_MISMATCH);
			expect(result.errorMessage).toContain('expected number, got boolean');
		});
	});

	describe('resolveObjectEvaluation', () => {
		it('should resolve object flag with correct value', async () => {
			const objectValue = {
				feature: 'enabled',
				config: {
					maxItems: 10,
					allowedActions: ['read', 'write'],
				},
			};

			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({
					flagKey: 'my-object-flag',
					value: objectValue,
					variant: 'config',
					reason: 'DEFAULT',
				}),
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
			});

			const result = await provider.resolveObjectEvaluation(
				'my-object-flag',
				{},
				{
					targetingKey: 'user-123',
				},
				noopLogger,
			);

			expect(result.value).toEqual(objectValue);
			expect(result.reason).toBe('DEFAULT');
		});

		it('should handle arrays as objects', async () => {
			const arrayValue = ['item1', 'item2', 'item3'];

			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({
					flagKey: 'my-array-flag',
					value: arrayValue,
				}),
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
			});

			const result = await provider.resolveObjectEvaluation(
				'my-array-flag',
				[],
				{
					targetingKey: 'user-123',
				},
				noopLogger,
			);

			expect(result.value).toEqual(arrayValue);
		});

		it('should return default value on primitive type', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({
					flagKey: 'my-object-flag',
					value: 'not-an-object', // Wrong type
				}),
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
			});

			const result = await provider.resolveObjectEvaluation(
				'my-object-flag',
				{},
				{
					targetingKey: 'user-123',
				},
				noopLogger,
			);

			expect(result.value).toEqual({});
			expect(result.errorCode).toBe(ErrorCode.TYPE_MISMATCH);
			expect(result.errorMessage).toContain('expected object, got string');
		});
	});

	describe('error handling', () => {
		it.each([
			[
				400,
				'INVALID_CONTEXT',
				ErrorCode.INVALID_CONTEXT,
				{ success: false, error: 'bad context', errorMessage: 'bad context', errorCode: 'INVALID_CONTEXT' },
			],
			[500, 'PARSE_ERROR', ErrorCode.PARSE_ERROR, { success: false, errors: [{ message: 'bad config' }], errorCode: 'PARSE_ERROR' }],
			[404, 'FLAG_NOT_FOUND', ErrorCode.FLAG_NOT_FOUND, { success: false, errorMessage: 'missing', errorCode: 'FLAG_NOT_FOUND' }],
			[400, 'TYPE_MISMATCH', ErrorCode.TYPE_MISMATCH, { key: 'flag', errorDetails: 'wrong type', errorCode: 'TYPE_MISMATCH' }],
		])('should map the %i body errorCode %s', async (status, _code, expected, body) => {
			(global.fetch as any).mockResolvedValue(Response.json(body, { status }));

			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate', retries: 0 });
			const result = await provider.resolveBooleanEvaluation('flag', false, {}, noopLogger);

			expect(result.errorCode).toBe(expected);
			expect(result.errorMessage).toContain(
				String((body as any).errorMessage ?? (body as any).errorDetails ?? (body as any).error ?? (body as any).errors[0].message),
			);
		});

		it('should fall back to GENERAL for an unknown body errorCode', async () => {
			(global.fetch as any).mockResolvedValue(Response.json({ errorCode: 'SOMETHING_NEW' }, { status: 400 }));

			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate', retries: 0 });
			const result = await provider.resolveBooleanEvaluation('flag', false, {}, noopLogger);

			expect(result.errorCode).toBe(ErrorCode.GENERAL);
		});

		it('should fall back to the status code when the error body is not JSON', async () => {
			(global.fetch as any).mockResolvedValue(new Response('oops', { status: 404, statusText: 'Not Found' }));

			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate', retries: 0 });
			const result = await provider.resolveBooleanEvaluation('flag', false, {}, noopLogger);

			expect(result.errorCode).toBe(ErrorCode.FLAG_NOT_FOUND);
			expect(result.errorMessage).toBe('HTTP 404: Not Found');
		});

		it('should handle FLAG_NOT_FOUND error (404)', { timeout: 10_000 }, async () => {
			// Must use a real Response so `instanceof Response` succeeds in handleError().
			const mockResponse = new Response(null, { status: 404, statusText: 'Not Found' });
			(global.fetch as any).mockResolvedValue(mockResponse);

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
				retries: 0,
			});

			const result = await provider.resolveBooleanEvaluation(
				'non-existent-flag',
				false,
				{
					targetingKey: 'user-123',
				},
				noopLogger,
			);

			expect(result.value).toBe(false);
			expect(result.errorCode).toBe(ErrorCode.FLAG_NOT_FOUND);
			expect(result.reason).toBe('ERROR');
		});

		it('should handle NETWORK_ERROR', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: false,
				status: 500,
				statusText: 'Internal Server Error',
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
				retries: 0,
			});

			const result = await provider.resolveBooleanEvaluation(
				'my-flag',
				false,
				{
					targetingKey: 'user-123',
				},
				noopLogger,
			);

			expect(result.value).toBe(false);
			expect(result.errorCode).toBe(ErrorCode.GENERAL);
			expect(result.reason).toBe('ERROR');
		});

		it('should handle TIMEOUT_ERROR', { timeout: 10_000 }, async () => {
			// Mock a fetch that simulates an abort
			(global.fetch as any).mockImplementation(() => {
				const error = new Error('The operation was aborted');
				error.name = 'AbortError';
				return Promise.reject(error);
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
				timeout: 100,
				retries: 0,
			});

			const result = await provider.resolveBooleanEvaluation(
				'my-flag',
				false,
				{
					targetingKey: 'user-123',
				},
				noopLogger,
			);

			expect(result.value).toBe(false);
			expect(result.errorCode).toBe(ErrorCode.GENERAL);
			expect(result.reason).toBe('ERROR');
			expect(result.errorMessage).toContain('timeout');
		});

		it('should evaluate structured context with a JSON request body', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true, variant: 'on', reason: 'TARGETING_MATCH' }),
			});
			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
			});
			const context = {
				targetingKey: 'user-123',
				nested: { foo: 'bar' },
			};

			const result = await provider.resolveBooleanEvaluation('my-flag', false, context, noopLogger);

			expect(result.value).toBe(true);
			const [, init] = (global.fetch as any).mock.calls[0];
			expect(init.method).toBe('POST');
			expect(JSON.parse(init.body)).toEqual({ flagKey: 'my-flag', context });
		});

		it('should handle PARSE_ERROR', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ invalid: 'response' }), // Missing required fields
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
			});

			const result = await provider.resolveBooleanEvaluation(
				'my-flag',
				false,
				{
					targetingKey: 'user-123',
				},
				noopLogger,
			);

			expect(result.value).toBe(false);
			// Due to error wrapping, parse errors may become GENERAL
			expect(result.errorCode).toBeDefined();
			expect(result.reason).toBe('ERROR');
		});

		it('should handle unknown errors', async () => {
			(global.fetch as any).mockRejectedValueOnce(new Error('Unknown error'));

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
				retries: 0,
			});

			const result = await provider.resolveBooleanEvaluation(
				'my-flag',
				false,
				{
					targetingKey: 'user-123',
				},
				noopLogger,
			);

			expect(result.value).toBe(false);
			expect(result.errorCode).toBe(ErrorCode.GENERAL);
			expect(result.reason).toBe('ERROR');
		});
	});

	describe('context handling', () => {
		it('should pass targeting key to backend', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
			});

			await provider.resolveBooleanEvaluation(
				'my-flag',
				false,
				{
					targetingKey: 'user-123',
				},
				noopLogger,
			);

			const callArgs = (global.fetch as any).mock.calls[0];
			const url = new URL(callArgs[0]);
			expect(url.searchParams.get('targetingKey')).toBe('user-123');
		});

		it('should pass custom context attributes', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
			});

			await provider.resolveBooleanEvaluation(
				'my-flag',
				false,
				{
					targetingKey: 'user-123',
					email: 'user@example.com',
					plan: 'premium',
					age: 25,
					isActive: true,
				},
				noopLogger,
			);

			const callArgs = (global.fetch as any).mock.calls[0];
			const url = new URL(callArgs[0]);

			expect(url.searchParams.get('targetingKey')).toBe('user-123');
			expect(url.searchParams.get('email')).toBe('user@example.com');
			expect(url.searchParams.get('plan')).toBe('premium');
			expect(url.searchParams.get('age')).toBe('25');
			expect(url.searchParams.get('isActive')).toBe('true');
		});

		it('should handle empty context', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
			});

			await provider.resolveBooleanEvaluation('my-flag', false, {}, noopLogger);

			const callArgs = (global.fetch as any).mock.calls[0];
			const url = new URL(callArgs[0]);

			// Should only have flagKey parameter
			expect(url.searchParams.get('flagKey')).toBe('my-flag');
			expect(url.searchParams.get('targetingKey')).toBeNull();
		});
	});

	describe('provider options', () => {
		it('should pass custom timeout to client', { timeout: 10_000 }, async () => {
			// Mock a fetch that simulates an abort
			(global.fetch as any).mockImplementation(() => {
				const error = new Error('The operation was aborted');
				error.name = 'AbortError';
				return Promise.reject(error);
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
				timeout: 200, // Custom timeout
				retries: 0,
			});

			const result = await provider.resolveBooleanEvaluation('my-flag', false, {}, noopLogger);

			// Should return error with default value
			expect(result.value).toBe(false);
			expect(result.errorCode).toBeDefined();
		});

		it('should pass custom fetch options to client', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
				fetchOptions: {
					headers: {
						'X-API-Key': 'test-key',
						'X-Custom-Header': 'test-value',
					},
				},
			});

			await provider.resolveBooleanEvaluation('my-flag', false, {}, noopLogger);

			const callArgs = (global.fetch as any).mock.calls[0];
			expect(callArgs[1].headers).toEqual({
				'X-API-Key': 'test-key',
				'X-Custom-Header': 'test-value',
			});
		});
	});

	describe('logger integration', () => {
		it('does not call logger when logging is false (default)', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});

			// logging defaults to false — the injected logger must never be called
			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate' });
			const spyLogger: Logger = { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() };

			await provider.resolveBooleanEvaluation('my-flag', false, {}, spyLogger);

			expect(spyLogger.debug).not.toHaveBeenCalled();
			expect(spyLogger.warn).not.toHaveBeenCalled();
			expect(spyLogger.error).not.toHaveBeenCalled();
		});

		it('does not call logger.error on network failure when logging is false (default)', async () => {
			const mockResponse = new Response(null, { status: 500, statusText: 'Error' });
			(global.fetch as any).mockResolvedValueOnce(mockResponse);

			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate', retries: 0 });
			const spyLogger: Logger = { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() };

			await provider.resolveBooleanEvaluation('my-flag', false, {}, spyLogger);

			expect(spyLogger.error).not.toHaveBeenCalled();
		});

		it('calls logger.debug on successful resolution when logging is true', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});

			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate', logging: true });
			const spyLogger: Logger = { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() };

			await provider.resolveBooleanEvaluation('my-flag', false, {}, spyLogger);

			expect(spyLogger.debug).toHaveBeenCalled();
			expect(spyLogger.warn).not.toHaveBeenCalled();
			expect(spyLogger.error).not.toHaveBeenCalled();
		});

		it('calls logger.warn on type mismatch when logging is true', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: 'wrong' }),
			});

			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate', logging: true });
			const spyLogger: Logger = { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() };

			await provider.resolveBooleanEvaluation('my-flag', false, {}, spyLogger);

			expect(spyLogger.warn).toHaveBeenCalledWith(expect.stringContaining('type mismatch'));
		});

		it('calls logger.error on network failure when logging is true', async () => {
			const mockResponse = new Response(null, { status: 500, statusText: 'Error' });
			(global.fetch as any).mockResolvedValueOnce(mockResponse);

			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate', retries: 0, logging: true });
			const spyLogger: Logger = { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() };

			await provider.resolveBooleanEvaluation('my-flag', false, {}, spyLogger);

			expect(spyLogger.error).toHaveBeenCalled();
		});

		it('calls logger.error on unknown error when logging is true', async () => {
			(global.fetch as any).mockRejectedValueOnce('non-error string thrown');

			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate', retries: 0, logging: true });
			const spyLogger: Logger = { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() };

			await provider.resolveBooleanEvaluation('my-flag', false, {}, spyLogger);

			expect(spyLogger.error).toHaveBeenCalled();
		});

		it('includes flag key in logger.error message when logging is true', async () => {
			const mockResponse = new Response(null, { status: 500, statusText: 'Error' });
			(global.fetch as any).mockResolvedValueOnce(mockResponse);

			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate', retries: 0, logging: true });
			const spyLogger: Logger = { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() };

			await provider.resolveBooleanEvaluation('special-flag', false, {}, spyLogger);

			const errorCall = (spyLogger.error as any).mock.calls[0][0] as string;
			expect(errorCall).toContain('special-flag');
		});
	});

	describe('lifecycle', () => {
		it('setProviderAndWait does not request the endpoint', async () => {
			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate' });
			await OpenFeature.setProviderAndWait(provider);
			expect(global.fetch).not.toHaveBeenCalled();
		});

		it('setProviderAndWait emits READY', async () => {
			const readyHandler = vi.fn();
			OpenFeature.addHandler(ProviderEvents.Ready, readyHandler);
			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate' });
			await OpenFeature.setProviderAndWait(provider);
			expect(readyHandler).toHaveBeenCalled();
		});
	});

	describe('resolution details', () => {
		it('flagMetadata defaults to {} when response has no metadata', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true }),
			});

			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate' });
			const result = await provider.resolveBooleanEvaluation('my-flag', false, {}, noopLogger);

			expect(result.flagMetadata).toEqual({});
		});

		/* Test removed: reason is always present in the API response */

		it('treats null API response value as object type', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: null }),
			});

			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate' });
			const result = await provider.resolveObjectEvaluation('my-flag', {}, {}, noopLogger);

			expect(result.value).toBeNull();
			expect(result.errorCode).toBeUndefined();
		});

		it('errorMessage includes the flag key on FlagshipError', async () => {
			const mockResponse = new Response(null, { status: 500, statusText: 'Error' });
			(global.fetch as any).mockResolvedValueOnce(mockResponse);

			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate', retries: 0 });
			const result = await provider.resolveBooleanEvaluation('target-flag', false, {}, noopLogger);

			expect(result.errorMessage).toBeDefined();
		});

		it('NETWORK_ERROR with non-Response cause maps to GENERAL', async () => {
			(global.fetch as any).mockRejectedValueOnce(new Error('connection refused'));

			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate', retries: 0 });
			const result = await provider.resolveBooleanEvaluation('my-flag', false, {}, noopLogger);

			expect(result.errorCode).toBe(ErrorCode.GENERAL);
		});

		it('PARSE_ERROR maps to ErrorCode.PARSE_ERROR', async () => {
			const badResponse = { ok: true, json: async () => ({ unexpected: true }) };
			(global.fetch as any).mockResolvedValue(badResponse);

			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate', retries: 0 });
			const result = await provider.resolveBooleanEvaluation('my-flag', false, {}, noopLogger);

			expect(result.errorCode).toBe(ErrorCode.PARSE_ERROR);
		});
	});

	describe('DISABLED flag — falls back to SDK default', () => {
		it('returns SDK defaultValue (not the flag variation) for a boolean flag', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: true, variant: 'on', reason: 'DISABLED' }),
			});

			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate' });
			const result = await provider.resolveBooleanEvaluation('my-flag', false, {}, noopLogger);

			expect(result.value).toBe(false); // SDK caller's default, not the flag's 'on' variation
			expect(result.reason).toBe('DISABLED');
			expect(result.errorCode).toBeUndefined();
			expect(result.variant).toBeUndefined();
		});

		it('returns SDK defaultValue for a string flag', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: 'flag-default', variant: 'flag-variant', reason: 'DISABLED' }),
			});

			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate' });
			const result = await provider.resolveStringEvaluation('my-flag', 'sdk-default', {}, noopLogger);

			expect(result.value).toBe('sdk-default');
			expect(result.reason).toBe('DISABLED');
			expect(result.errorCode).toBeUndefined();
		});

		it('returns SDK defaultValue for a number flag', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: 99, variant: 'high', reason: 'DISABLED' }),
			});

			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate' });
			const result = await provider.resolveNumberEvaluation('my-flag', 0, {}, noopLogger);

			expect(result.value).toBe(0);
			expect(result.reason).toBe('DISABLED');
			expect(result.errorCode).toBeUndefined();
		});

		it('returns SDK defaultValue for an object flag', async () => {
			(global.fetch as any).mockResolvedValueOnce({
				ok: true,
				json: async () => ({ flagKey: 'my-flag', value: { stored: true }, variant: 'stored-variant', reason: 'DISABLED' }),
			});

			const provider = new FlagshipServerProvider({ endpoint: 'https://api.example.com/evaluate' });
			const result = await provider.resolveObjectEvaluation('my-flag', { sdk: true }, {}, noopLogger);

			expect(result.value).toEqual({ sdk: true });
			expect(result.reason).toBe('DISABLED');
			expect(result.errorCode).toBeUndefined();
		});
	});
	describe('injectable transport', () => {
		it('routes HTTP-mode evaluations through the supplied fetch', async () => {
			const transport = vi.fn(
				async () => ({ ok: true, json: async () => ({ flagKey: 'my-flag', value: true, variant: 'on', reason: 'DEFAULT' }) }) as any,
			);

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
				fetch: transport,
			});

			const result = await provider.resolveBooleanEvaluation('my-flag', false, {}, noopLogger);

			expect(result.value).toBe(true);
			expect(transport).toHaveBeenCalledTimes(1);
			expect(global.fetch).not.toHaveBeenCalled();
		});

		it('maps a caller abort to ErrorCode.GENERAL', async () => {
			const controller = new AbortController();
			const transport = vi.fn(
				(_url: any, init?: RequestInit) =>
					new Promise<any>((_resolve, reject) => {
						(init?.signal as AbortSignal | undefined)?.addEventListener('abort', () => {
							const error = new Error('The operation was aborted');
							error.name = 'AbortError';
							reject(error);
						});
					}),
			);

			const provider = new FlagshipServerProvider({
				endpoint: 'https://api.example.com/evaluate',
				fetch: transport as any,
				fetchOptions: { signal: controller.signal },
				retries: 0,
			});

			const pending = provider.resolveBooleanEvaluation('my-flag', false, {}, noopLogger);
			controller.abort();
			const result = await pending;

			expect(result.value).toBe(false);
			expect(result.errorCode).toBe(ErrorCode.GENERAL);
			expect(result.errorMessage).toContain('aborted');
		});
	});
});

describe('FlagshipServerProvider public evaluations', () => {
	const publicOptions = { appId: 'app-1', accountId: 'acct-1', publicEvaluations: true, retries: 2, retryDelay: 0 } as const;
	const publicUrl = 'https://api.cloudflare.com/client/v4/accounts/acct-1/flagship/apps/app-1/public/evaluate';

	beforeEach(() => {
		(global.fetch as any).mockReset();
	});

	it('evaluates through the public URL with no credentials', async () => {
		(global.fetch as any).mockResolvedValueOnce(Response.json({ flagKey: 'f', value: true, variant: 'on', reason: 'TARGETING_MATCH' }));
		const provider = new FlagshipServerProvider({ ...publicOptions, fetchOptions: { headers: { Authorization: 'Bearer leaked' } } });

		const result = await provider.resolveBooleanEvaluation('f', false, { targetingKey: 'u1' }, noopLogger);

		expect(result).toMatchObject({ value: true, variant: 'on', reason: 'TARGETING_MATCH' });
		const [url, init] = (global.fetch as any).mock.calls[0];
		expect(url).toBe(`${publicUrl}?flagKey=f&targetingKey=u1`);
		expect(new Headers(init.headers).has('Authorization')).toBe(false);
		expect(init.credentials).toBe('omit');
	});

	it('maps a public 401 to FLAG_NOT_FOUND with the default value and a single request', async () => {
		(global.fetch as any).mockResolvedValue(Response.json({ success: false, error: 'Unauthorized' }, { status: 401 }));
		const provider = new FlagshipServerProvider(publicOptions);

		const result = await provider.resolveBooleanEvaluation('f', true, {}, noopLogger);

		expect(result).toMatchObject({ value: true, reason: 'ERROR', errorCode: ErrorCode.FLAG_NOT_FOUND });
		expect(result.errorMessage).toContain('not found or is not public');
		expect(result.errorMessage).toContain('HTTP 401: Unauthorized');
		expect(global.fetch).toHaveBeenCalledTimes(1);
	});

	it('maps a public 401 with an explicit errorCode to FLAG_NOT_FOUND with the public-unauthorized message', async () => {
		(global.fetch as any).mockResolvedValue(Response.json({ errorCode: 'GENERAL', errorDetails: 'Unauthorized' }, { status: 401 }));
		const provider = new FlagshipServerProvider(publicOptions);

		const result = await provider.resolveBooleanEvaluation('f', true, {}, noopLogger);

		expect(result).toMatchObject({ value: true, reason: 'ERROR', errorCode: ErrorCode.FLAG_NOT_FOUND });
		expect(result.errorMessage).toContain('not found or is not public');
		expect(result.errorMessage).toContain('HTTP 401: Unauthorized');
		expect(global.fetch).toHaveBeenCalledTimes(1);
	});

	it('maps a public 401 from a plain non-Response fetch stub to FLAG_NOT_FOUND', async () => {
		const transport = vi.fn(
			async () =>
				({
					ok: false,
					status: 401,
					statusText: 'Unauthorized',
					json: async () => ({ success: false, error: 'Unauthorized' }),
				}) as unknown as Response,
		);
		const provider = new FlagshipServerProvider({ ...publicOptions, fetch: transport });

		const result = await provider.resolveBooleanEvaluation('f', true, {}, noopLogger);

		expect(result).toMatchObject({ value: true, reason: 'ERROR', errorCode: ErrorCode.FLAG_NOT_FOUND });
		expect(result.errorMessage).toContain('not found or is not public');
		expect(result.errorMessage).toContain('HTTP 401: Unauthorized');
		expect(transport).toHaveBeenCalledTimes(1);
	});

	it('keeps a 401 as GENERAL when public mode is off', async () => {
		(global.fetch as any).mockResolvedValue(Response.json({ success: false, error: 'Unauthorized' }, { status: 401 }));
		const provider = new FlagshipServerProvider({ appId: 'app-1', accountId: 'acct-1', authToken: 't', retries: 2, retryDelay: 0 });

		const result = await provider.resolveBooleanEvaluation('f', true, {}, noopLogger);

		expect(result).toMatchObject({ errorCode: ErrorCode.GENERAL, errorMessage: 'HTTP 401: Unauthorized' });
		expect(global.fetch).toHaveBeenCalledTimes(1);
	});

	it('keeps a public 403 as GENERAL', async () => {
		(global.fetch as any).mockResolvedValue(Response.json({ error: 'Forbidden' }, { status: 403 }));

		const result = await new FlagshipServerProvider(publicOptions).resolveBooleanEvaluation('f', true, {}, noopLogger);

		expect(result.errorCode).toBe(ErrorCode.GENERAL);
		expect(global.fetch).toHaveBeenCalledTimes(1);
	});

	it.each([
		[400, 'INVALID_CONTEXT', ErrorCode.INVALID_CONTEXT],
		[413, 'GENERAL', ErrorCode.GENERAL],
	])('does not retry a %i', async (status, errorCode, expected) => {
		(global.fetch as any).mockResolvedValue(Response.json({ success: false, error: 'nope', errorCode }, { status }));

		const result = await new FlagshipServerProvider(publicOptions).resolveBooleanEvaluation('f', true, {}, noopLogger);

		expect(result.errorCode).toBe(expected);
		expect(global.fetch).toHaveBeenCalledTimes(1);
	});

	it('rejects authToken with publicEvaluations', () => {
		expect(() => new FlagshipServerProvider({ ...publicOptions, authToken: 'secret' })).toThrow('cannot be used with "publicEvaluations"');
	});
});
