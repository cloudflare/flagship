import type { Provider, ResolutionDetails, EvaluationContext, JsonValue, ProviderMetadata, Logger } from '@openfeature/web-sdk';
import { ErrorCode, OpenFeatureEventEmitter, ProviderEvents, ProviderFatalError, ProviderStatus } from '@openfeature/web-sdk';
import {
	clampTimerDelay,
	DEFAULT_FALLBACK_POLL_INTERVAL_MS,
	DEFAULT_PUBLIC_POLL_INTERVAL_MS,
	formatSeconds,
	hasCustomHeaders,
	PUBLIC_FLAG_NOT_FOUND_MESSAGE,
	resolveAccessMode,
	resolvePollInterval,
	toPublicOptions,
	withJitter,
	withRetryAfterJitter,
} from './access.js';
import { FlagshipClient, httpStatus, isAuthFailure, retryAfterMs } from './client.js';
import type { BulkFetchOptions } from './client.js';
import { toFlagMetadata } from './metadata.js';
import { hasUsableStream, settlesChange, SseManager } from './sse-manager.js';
import type { PendingChange, RefetchOutcome } from './sse-manager.js';
import { FlagshipError, FlagshipErrorCode } from './types.js';
import type {
	FlagshipAccessMode,
	FlagshipBulkEvaluationResponse,
	FlagshipChangeDetectionStatus,
	FlagshipClientProviderOptions,
	CachedFlag,
} from './types.js';

const ERROR_CODES = new Set<string>(Object.values(ErrorCode));
/** The OFREP static-context provider guideline's default request timeout. */
const DEFAULT_TIMEOUT_MS = 10_000;
/** Seconds a hidden page keeps polling, matching the default for event streams. */
const DEFAULT_INACTIVITY_SECONDS = 120;
/** Upper bound of the backoff between polls that keep failing. */
const MAX_POLL_BACKOFF_MS = 300_000;
/** Without public flags the provider polls at this multiple of its interval, and no faster than the minimum. */
const NO_PUBLIC_FLAGS_INTERVAL_FACTOR = 5;
const NO_PUBLIC_FLAGS_MIN_INTERVAL_MS = 120_000;
const NO_PUBLIC_FLAGS_MESSAGE =
	"This app has no public flags, or doesn't exist. Mark a flag public, check accountId and appId, or pass authToken to evaluate private flags.";
const NO_PUBLIC_FLAGS_REMAIN_MESSAGE = 'No public flags remain';
const RATE_LIMIT_BLOCK_MESSAGE = 'Flagship: bulk evaluation is rate limited until the Retry-After time';

type RefreshKind = 'discover' | 'hint' | 'revalidate';

/**
 * OpenFeature provider for Flagship (client-side / browser).
 *
 * Evaluates every flag for the current context in a single OFREP bulk request
 * during initialization and on every context change, storing results in an
 * in-memory cache. All `resolve*` methods are synchronous, as required by the
 * OpenFeature web SDK.
 *
 * A flag that is missing from the response returns `ErrorCode.FLAG_NOT_FOUND`
 * with the default value.
 *
 * @example
 * ```typescript
 * import { OpenFeature } from '@openfeature/web-sdk';
 * import { FlagshipClientProvider } from '@cloudflare/flagship/web';
 *
 * await OpenFeature.setProviderAndWait(
 *   new FlagshipClientProvider({
 *     appId: 'app-abc123',
 *     accountId: 'your-account-id',
 *     authToken: 'your-token',
 *   })
 * );
 *
 * await OpenFeature.setContext({ targetingKey: 'user-123', plan: 'premium' });
 *
 * const client = OpenFeature.getClient();
 * const darkMode = client.getBooleanValue('dark-mode', false);
 * ```
 */
export class FlagshipClientProvider implements Provider {
	readonly metadata: ProviderMetadata;
	readonly runsOn = 'client' as const;
	readonly events = new OpenFeatureEventEmitter();

	private cache: Map<string, CachedFlag> = new Map();
	private client: FlagshipClient;
	private readonly logging: boolean;
	private readonly access: FlagshipAccessMode;
	private readonly detection: 'sse' | 'polling' | 'none';
	private readonly streamFallback: 'polling' | 'none';
	/** Interval for `changeDetection: 'polling'`; `undefined` when unset. */
	private readonly pollInterval?: number;
	private readonly fallbackPollInterval: number;
	/** The option that fixed the request URL in proxied access, for log messages. */
	private readonly urlSource: string;
	private readonly EventSourceImpl?: typeof EventSource;
	private readonly inactivityDelaySec?: number;
	private timer?: ReturnType<typeof setTimeout>;
	private hiddenTimer?: ReturnType<typeof setTimeout>;
	private sse?: SseManager;
	private visibility?: () => void;
	private currentStatus: ProviderStatus = ProviderStatus.NOT_READY;
	/** `metadata.version` of the applied bulk response. */
	private configurationVersion?: string;
	private context: EvaluationContext = {};
	/** HTTP `ETag` of the cached bulk response, for `If-None-Match`. It validates one context's results, not the configuration. */
	private responseEtag?: string;
	/** No bulk request is sent before this time, per the server's `Retry-After`. */
	private blockedUntil = 0;
	private revalidating?: Promise<RefetchOutcome>;
	private epoch = 0;
	private detectionStatus: FlagshipChangeDetectionStatus;
	/** Why there is no working event stream. Set only in `'sse'` mode with credentials or a proxy. */
	private streamDownReason?: string;
	/** Consecutive failed refreshes, for the polling backoff. */
	private pollFailures = 0;
	/** Public access only: the app has no public flags, so polls are spaced out until one appears. */
	private noPublicFlags = false;
	/** Public access only: the server rejected the context, so nothing is sent until it changes. */
	private contextRejected = false;
	/** True once a hidden page has outlasted the inactivity delay; polling waits for the page to return. */
	private paused = false;
	/**
	 * A load or a poll failed and nothing else would repeat it, so the provider polls until a
	 * refresh succeeds, even while it would otherwise not poll.
	 */
	private retrying = false;
	/** Order in which bulk requests were sent, and the newest one whose response was applied. */
	private requestSeq = 0;
	private appliedSeq = 0;

	constructor(options: FlagshipClientProviderOptions) {
		this.metadata = { name: 'Flagship Client Provider' };
		this.logging = options.logging ?? false;
		this.access = resolveAccessMode(options);
		this.urlSource = options.ofrepBaseUrl !== undefined ? 'ofrepBaseUrl' : options.endpoint ? 'endpoint' : 'the custom fetch';
		const merged = resolveOfrepOptions(options);
		const absolute = resolveRelativeEndpoint(merged);
		const resolved = this.access === 'public' ? toPublicOptions(absolute) : absolute;
		this.client = new FlagshipClient({ ...resolved, timeout: options.timeout ?? DEFAULT_TIMEOUT_MS });
		this.detection = options.changeDetection ?? 'sse';
		this.pollInterval = this.interval('pollInterval', options.pollInterval);
		const fallbackPollInterval = this.interval('fallbackPollInterval', options.fallbackPollInterval) ?? this.pollInterval;
		// Polling is opt-in: setting an interval asks for it, unless `streamFallback` says otherwise.
		this.streamFallback = options.streamFallback ?? (fallbackPollInterval === undefined ? 'none' : 'polling');
		this.fallbackPollInterval =
			fallbackPollInterval ?? (this.access === 'public' ? DEFAULT_PUBLIC_POLL_INTERVAL_MS : DEFAULT_FALLBACK_POLL_INTERVAL_MS);
		this.EventSourceImpl = options.eventSource ?? globalThis.EventSource;
		this.inactivityDelaySec = options.inactivityDelaySec;
		this.detectionStatus = this.initialDetectionStatus();

		if (this.pollInterval !== undefined && this.detection === 'none') {
			this.log('debug', "pollInterval is ignored with changeDetection: 'none'");
		}
		if (this.access === 'public') {
			const interval = this.pollingInterval();
			const changes =
				interval === undefined
					? 'not checking for changes in the background'
					: `polling for changes every ${formatSeconds(interval)} instead of streaming`;
			this.log(
				'info',
				options.public
					? `Evaluating public flags only, and ${changes}.`
					: `No credentials configured: evaluating public flags only, and ${changes}. Pass authToken to evaluate every flag and stream changes.`,
			);
			if (hasCustomHeaders(options)) {
				this.log('debug', 'Configured request headers are not sent to the public endpoint');
			}
		}
	}

	get status(): ProviderStatus {
		return this.currentStatus;
	}

	/**
	 * How this provider currently learns about configuration changes, and which
	 * endpoint it evaluates against. `fallback` is true while polling stands in
	 * for an event stream.
	 *
	 * @example
	 * const { access, mode, fallback } = provider.changeDetection;
	 * // { access: 'authenticated', mode: 'stream', fallback: false, since: Date }
	 */
	get changeDetection(): FlagshipChangeDetectionStatus {
		return { ...this.detectionStatus, since: new Date(this.detectionStatus.since) };
	}

	async initialize(context: EvaluationContext = {}): Promise<void> {
		this.installVisibility();
		this.observeHiddenPage();
		if (await this.load(context, 'initialization')) {
			this.events.emit(ProviderEvents.Ready);
		}
	}

	async onClose(): Promise<void> {
		this.epoch += 1;
		clearTimeout(this.timer);
		clearTimeout(this.hiddenTimer);
		this.hiddenTimer = undefined;
		this.sse?.disconnect();
		this.sse = undefined;
		if (this.visibility && typeof document !== 'undefined') {
			document.removeEventListener('visibilitychange', this.visibility);
		}
		this.visibility = undefined;
		this.cache.clear();
		this.configurationVersion = undefined;
		this.responseEtag = undefined;
		this.revalidating = undefined;
		this.streamDownReason = undefined;
		this.pollFailures = 0;
		this.noPublicFlags = false;
		this.contextRejected = false;
		this.paused = false;
		this.retrying = false;
		this.currentStatus = ProviderStatus.NOT_READY;
		const initial = this.initialDetectionStatus();
		this.setDetectionStatus(initial.mode, initial.fallback, initial.reason);
	}

	/**
	 * Invalidates the entire cache and re-evaluates every flag for the new
	 * context. Returning a Promise causes the SDK to automatically emit
	 * `ProviderEvents.Reconciling` while this method executes.
	 */
	async onContextChange(_oldContext: EvaluationContext, newContext: EvaluationContext = {}): Promise<void> {
		this.cache.clear();
		await this.load(newContext, 'context change');
	}

	resolveBooleanEvaluation(
		flagKey: string,
		defaultValue: boolean,
		_context: EvaluationContext,
		logger: Logger,
	): ResolutionDetails<boolean> {
		return this.resolveFromCache(flagKey, defaultValue, 'boolean', logger);
	}

	resolveStringEvaluation(flagKey: string, defaultValue: string, _context: EvaluationContext, logger: Logger): ResolutionDetails<string> {
		return this.resolveFromCache(flagKey, defaultValue, 'string', logger);
	}

	resolveNumberEvaluation(flagKey: string, defaultValue: number, _context: EvaluationContext, logger: Logger): ResolutionDetails<number> {
		return this.resolveFromCache(flagKey, defaultValue, 'number', logger);
	}

	resolveObjectEvaluation<T extends JsonValue>(
		flagKey: string,
		defaultValue: T,
		_context: EvaluationContext,
		logger: Logger,
	): ResolutionDetails<T> {
		return this.resolveFromCache(flagKey, defaultValue, 'object', logger);
	}

	/**
	 * Evaluates every flag for a new context. The request is unconditional so a
	 * previous context's `ETag` can never validate another context's results.
	 * Resolves to false when `onClose()` or a newer load superseded this one.
	 *
	 * In public access a failure is never fatal: the provider keeps polling so
	 * that a flag made public later, or public evaluation being re-enabled, is
	 * picked up without a reload. Only a rejected context stops it, until the
	 * context changes.
	 *
	 * With credentials or a proxy a `401` or `403` is fatal. Any other failure
	 * reports `ERROR` and is retried at the polling interval, with backoff, by a
	 * provider that polls or falls back to polling; the first success makes it
	 * `READY` and connects the advertised streams.
	 */
	private async load(context: EvaluationContext, phase: string): Promise<boolean> {
		const epoch = ++this.epoch;
		clearTimeout(this.timer);
		this.context = context;
		this.responseEtag = undefined;
		this.revalidating = undefined;
		this.pollFailures = 0;
		this.noPublicFlags = false;
		this.contextRejected = false;
		this.retrying = false;
		const seq = ++this.requestSeq;
		try {
			const response = await this.fetchAll('discover', phase);
			if (epoch !== this.epoch) {
				return false;
			}
			if (response === 'not-modified') {
				throw new Error('Flagship: unexpected 304 for an unconditional bulk evaluation');
			}
			this.appliedSeq = seq;
			this.apply(response);
			this.currentStatus = ProviderStatus.READY;
			this.reconcileStreams(response, true);
			this.schedulePoll(epoch);
			return true;
		} catch (error) {
			if (epoch !== this.epoch) {
				throw error;
			}
			this.sse?.disconnect();
			if (this.access !== 'public') {
				if (error instanceof ProviderFatalError) {
					this.currentStatus = ProviderStatus.FATAL;
					this.setDetectionStatus('none', false, 'credentials rejected');
					throw error;
				}
				this.currentStatus = ProviderStatus.ERROR;
				this.loadFailed(error, epoch);
				throw error;
			}
			this.currentStatus = ProviderStatus.ERROR;
			const status = httpStatus(error);
			if (status === 400) {
				this.contextRejected = true;
				throw error;
			}
			if (status === 401) {
				this.noPublicFlags = true;
				this.schedulePoll(epoch);
				throw noPublicFlagsError(error);
			}
			this.countFailure(error);
			this.schedulePoll(epoch);
			throw error;
		}
	}

	/**
	 * Keeps change detection alive after a load failed for a reason that may pass. The
	 * streams are closed, so a provider that polls, or falls back to polling, retries
	 * until a refresh succeeds; one that waits for streams has nothing to wait for and
	 * reports that it detects nothing.
	 */
	private loadFailed(error: unknown, epoch: number): void {
		const retries = this.detection === 'polling' || (this.detection === 'sse' && this.streamFallback === 'polling');
		if (this.detection === 'sse' && this.streamDownReason === undefined) {
			this.setDetectionStatus(retries ? 'polling' : 'none', retries, 'evaluation failed');
		}
		if (!retries) {
			return;
		}
		this.retrying = true;
		this.countFailure(error);
		this.schedulePoll(epoch);
	}

	/**
	 * Connects to advertised event streams. A context change replaces streams whose
	 * URLs changed and closes them when none are advertised; other refreshes keep a
	 * healthy stream and connect only when none is open. A response without a usable
	 * stream, while none is open or being re-established, starts the stream fallback.
	 */
	private reconcileStreams(response: FlagshipBulkEvaluationResponse, contextChanged: boolean): void {
		if (this.detection !== 'sse' || this.access === 'public') {
			return;
		}
		if (!this.EventSourceImpl) {
			this.streamDown('no EventSource implementation');
			return;
		}
		const streams = response.eventStreams ?? [];
		if (!hasUsableStream(streams)) {
			if (contextChanged) {
				this.sse?.disconnect();
			}
			if (!this.sse?.active && !this.sse?.managing) {
				this.streamDown('no event stream advertised');
			}
			return;
		}
		if (this.sse?.active && (!contextChanged || this.sse.matches(streams))) {
			return;
		}
		this.sse ??= new SseManager(
			{
				configurationVersion: () => this.configurationVersion,
				onRefetch: (change, first) => this.applyRefresh('hint', change, first),
				// Both reasons need a fresh stream URL, which a 304 cannot carry, and
				// a resume after inactivity must refetch unconditionally.
				onReconnect: (reason, message) => {
					// While fallback polling keeps the cache current, a failed reconnect is not staleness.
					if (reason === 'error' && !this.fallbackPolling) {
						this.markStale(message);
					}
					return this.refresh('discover');
				},
				// A full or rate-limited stream endpoint will not recover by reconnecting at once;
				// any other failure may be a single drop, so wait for the second in a row.
				onDown: (failures, status) => {
					if (status === 429) {
						this.streamDown('stream capacity reached');
					} else if (failures >= 2) {
						this.streamDown('stream unavailable');
					}
				},
				onOpen: () => {
					this.streamUp();
					// The refetch that led here succeeded, so the cache is current as well.
					this.recover();
				},
			},
			this.EventSourceImpl,
			this.inactivityDelaySec,
		);
		if (this.sse.connect(streams) && this.streamDownReason === undefined) {
			this.setDetectionStatus('stream', false);
		}
	}

	/** True while polling stands in for an event stream that failed or was never advertised. */
	private get fallbackPolling(): boolean {
		return this.streamDownReason !== undefined && this.streamFallback === 'polling';
	}

	/** Records that there is no working stream and starts the fallback. Logs once per outage. */
	private streamDown(reason: string): void {
		if (this.streamDownReason !== undefined) {
			return;
		}
		this.streamDownReason = reason;
		const polling = this.streamFallback === 'polling';
		this.setDetectionStatus(polling ? 'polling' : 'none', polling, reason);
		const next = polling
			? `changes are polled every ${formatSeconds(this.fallbackPollInterval)}`
			: 'changes are not detected until one is advertised';
		if (this.access === 'proxied' && reason === 'no event stream advertised') {
			this.log(
				'warn',
				`The response from ${this.urlSource} advertised no event stream, so ${next}. ` +
					'If this is a proxy, forward the Flagship-Event-Stream and Origin headers and return the body unchanged.',
			);
		} else {
			this.log(
				'warn',
				`Real-time updates are unavailable (${reason}). ` +
					(polling ? `Polling every ${formatSeconds(this.fallbackPollInterval)} until they resume.` : 'Waiting for them to resume.'),
			);
		}
		if (polling) {
			this.schedulePoll(this.epoch);
		}
	}

	/** A stream opened: fallback polling stops. The polls kept every flag current, so nothing is refetched. */
	private streamUp(): void {
		if (this.streamDownReason !== undefined) {
			this.streamDownReason = undefined;
			clearTimeout(this.timer);
			this.log('info', 'Real-time updates resumed.');
		}
		this.setDetectionStatus('stream', false);
	}

	/**
	 * The interval the provider polls at right now, or `undefined` when it does not
	 * poll: change detection is off, a stream covers it, or the fallback is disabled.
	 */
	private pollingInterval(): number | undefined {
		if (this.detection === 'none') {
			return undefined;
		}
		if (this.detection === 'polling') {
			return this.pollInterval ?? this.fallbackPollInterval;
		}
		if (this.streamFallback === 'none') {
			return undefined;
		}
		// Without credentials no stream is possible, so the fallback is always active.
		return this.access === 'public' || this.streamDownReason !== undefined || this.retrying ? this.fallbackPollInterval : undefined;
	}

	/**
	 * Time until the next poll before jitter and `Retry-After`: the polling interval,
	 * doubling from it up to five minutes while polls fail, or the slow interval used
	 * while an app has no public flags. `undefined` when the provider does not poll.
	 */
	private pollDelay(): number | undefined {
		const interval = this.pollingInterval();
		if (interval === undefined) {
			return undefined;
		}
		if (this.noPublicFlags) {
			return Math.max(interval * NO_PUBLIC_FLAGS_INTERVAL_FACTOR, NO_PUBLIC_FLAGS_MIN_INTERVAL_MS);
		}
		if (this.pollFailures === 0) {
			return interval;
		}
		return Math.max(interval, Math.min(interval * 2 ** Math.min(this.pollFailures - 1, 16), MAX_POLL_BACKOFF_MS));
	}

	private schedulePoll(epoch: number): void {
		// A poll for a previous context must not cancel the current context's timer.
		if (epoch !== this.epoch) {
			return;
		}
		clearTimeout(this.timer);
		const delay = this.pollDelay();
		if (delay === undefined || this.paused || this.contextRejected || this.currentStatus === ProviderStatus.FATAL) {
			return;
		}
		const poll = async () => {
			if (epoch !== this.epoch) {
				return;
			}
			await this.refresh('revalidate');
			this.schedulePoll(epoch);
		};
		this.timer = setTimeout(() => {
			poll().catch((error: unknown) => this.log('warn', `Failed to poll for flag updates: ${String(error)}`));
		}, this.timerDelay(delay));
	}

	/**
	 * Jitter spreads clients out. A `Retry-After` is a floor the server asked for, so it is
	 * only ever spread upwards. The result is bounded to what a timer accepts.
	 */
	private timerDelay(delay: number): number {
		const blocked = this.blockedUntil - Date.now();
		return clampTimerDelay(Math.max(withJitter(delay), blocked > 0 ? withRetryAfterJitter(blocked) : 0));
	}

	/**
	 * Handles page visibility. A page hidden for longer than the inactivity delay
	 * stops polling; when it returns, the provider refetches unconditionally and
	 * resumes. A shorter absence only revalidates on return. An open or managed
	 * event stream covers change detection and handles its own resumption.
	 */
	private installVisibility(): void {
		if (this.visibility || this.detection === 'none' || typeof document === 'undefined') {
			return;
		}
		this.visibility = () => {
			if (document.visibilityState === 'hidden') {
				clearTimeout(this.hiddenTimer);
				this.hiddenTimer = setTimeout(
					() => {
						this.hiddenTimer = undefined;
						this.paused = true;
						clearTimeout(this.timer);
					},
					clampTimerDelay((this.inactivityDelaySec ?? DEFAULT_INACTIVITY_SECONDS) * 1000),
				);
				return;
			}
			if (document.visibilityState !== 'visible') {
				return;
			}
			clearTimeout(this.hiddenTimer);
			this.hiddenTimer = undefined;
			const resumed = this.paused;
			this.paused = false;
			if (this.currentStatus === ProviderStatus.NOT_READY || this.currentStatus === ProviderStatus.FATAL || this.contextRejected) {
				return;
			}
			if (resumed && this.pollingInterval() !== undefined) {
				const epoch = this.epoch;
				void this.refresh('discover').then(() => this.schedulePoll(epoch));
				return;
			}
			if (this.detection === 'sse' && this.sse?.managing) {
				return;
			}
			// Without credentials and with the fallback off, the provider makes no background requests.
			if (this.detection === 'sse' && this.access === 'public' && this.streamFallback === 'none') {
				return;
			}
			void this.refresh('revalidate');
		};
		document.addEventListener('visibilitychange', this.visibility);
	}

	/**
	 * A page can already be hidden when the provider initializes, for example a tab opened
	 * in the background. No `visibilitychange` event announces that, so the inactivity
	 * delay starts here.
	 */
	private observeHiddenPage(): void {
		if (this.visibility && document.visibilityState === 'hidden' && this.hiddenTimer === undefined && !this.paused) {
			this.visibility();
		}
	}

	private refresh(kind: 'discover' | 'revalidate'): Promise<RefetchOutcome> {
		if (kind !== 'revalidate') {
			return this.applyRefresh(kind);
		}
		// Coalesce overlapping poll and foreground refreshes.
		if (!this.revalidating) {
			const pending = this.applyRefresh(kind).finally(() => {
				if (this.revalidating === pending) {
					this.revalidating = undefined;
				}
			});
			this.revalidating = pending;
		}
		return this.revalidating;
	}

	/** Refreshes the cache and reports whether the response covers `change`, if one was given. */
	private async applyRefresh(kind: RefreshKind, change: PendingChange = {}, configurationEvent = false): Promise<RefetchOutcome> {
		if (this.currentStatus === ProviderStatus.FATAL || this.contextRejected) {
			return 'unanswered';
		}
		const epoch = this.epoch;
		const seq = ++this.requestSeq;
		try {
			const response = await this.fetchAll(kind, 'refresh', change);
			if (epoch !== this.epoch) {
				return 'unanswered';
			}
			this.pollFailures = 0;
			this.noPublicFlags = false;
			this.retrying = false;
			this.recover();
			if (response === 'not-modified') {
				return settlesChange(change, { metadata: { version: this.configurationVersion } });
			}
			if (seq < this.appliedSeq) {
				// A request sent after this one has already been applied, so these evaluations
				// may be older than the cache. Only the stream descriptors are still of use.
				this.reconcileStreams(response, false);
				if (configurationEvent) {
					this.events.emit(ProviderEvents.ConfigurationChanged);
				}
				return settlesChange(change, { metadata: { version: this.configurationVersion } });
			}
			this.appliedSeq = seq;
			const previous = this.cache;
			const previousVersion = this.configurationVersion;
			this.apply(response);
			const flagsChanged = changedKeys(previous, this.cache);
			const versionChanged = Boolean(response.metadata?.version && response.metadata.version !== previousVersion);
			this.reconcileStreams(response, false);
			// A poll reports only keys whose evaluation changed; a new version alone is not a change for this context.
			if (flagsChanged.length > 0 || (kind !== 'revalidate' && (configurationEvent || versionChanged))) {
				this.events.emit(ProviderEvents.ConfigurationChanged, flagsChanged.length > 0 ? { flagsChanged } : undefined);
			}
			return settlesChange(change, response);
		} catch (error) {
			// Once a later request was applied, this failure says nothing about the current state.
			if (epoch === this.epoch && seq > this.appliedSeq) {
				this.refreshFailed(error, kind);
			}
			return 'unanswered';
		}
	}

	/**
	 * Applies a failed background refresh. With credentials a `401` or `403` is fatal.
	 * Without them nothing is: a `401` means the app has no public flags left, so the
	 * cache is cleared, and a `400` means the context was rejected. Everything else
	 * keeps the cache and reports `PROVIDER_STALE` until a refresh succeeds.
	 */
	private refreshFailed(error: unknown, kind: RefreshKind): void {
		const message = error instanceof Error ? error.message : String(error);
		if (error instanceof ProviderFatalError) {
			this.fail(message);
			return;
		}
		const status = this.access === 'public' ? httpStatus(error) : undefined;
		if (status === 401) {
			const serving = this.currentStatus === ProviderStatus.READY || this.currentStatus === ProviderStatus.STALE;
			const announced = this.noPublicFlags;
			this.cache = new Map();
			this.responseEtag = undefined;
			this.configurationVersion = undefined;
			this.noPublicFlags = true;
			this.pollFailures = 0;
			this.currentStatus = ProviderStatus.ERROR;
			if (!announced) {
				this.events.emit(ProviderEvents.Error, { message: serving ? NO_PUBLIC_FLAGS_REMAIN_MESSAGE : NO_PUBLIC_FLAGS_MESSAGE });
			}
			return;
		}
		if (status === 400) {
			this.contextRejected = true;
			clearTimeout(this.timer);
			this.currentStatus = ProviderStatus.ERROR;
			this.events.emit(ProviderEvents.Error, { message, errorCode: ErrorCode.INVALID_CONTEXT });
			return;
		}
		this.countFailure(error);
		// Stream-driven refreshes are repeated by the stream manager. A poll is repeated only
		// while the provider polls, which a stream opening in the meantime ends.
		if (kind === 'revalidate') {
			this.retrying = true;
		}
		this.markStale(this.staleMessage(error, message));
	}

	/** Counts a failure towards the polling backoff, unless the server said when to retry. */
	private countFailure(error: unknown): void {
		const rateLimitBlock = error instanceof Error && error.message === RATE_LIMIT_BLOCK_MESSAGE;
		if (!rateLimitBlock && retryAfterMs(error) === undefined) {
			this.pollFailures += 1;
		}
	}

	/** Names rate limiting and a disabled public endpoint, with the time until the next attempt. */
	private staleMessage(error: unknown, message: string): string {
		const status = httpStatus(error);
		const retryAfter = retryAfterMs(error);
		if (status !== 429 && !(status === 503 && retryAfter !== undefined)) {
			return message;
		}
		// Only a polling provider retries on its own; the next poll waits for the longer of the two.
		const next = this.pollDelay();
		const retrying = next === undefined ? '' : `; retrying in ${Math.ceil(Math.max(retryAfter ?? 0, next) / 1000)} s`;
		if (status === 429) {
			return `Rate limited${retrying}`;
		}
		return `${this.access === 'public' ? 'Public evaluation is disabled for this app' : 'Service unavailable'}${retrying}`;
	}

	private apply(response: FlagshipBulkEvaluationResponse): void {
		this.cache = toCache(response);
		this.responseEtag = response.etag;
		this.configurationVersion = response.metadata?.version ?? this.configurationVersion;
	}

	private markStale(message: string): void {
		if (this.currentStatus !== ProviderStatus.READY) {
			return;
		}
		this.currentStatus = ProviderStatus.STALE;
		this.events.emit(ProviderEvents.Stale, { message });
	}

	/**
	 * Returns to `READY` after a successful refresh. That includes leaving `ERROR`, which
	 * a failed load or an app without public flags sets; only `FATAL` is final. While a
	 * stream is interrupted and nothing polls in its place, a refetch says nothing about
	 * later changes, so the provider stays `STALE` until a stream opens.
	 */
	private recover(): void {
		if (this.currentStatus === ProviderStatus.STALE && this.sse?.interrupted && !this.fallbackPolling) {
			return;
		}
		if (this.currentStatus !== ProviderStatus.STALE && this.currentStatus !== ProviderStatus.ERROR) {
			return;
		}
		this.currentStatus = ProviderStatus.READY;
		this.events.emit(ProviderEvents.Ready);
	}

	/** Stops background refreshes after the server rejects the credentials. */
	private fail(message: string): void {
		this.currentStatus = ProviderStatus.FATAL;
		this.retrying = false;
		clearTimeout(this.timer);
		this.sse?.disconnect();
		this.sse = undefined;
		this.setDetectionStatus('none', false, 'credentials rejected');
		this.events.emit(ProviderEvents.Error, { message, errorCode: ErrorCode.PROVIDER_FATAL });
	}

	/**
	 * Evaluates every flag for the current context. `discover` is unconditional and
	 * always requests an event stream, because a new context can need a different one;
	 * `hint` forwards change-event metadata; `revalidate` sends the stored `ETag`. Throws
	 * when the request fails, with `PROVIDER_FATAL` on a 401 or 403 unless the provider
	 * has no credentials.
	 */
	private async fetchAll(
		kind: RefreshKind,
		phase: string,
		change?: PendingChange,
	): Promise<FlagshipBulkEvaluationResponse | 'not-modified'> {
		if (Date.now() < this.blockedUntil) {
			throw new Error(RATE_LIMIT_BLOCK_MESSAGE);
		}
		// The public endpoint has no streams and accepts no stream-discovery header.
		const supportsStream = this.detection === 'sse' && this.access !== 'public' && this.EventSourceImpl !== undefined;
		const request: BulkFetchOptions =
			kind === 'discover'
				? { requestEventStream: supportsStream }
				: kind === 'hint'
					? {
							ifNoneMatch: this.responseEtag,
							flagConfigEtag: change?.pendingConfigurationVersion,
							flagConfigLastModified: change?.lastModified,
						}
					: { ifNoneMatch: this.responseEtag, requestEventStream: supportsStream && !this.sse?.active };
		try {
			return await this.client.fetchBulk(this.context, request);
		} catch (error) {
			const wait = retryAfterMs(error);
			if (wait !== undefined) {
				this.blockedUntil = Date.now() + wait;
			}
			const message = error instanceof Error ? error.message : String(error);
			this.log('warn', `Failed to evaluate flags during ${phase}: ${message}`);
			throw this.access !== 'public' && isAuthFailure(error) ? new ProviderFatalError(message) : error;
		}
	}

	private initialDetectionStatus(): FlagshipChangeDetectionStatus {
		const since = new Date();
		if (this.detection !== 'sse') {
			return { access: this.access, mode: this.detection, fallback: false, since };
		}
		if (this.access !== 'public') {
			return { access: this.access, mode: 'none', fallback: false, reason: 'not initialized', since };
		}
		const polling = this.streamFallback === 'polling';
		return { access: this.access, mode: polling ? 'polling' : 'none', fallback: polling, reason: 'no credentials', since };
	}

	private setDetectionStatus(mode: FlagshipChangeDetectionStatus['mode'], fallback: boolean, reason?: string): void {
		const current = this.detectionStatus;
		if (current.mode === mode && current.fallback === fallback && current.reason === reason) {
			return;
		}
		this.detectionStatus = { access: this.access, mode, fallback, ...(reason === undefined ? null : { reason }), since: new Date() };
	}

	private interval(name: string, value: number | undefined): number | undefined {
		return resolvePollInterval(value, () => this.log('warn', `${name} is below the 5 s minimum and was raised to 5000 ms`));
	}

	/** SDK-level console output, off unless `logging` is enabled. */
	private log(level: 'debug' | 'info' | 'warn', message: string): void {
		if (this.logging) {
			console[level](`[Flagship] ${message}`);
		}
	}

	private resolveFromCache<T>(flagKey: string, defaultValue: T, expectedType: string, logger: Logger): ResolutionDetails<T> {
		const cached = this.cache.get(flagKey);

		if (!cached) {
			const msg = this.access === 'public' ? PUBLIC_FLAG_NOT_FOUND_MESSAGE : `Flag "${flagKey}" was not returned by the bulk evaluation`;
			if (this.logging) {
				logger.warn(`[Flagship] ${msg}`);
			}
			return {
				value: defaultValue,
				reason: 'ERROR',
				errorCode: ErrorCode.FLAG_NOT_FOUND,
				errorMessage: msg,
			};
		}

		const flagMetadata = toFlagMetadata(cached.metadata);

		if (cached.errorCode) {
			const msg = cached.errorDetails ?? `Flag "${flagKey}" evaluation failed`;
			if (this.logging) {
				logger.warn(`[Flagship] ${msg}`);
			}
			return {
				value: defaultValue,
				reason: 'ERROR',
				errorCode: ERROR_CODES.has(cached.errorCode) ? (cached.errorCode as ErrorCode) : ErrorCode.GENERAL,
				errorMessage: msg,
			};
		}

		if (cached.reason === 'DISABLED') {
			return { value: defaultValue, reason: 'DISABLED', flagMetadata };
		}

		const actualType = this.getValueType(cached.value);
		if (actualType !== expectedType) {
			const msg = `Flag "${flagKey}" type mismatch: expected ${expectedType}, got ${actualType}`;
			if (this.logging) {
				logger.warn(`[Flagship] ${msg}`);
			}
			return {
				value: defaultValue,
				errorCode: ErrorCode.TYPE_MISMATCH,
				errorMessage: msg,
				reason: 'ERROR',
			};
		}

		return {
			value: cached.value as T,
			reason: cached.reason,
			variant: cached.variant,
			flagMetadata,
		};
	}

	private getValueType(value: unknown): string {
		if (typeof value === 'boolean') {
			return 'boolean';
		}
		if (typeof value === 'string') {
			return 'string';
		}
		if (typeof value === 'number') {
			return 'number';
		}
		return 'object';
	}
}

/**
 * Applies `headers` beneath `fetchOptions.headers` and maps `ofrepBaseUrl` to an
 * endpoint whose OFREP bulk URL is `{ofrepBaseUrl}/ofrep/v1/evaluate/flags`.
 */
function resolveOfrepOptions(options: FlagshipClientProviderOptions): FlagshipClientProviderOptions {
	const { ofrepBaseUrl, headers, ...rest } = options;
	let resolved: FlagshipClientProviderOptions = rest;
	if (headers) {
		const merged = new Headers(headers);
		new Headers(rest.fetchOptions?.headers).forEach((value, key) => merged.set(key, value));
		resolved = { ...rest, fetchOptions: { ...rest.fetchOptions, headers: merged } };
	}
	if (ofrepBaseUrl === undefined) {
		return resolved;
	}
	if (rest.appId || rest.endpoint) {
		throw new Error('Flagship: provide only one of "ofrepBaseUrl", "appId", or "endpoint"');
	}
	// A path such as `/api/flagship` is relative to the page, like a relative `endpoint`.
	const absolute = ofrepBaseUrl.startsWith('/') ? `${pageOrigin('ofrepBaseUrl', ofrepBaseUrl)}${ofrepBaseUrl}` : ofrepBaseUrl;
	let url: URL;
	try {
		url = new URL(absolute);
	} catch {
		throw new Error(`Flagship: invalid ofrepBaseUrl: ${ofrepBaseUrl}`);
	}
	if (url.protocol !== 'https:' && url.protocol !== 'http:') {
		throw new Error(`Flagship: ofrepBaseUrl must use http or https: ${ofrepBaseUrl}`);
	}
	url.search = '';
	url.hash = '';
	url.pathname = `${url.pathname.replace(/\/+$/, '')}/evaluate`;
	return { ...resolved, endpoint: url.toString() };
}

function resolveRelativeEndpoint(options: FlagshipClientProviderOptions): FlagshipClientProviderOptions {
	const { endpoint } = options;
	if (!endpoint || !endpoint.startsWith('/')) {
		return options;
	}

	return { ...options, endpoint: `${pageOrigin('endpoint', endpoint)}${endpoint}` };
}

/** The page origin that a relative URL option resolves against. Throws outside a browser. */
function pageOrigin(option: string, value: string): string {
	if (typeof window === 'undefined' || !window.location?.origin) {
		throw new Error(`Flagship: relative ${option} "${value}" requires a browser context with window.location.origin`);
	}
	return window.location.origin;
}

/** The initialization error for an app without public flags: not fatal, and it names the ways out. */
function noPublicFlagsError(error: unknown): FlagshipError {
	const cause = error instanceof FlagshipError ? error.cause : error;
	return new FlagshipError(NO_PUBLIC_FLAGS_MESSAGE, FlagshipErrorCode.NETWORK_ERROR, cause, false);
}

function toCache(response: FlagshipBulkEvaluationResponse): Map<string, CachedFlag> {
	return new Map(response.flags.map(({ key, ...flag }) => [key, flag]));
}

function changedKeys(previous: Map<string, CachedFlag>, next: Map<string, CachedFlag>): Array<string> {
	return [...new Set([...previous.keys(), ...next.keys()])].filter(
		(key) => JSON.stringify(previous.get(key)) !== JSON.stringify(next.get(key)),
	);
}
