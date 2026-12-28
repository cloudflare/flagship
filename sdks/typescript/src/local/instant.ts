import { fromString } from 'temporal-polyfill/fns/Instant';

const NAMED_ZONE = /^([^[]*)\[!?[A-Za-z._][A-Za-z0-9._+-]*(?:\/[A-Za-z0-9._+-]+)*\]/;

export function parseInstantMillis(value: unknown): number | undefined {
	if (typeof value !== 'string') {
		return undefined;
	}
	try {
		// Workerd accepts these zone names syntactically; the explicit offset determines the instant.
		return fromString(value.replace(NAMED_ZONE, '$1[UTC]')).epochMilliseconds;
	} catch {
		return undefined;
	}
}
