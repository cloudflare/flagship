import type { Hook, HookContext, EvaluationDetails, FlagValue, HookHints, BeforeHookContext, ErrorCode } from '@openfeature/server-sdk';
import type { FlagshipAccessMode, FlagshipChangeDetectionStatus } from '../types.js';

/**
 * Telemetry event data
 */
export interface TelemetryEvent {
	type: 'evaluation' | 'error';
	flagKey: string;
	timestamp: number;
	duration?: number;
	value?: unknown;
	reason?: string;
	variant?: string;
	/** The OpenFeature ErrorCode, if evaluation produced an error. */
	errorCode?: ErrorCode;
	errorMessage?: string;
	context?: Record<string, unknown>;
	/**
	 * Caller-supplied hints forwarded from `EvaluationOptions.hookHints`.
	 * Use this to attach trace IDs, request IDs, or any other metadata
	 * that the application author wants to associate with the evaluation.
	 */
	hints?: Readonly<Record<string, unknown>>;
	/**
	 * Which endpoint the provider evaluates against. Set when the hook was
	 * created with a `provider`.
	 */
	access?: FlagshipAccessMode;
	/**
	 * How the provider was learning about configuration changes at the time of
	 * the evaluation: `'stream'`, `'polling'` or `'none'`. Set when the hook was
	 * created with a `provider`. Graph it to see how often clients run without a stream.
	 */
	changeDetectionMode?: FlagshipChangeDetectionStatus['mode'];
}

/** Options for `TelemetryHook`. */
export interface TelemetryHookOptions {
	/**
	 * The Flagship provider whose `changeDetection` state is recorded on every
	 * event as `access` and `changeDetectionMode`.
	 */
	provider?: { readonly changeDetection: FlagshipChangeDetectionStatus };
}

/**
 * Telemetry hook for tracking flag evaluations
 *
 * @example
 * ```typescript
 * import { OpenFeature } from '@openfeature/server-sdk';
 * import { FlagshipServerProvider, TelemetryHook } from '@cloudflare/flagship/server';
 *
 * const telemetryHook = new TelemetryHook((event) => {
 *   // Send to your analytics service
 *   analytics.track('flag_evaluated', event);
 * });
 *
 * OpenFeature.addHooks(telemetryHook);
 * ```
 *
 * @example Recording the provider's access and change detection mode
 * ```typescript
 * const provider = new FlagshipServerProvider({ appId, accountId, authToken });
 * OpenFeature.addHooks(new TelemetryHook(onEvent, { provider }));
 * ```
 */
export class TelemetryHook implements Hook {
	// Maps each evaluation's unique key to its start timestamp.
	// Keyed by a string stored in `contextKeys` to link the hookContext to its entry.
	private startTimes: Map<string, number> = new Map();

	// WeakMap<object> avoids the `as HookContext` cast: OpenFeature passes the same
	// object reference to all hook stages, so the lookup is always correct at runtime.
	private contextKeys: WeakMap<object, string> = new WeakMap();
	private hints: WeakMap<object, HookHints> = new WeakMap();

	private readonly onEvent: (event: TelemetryEvent) => void;

	private readonly provider: TelemetryHookOptions['provider'];

	constructor(onEvent: (event: TelemetryEvent) => void, options: TelemetryHookOptions = {}) {
		this.onEvent = onEvent;
		this.provider = options.provider;
	}

	private detection(): Pick<TelemetryEvent, 'access' | 'changeDetectionMode'> {
		const status = this.provider?.changeDetection;
		return status ? { access: status.access, changeDetectionMode: status.mode } : {};
	}

	before(hookContext: BeforeHookContext, hookHints?: HookHints): void {
		const now = Date.now();
		const key = `${hookContext.flagKey}-${now}-${Math.random()}`;
		this.startTimes.set(key, now);
		this.contextKeys.set(hookContext, key);
		// Store hints alongside the key so they can be forwarded in after/error.
		if (hookHints !== undefined) {
			this.hints.set(hookContext, hookHints);
		}
	}

	after(hookContext: Readonly<HookContext>, evaluationDetails: EvaluationDetails<FlagValue>, _hookHints?: HookHints): void {
		const telemetryKey = this.contextKeys.get(hookContext);
		const startTime = telemetryKey ? this.startTimes.get(telemetryKey) : undefined;
		const duration = startTime !== undefined ? Date.now() - startTime : undefined;

		if (telemetryKey !== undefined) {
			this.startTimes.delete(telemetryKey);
			this.contextKeys.delete(hookContext);
		}

		this.onEvent({
			type: 'evaluation',
			flagKey: hookContext.flagKey,
			timestamp: Date.now(),
			duration,
			value: evaluationDetails.value,
			reason: evaluationDetails.reason,
			variant: evaluationDetails.variant,
			errorCode: evaluationDetails.errorCode,
			context: hookContext.context,
			hints: this.hints.get(hookContext),
			...this.detection(),
		});
	}

	error(hookContext: Readonly<HookContext>, error: unknown, _hookHints?: HookHints): void {
		const telemetryKey = this.contextKeys.get(hookContext);
		const startTime = telemetryKey ? this.startTimes.get(telemetryKey) : undefined;
		const duration = startTime !== undefined ? Date.now() - startTime : undefined;

		if (telemetryKey !== undefined) {
			this.startTimes.delete(telemetryKey);
			this.contextKeys.delete(hookContext);
		}

		const errorMessage = error instanceof Error ? error.message : String(error);
		this.onEvent({
			type: 'error',
			flagKey: hookContext.flagKey,
			timestamp: Date.now(),
			duration,
			errorMessage,
			context: hookContext.context,
			hints: this.hints.get(hookContext),
			...this.detection(),
		});
	}

	finally(hookContext: Readonly<HookContext>, _evaluationDetails: EvaluationDetails<FlagValue>, _hookHints?: HookHints): void {
		const telemetryKey = this.contextKeys.get(hookContext);
		if (telemetryKey !== undefined) {
			this.startTimes.delete(telemetryKey);
			this.contextKeys.delete(hookContext);
		}
		this.hints.delete(hookContext);
	}
}
