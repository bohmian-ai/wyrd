/**
 * The Verify and Observe boards' browser-side reads beside their list. The
 * route loader reads only the list, so paging, sorting, grouping and columns
 * cost one list read. Population support (charts, overview, counts) is read
 * from the board's `support` route, and each facet the URL opens is read on
 * its own, for the displayed list's scope: its tenant, population and
 * resolved window. A read shows only while its scope is the displayed one,
 * so another workspace or range never shows the last one's answers, and a
 * superseded read's reply, success or failure, is dropped. Live re-reads the
 * list and then its support on a serialized cadence; leaving cancels what is
 * in flight.
 */
import { useEffect, useRef, useState, type FocusEvent, type PointerEvent, type UIEvent } from 'react';
import { useRevalidator, useSearchParams } from 'react-router';
import { wyrdProblem, type FacetRailProps, type Problem } from 'wyrd-ai-ui/loaders';
import { pinWindow } from './revalidate';

/** How often Live re-reads the board. */
export const LIVE_MS = 10_000;

/** The answer of one support read: its value, or the server's problem. */
export type Settled<T> = { readonly value?: T; readonly problem?: Problem };

/** A settled read and the scope and refresh it answered. */
type Read<T> = Settled<T> & { readonly scope: string; readonly key: string };

/** A refused read's problem: the server's own when it sent one. */
function problemOf(error: unknown): Problem {
  return typeof error === 'object' && error !== null && 'code' in error && 'title' in error ? (error as Problem) : wyrdProblem('upstream', 'The section could not be read.');
}

/** Read `href` as JSON; a refusal throws the server's problem body. */
async function readJson<T>(href: string, signal: AbortSignal): Promise<T> {
  const response = await fetch(href, { signal });
  if (response.ok) return (await response.json()) as T;
  throw (await response.json().catch(() => undefined)) ?? wyrdProblem('upstream', `The section could not be read: ${response.status}.`);
}

/** Read `href`, then hand its answer to `keep` unless `signal` cancelled it first. */
function settle<T>(href: string, signal: AbortSignal, keep: (settled: Settled<T>) => void): Promise<void> {
  return readJson<T>(href, signal).then(
    (value) => void (signal.aborted || keep({ value })),
    (error: unknown) => void (signal.aborted || keep({ problem: problemOf(error) })),
  );
}

export interface BoardOptions {
  /** The displayed list's tenant, population and resolved window; absent, the board reads nothing beside its list. */
  readonly scope: string | undefined;
  /** The population support's URL for the displayed scope. */
  readonly support: () => string;
  /** One facet's counts' URL for the displayed scope. */
  readonly facet: (column: string) => string;
  /** The facets the URL opens beyond the support's own. */
  readonly facets: readonly string[];
  readonly live: boolean;
  /** The route's loader data, whose change marks a new list rendered. */
  readonly data: unknown;
  /** The resolved end of the displayed relative window, which the URL records; absent for an absolute range. */
  readonly at: string | undefined;
  /**
   * The support answer the route loader started beside this `data`'s list, as
   * an initial document does: it answers the displayed scope's first read in
   * place of fetching it, once, and never lands once that read is superseded.
   */
  readonly seed?: Promise<Settled<unknown>>;
}

/**
 * The board's support and facet reads for the displayed list. Each read is
 * keyed by its scope and Live refresh: a new scope or refresh reads support
 * once and every open facet once, cancelling the reads it supersedes.
 * Within one scope a newly opened facet reads alone, a closed one is
 * cancelled and dropped, and the others keep their answers. `support` is
 * absent until the displayed scope's read settles; `pending` says a read
 * for the displayed list is in flight.
 *
 * The displayed relative window is recorded in the URL as `at`, so Back,
 * paging and sorting reread that window. Live moves it: each refresh reads
 * the list over a window ending now, then its support, timed from the end
 * of the last refresh, so slow reads never overlap; pausing or leaving
 * stops the next one.
 */
export function useBoard<S, F>({ scope, support: supportHref, facet: facetHref, facets, live, data, at, seed }: BoardOptions) {
  const revalidator = useRevalidator();
  const [search, setSearch] = useSearchParams();

  // Each Live refresh's list starts a new refresh of its support, even over an unchanged window.
  const refresh = useRef({ data, asked: false, count: 0 });
  if (refresh.current.data !== data) refresh.current = { data, asked: false, count: refresh.current.count + (refresh.current.asked ? 1 : 0) };
  const key = scope === undefined ? undefined : `${scope}#${refresh.current.count}`;

  const latest = useRef({ supportHref, facetHref, facets, scope, key, seed });
  latest.current = { supportHref, facetHref, facets, scope, key, seed };
  /** Seeds already used: each answers one read only. */
  const seeded = useRef(new WeakSet<Promise<Settled<unknown>>>());

  const [support, setSupport] = useState<Read<S>>();
  const [facetReads, setFacetReads] = useState<Readonly<Record<string, Read<F>>>>({});
  /** The reads in flight for the current key, which a Live refresh waits for. */
  const inflight = useRef<Promise<unknown>>(Promise.resolve());

  const supported = useRef<string>(undefined);
  supported.current = support?.key;
  useEffect(() => {
    if (key === undefined || scope === undefined || supported.current === key) return;
    const controller = new AbortController();
    const keep = (settled: Settled<S>) => setSupport({ ...settled, scope, key });
    const started = latest.current.seed;
    if (started && !seeded.current.has(started)) {
      seeded.current.add(started);
      inflight.current = started.then((settled) => void (controller.signal.aborted || keep(settled as Settled<S>)));
    } else inflight.current = settle<S>(latest.current.supportHref(), controller.signal, keep);
    return () => controller.abort();
  }, [key]);

  // Facet reads follow the URL's open facets: one read per open facet and key, cancelled when it closes or the key moves on.
  const reading = useRef(new Map<string, { key: string; controller: AbortController }>());
  const open = facets.join(',');
  useEffect(() => {
    const wanted = new Set(key === undefined ? [] : facets);
    const started: Promise<void>[] = [];
    for (const [column, read] of reading.current) {
      if (wanted.has(column) && read.key === key) continue;
      read.controller.abort();
      reading.current.delete(column);
    }
    setFacetReads((all) => {
      const kept = Object.entries(all).filter(([column]) => wanted.has(column));
      return kept.length === Object.keys(all).length ? all : Object.fromEntries(kept);
    });
    if (key === undefined || scope === undefined) return;
    for (const column of wanted) {
      if (reading.current.has(column)) continue;
      const controller = new AbortController();
      reading.current.set(column, { key, controller });
      started.push(settle<F>(latest.current.facetHref(column), controller.signal, (settled) => setFacetReads((all) => ({ ...all, [column]: { ...settled, scope, key } }))));
    }
    if (started.length) inflight.current = Promise.all([inflight.current, ...started]);
  }, [key, open]);
  useEffect(() => () => reading.current.forEach((read) => read.controller.abort()), []);

  // The URL records the window the displayed relative range resolved to.
  useEffect(() => {
    if (at === undefined || search.get('at') === at) return;
    pinWindow(search.toString(), at);
    setSearch(
      (now) => {
        const next = new URLSearchParams(now);
        next.set('at', at);
        return next;
      },
      { replace: true, preventScrollReset: true },
    );
  }, [at]);

  // Live: each refresh waits for its list to render, then for that list's support and facets.
  const version = useRef(0);
  const waiting = useRef<Array<() => void>>([]);
  useEffect(() => {
    version.current += 1;
    for (const resolve of waiting.current.splice(0)) resolve();
  }, [data]);
  const advance = useRef(() => {});
  advance.current = () => {
    refresh.current.asked = true;
    if (!search.has('at')) return void revalidator.revalidate();
    const next = new URLSearchParams(search);
    next.delete('at');
    setSearch(next, { replace: true, preventScrollReset: true });
  };
  useEffect(() => {
    if (!live) return;
    let stopped = false;
    let timer: ReturnType<typeof setTimeout>;
    const tick = async () => {
      const seen = version.current;
      advance.current();
      if (version.current === seen) await new Promise<void>((resolve) => waiting.current.push(resolve));
      if (!stopped) await inflight.current.catch(() => undefined);
    };
    const schedule = () => {
      timer = setTimeout(() => void tick().finally(() => stopped || schedule()), LIVE_MS);
    };
    schedule();
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [live]);

  const current = (read: Read<unknown> | undefined) => read !== undefined && read.scope === scope;
  return {
    /** The displayed scope's support, absent until it settles. */
    support: current(support) ? (support as Settled<S>) : undefined,
    /** Each open facet's answer for the displayed scope. */
    facets: Object.fromEntries(facets.flatMap((column) => (current(facetReads[column]) ? [[column, facetReads[column] as Settled<F>]] : []))) as Readonly<Record<string, Settled<F>>>,
    /** A read for the displayed list is in flight. */
    pending: key !== undefined && support?.key !== key,
  };
}

/** What keeps a Live list held while its reader works with it; each starts and ends on its own. */
interface Reading {
  readonly pointer: boolean;
  readonly focus: boolean;
  readonly scroll: boolean;
}
const IDLE: Reading = { pointer: false, focus: false, scroll: false };

/**
 * Keep a Live list's rows still while its reader works with them. While
 * `live` and the pointer is over the list, focus is within it, or it is
 * scrolled, or after a record opens until Resume, the list shows the rows it
 * held when the hold began; Live keeps reading, and `fresh` counts the
 * distinct arrivals the held rows lack, each once across refreshes. Each
 * reason is tracked apart, so one ending never releases another; the last
 * release shows the latest rows. A new tenant, population or list choice
 * (`scope`) shows its own rows at once and ends every hold. Only the pointer
 * moving ends its hold: when the page's layout moves the list from under a
 * still pointer (a chart above it re-reading), the browser reports a leave at
 * the pointer's last position, and the hold stays until the pointer itself
 * moves somewhere outside the list.
 */
export function useLiveHold<T>(latest: T, { live, scope, opened, keys }: { live: boolean; scope: string; opened: boolean; keys: (value: T) => readonly string[] }) {
  const [reading, setReading] = useState<Reading & { readonly scope: string }>({ ...IDLE, scope });
  /** The scope a record was opened in while Live: it holds until Resume or another scope. */
  const [kept, setKept] = useState(opened ? scope : undefined);
  const [wasOpened, setWasOpened] = useState(opened);
  const [held, setHeld] = useState<{ scope: string; value: T; latest: T; arrived: ReadonlySet<string> }>();
  /** Where the pointer last was over the list. */
  const pointerAt = useRef<{ x: number; y: number }>(undefined);
  const track = (event: PointerEvent<HTMLElement>) => void (pointerAt.current = { x: event.clientX, y: event.clientY });
  if (opened !== wasOpened) {
    setWasOpened(opened);
    if (opened) setKept(scope);
  } else if (kept !== undefined && kept !== scope) {
    // Leaving the opened record's scope ends its hold, so a return there shows its rows at once.
    setKept(undefined);
  }
  const reasons = reading.scope === scope ? reading : IDLE;
  if (reading.scope !== scope) setReading({ ...IDLE, scope });
  const holding = live && (reasons.pointer || reasons.focus || reasons.scroll || kept === scope);
  let arrived = held?.arrived ?? new Set<string>();
  if (!holding && held) setHeld(undefined);
  else if (holding && held?.scope !== scope) setHeld({ scope, value: latest, latest, arrived: new Set() });
  else if (holding && held && held.latest !== latest) {
    const seen = new Set(keys(held.value));
    arrived = new Set([...held.arrived, ...keys(latest).filter((key) => !seen.has(key))]);
    setHeld({ ...held, latest, arrived });
  }
  const shown = holding && held?.scope === scope ? held.value : latest;
  const reason = (change: Partial<Reading>) => setReading((now) => ({ ...(now.scope === scope ? now : { ...IDLE, scope }), ...change }));
  const scrolled = (element: HTMLElement) => element.scrollTop > 0 || element.scrollLeft > 0;
  return {
    shown,
    holding,
    fresh: shown === latest ? 0 : arrived.size,
    /** Release every hold and show the latest rows. */
    resume: () => {
      setReading({ ...IDLE, scope });
      setKept(undefined);
      setHeld(undefined);
    },
    /** Handlers for the list's scrolling region. */
    region: {
      onPointerEnter: (event: PointerEvent<HTMLElement>) => {
        track(event);
        reason({ pointer: true });
      },
      onPointerMove: track,
      onPointerLeave: (event: PointerEvent<HTMLElement>) => {
        const still = pointerAt.current?.x === event.clientX && pointerAt.current?.y === event.clientY;
        if (!still) return reason({ pointer: false });
        // The list moved, not the pointer: the reader's next move says whether it is still over the list.
        const region = event.currentTarget;
        region.ownerDocument.addEventListener('pointermove', (move) => reason({ pointer: region.contains(move.target as Node) }), { once: true });
      },
      onFocus: () => reason({ focus: true }),
      onBlur: (event: FocusEvent<HTMLElement>) => reason({ focus: event.currentTarget.contains(event.relatedTarget as Node | null) }),
      onScroll: (event: UIEvent<HTMLElement>) => reason({ scroll: scrolled(event.currentTarget) }),
    },
  };
}

/** Each facet of `columns` whose own read was refused or failed, though its envelope succeeded, with its problem: shown beside its counted siblings, never dropped. */
export function failedRails(columns: readonly string[], read: Readonly<Record<string, FacetRailProps | undefined>>): { readonly column: string; readonly problem: Problem }[] {
  return columns.flatMap((column) => {
    const result = read[column]?.result;
    return result?.state === 'error' || result?.state === 'denied' ? [{ column, problem: result.problem }] : [];
  });
}

/** One rail of the facets read apart, in `columns` order; none when nothing has been counted yet. */
export function mergedRail(columns: readonly string[], read: Readonly<Record<string, FacetRailProps | undefined>>): FacetRailProps | undefined {
  const counted = columns.map((column) => read[column]).filter((f): f is FacetRailProps => f?.result.state === 'populated' || f?.result.state === 'empty');
  if (!counted.length) return undefined;
  const facets = counted.flatMap((f) => ('data' in f.result ? f.result.data.facets : []));
  return { input: { ...counted[0].input, facets: facets.map((f) => f.column) }, result: { state: 'populated', data: { facets } } };
}
