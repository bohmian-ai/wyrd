/**
 * Timezone-aware investigation range helpers.
 *
 * URLs always carry absolute UTC RFC 3339 bounds (`from`, `to`) so shared links
 * and Back/Forward navigation resolve identically in every timezone. Committed
 * bounds stay strings compared through integer epoch nanoseconds, because a
 * JavaScript `Date` would silently truncate them to milliseconds. Display and
 * custom editing honor the viewer's persisted Local/UTC preference, resolving
 * each boundary independently across DST transitions.
 */
import type { ShownProblem } from './problems';

export type TimeZoneMode = 'local' | 'utc';

const TZ_STORAGE_KEY = 'wyrd-time-zone';

export interface TimePreset {
  readonly id: string;
  readonly label: string;
  readonly durationMs: number;
}

export const TIME_PRESETS: readonly TimePreset[] = [
  { id: '15m', label: 'Last 15m', durationMs: 15 * 60_000 },
  { id: '1h', label: 'Last 1h', durationMs: 60 * 60_000 },
  { id: '6h', label: 'Last 6h', durationMs: 6 * 60 * 60_000 },
  { id: '24h', label: 'Last 24h', durationMs: 24 * 60 * 60_000 },
  { id: '7d', label: 'Last 7d', durationMs: 7 * 24 * 60 * 60_000 },
  { id: '30d', label: 'Last 30d', durationMs: 30 * 24 * 60 * 60_000 },
] as const;

export interface UtcRange {
  readonly from: string;
  readonly to: string;
}

/** Read persisted timezone display mode (`local` by default). */
export function readTimeZoneMode(): TimeZoneMode {
  if (typeof localStorage === 'undefined') return 'local';
  try {
    return localStorage.getItem(TZ_STORAGE_KEY) === 'utc' ? 'utc' : 'local';
  } catch {
    return 'local';
  }
}

/** Persist timezone display mode. */
export function writeTimeZoneMode(mode: TimeZoneMode): void {
  if (typeof localStorage === 'undefined') return;
  try {
    localStorage.setItem(TZ_STORAGE_KEY, mode);
  } catch {
    // Ignore storage errors in restricted contexts.
  }
}

/** Compute an absolute UTC range `[now - durationMs, now)` rounded to whole seconds. */
export function presetRange(durationMs: number, nowMs = Date.now()): UtcRange {
  const toMs = Math.ceil(nowMs / 1000) * 1000;
  const fromMs = toMs - durationMs;
  return {
    from: new Date(fromMs).toISOString(),
    to: new Date(toMs).toISOString(),
  };
}

export type RangeValidationResult =
  | { readonly ok: true; readonly range: UtcRange }
  | { readonly ok: false; readonly problem: ShownProblem };

const RFC3339 = /^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})(?:\.(\d{1,9}))?(Z|[+-](?:[01]\d|2[0-3]):[0-5]\d)$/;
const NANOS_PER_MS = 1_000_000n;

/** Epoch nanoseconds of a real RFC 3339 instant, or `null` when `iso` is not one. */
export function parseInstantNanos(iso: string): bigint | null {
  const match = RFC3339.exec(iso);
  if (!match) return null;
  const [, civil, fraction = '', zone] = match;
  const ms = Date.parse(`${civil}Z`);
  // Date rolls impossible dates such as February 30 forward instead of refusing them.
  if (!Number.isFinite(ms) || new Date(ms).toISOString().slice(0, 19) !== civil) return null;
  const offsetMinutes =
    zone === 'Z' ? 0 : (zone[0] === '-' ? -1 : 1) * (Number(zone.slice(1, 3)) * 60 + Number(zone.slice(4, 6)));
  return BigInt(ms - offsetMinutes * 60_000) * NANOS_PER_MS + BigInt(fraction.padEnd(9, '0'));
}

/** Render epoch nanoseconds as an absolute UTC instant without losing precision. */
export function formatInstantNanos(nanos: bigint): string {
  const subMs = ((nanos % NANOS_PER_MS) + NANOS_PER_MS) % NANOS_PER_MS;
  const iso = new Date(Number((nanos - subMs) / NANOS_PER_MS)).toISOString();
  return subMs === 0n ? iso : `${iso.slice(0, -1)}${String(subMs).padStart(6, '0')}Z`;
}

/** The next representable instant, closing a zero-duration span into a half-open range. */
export function addOneNanosecond(isoNano: string): string {
  const nanos = parseInstantNanos(isoNano);
  if (nanos === null) throw new RangeError(`Not an RFC 3339 instant: ${isoNano}`);
  return formatInstantNanos(nanos + 1n);
}

/** Half-open UTC range covering recorded `[start, end]` epoch-nanosecond strings. */
export function unixNanoRange(start: string, end: string): UtcRange {
  const from = formatInstantNanos(BigInt(start));
  const to = formatInstantNanos(BigInt(end));
  return { from, to: from === to ? addOneNanosecond(to) : to };
}

/** The same-length window ending now, or `range` itself while it still extends into the future. */
export function slideRangeToNow(range: UtcRange, nowMs = Date.now()): UtcRange {
  const from = parseInstantNanos(range.from);
  const to = parseInstantNanos(range.to);
  const now = BigInt(nowMs) * NANOS_PER_MS;
  if (from === null || to === null || to >= now) return range;
  return { from: formatInstantNanos(now - (to - from)), to: formatInstantNanos(now) };
}

function invalidRange(detail: string): RangeValidationResult {
  return {
    ok: false,
    problem: { code: 'WYRD_SPEC_400_VALIDATION', status: 400, title: 'Invalid time range', detail },
  };
}

/** Keep a UTC instant verbatim; rewrite an offset instant as the same UTC instant. */
function asUtc(iso: string, nanos: bigint): string {
  return iso.endsWith('Z') ? iso : formatInstantNanos(nanos);
}

/**
 * Validate explicit `[from, to)` bounds, preserving their supplied precision.
 *
 * Only when neither bound is present does the default preset apply. A one-sided,
 * malformed, or non-increasing range is refused so callers can block
 * analytical execution instead of reading a different window.
 */
export function validateUtcRange(
  from: string | undefined,
  to: string | undefined,
  defaultDurationMs = 60 * 60_000,
): RangeValidationResult {
  if (from === undefined && to === undefined) {
    return { ok: true, range: presetRange(defaultDurationMs) };
  }
  if (from === undefined || to === undefined) {
    return invalidRange('Both `from` and `to` UTC timestamps are required when an explicit range is supplied.');
  }
  const start = parseInstantNanos(from);
  const end = parseInstantNanos(to);
  if (start === null || end === null) {
    return invalidRange('Both `from` and `to` must be valid RFC 3339 timestamps.');
  }
  if (start >= end) {
    return invalidRange('Start time (`from`) must strictly precede end time (`to`).');
  }
  return { ok: true, range: { from: asUtc(from, start), to: asUtc(to, end) } };
}

/**
 * The half-open UTC range of one `YYYY-MM-DD` calendar day in the active mode.
 *
 * Start and end resolve separately, so a local day spans 23 or 25 hours across
 * a DST transition.
 */
export function calendarDayRange(day: string, mode: TimeZoneMode): UtcRange | null {
  if (parseInstantNanos(`${day}T00:00:00Z`) === null) return null;
  const [year, month, date] = day.split('-').map(Number);
  const midnight = (offset: number) =>
    mode === 'utc' ? new Date(Date.UTC(year, month - 1, date + offset)) : new Date(year, month - 1, date + offset);
  return { from: midnight(0).toISOString(), to: midnight(1).toISOString() };
}

/** Format one instant independently in either UTC or the viewer's local timezone (DST-safe). */
export function fmtTimestamp(isoOrMs: string | number | null | undefined, mode: TimeZoneMode): string {
  if (isoOrMs === null || isoOrMs === undefined || isoOrMs === '') return '—';
  const ms = typeof isoOrMs === 'number' ? isoOrMs : Date.parse(isoOrMs);
  if (!Number.isFinite(ms)) return String(isoOrMs);
  const d = new Date(ms);
  if (mode === 'utc') {
    return `${d.toISOString().slice(0, 19).replace('T', ' ')} UTC`;
  }
  return new Intl.DateTimeFormat(undefined, {
    year: 'numeric',
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
    hour12: false,
  }).format(d);
}

/** Clock options down to the millisecond → "14:59:46.147". */
export const MILLISECOND_CLOCK = {
  hour: '2-digit',
  minute: '2-digit',
  second: '2-digit',
  fractionalSecondDigits: 3,
  hourCycle: 'h23',
} as const satisfies Intl.DateTimeFormatOptions;

/** Whether row times need a date: the window touches more than one day in the viewer's zone. */
export function spansDays(range: UtcRange, timeZone: TimeZoneMode): boolean {
  const day = new Intl.DateTimeFormat('en-US', { dateStyle: 'short', timeZone: timeZone === 'utc' ? 'UTC' : undefined });
  return day.format(new Date(range.from)) !== day.format(new Date(range.to));
}

/** Row times to the second → "14:59:53", or "Dec 17, 14:59:53" when the window spans days. */
export function rowClock(range: UtcRange, timeZone: TimeZoneMode): Intl.DateTimeFormat {
  return new Intl.DateTimeFormat('en-US', {
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
    hourCycle: 'h23',
    ...(spansDays(range, timeZone) && { month: 'short', day: 'numeric' }),
    timeZone: timeZone === 'utc' ? 'UTC' : undefined,
  });
}

/** Convert an ISO UTC string to an HTML `datetime-local` input value in the active mode. */
export function toDateTimeInput(iso: string, mode: TimeZoneMode): string {
  const ms = Date.parse(iso);
  if (!Number.isFinite(ms)) return '';
  const d = new Date(ms);
  if (mode === 'utc') {
    return d.toISOString().slice(0, 16);
  }
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

/** Parse one `datetime-local` value independently in the active mode (DST-safe per boundary). */
export function fromDateTimeInput(value: string, mode: TimeZoneMode): string | null {
  if (!value) return null;
  const ms = mode === 'utc' ? Date.parse(`${value}:00.000Z`) : Date.parse(value);
  if (!Number.isFinite(ms)) return null;
  return new Date(ms).toISOString();
}
