import { clampTimerDelay } from './access.js';
import type { FlagshipEventStream } from './types.js';

type EventSourceConstructor = new (url: string | URL, eventSourceInitDict?: EventSourceInit) => EventSource;

/**
 * A change announced by an event stream that no response has settled yet.
 *
 * `pendingConfigurationVersion` is the event's `etag`, which is sent back as `flagConfigEtag`.
 * It names an announced configuration, unlike the applied `metadata.version`, and is unrelated
 * to the HTTP `ETag` of a response, which only validates that response.
 */
export type PendingChange = {
	readonly pendingConfigurationVersion?: string;
	readonly lastModified?: number | string;
	/** The configuration version that was applied when the event arrived. */
	readonly baselineVersion?: string;
};

/**
 * How a refetch for a change ended:
 *
 * - `'settled'`: the response covers the change.
 * - `'unchanged'`: the server still serves the configuration from before the change.
 * - `'unanswered'`: the request failed, so nothing is known about the change.
 */
export type RefetchOutcome = 'settled' | 'unchanged' | 'unanswered';

/**
 * Why the manager needs a fresh stream: `'error'` after a dropped or failed
 * connection, `'resume'` after it closed an idle connection and the page became
 * visible again. OFREP requires a full unconditional refetch on `'resume'`.
 */
export type ReconnectReason = 'error' | 'resume';

type Callbacks = {
	/**
	 * Refetches after a change. `first` is true until a refetch for this change was answered.
	 */
	onRefetch: (change: PendingChange, first: boolean) => Promise<RefetchOutcome>;
	/** The configuration version that is applied now. */
	configurationVersion: () => string | undefined;
	/**
	 * Refetches and requests fresh stream descriptors. Stream URLs can carry short-lived
	 * credentials, so the provider must call `connect()` with the new descriptors.
	 */
	onReconnect: (reason: ReconnectReason, message: string) => Promise<RefetchOutcome>;
	/**
	 * A stream failed or could not be re-established. `failures` counts consecutive
	 * failures since a stream last opened, so 1 is a single drop. `status` is the HTTP
	 * status of the failed connection when the `EventSource` implementation exposes it;
	 * browsers do not.
	 */
	onDown?: (failures: number, status: number | undefined) => void;
	/** A stream opened. */
	onOpen?: () => void;
};

const DEFAULT_INACTIVITY_SECONDS = 120;
const DEBOUNCE_MS = 50;
/** How long a stream must stay open, unless it delivers an event, before a drop counts as a fresh outage. */
const HEALTHY_STREAM_MS = 10_000;
const MAX_METADATA_LENGTH = 256;
/** Retry delays for a change that no response has settled. The last one repeats. */
const REFETCH_RETRY_DELAYS_MS = [1000, 2000, 4000, 8000, 16_000, 30_000];
/**
 * Retries while the server still answers with the configuration from before the change, e.g.
 * until an edge cache catches up. Bounded because a change can also be undone. A request that
 * fails has no such limit: it says nothing about the change.
 */
const MAX_UNCHANGED_RETRIES = 5;

export class SseManager {
	private sources: Array<EventSource> = [];
	private streams: Array<FlagshipEventStream> = [];
	private urls: Array<string> = [];
	private debounce?: ReturnType<typeof setTimeout>;
	private inactivity?: ReturnType<typeof setTimeout>;
	private retry?: ReturnType<typeof setTimeout>;
	private reconnect?: ReturnType<typeof setTimeout>;
	private reconnectAttempt = 0;
	/** Consecutive stream failures since a stream last opened. */
	private failures = 0;
	private generation = 0;
	private visibility?: () => void;
	/**
	 * The newest change that is not settled. Every event creates its own, so a refetch for
	 * an older event can tell that it was superseded and must not retry or settle anything.
	 */
	private pending?: { change: PendingChange; answered: boolean; attempts: number; unchanged: number };
	private down = false;
	private stale = false;
	private idle = false;

	constructor(
		private readonly callbacks: Callbacks,
		private readonly EventSourceImpl: EventSourceConstructor,
		private readonly inactivityOverride?: number,
	) {}

	/**
	 * True while a stream is open and healthy. Streams persist across configuration
	 * versions, so providers neither request a new stream URL nor reconnect while active.
	 */
	get active(): boolean {
		return this.sources.length > 0 && !this.stale;
	}

	/**
	 * True while the manager owns stream descriptors, including while it is closed
	 * for inactivity or waiting to reconnect. The provider then leaves visibility
	 * and recovery handling to the manager.
	 */
	get managing(): boolean {
		return this.streams.length > 0;
	}

	/** True from a stream failure until a stream opens again. A refetch in between does not restore change detection. */
	get interrupted(): boolean {
		return this.down;
	}

	/** True when `streams` resolves to exactly the URLs this manager is connected to. */
	matches(streams: Array<FlagshipEventStream>): boolean {
		const next = usableStreams(streams).map(resolveUrl);
		return next.length === this.urls.length && next.every((url) => url !== undefined && this.urls.includes(url));
	}

	connect(streams: Array<FlagshipEventStream>): boolean {
		// Replacing a stream must not drop a change it announced that is not settled yet.
		const pending = this.pending;
		const down = this.down;
		this.disconnect();
		this.down = down;
		this.streams = usableStreams(streams);
		this.urls = this.streams.map(resolveUrl).filter((url): url is string => url !== undefined);
		if (this.streams.length === 0) {
			return false;
		}
		for (const url of this.urls) {
			let source: EventSource;
			let openedAt: number | undefined;
			try {
				source = new this.EventSourceImpl(url);
			} catch {
				continue;
			}
			source.addEventListener('message', (event) => {
				if (this.sources.includes(source)) {
					this.reconnectAttempt = 0;
					this.message(event);
				}
			});
			source.addEventListener('open', () => {
				if (this.sources.includes(source)) {
					openedAt = Date.now();
					this.down = false;
					this.failures = 0;
					this.callbacks.onOpen?.();
				}
			});
			source.addEventListener('error', (event) => {
				if (!this.sources.includes(source)) {
					return;
				}
				for (const item of this.sources) {
					item.close();
				}
				this.sources = [];
				// Only a stream that proved healthy ends the backoff. A proxy that accepts a stream
				// and closes it at once would otherwise cause a refetch-and-reconnect loop.
				if (openedAt !== undefined && Date.now() - openedAt >= HEALTHY_STREAM_MS) {
					this.reconnectAttempt = 0;
				}
				this.recoverConnection('error', 'SSE connection interrupted', errorStatus(event));
			});
			this.sources.push(source);
		}
		this.installVisibility();
		if (this.sources.length === 0) {
			this.recoverConnection('error', 'SSE connection unavailable');
			return false;
		}
		this.stale = false;
		if (pending) {
			this.pending = pending;
			this.refetch();
		}
		return true;
	}

	disconnect(): void {
		this.generation++;
		if (this.debounce) {
			clearTimeout(this.debounce);
		}
		if (this.inactivity) {
			clearTimeout(this.inactivity);
		}
		if (this.retry) {
			clearTimeout(this.retry);
		}
		if (this.reconnect) {
			clearTimeout(this.reconnect);
		}
		this.debounce = undefined;
		this.inactivity = undefined;
		this.retry = undefined;
		this.reconnect = undefined;
		this.pending = undefined;
		this.down = false;
		this.idle = false;
		for (const source of this.sources) {
			source.close();
		}
		this.sources = [];
		this.streams = [];
		this.urls = [];
		if (this.visibility && typeof document !== 'undefined') {
			document.removeEventListener('visibilitychange', this.visibility);
		}
		this.visibility = undefined;
	}

	private message(event: MessageEvent): void {
		const data = parseEvent(event.data);
		if (data?.type !== 'refetchEvaluation') {
			return;
		}
		this.pending = {
			change: {
				pendingConfigurationVersion: isMetadataString(data.etag) ? data.etag : undefined,
				lastModified: isLastModified(data.lastModified) ? data.lastModified : undefined,
				baselineVersion: this.callbacks.configurationVersion(),
			},
			answered: false,
			attempts: 0,
			unchanged: 0,
		};
		if (this.debounce) {
			clearTimeout(this.debounce);
		}
		if (this.retry) {
			clearTimeout(this.retry);
		}
		this.retry = undefined;
		// Coalesce bursts, including the same change arriving on several streams.
		this.debounce = setTimeout(() => {
			this.debounce = undefined;
			this.refetch();
		}, DEBOUNCE_MS);
	}

	/** Refetches for the pending change, and again with backoff until it is settled or superseded. */
	private refetch(): void {
		const pending = this.pending;
		if (!pending) {
			return;
		}
		const generation = this.generation;
		const current = () => this.generation === generation && this.pending === pending;
		void Promise.resolve()
			.then(() => (current() ? this.callbacks.onRefetch(pending.change, !pending.answered) : undefined))
			.catch((): RefetchOutcome => 'unanswered')
			.then((outcome) => {
				if (outcome === undefined || !current()) {
					return;
				}
				if (outcome !== 'unanswered') {
					pending.answered = true;
				}
				if (outcome === 'settled' || (outcome === 'unchanged' && ++pending.unchanged > MAX_UNCHANGED_RETRIES)) {
					this.pending = undefined;
					return;
				}
				// Without an open stream the change stays pending, and the next connection refetches it.
				if (!this.active) {
					return;
				}
				const delay = REFETCH_RETRY_DELAYS_MS[Math.min(pending.attempts++, REFETCH_RETRY_DELAYS_MS.length - 1)];
				this.retry = setTimeout(() => this.refetch(), delay);
			});
	}

	private recoverConnection(reason: ReconnectReason, message: string, status?: number): void {
		if (this.reconnect) {
			return;
		}
		if (reason === 'error') {
			this.down = true;
			this.callbacks.onDown?.(++this.failures, status);
		}
		if (this.retry) {
			clearTimeout(this.retry);
		}
		this.retry = undefined;
		this.stale = true;
		const generation = this.generation;
		// The first failure refetches right away. If the streams it reconnects to fail again before
		// opening, wait with backoff first, so an outage doesn't become a refetch-and-reconnect loop.
		const wait =
			reason === 'resume' || this.reconnectAttempt === 0
				? Promise.resolve()
				: new Promise<void>((resolve) => {
						this.reconnect = setTimeout(
							() => {
								this.reconnect = undefined;
								resolve();
							},
							reconnectDelay(this.reconnectAttempt - 1),
						);
					});
		this.reconnectAttempt++;
		void wait
			.then(async () => {
				if (this.generation !== generation) {
					return undefined;
				}
				return this.callbacks.onReconnect(reason, message);
			})
			.catch(() => undefined)
			.then(() => {
				if (this.generation !== generation || this.sources.length > 0 || this.reconnect || this.idle) {
					return;
				}
				const delay = reconnectDelay(this.reconnectAttempt++);
				this.reconnect = setTimeout(() => {
					this.reconnect = undefined;
					if (this.generation === generation) {
						this.recoverConnection('error', 'SSE reconnect failed');
					}
				}, delay);
			});
	}

	private installVisibility(): void {
		if (typeof document === 'undefined' || this.visibility) {
			return;
		}
		this.visibility = () => {
			if (document.visibilityState === 'hidden') {
				const serverDelay = this.streams.find((stream) => stream.inactivityDelaySec !== undefined)?.inactivityDelaySec;
				const delay = this.inactivityOverride ?? serverDelay ?? DEFAULT_INACTIVITY_SECONDS;
				if (this.inactivity) {
					clearTimeout(this.inactivity);
				}
				this.inactivity = setTimeout(
					() => {
						this.inactivity = undefined;
						this.idle = true;
						if (this.reconnect) {
							clearTimeout(this.reconnect);
						}
						this.reconnect = undefined;
						if (this.retry) {
							clearTimeout(this.retry);
						}
						this.retry = undefined;
						for (const source of this.sources) {
							source.close();
						}
						this.sources = [];
					},
					clampTimerDelay(delay * 1000),
				);
				return;
			}
			if (this.inactivity) {
				clearTimeout(this.inactivity);
			}
			this.inactivity = undefined;
			if (!this.idle) {
				return;
			}
			// The old URL's credentials may have expired, so never reopen it: the provider
			// refetches unconditionally, requests fresh descriptors, and reconnects with them.
			this.idle = false;
			this.recoverConnection('resume', 'SSE resumed after inactivity');
		};
		document.addEventListener('visibilitychange', this.visibility);
	}
}

/** Exponential backoff from about 0.5 s to 30 s, with jitter. */
function reconnectDelay(attempt: number): number {
	return Math.min(30_000, 500 * 2 ** Math.min(attempt, 6)) * (0.75 + Math.random() * 0.5);
}

/**
 * Whether a successful response covers an announced change. It does when it names the announced
 * version, or when it has no version to compare. OFREP doesn't say that `metadata.version` equals
 * the event's `etag`, so a matching HTTP `ETag` counts too.
 *
 * Any version other than the one applied before the event also covers it: the announced version can
 * be replaced before the first refetch, and Flagship answers a refetch that names a version with that
 * version or a later one, or else fails it. Versions are opaque, so they can't show which is newer.
 * An unchanged version can come from a cache that has not caught up.
 */
export function settlesChange(
	change: PendingChange,
	response: { etag?: string; metadata?: { version?: string } },
): Exclude<RefetchOutcome, 'unanswered'> {
	const announced = change.pendingConfigurationVersion;
	const version = response.metadata?.version;
	if (announced === undefined || version === undefined || version === announced || version !== change.baselineVersion) {
		return 'settled';
	}
	return response.etag && opaqueTag(response.etag) === opaqueTag(announced) ? 'settled' : 'unchanged';
}

/** An entity tag without its weak prefix and quotes. */
function opaqueTag(etag: string): string {
	return etag.replace(/^W\//, '').replace(/^"(.*)"$/, '$1');
}

/** True when `streams` holds at least one stream this manager can connect to. */
export function hasUsableStream(streams: Array<FlagshipEventStream> | undefined): streams is Array<FlagshipEventStream> {
	return usableStreams(streams ?? []).length > 0;
}

/**
 * HTTP status of a failed connection. The standard `EventSource` does not report one;
 * common Node.js implementations set `status` or `code` on the error event.
 */
function errorStatus(event: Event): number | undefined {
	const status: unknown = 'status' in event ? event.status : undefined;
	const code: unknown = 'code' in event ? event.code : undefined;
	return typeof status === 'number' ? status : typeof code === 'number' ? code : undefined;
}

function usableStreams(streams: Array<FlagshipEventStream>): Array<FlagshipEventStream> {
	return streams.filter((stream) => stream.type === 'sse' && Boolean(resolveUrl(stream)));
}

function resolveUrl(stream: FlagshipEventStream): string | undefined {
	if (stream.url) {
		return stream.url;
	}
	if (!stream.endpoint) {
		return undefined;
	}
	try {
		return new URL(stream.endpoint.requestUri, stream.endpoint.origin ?? globalThis.location?.origin).toString();
	} catch {
		return undefined;
	}
}

/** Parses string `data` as JSON and passes already-decoded data through, as OFREP specifies. */
function parseEvent(data: unknown): { type?: unknown; etag?: unknown; lastModified?: unknown } | undefined {
	try {
		const value: unknown = typeof data === 'string' ? JSON.parse(data) : data;
		return value && typeof value === 'object' ? value : undefined;
	} catch {
		return undefined;
	}
}

function isMetadataString(value: unknown): value is string {
	return typeof value === 'string' && value.length > 0 && value.length <= MAX_METADATA_LENGTH;
}

/** OFREP allows Unix seconds or an ISO 8601 date-time string. */
function isLastModified(value: unknown): value is number | string {
	if (typeof value === 'number') {
		return Number.isSafeInteger(value) && value >= 0;
	}
	return isMetadataString(value) && !Number.isNaN(Date.parse(value));
}
