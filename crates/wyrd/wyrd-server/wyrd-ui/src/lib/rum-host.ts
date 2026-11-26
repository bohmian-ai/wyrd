/**
 * The Browser (RUM) explorer's URL state: which application, which trailing
 * range, which view, and which session or error is open. Everything a reader
 * shares, reloads or goes Back to lives here; the server owns every count,
 * ordering and mapping the page shows.
 */

/** Trailing ranges the explorer offers, in milliseconds. */
export const RUM_RANGES = { '1h': 3_600_000, '6h': 21_600_000, '24h': 86_400_000, '7d': 604_800_000 } as const;
/** A trailing range key. */
export type RumRangeKey = keyof typeof RUM_RANGES;
/** The range a URL without one shows. */
export const DEFAULT_RUM_RANGE: RumRangeKey = '24h';
/** The explorer's views. */
export const RUM_TABS = ['sessions', 'errors', 'performance'] as const;
/** One explorer view. */
export type RumTab = (typeof RUM_TABS)[number];

/** The explorer state one URL names. */
export interface RumState {
  /** Application name; absent means the first the tenant has. */
  readonly app?: string;
  readonly range: RumRangeKey;
  readonly tab: RumTab;
  /** The open session's id. */
  readonly session?: string;
  /** The open error event's id. */
  readonly error?: string;
}

/** The state `params` names; unknown values fall back to the defaults. */
export function readRum(params: URLSearchParams): RumState {
  const range = params.get('range');
  const tab = params.get('tab');
  return {
    app: params.get('app') || undefined,
    range: range && range in RUM_RANGES ? (range as RumRangeKey) : DEFAULT_RUM_RANGE,
    tab: RUM_TABS.find((each) => each === tab) ?? 'sessions',
    session: params.get('session') || undefined,
    error: params.get('error') || undefined
  };
}

/** The explorer URL under `base` (the tenant root) for `state`; defaults are left out. */
export function rumHref(base: string, state: RumState): string {
  const params = new URLSearchParams();
  if (state.app) params.set('app', state.app);
  if (state.range !== DEFAULT_RUM_RANGE) params.set('range', state.range);
  if (state.tab !== 'sessions') params.set('tab', state.tab);
  if (state.session) params.set('session', state.session);
  if (state.error) params.set('error', state.error);
  const query = params.toString();
  return `${base}/rum${query ? `?${query}` : ''}`;
}

/** The ingestion-time window of `range` ending at `now`, as the RUM read query string. */
export function rumWindow(range: RumRangeKey, now: number): { from: string; to: string } {
  return { from: new Date(now - RUM_RANGES[range]).toISOString(), to: new Date(now).toISOString() };
}
