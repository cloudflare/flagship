import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import type { Logger } from '@openfeature/server-sdk';
import { ErrorCode } from '@openfeature/server-sdk';
import { FlagshipClient, resolveDefinitionsEndpoint } from '../src/client.js';
import { evaluateFlag, FlagConfigError, murmurhash3 } from '../src/local/evaluate.js';
import type { EvalFlag, EvaluationContext, Operator } from '../src/local/evaluate.js';
import { parseInstantMillis } from '../src/local/instant.js';
import { FlagshipServerProvider } from '../src/server-provider.js';

const __dirname = import.meta.dirname;
const casesPath = resolve(__dirname, '../../../spec/local-evaluation/cases.json');
const suite = JSON.parse(readFileSync(casesPath, 'utf8')) as {
	cases: Array<{
		name: string;
		definitions: { flags: Record<string, EvalFlag> };
		accountId: string;
		flagKey: string;
		context: Record<string, unknown>;
		now?: number;
		expected: { value: unknown; variant: string; reason: string } | { error: string } | { reasonOneOf: Array<string> };
	}>;
	murmur: Array<{ name: string; input: string; seed: number; expected: number }>;
};

const noopLogger: Logger = {
	debug: () => {},
	info: () => {},
	warn: () => {},
	error: () => {},
};

describe('local evaluation engine — JS edge cases', () => {
	it('preserves the explicit offset with a Workerd-compatible zone annotation', () => {
		expect(parseInstantMillis('2027-01-01T12:00+01[Europe/1Paris]')).toBe(Date.parse('2027-01-01T11:00:00Z'));
		expect(parseInstantMillis('2027-01-01T12:00+01[Europe/1Paris][UTC]')).toBeUndefined();
	});

	it('uses one clock reading for all current-time conditions', () => {
		const cutoff = Date.parse('2027-01-01T00:00:00Z');
		const clock = vi
			.spyOn(Date, 'now')
			.mockReturnValueOnce(cutoff)
			.mockReturnValue(cutoff + 1);
		const flagDef: EvalFlag = {
			key: 'launch-window',
			enabled: true,
			default_variation: 'off',
			variations: { off: false, on: true },
			rules: [
				{
					conditions: [
						{ attribute: '$now', operator: 'after', value: '2026-12-31T23:59:59.999Z' },
						{ attribute: '$now', operator: 'before', value: '2027-01-01T00:00:00.001Z' },
					],
					serve_variation: 'on',
				},
			],
		};
		try {
			expect(evaluateFlag(flagDef, {}, 'acct')).toMatchObject({ value: true });
			expect(clock).toHaveBeenCalledTimes(1);
			expect(evaluateFlag(flagDef, {}, 'acct')).toMatchObject({ value: false });
		} finally {
			clock.mockRestore();
		}
	});

	it('orders Infinity via Number()', () => {
		const flagDef: EvalFlag = {
			key: 'inf',
			enabled: true,
			default_variation: 'none',
			variations: { none: 'none', hit: 'hit' },
			rules: [{ conditions: [{ attribute: 'v', operator: 'greater_than', value: 1 }], serve_variation: 'hit' }],
		};
		expect(evaluateFlag(flagDef, { v: Infinity }, 'acct')).toMatchObject({ reason: 'TARGETING_MATCH', value: 'hit' });
	});
});

describe('local evaluation engine — condition case_sensitive', () => {
	type Cond = Record<string, unknown>;
	const flagWith = (conditions: Array<Cond>, rule: Record<string, unknown> = {}): EvalFlag =>
		({
			key: 'cs',
			enabled: true,
			default_variation: 'none',
			variations: { none: 'none', hit: 'hit' },
			rules: [{ conditions, serve_variation: 'hit', ...rule }],
		}) as EvalFlag;
	const cond = (operator: string, value: unknown, caseSensitive?: unknown, attribute = 'v') =>
		caseSensitive === undefined ? { attribute, operator, value } : { attribute, operator, value, case_sensitive: caseSensitive };
	const run = (flagDef: EvalFlag, context: unknown) => evaluateFlag(flagDef, context as EvaluationContext, 'acct').variant;

	it('matches case-insensitively only when the condition sets case_sensitive to false', () => {
		expect(run(flagWith([cond('equals', 'Pro', false)]), { v: 'PRO' })).toBe('hit');
		expect(run(flagWith([cond('equals', 'Pro', true)]), { v: 'PRO' })).toBe('none');
		expect(run(flagWith([cond('equals', 'Pro')]), { v: 'PRO' })).toBe('none');
	});

	it.each(['false', 0, null, 'no', {}, []])('treats non-boolean case_sensitive %j as case-sensitive without throwing', (bad) => {
		expect(run(flagWith([cond('equals', 'Pro', bad)]), { v: 'PRO' })).toBe('none');
		expect(run(flagWith([cond('equals', 'Pro', bad)]), { v: 'Pro' })).toBe('hit');
	});

	it('ignores a rule-level case_sensitive', () => {
		for (const ruleLevel of [false, true]) {
			expect(run(flagWith([cond('equals', 'Pro')], { case_sensitive: ruleLevel }), { v: 'PRO' })).toBe('none');
		}
		// The condition-level value still wins over a contradicting rule-level value.
		expect(run(flagWith([cond('equals', 'Pro', false)], { case_sensitive: true }), { v: 'PRO' })).toBe('hit');
	});

	it('applies per condition, leaving other conditions in the same rule case-sensitive', () => {
		const flagDef = flagWith([cond('equals', 'Pro', false, 'plan'), cond('equals', 'US', undefined, 'country')]);
		expect(run(flagDef, { plan: 'PRO', country: 'US' })).toBe('hit');
		expect(run(flagDef, { plan: 'PRO', country: 'us' })).toBe('none');
		expect(run(flagDef, { plan: 'pro', country: 'US' })).toBe('hit');
	});

	it('applies per clause inside nested AND/OR groups without affecting siblings', () => {
		const group = (operator: 'AND' | 'OR') =>
			flagWith([
				{
					logical_operator: operator,
					clauses: [
						cond('equals', 'Pro', false, 'plan'),
						{ logical_operator: 'AND', clauses: [cond('contains', 'Beta', false, 'tag'), cond('equals', 'US', undefined, 'country')] },
					],
				},
			]);
		const orFlag = group('OR');
		expect(run(orFlag, { plan: 'PRO' })).toBe('hit');
		expect(run(orFlag, { tag: 'xBETAx', country: 'US' })).toBe('hit');
		// The sibling clause in the same group stays case-sensitive.
		expect(run(orFlag, { tag: 'xBETAx', country: 'us' })).toBe('none');
		const andFlag = group('AND');
		expect(run(andFlag, { plan: 'PRO', tag: 'xBETAx', country: 'US' })).toBe('hit');
		expect(run(andFlag, { plan: 'PRO', tag: 'xBETAx', country: 'us' })).toBe('none');
		// A `case_sensitive` on the logical group itself is not honoured.
		const groupLevel = flagWith([{ logical_operator: 'OR', case_sensitive: false, clauses: [cond('equals', 'Pro')] }]);
		expect(run(groupLevel, { v: 'PRO' })).toBe('none');
	});

	it('does not lowercase the rollout bucketing attribute', () => {
		// The condition is case-insensitive but the rollout hashes the raw attribute, so buckets match the case-sensitive rule.
		const rollout = { percentage: 50, attribute: 'user' };
		const withFalse = flagWith([cond('equals', 'a', false, 'tier')], { rollout });
		const without = flagWith([cond('equals', 'a', undefined, 'tier')], { rollout });
		for (let i = 0; i < 50; i++) {
			const ctx = { tier: 'a', user: `User-${i}-ABC` };
			expect(run(withFalse, ctx)).toBe(run(without, ctx));
		}
	});

	it('compares numbers and booleans exactly even when case_sensitive is false', () => {
		expect(run(flagWith([cond('equals', 'TRUE', false)]), { v: true })).toBe('none');
		expect(run(flagWith([cond('equals', true, false)]), { v: 'TRUE' })).toBe('none');
		expect(run(flagWith([cond('equals', true, false)]), { v: true })).toBe('hit');
		expect(run(flagWith([cond('equals', '1E+21', false)]), { v: 1e21 })).toBe('none');
		expect(run(flagWith([cond('equals', '1e+21', false)]), { v: 1e21 })).toBe('hit');
		expect(run(flagWith([cond('not_equals', 'TRUE', false)]), { v: true })).toBe('hit');
		expect(run(flagWith([cond('in', ['TRUE'], false)]), { v: true })).toBe('none');
		expect(run(flagWith([cond('in', [true], false)]), { v: 'TRUE' })).toBe('none');
		expect(run(flagWith([cond('in', [true, 'x'], false)]), { v: 'TRUE' })).toBe('none');
		expect(run(flagWith([cond('has', true, false)]), { v: ['TRUE'] })).toBe('none');
		expect(run(flagWith([cond('has', 'TRUE', false)]), { v: [true] })).toBe('none');
	});

	it('compares non-string list elements exactly alongside case-insensitive string elements', () => {
		expect(run(flagWith([cond('in', [1, 'Pro'], false)]), { v: 'PRO' })).toBe('hit');
		expect(run(flagWith([cond('in', [1, 'Pro'], false)]), { v: 1 })).toBe('hit');
		expect(run(flagWith([cond('in', [1, 'Pro'], false)]), { v: '1' })).toBe('hit');
		expect(run(flagWith([cond('has', 'a', false)]), { v: [1, 'A'] })).toBe('hit');
	});

	it('ordering operators ignore case_sensitive', () => {
		const ops: Array<[string, unknown, unknown]> = [
			['greater_than', 5, 10],
			['less_than', 5, 1],
			['greater_than_or_equals', 5, 5],
			['less_than_or_equals', 5, 5],
			['greater_than', 'b', 'a'],
			['greater_than', 'A', 'b'],
		];
		for (const [operator, target, value] of ops) {
			expect(run(flagWith([cond(operator, target, false)]), { v: value })).toBe(run(flagWith([cond(operator, target)]), { v: value }));
		}
		expect(run(flagWith([cond('greater_than', 'a', false)]), { v: 'B' })).toBe('none');
		expect(run(flagWith([cond('greater_than', 5, false)]), { v: 10 })).toBe('hit');
	});

	// [operator, target, context value, variant when case_sensitive is false, variant by default]
	it.each<[Operator, unknown, unknown, string, string]>([
		['equals', 'Pro', 'PRO', 'hit', 'none'],
		['not_equals', 'Pro', 'PRO', 'none', 'hit'],
		['contains', 'ro', 'PRO', 'hit', 'none'],
		['starts_with', 'pr', 'PRO', 'hit', 'none'],
		['ends_with', 'RO', 'pro', 'hit', 'none'],
		['in', ['Free', 'Pro'], 'PRO', 'hit', 'none'],
		['not_in', ['Free', 'Pro'], 'PRO', 'none', 'hit'],
		['has', 'user', ['Admin', 'USER'], 'hit', 'none'],
		['not_has', 'user', ['Admin', 'USER'], 'none', 'hit'],
	])('%s compares case-insensitively only when case_sensitive is false', (operator, target, value, insensitive, sensitive) => {
		expect(run(flagWith([cond(operator, target, false)]), { v: value })).toBe(insensitive);
		expect(run(flagWith([cond(operator, target)]), { v: value })).toBe(sensitive);
		expect(run(flagWith([cond(operator, target, true)]), { v: value })).toBe(sensitive);
	});

	it('still skips null entries in an `in` array when case-insensitive', () => {
		// "NULL" would match String(null) after lowercasing if the null entry were not skipped.
		expect(run(flagWith([cond('in', [null, 'x'], false)]), { v: 'NULL' })).toBe('none');
		expect(run(flagWith([cond('not_in', [null, 'x'], false)]), { v: 'NULL' })).toBe('hit');
		expect(run(flagWith([cond('in', [null, 'x'], false)]), { v: 'X' })).toBe('hit');
	});

	it('still skips non-scalar entries in a `has` array when case-insensitive', () => {
		// String(['A']) is "A" and would match "a" after lowercasing if non-scalar entries were considered.
		const context = { v: [['A'], { k: 'A' }] };
		expect(run(flagWith([cond('has', 'a', false)]), context)).toBe('none');
		expect(run(flagWith([cond('not_has', 'a', false)]), context)).toBe('hit');
		expect(run(flagWith([cond('has', 'a', false)]), { v: [['A'], 'A'] })).toBe('hit');
	});

	it('uses simple lowercasing, not full case folding', () => {
		const flagDef = flagWith([cond('equals', 'straße', false)]);
		expect(run(flagDef, { v: 'STRASSE' })).toBe('none');
		expect(run(flagDef, { v: 'STRAßE' })).toBe('hit');
	});
});

describe('local evaluation engine — shared vectors', () => {
	for (const c of suite.cases) {
		it(c.name, () => {
			const flagDef = c.definitions.flags[c.flagKey];
			expect(flagDef).toBeDefined();

			if ('error' in c.expected) {
				expect(() => evaluateFlag(flagDef, c.context as never, c.accountId, c.now)).toThrow(FlagConfigError);
				return;
			}

			if ('reasonOneOf' in c.expected) {
				const result = evaluateFlag(flagDef, c.context as never, c.accountId, c.now);
				expect(c.expected.reasonOneOf).toContain(result.reason);
				return;
			}

			const result = evaluateFlag(flagDef, c.context as never, c.accountId, c.now);
			expect(result).toEqual({
				value: c.expected.value,
				variant: c.expected.variant,
				reason: c.expected.reason,
			});
		});
	}

	for (const m of suite.murmur) {
		it(m.name, () => {
			expect(murmurhash3(m.input, m.seed) >>> 0).toBe(m.expected);
		});
	}
});

describe('resolveDefinitionsEndpoint', () => {
	it('builds definitions URL from appId + accountId', () => {
		expect(
			resolveDefinitionsEndpoint({
				appId: 'app-1',
				accountId: 'acct-1',
				baseUrl: 'https://api.example.com',
			}),
		).toBe('https://api.example.com/client/v4/accounts/acct-1/flagship/apps/app-1/definitions');
	});

	it('replaces trailing /evaluate on endpoint', () => {
		expect(
			resolveDefinitionsEndpoint({
				endpoint: 'https://api.example.com/v1/acct/apps/app/evaluate',
			}),
		).toBe('https://api.example.com/v1/acct/apps/app/definitions');
	});

	it('rejects endpoint that does not end in /evaluate', () => {
		expect(() => resolveDefinitionsEndpoint({ endpoint: 'https://api.example.com/v1/flags' })).toThrow(/must end in "\/evaluate"/);
	});
});

describe('FlagshipClient.fetchDefinitions', () => {
	beforeEach(() => {
		vi.restoreAllMocks();
	});

	it('returns flags and etag on 200', async () => {
		const fetch = vi.fn().mockResolvedValue({
			ok: true,
			status: 200,
			headers: new Headers({ etag: '"abc"' }),
			json: async () => ({ flags: { f1: { key: 'f1' } } }),
		});

		const client = new FlagshipClient({
			appId: 'app-1',
			accountId: 'acct-1',
			fetch,
		});

		const result = await client.fetchDefinitions();
		expect(result).toEqual({ etag: '"abc"', flags: { f1: { key: 'f1' } } });
		expect(fetch).toHaveBeenCalledOnce();
		const [url, init] = fetch.mock.calls[0];
		expect(String(url)).toContain('/definitions');
		expect(init.method).toBe('GET');
	});

	it('throws a configuration error when the definitions endpoint cannot be derived', async () => {
		const client = new FlagshipClient({ endpoint: 'https://api.example.com/flags', fetch: vi.fn() });
		await expect(client.fetchDefinitions()).rejects.toThrow(/definitions endpoint is not configured/);
	});

	it('sends If-None-Match and returns not-modified on 304', async () => {
		const fetch = vi.fn().mockResolvedValue({
			ok: false,
			status: 304,
			statusText: 'Not Modified',
			headers: new Headers({ etag: '"abc"' }),
		});

		const client = new FlagshipClient({
			appId: 'app-1',
			accountId: 'acct-1',
			fetch,
		});

		const result = await client.fetchDefinitions('"abc"');
		expect(result).toBe('not-modified');
		const init = fetch.mock.calls[0][1] as RequestInit;
		expect(new Headers(init.headers).get('If-None-Match')).toBe('"abc"');
	});

	it('rejects malformed definitions payload', async () => {
		const fetch = vi.fn().mockResolvedValue({
			ok: true,
			status: 200,
			headers: new Headers(),
			json: async () => ({ notFlags: true }),
		});

		const client = new FlagshipClient({
			appId: 'app-1',
			accountId: 'acct-1',
			fetch,
		});

		await expect(client.fetchDefinitions()).rejects.toMatchObject({ code: 'PARSE_ERROR' });
	});
});

describe('FlagshipServerProvider local evaluation', () => {
	const definitions = {
		flags: {
			bool_flag: {
				key: 'bool_flag',
				enabled: true,
				default_variation: 'off',
				variations: { on: true, off: false },
				rules: [{ conditions: [{ attribute: 'plan', operator: 'equals', value: 'pro' }], serve_variation: 'on' }],
			},
			string_flag: {
				key: 'string_flag',
				enabled: true,
				default_variation: 'a',
				variations: { a: 'hello', b: 'world' },
				rules: [],
			},
			disabled_flag: {
				key: 'disabled_flag',
				enabled: false,
				default_variation: 'off',
				variations: { on: true, off: false },
				rules: [],
			},
			bad_flag: {
				key: 'bad_flag',
				enabled: true,
				default_variation: 'missing',
				variations: { on: true },
				rules: [],
			},
		} satisfies Record<string, EvalFlag>,
	};

	function mockFetch(handlers: {
		definitions?: () => Promise<Response> | Response;
		onDefinitions?: (request: RequestInit & { url: string }) => void;
	}) {
		return vi.fn(async (url: string | URL | Request, init?: RequestInit) => {
			const href = String(url);
			if (href.includes('/definitions')) {
				handlers.onDefinitions?.({ ...init, url: href });
				if (handlers.definitions) {
					return handlers.definitions();
				}
				return {
					ok: true,
					status: 200,
					headers: new Headers({ etag: '"v1"' }),
					json: async () => definitions,
				};
			}
			throw new Error(`unexpected fetch: ${href}`);
		});
	}

	beforeEach(() => {
		vi.useRealTimers();
	});

	afterEach(() => {
		vi.useRealTimers();
		vi.restoreAllMocks();
	});

	describe('constructor', () => {
		it('throws when localEvaluation lacks accountId', () => {
			expect(
				() =>
					new FlagshipServerProvider({
						endpoint: 'https://api.example.com/v1/a/apps/b/evaluate',
						localEvaluation: true,
					}),
			).toThrow(/accountId/);
		});

		it('throws when localEvaluation + cacheTtl', () => {
			expect(
				() =>
					new FlagshipServerProvider({
						appId: 'app-1',
						accountId: 'acct-1',
						localEvaluation: true,
						cacheTtl: 1000,
					}),
			).toThrow(/cacheTtl/);
		});

		it('throws when localEvaluation + binding', () => {
			expect(
				() =>
					new FlagshipServerProvider({
						binding: {} as never,
						localEvaluation: true,
					}),
			).toThrow(/binding/);
		});

		it.each([0, -1, Number.NaN, Infinity])('throws on invalid refreshInterval %s', (refreshInterval) => {
			expect(() => new FlagshipServerProvider({ appId: 'a', accountId: 'b', localEvaluation: true, refreshInterval })).toThrow(
				/refreshInterval/,
			);
		});

		it('throws when endpoint cannot derive definitions URL', () => {
			expect(
				() =>
					new FlagshipServerProvider({
						endpoint: 'https://api.example.com/flags',
						accountId: 'acct-1',
						localEvaluation: true,
					}),
			).toThrow(/\/evaluate/);
		});
	});

	describe('initialize', () => {
		it('loads definitions on success', async () => {
			const fetch = mockFetch({});
			const provider = new FlagshipServerProvider({
				appId: 'app-1',
				accountId: 'acct-1',
				localEvaluation: true,
				fetch,
			});

			await provider.initialize();
			expect(fetch).toHaveBeenCalledOnce();

			const result = await provider.resolveBooleanEvaluation('bool_flag', false, { plan: 'pro' }, noopLogger);
			expect(result).toMatchObject({ value: true, reason: 'TARGETING_MATCH', variant: 'on' });
		});

		it('does not send If-None-Match on the next refresh when the response had no ETag', async () => {
			vi.useFakeTimers();
			const etags: Array<string | null> = [];
			const fetch = mockFetch({
				definitions: () => ({ ok: true, status: 200, headers: new Headers(), json: async () => definitions }) as Response,
				onDefinitions: (req) => etags.push(new Headers(req.headers).get('If-None-Match')),
			});
			const provider = new FlagshipServerProvider({ appId: 'a', accountId: 'b', localEvaluation: true, fetch, refreshInterval: 10 });
			await provider.initialize();
			await vi.advanceTimersByTimeAsync(10);
			await provider.resolveBooleanEvaluation('bool_flag', false, {}, noopLogger);
			await vi.advanceTimersByTimeAsync(0);
			expect(etags).toEqual([null, null]);
		});

		it('throws on failure', async () => {
			const fetch = mockFetch({
				definitions: () =>
					Promise.resolve({
						ok: false,
						status: 500,
						statusText: 'err',
						headers: new Headers(),
					} as Response),
			});
			const provider = new FlagshipServerProvider({
				appId: 'app-1',
				accountId: 'acct-1',
				localEvaluation: true,
				fetch,
				retries: 0,
			});

			await expect(provider.initialize()).rejects.toBeTruthy();
		});
	});

	describe('evaluation', () => {
		async function readyProvider(fetchImpl = mockFetch({})) {
			const provider = new FlagshipServerProvider({
				appId: 'app-1',
				accountId: 'acct-1',
				localEvaluation: true,
				fetch: fetchImpl,
				refreshInterval: 30_000,
			});
			await provider.initialize();
			return provider;
		}

		it('returns FLAG_NOT_FOUND for unknown keys', async () => {
			const provider = await readyProvider();
			const result = await provider.resolveBooleanEvaluation('nope', false, {}, noopLogger);
			expect(result.errorCode).toBe(ErrorCode.FLAG_NOT_FOUND);
		});

		it('returns PARSE_ERROR for missing variation', async () => {
			const provider = await readyProvider();
			const result = await provider.resolveBooleanEvaluation('bad_flag', false, {}, noopLogger);
			expect(result.errorCode).toBe(ErrorCode.PARSE_ERROR);
		});

		it('returns PARSE_ERROR for malformed flag entries', async () => {
			const malformed = {
				flags: { broken: { key: 'broken', enabled: true, default_variation: 'a' }, ok: definitions.flags.string_flag },
			};
			const provider = await readyProvider(
				mockFetch({ definitions: () => ({ ok: true, status: 200, headers: new Headers(), json: async () => malformed }) as Response }),
			);
			const result = await provider.resolveBooleanEvaluation('broken', false, {}, noopLogger);
			expect(result.errorCode).toBe(ErrorCode.PARSE_ERROR);
			// A malformed flag doesn't poison the others.
			const ok = await provider.resolveStringEvaluation('ok', 'x', {}, noopLogger);
			expect(ok.value).toBe('hello');
		});

		it.each(['constructor', '__proto__', 'toString', 'hasOwnProperty'])('returns FLAG_NOT_FOUND for prototype key %s', async (key) => {
			const provider = await readyProvider();
			const result = await provider.resolveBooleanEvaluation(key, false, {}, noopLogger);
			expect(result.errorCode).toBe(ErrorCode.FLAG_NOT_FOUND);
		});

		it('returns DISABLED default', async () => {
			const provider = await readyProvider();
			const result = await provider.resolveBooleanEvaluation('disabled_flag', true, {}, noopLogger);
			expect(result).toMatchObject({ value: true, reason: 'DISABLED' });
		});

		it('returns TYPE_MISMATCH', async () => {
			const provider = await readyProvider();
			const result = await provider.resolveBooleanEvaluation('string_flag', false, {}, noopLogger);
			expect(result.errorCode).toBe(ErrorCode.TYPE_MISMATCH);
		});

		it('returns STATIC for rule-less flags', async () => {
			const provider = await readyProvider();
			const result = await provider.resolveStringEvaluation('string_flag', 'x', {}, noopLogger);
			expect(result).toMatchObject({ value: 'hello', reason: 'STATIC', variant: 'a' });
		});

		it('returns PROVIDER_NOT_READY before initialize', async () => {
			const provider = new FlagshipServerProvider({
				appId: 'app-1',
				accountId: 'acct-1',
				localEvaluation: true,
				fetch: mockFetch({}),
			});
			const result = await provider.resolveBooleanEvaluation('bool_flag', false, {}, noopLogger);
			expect(result.errorCode).toBe(ErrorCode.PROVIDER_NOT_READY);
		});
	});

	describe('refresh', () => {
		it('sends If-None-Match and keeps snapshot on 304', async () => {
			let calls = 0;
			const etags: Array<string | null> = [];
			const fetch = mockFetch({
				definitions: () => {
					calls += 1;
					if (calls === 1) {
						return {
							ok: true,
							status: 200,
							headers: new Headers({ etag: '"v1"' }),
							json: async () => definitions,
						} as Response;
					}
					return {
						ok: false,
						status: 304,
						statusText: 'Not Modified',
						headers: new Headers({ etag: '"v1"' }),
					} as Response;
				},
				onDefinitions: (req) => {
					etags.push(new Headers(req.headers).get('If-None-Match'));
				},
			});

			vi.useFakeTimers();
			const provider = new FlagshipServerProvider({
				appId: 'app-1',
				accountId: 'acct-1',
				localEvaluation: true,
				fetch,
				refreshInterval: 1000,
			});
			await provider.initialize();
			expect(etags[0]).toBeNull();

			await vi.advanceTimersByTimeAsync(1000);
			const p = provider.resolveBooleanEvaluation('bool_flag', false, { plan: 'pro' }, noopLogger);
			await p;
			// allow background refresh to settle
			await vi.advanceTimersByTimeAsync(0);
			await Promise.resolve();
			await Promise.resolve();

			expect(calls).toBeGreaterThanOrEqual(2);
			expect(etags[1]).toBe('"v1"');

			const result = await provider.resolveBooleanEvaluation('bool_flag', false, { plan: 'pro' }, noopLogger);
			expect(result.value).toBe(true);
		});

		it('swaps snapshot on 200 refresh', async () => {
			let calls = 0;
			const fetch = mockFetch({
				definitions: () => {
					calls += 1;
					if (calls === 1) {
						return {
							ok: true,
							status: 200,
							headers: new Headers({ etag: '"v1"' }),
							json: async () => definitions,
						} as Response;
					}
					return {
						ok: true,
						status: 200,
						headers: new Headers({ etag: '"v2"' }),
						json: async () => ({
							flags: {
								bool_flag: {
									key: 'bool_flag',
									enabled: true,
									default_variation: 'off',
									variations: { on: true, off: false },
									rules: [{ conditions: [{ attribute: 'plan', operator: 'equals', value: 'enterprise' }], serve_variation: 'on' }],
								},
							},
						}),
					} as Response;
				},
			});

			vi.useFakeTimers();
			const provider = new FlagshipServerProvider({
				appId: 'app-1',
				accountId: 'acct-1',
				localEvaluation: true,
				fetch,
				refreshInterval: 1000,
			});
			await provider.initialize();

			await vi.advanceTimersByTimeAsync(1000);
			await provider.resolveBooleanEvaluation('bool_flag', false, { plan: 'pro' }, noopLogger);
			await Promise.resolve();
			await Promise.resolve();
			await Promise.resolve();

			const after = await provider.resolveBooleanEvaluation('bool_flag', false, { plan: 'pro' }, noopLogger);
			// rule now requires enterprise — pro no longer matches
			expect(after).toMatchObject({ value: false, reason: 'DEFAULT' });
		});

		it('keeps old snapshot when refresh fails', async () => {
			let calls = 0;
			const fetch = mockFetch({
				definitions: () => {
					calls += 1;
					if (calls === 1) {
						return {
							ok: true,
							status: 200,
							headers: new Headers({ etag: '"v1"' }),
							json: async () => definitions,
						} as Response;
					}
					return {
						ok: false,
						status: 500,
						statusText: 'boom',
						headers: new Headers(),
					} as Response;
				},
			});

			vi.useFakeTimers();
			const provider = new FlagshipServerProvider({
				appId: 'app-1',
				accountId: 'acct-1',
				localEvaluation: true,
				fetch,
				refreshInterval: 1000,
				retries: 0,
			});
			await provider.initialize();

			await vi.advanceTimersByTimeAsync(1000);
			await provider.resolveBooleanEvaluation('bool_flag', false, { plan: 'pro' }, noopLogger);
			await Promise.resolve();
			await Promise.resolve();
			await Promise.resolve();

			const result = await provider.resolveBooleanEvaluation('bool_flag', false, { plan: 'pro' }, noopLogger);
			expect(result.value).toBe(true);
		});

		it('does not start concurrent refreshes', async () => {
			let inFlight = 0;
			let maxInFlight = 0;
			let calls = 0;
			let releaseRefresh!: () => void;
			const refreshGate = new Promise<void>((resolve) => {
				releaseRefresh = resolve;
			});

			const fetch = mockFetch({
				definitions: async () => {
					calls += 1;
					if (calls === 1) {
						return {
							ok: true,
							status: 200,
							headers: new Headers({ etag: '"v1"' }),
							json: async () => definitions,
						} as Response;
					}
					inFlight += 1;
					maxInFlight = Math.max(maxInFlight, inFlight);
					await refreshGate;
					inFlight -= 1;
					return {
						ok: true,
						status: 200,
						headers: new Headers({ etag: `"v${calls}"` }),
						json: async () => definitions,
					} as Response;
				},
			});

			vi.useFakeTimers();
			const provider = new FlagshipServerProvider({
				appId: 'app-1',
				accountId: 'acct-1',
				localEvaluation: true,
				fetch,
				refreshInterval: 10,
			});
			await provider.initialize();

			await vi.advanceTimersByTimeAsync(10);
			const a = provider.resolveBooleanEvaluation('bool_flag', false, {}, noopLogger);
			const b = provider.resolveBooleanEvaluation('bool_flag', false, {}, noopLogger);
			const c = provider.resolveBooleanEvaluation('bool_flag', false, {}, noopLogger);
			await Promise.all([a, b, c]);
			// Refresh should be in flight exactly once while gated.
			expect(maxInFlight).toBe(1);
			expect(calls).toBe(2);
			releaseRefresh();
			await Promise.resolve();
			await Promise.resolve();
		});
	});

	describe('onClose', () => {
		it('drops the snapshot', async () => {
			const provider = new FlagshipServerProvider({
				appId: 'app-1',
				accountId: 'acct-1',
				localEvaluation: true,
				fetch: mockFetch({}),
			});
			await provider.initialize();
			await provider.onClose();

			const result = await provider.resolveBooleanEvaluation('bool_flag', false, { plan: 'pro' }, noopLogger);
			expect(result.errorCode).toBe(ErrorCode.PROVIDER_NOT_READY);
		});

		it('can be re-initialized after close', async () => {
			const provider = new FlagshipServerProvider({
				appId: 'app-1',
				accountId: 'acct-1',
				localEvaluation: true,
				fetch: mockFetch({}),
			});
			await provider.initialize();
			await provider.onClose();
			await provider.initialize();

			const result = await provider.resolveBooleanEvaluation('bool_flag', false, { plan: 'pro' }, noopLogger);
			expect(result.value).toBe(true);
		});

		it('ignores in-flight refresh after close', async () => {
			let resolveFetch!: (value: Response) => void;
			let calls = 0;
			const fetch = mockFetch({
				definitions: () => {
					calls += 1;
					if (calls === 1) {
						return {
							ok: true,
							status: 200,
							headers: new Headers({ etag: '"v1"' }),
							json: async () => definitions,
						} as Response;
					}
					return new Promise<Response>((resolve) => {
						resolveFetch = resolve;
					});
				},
			});

			vi.useFakeTimers();
			const provider = new FlagshipServerProvider({
				appId: 'app-1',
				accountId: 'acct-1',
				localEvaluation: true,
				fetch,
				refreshInterval: 10,
			});
			await provider.initialize();

			await vi.advanceTimersByTimeAsync(10);
			void provider.resolveBooleanEvaluation('bool_flag', false, {}, noopLogger);
			await Promise.resolve();

			await provider.onClose();
			resolveFetch({
				ok: true,
				status: 200,
				headers: new Headers({ etag: '"v2"' }),
				json: async () => ({
					flags: {
						bool_flag: {
							key: 'bool_flag',
							enabled: true,
							default_variation: 'off',
							variations: { on: true, off: false },
							rules: [],
						},
					},
				}),
			} as Response);
			await Promise.resolve();
			await Promise.resolve();

			const result = await provider.resolveBooleanEvaluation('bool_flag', false, {}, noopLogger);
			expect(result.errorCode).toBe(ErrorCode.PROVIDER_NOT_READY);
		});

		it('ignores stale in-flight refresh after close + re-initialize', async () => {
			// Regression: a boolean `closed` flag is reset by initialize(), so a
			// refresh that started before onClose can still write after re-init
			// and silently overwrite the fresh snapshot. An epoch/generation
			// guard is required.
			const staleDefinitions = {
				flags: {
					bool_flag: {
						key: 'bool_flag',
						enabled: true,
						default_variation: 'off',
						variations: { on: true, off: false },
						rules: [],
					},
				},
			};
			const freshDefinitions = {
				flags: {
					bool_flag: {
						key: 'bool_flag',
						enabled: true,
						default_variation: 'on',
						variations: { on: true, off: false },
						rules: [],
					},
				},
			};

			let resolveStale!: (value: Response) => void;
			let calls = 0;
			const fetch = mockFetch({
				definitions: () => {
					calls += 1;
					if (calls === 1) {
						// First initialize — baseline snapshot (default off).
						return {
							ok: true,
							status: 200,
							headers: new Headers({ etag: '"v1"' }),
							json: async () => staleDefinitions,
						} as Response;
					}
					if (calls === 2) {
						// Background refresh started before close — held open.
						return new Promise<Response>((resolve) => {
							resolveStale = resolve;
						});
					}
					// Re-initialize after close — fresh snapshot (default on).
					return {
						ok: true,
						status: 200,
						headers: new Headers({ etag: '"v2"' }),
						json: async () => freshDefinitions,
					} as Response;
				},
			});

			vi.useFakeTimers();
			const provider = new FlagshipServerProvider({
				appId: 'app-1',
				accountId: 'acct-1',
				localEvaluation: true,
				fetch,
				refreshInterval: 10,
			});
			await provider.initialize();

			await vi.advanceTimersByTimeAsync(10);
			await provider.resolveBooleanEvaluation('bool_flag', false, {}, noopLogger);
			await Promise.resolve();

			await provider.onClose();
			await provider.initialize();

			const before = await provider.resolveBooleanEvaluation('bool_flag', false, {}, noopLogger);
			expect(before).toMatchObject({ value: true, reason: 'STATIC', variant: 'on' });

			// Stale refresh from the previous session finally resolves with the
			// old definitions. It must not overwrite the fresh snapshot.
			resolveStale({
				ok: true,
				status: 200,
				headers: new Headers({ etag: '"stale"' }),
				json: async () => staleDefinitions,
			} as Response);
			await Promise.resolve();
			await Promise.resolve();

			const after = await provider.resolveBooleanEvaluation('bool_flag', false, {}, noopLogger);
			expect(after).toMatchObject({ value: true, reason: 'STATIC', variant: 'on' });
		});
	});
});
