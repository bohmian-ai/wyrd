/**
 * The Browser (RUM) explorer's URL state: which application, which resolved
 * absolute ingestion-time window, which view and list page, which error
 * group, and which session or error is open. Everything a reader shares,
 * reloads or goes Back to lives here; the server owns every count, ordering,
 * cursor and mapping the page shows.
 */
import { httpError } from '$lib/server/http';
import type { CardTypes } from 'wyrd-ai';
import type { WyrdProblem } from '$lib/server/problem';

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

/**
 * The explorer view one URL names: application, window, tab, and the tab's
 * list page. `page` only filters Sessions and `cursor` only continues the
 * Sessions or Errors list, so neither is ever read for another tab.
 */
export interface RumView {
  /** Application name; absent means the first the tenant has. */
  readonly app?: string;
  /** The trailing range the window was resolved from; it only labels the controls. */
  readonly range: RumRangeKey;
  /** Inclusive start of the resolved ingestion-time window. */
  readonly from?: string;
  /** Exclusive end of the resolved ingestion-time window. */
  readonly to?: string;
  readonly tab: RumTab;
  /** Exact view name the Sessions list is filtered to. */
  readonly page?: string;
  /** The Sessions or Errors list continuation. */
  readonly cursor?: string;
}

/** The exact error group one Errors URL opens, and its occurrence page. */
export interface RumGroup {
  readonly error_type: string;
  readonly message: string;
  readonly occurrence_cursor?: string;
}

/** The open drawer: an exact error wins over a session, whose timeline may continue. */
export interface RumDrawer {
  readonly session?: string;
  readonly event_cursor?: string;
  readonly error?: string;
}

/** The explorer state one URL names. */
export interface RumState extends RumView, Partial<RumGroup>, RumDrawer {}

/** Every URL key the server's explorer read accepts, in the order the BFF sends them. */
export const RUM_READ_KEYS = ['app', 'from', 'to', 'tab', 'page', 'cursor', 'error_type', 'message', 'occurrence_cursor', 'session', 'event_cursor', 'error'] as const;

const value = (params: URLSearchParams, key: string) => params.get(key) || undefined;

/**
 * The view `params` names, reading only its own keys, so a load that reads
 * it reruns when those change and not when a group or drawer does. Unknown
 * values fall back to the defaults.
 */
export function readRumView(params: URLSearchParams): RumView {
  const range = params.get('range');
  const tab = RUM_TABS.find((each) => each === params.get('tab')) ?? 'sessions';
  return {
    app: value(params, 'app'),
    range: range && range in RUM_RANGES ? (range as RumRangeKey) : DEFAULT_RUM_RANGE,
    from: value(params, 'from'),
    to: value(params, 'to'),
    tab,
    page: tab === 'sessions' ? value(params, 'page') : undefined,
    cursor: tab === 'performance' ? undefined : value(params, 'cursor')
  };
}

/** The error group `params` names: only on the Errors tab, and only as a whole type and message pair. */
export function readRumGroup(params: URLSearchParams): RumGroup | null {
  const [error_type, message] = [params.get('error_type'), params.get('message')];
  if (params.get('tab') !== 'errors' || error_type === null || message === null) return null;
  return { error_type, message, occurrence_cursor: value(params, 'occurrence_cursor') };
}

/** The open drawer `params` names, reading only its own keys. */
export function readRumDrawer(params: URLSearchParams): RumDrawer {
  const error = value(params, 'error');
  const session = error ? undefined : value(params, 'session');
  return { session, event_cursor: session ? value(params, 'event_cursor') : undefined, error };
}

/** The state `params` names; unknown values fall back to the defaults. */
export function readRum(params: URLSearchParams): RumState {
  return { ...readRumView(params), ...readRumGroup(params), ...readRumDrawer(params) };
}

/** One read's answer, or the safe problem it was refused with. */
export type RumSection<T> = { readonly value: T; readonly problem?: undefined } | { readonly value?: undefined; readonly problem: WyrdProblem };

/** Performance as the page shows it: each failed panel carries its safe problem. */
export type RumPerformanceShown = Omit<CardTypes.RumPerformance, 'problems'> & {
  readonly problems: readonly { readonly section: CardTypes.RumPerformanceSection; readonly problem: WyrdProblem }[];
};

/** One explorer read's sections; `null` for a section not asked or not read. */
export interface RumExplored {
  readonly application: CardTypes.RumApplication | null;
  readonly applications: RumSection<CardTypes.RumApplicationList> | null;
  readonly sessions: RumSection<CardTypes.RumSessionList> | null;
  readonly errors: RumSection<CardTypes.RumErrorGroupList> | null;
  readonly performance: RumSection<RumPerformanceShown> | null;
  readonly occurrences: RumSection<CardTypes.RumErrorOccurrenceList> | null;
  readonly timeline: RumSection<CardTypes.RumSessionTimeline> | null;
  readonly error: RumSection<CardTypes.RumErrorDetail> | null;
}

/**
 * First-paint boot reads a later navigation has moved away from. The
 * explorer's loads reuse a boot read only for the URL it was read for and
 * only until the first navigation away; this marks that, it holds no data.
 */
export const spentBoots = new WeakSet<object>();

/** Read the explorer's BFF at `href` with the load's `fetch`. */
export async function exploreRum(fetch: typeof globalThis.fetch, href: string): Promise<RumExplored> {
  const response = await fetch(href);
  if (!response.ok) httpError(response.status, await response.json());
  return response.json();
}

/** The server explorer query for `ask`'s present keys, in [`RUM_READ_KEYS`] order. */
export function rumReadQuery(ask: Partial<Record<(typeof RUM_READ_KEYS)[number], string | undefined>>): URLSearchParams {
  const query = new URLSearchParams();
  for (const key of RUM_READ_KEYS) {
    const each = ask[key];
    if (each !== undefined) query.set(key, each);
  }
  return query;
}

/** The explorer's BFF read under `base` (the tenant root) for exactly the sections `ask` names. */
export function rumExplorerHref(base: string, ask: Partial<RumState>): string {
  return `${base}/rum/explorer?${rumReadQuery(ask)}`;
}

/** The explorer URL under `base` (the tenant root) for `state`; the default range and tab are left out. */
export function rumHref(base: string, state: RumState): string {
  const params = new URLSearchParams();
  if (state.range !== DEFAULT_RUM_RANGE) params.set('range', state.range);
  for (const [key, each] of rumReadQuery({ ...state, tab: state.tab === 'sessions' ? undefined : state.tab })) params.set(key, each);
  const query = params.toString();
  return `${base}/rum${query ? `?${query}` : ''}`;
}

/** The ingestion-time window of `range` ending at `now`. */
export function rumWindow(range: RumRangeKey, now: number): { from: string; to: string } {
  return { from: new Date(now - RUM_RANGES[range]).toISOString(), to: new Date(now).toISOString() };
}

/**
 * `url` with its range resolved to an absolute window at `now`, when it names
 * none, so every later list page, tab and drill-down reads the same window;
 * `null` when it already names one.
 */
export function rumResolved(url: URL, now: number): string | null {
  const view = readRumView(url.searchParams);
  if (view.from && view.to) return null;
  const params = new URLSearchParams(url.searchParams);
  const window = rumWindow(view.range, now);
  params.set('from', window.from);
  params.set('to', window.to);
  return `${url.pathname}?${params}`;
}
