import { describe, it, expect, beforeEach, vi } from 'vitest';
import { OpenFeature } from '@openfeature/server-sdk';
import { OpenFeature as WebOpenFeature } from '@openfeature/web-sdk';
import { FlagshipClientProvider } from '../src/client-provider.js';
import { FlagshipServerProvider } from '../src/server-provider.js';

/**
 * Integration tests for Flagship OpenFeature Provider
 *
 * These tests verify the full integration with the OpenFeature SDK
 * and mock the backend API responses.
 */

// Mock fetch globally
global.fetch = vi.fn();

describe('Flagship Integration Tests', () => {
	beforeEach(async () => {
		vi.clearAllMocks();
		// Clear any previous providers
		await OpenFeature.clearProviders();
	});

	describe('Server Provider Integration', () => {
		it('should integrate with OpenFeature server SDK', async () => {
			(global.fetch as any).mockResolvedValue({
				ok: true,
				json: async () => ({
					flagKey: 'feature-flag',
					value: true,
				}),
			});

			await OpenFeature.setProviderAndWait(
				new FlagshipServerProvider({
					endpoint: 'https://api.example.com/evaluate',
				}),
			);

			const client = OpenFeature.getClient();

			const value = await client.getBooleanValue('feature-flag', false, {
				targetingKey: 'user-123',
				email: 'user@example.com',
			});

			expect(value).toBe(true);
			expect(global.fetch).toHaveBeenCalledTimes(1);

			const callArgs = (global.fetch as any).mock.calls[0];
			const url = new URL(callArgs[0]);
			expect(url.searchParams.get('flagKey')).toBe('feature-flag');
			expect(url.searchParams.get('targetingKey')).toBe('user-123');
			expect(url.searchParams.get('email')).toBe('user@example.com');
		});

		it('should handle string flags with OpenFeature', async () => {
			(global.fetch as any).mockResolvedValue({
				ok: true,
				json: async () => ({
					flagKey: 'welcome-message',
					value: 'Hello Premium User!',
				}),
			});

			await OpenFeature.setProviderAndWait(
				new FlagshipServerProvider({
					endpoint: 'https://api.example.com/evaluate',
				}),
			);

			const client = OpenFeature.getClient();
			const value = await client.getStringValue('welcome-message', 'Hello User!', {
				targetingKey: 'user-123',
				plan: 'premium',
			});

			expect(value).toBe('Hello Premium User!');
		});

		it('should handle number flags with OpenFeature', async () => {
			(global.fetch as any).mockResolvedValue({
				ok: true,
				json: async () => ({
					flagKey: 'max-items',
					value: 100,
				}),
			});

			await OpenFeature.setProviderAndWait(
				new FlagshipServerProvider({
					endpoint: 'https://api.example.com/evaluate',
				}),
			);

			const client = OpenFeature.getClient();
			const value = await client.getNumberValue('max-items', 10, {
				targetingKey: 'user-123',
			});

			expect(value).toBe(100);
		});

		it('should handle object flags with OpenFeature', async () => {
			const configValue = {
				theme: 'dark',
				language: 'en',
				features: ['feature1', 'feature2'],
			};

			(global.fetch as any).mockResolvedValue({
				ok: true,
				json: async () => ({
					flagKey: 'user-config',
					value: configValue,
				}),
			});

			await OpenFeature.setProviderAndWait(
				new FlagshipServerProvider({
					endpoint: 'https://api.example.com/evaluate',
				}),
			);

			const client = OpenFeature.getClient();
			const value = await client.getObjectValue(
				'user-config',
				{},
				{
					targetingKey: 'user-123',
				},
			);

			expect(value).toEqual(configValue);
		});

		it('should return default value on flag not found', async () => {
			const mockResponse = new Response(null, { status: 404, statusText: 'Not Found' });
			Object.defineProperty(mockResponse, 'ok', { value: false });

			(global.fetch as any).mockResolvedValueOnce(mockResponse);

			await OpenFeature.setProviderAndWait(
				new FlagshipServerProvider({
					endpoint: 'https://api.example.com/evaluate',
					retries: 0,
				}),
			);

			const client = OpenFeature.getClient();
			const value = await client.getBooleanValue('non-existent-flag', false, {
				targetingKey: 'user-123',
			});

			expect(value).toBe(false); // Default value
		});

		it('should return default value on type mismatch', async () => {
			(global.fetch as any).mockResolvedValue({
				ok: true,
				json: async () => ({
					flagKey: 'boolean-flag',
					value: 'not-a-boolean', // Wrong type
				}),
			});

			await OpenFeature.setProviderAndWait(
				new FlagshipServerProvider({
					endpoint: 'https://api.example.com/evaluate',
				}),
			);

			const client = OpenFeature.getClient();
			const value = await client.getBooleanValue('boolean-flag', false, {
				targetingKey: 'user-123',
			});

			expect(value).toBe(false); // Default value
		});

		it('flagMetadata is empty when the API response has no metadata', async () => {
			(global.fetch as any).mockResolvedValue({
				ok: true,
				json: async () => ({
					flagKey: 'premium-feature',
					value: true,
					reason: 'TARGETING_MATCH',
					variant: 'premium-enabled',
				}),
			});

			await OpenFeature.setProviderAndWait(
				new FlagshipServerProvider({
					endpoint: 'https://api.example.com/evaluate',
				}),
			);

			const client = OpenFeature.getClient();
			const details = await client.getBooleanDetails('premium-feature', false, {
				targetingKey: 'user-123',
			});

			expect(details.value).toBe(true);
			expect(details.reason).toBe('TARGETING_MATCH');
			expect(details.variant).toBe('premium-enabled');
			expect(details.flagMetadata).toEqual({});
		});

		it('should handle multiple sequential evaluations', async () => {
			(global.fetch as any)
				.mockResolvedValueOnce({
					ok: true,
					json: async () => ({ flagKey: 'flag1', value: true }),
				})
				.mockResolvedValueOnce({
					ok: true,
					json: async () => ({ flagKey: 'flag2', value: 'variant-b' }),
				});

			await OpenFeature.setProviderAndWait(
				new FlagshipServerProvider({
					endpoint: 'https://api.example.com/evaluate',
				}),
			);

			const client = OpenFeature.getClient();

			const value1 = await client.getBooleanValue('flag1', false, {
				targetingKey: 'user-123',
			});

			const value2 = await client.getStringValue('flag2', 'variant-a', {
				targetingKey: 'user-123',
			});

			expect(value1).toBe(true);
			expect(value2).toBe('variant-b');
			expect(global.fetch).toHaveBeenCalledTimes(2);
		});

		it('should work with empty context', async () => {
			(global.fetch as any).mockResolvedValue({
				ok: true,
				json: async () => ({
					flagKey: 'default-feature',
					value: true,
				}),
			});

			await OpenFeature.setProviderAndWait(
				new FlagshipServerProvider({
					endpoint: 'https://api.example.com/evaluate',
				}),
			);

			const client = OpenFeature.getClient();
			const value = await client.getBooleanValue('default-feature', false);

			expect(value).toBe(true);

			const callArgs = (global.fetch as any).mock.calls[0];
			const url = new URL(callArgs[0]);
			expect(url.searchParams.get('flagKey')).toBe('default-feature');
			expect(url.searchParams.get('targetingKey')).toBeNull();
		});

		it('should pass custom headers from fetchOptions', async () => {
			(global.fetch as any).mockResolvedValue({
				ok: true,
				json: async () => ({
					flagKey: 'feature',
					value: true,
				}),
			});

			await OpenFeature.setProviderAndWait(
				new FlagshipServerProvider({
					endpoint: 'https://api.example.com/evaluate',
					fetchOptions: {
						headers: {
							'X-API-Key': 'secret-key',
							'X-Custom-Header': 'custom-value',
						},
					},
				}),
			);

			const client = OpenFeature.getClient();
			await client.getBooleanValue('feature', false, {
				targetingKey: 'user-123',
			});

			const callArgs = (global.fetch as any).mock.calls[0];
			expect(callArgs[1].headers).toEqual({
				'X-API-Key': 'secret-key',
				'X-Custom-Header': 'custom-value',
			});
		});
	});
});

describe('Public evaluations integration', () => {
	const base = 'https://api.cloudflare.com/client/v4/accounts/acct-1/flagship/apps/app-1/public';
	// Only serves the public paths and rejects anything that carries credentials.
	const publicOnlyFetch = vi.fn(async (url: string, init?: RequestInit) => {
		const headers = new Headers(init?.headers);
		if (headers.has('Authorization') || init?.credentials !== 'omit') {
			return Response.json({ error: 'credentials sent' }, { status: 400 });
		}
		if (url.startsWith(`${base}/evaluate`)) {
			return url.includes('flagKey=public-flag')
				? Response.json({ flagKey: 'public-flag', value: true, variant: 'on', reason: 'TARGETING_MATCH' })
				: Response.json({ success: false, error: 'Unauthorized' }, { status: 401 });
		}
		if (url === `${base}/ofrep/v1/evaluate/flags`) {
			return Response.json({ flags: [{ key: 'public-flag', value: 'yes', variant: 'a', reason: 'STATIC' }], metadata: { version: 'v1' } });
		}
		return new Response(null, { status: 404 });
	});

	beforeEach(async () => {
		publicOnlyFetch.mockClear();
		await OpenFeature.clearProviders();
		await WebOpenFeature.clearProviders();
	});

	it('evaluates a public flag and reports FLAG_NOT_FOUND for others through the server SDK', async () => {
		await OpenFeature.setProviderAndWait(
			new FlagshipServerProvider({
				appId: 'app-1',
				accountId: 'acct-1',
				publicEvaluations: true,
				fetch: publicOnlyFetch as unknown as typeof fetch,
				fetchOptions: { headers: { Authorization: 'Bearer leaked' } },
			}),
		);
		const client = OpenFeature.getClient();

		expect(await client.getBooleanValue('public-flag', false, { targetingKey: 'u1' })).toBe(true);
		const missing = await client.getBooleanDetails('private-flag', false, { targetingKey: 'u1' });

		expect(missing).toMatchObject({ value: false, reason: 'ERROR', errorCode: 'FLAG_NOT_FOUND' });
		expect(publicOnlyFetch).toHaveBeenCalledTimes(2);
		expect(publicOnlyFetch.mock.calls[0][0]).toBe(`${base}/evaluate?flagKey=public-flag&targetingKey=u1`);
	});

	it('loads bulk flags through the web SDK with text/plain and no credentials', async () => {
		await WebOpenFeature.setProviderAndWait(
			new FlagshipClientProvider({
				appId: 'app-1',
				accountId: 'acct-1',
				publicEvaluations: true,
				fetch: publicOnlyFetch as unknown as typeof fetch,
			}),
		);

		expect(WebOpenFeature.getClient().getStringValue('public-flag', 'no')).toBe('yes');
		const [url, init] = publicOnlyFetch.mock.calls[0];
		expect(url).toBe(`${base}/ofrep/v1/evaluate/flags`);
		expect(init?.credentials).toBe('omit');
		expect(new Headers(init?.headers).get('Content-Type')).toBe('text/plain;charset=UTF-8');
		expect(new Headers(init?.headers).has('Authorization')).toBe(false);
		await WebOpenFeature.clearProviders();
	});
});
