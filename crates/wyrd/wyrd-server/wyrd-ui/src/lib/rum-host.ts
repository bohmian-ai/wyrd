/**
 * The Browser (RUM) explorer's URL state: which application, which trailing
 * range, which view, and which session or error is open. Everything a reader
 * shares, reloads or goes Back to lives here; the server owns every count,
 * ordering and mapping the page shows.
 */
import { error } from '@sveltejs/kit';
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

/** The explorer view one URL names: application, range and tab. */
export interface RumView {
  /** Application name; absent means the first the tenant has. */
  readonly app?: string;
  readonly range: RumRangeKey;
  readonly tab: RumTab;
}

/** The explorer state one URL names: its view and the open drawer. */
export interface RumState extends RumView {
  /** The open session's id. */
  readonly session?: string;
  /** The open error event's id. */
  readonly error?: string;
}

/**
 * The view `params` names, reading only `app`, `range` and `tab`, so a load
 * that reads it reruns when those change and not when a drawer does.
 * Unknown values fall back to the defaults.
 */
export function readRumView(params: URLSearchParams): RumView {
  const range = params.get('range');
  const tab = params.get('tab');
  return {
    app: params.get('app') || undefined,
    range: range && range in RUM_RANGES ? (range as RumRangeKey) : DEFAULT_RUM_RANGE,
    tab: RUM_TABS.find((each) => each === tab) ?? 'sessions'
  };
}

/** The open drawer `params` names, reading only `session` and `error`. */
export function readRumDrawer(params: URLSearchParams): Pick<RumState, 'session' | 'error'> {
  return { session: params.get('session') || undefined, error: params.get('error') || undefined };
}

/** The state `params` names; unknown values fall back to the defaults. */
export function readRum(params: URLSearchParams): RumState {
  return { ...readRumView(params), ...readRumDrawer(params) };
}

/** One read's answer, or the safe problem it was refused with. */
export type RumSection<T> = { readonly value: T; readonly problem?: undefined } | { readonly value?: undefined; readonly problem: WyrdProblem };

/** One explorer read's sections; `null` for a section not asked or not read. */
export interface RumExplored {
  readonly application: CardTypes.RumApplication | null;
  readonly applications: RumSection<CardTypes.RumApplicationList> | null;
  readonly sessions: RumSection<CardTypes.RumSessionList> | null;
  readonly errors: RumSection<CardTypes.RumErrorGroupList> | null;
  readonly performance: RumSection<CardTypes.RumPerformance> | null;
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
  if (!response.ok) error(response.status, await response.json());
  return response.json();
}

/** The explorer's BFF read under `base` (the tenant root) for `view`'s sections or the open drawer, over `window`. */
export function rumExplorerHref(base: string, ask: { app?: string; tab?: RumTab; session?: string; error?: string; window: { from: string; to: string } }): string {
  const query = new URLSearchParams(ask.window);
  for (const key of ['app', 'tab', 'session', 'error'] as const) {
    const value = ask[key];
    if (value) query.set(key, value);
  }
  return `${base}/rum/explorer?${query}`;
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
