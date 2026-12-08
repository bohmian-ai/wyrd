/**
 * The Verify and Observe boards' browser-side reads beside their list. The
 * route loader reads only the list, so paging, sorting, grouping and columns
 * cost one list read. Population support (charts, overview, counts) is read
 * from the board's `support` route when its population changes, each opened
 * facet is read on its own, and Live re-reads the list and then its support
 * on a serialized cadence. A newer read cancels the one it supersedes and
 * leaving the page cancels what is in flight.
 */
import { useCallback, useEffect, useRef, useState } from 'react';
import { useRevalidator } from 'react-router';
import { wyrdProblem, type FacetRailProps, type Problem } from 'wyrd-ai-ui/loaders';

/** How often Live re-reads the board. */
export const LIVE_MS = 10_000;

/** The answer of one support read: its value, or the server's problem. */
export type Settled<T> = { readonly value?: T; readonly problem?: Problem };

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

/**
 * The support read at `href()` for the population `key` names: read when the
 * key changes and again on `reload`. The previous value stays shown while its
 * successor is read; `pending` says it belongs to another population.
 */
export function useSupport<T>(key: string | undefined, href: () => string | undefined) {
  const [settled, setSettled] = useState<Settled<T> & { key?: string }>({});
  const [reading, setReading] = useState<string>();
  const controller = useRef<AbortController>(undefined);
  const latest = useRef({ key, href });
  latest.current = { key, href };

  const reload = useCallback((): Promise<void> => {
    controller.current?.abort();
    const { key: at, href: target } = latest.current;
    const url = target();
    if (at === undefined || url === undefined) {
      setSettled({});
      return Promise.resolve();
    }
    const mine = (controller.current = new AbortController());
    setReading(at);
    return readJson<T>(url, mine.signal).then(
      (value) => {
        if (controller.current !== mine) return;
        setSettled({ value, key: at });
        setReading(undefined);
      },
      (error: unknown) => {
        if (mine.signal.aborted || controller.current !== mine) return;
        setSettled({ problem: problemOf(error), key: at });
        setReading(undefined);
      },
    );
  }, []);

  useEffect(() => void reload(), [key, reload]);
  useEffect(() => () => controller.current?.abort(), []);
  return { value: settled.value, problem: settled.problem, pending: reading !== undefined && reading !== settled.key, reload };
}

/**
 * Facets read one at a time: `open` reads a column's counts at `href(column)`
 * alone, `close` cancels and drops it, and `reload` reads every open one again
 * (a new population, a Live refresh). A superseded read never replaces its
 * successor.
 */
export function useFacetReads<T>(href: (column: string) => string | undefined) {
  const [reads, setReads] = useState<Readonly<Record<string, Settled<T>>>>({});
  const controllers = useRef(new Map<string, AbortController>());
  const latest = useRef(href);
  latest.current = href;

  const read = useCallback((column: string): Promise<void> => {
    controllers.current.get(column)?.abort();
    const url = latest.current(column);
    if (url === undefined) return Promise.resolve();
    const mine = new AbortController();
    controllers.current.set(column, mine);
    const keep = (settled: Settled<T>) => controllers.current.get(column) === mine && setReads((all) => ({ ...all, [column]: settled }));
    return readJson<T>(url, mine.signal)
      .then(
        (value) => void keep({ value }),
        (error: unknown) => void (mine.signal.aborted || keep({ problem: problemOf(error) })),
      )
      .finally(() => controllers.current.get(column) === mine && controllers.current.delete(column));
  }, []);

  const close = useCallback((column: string) => {
    controllers.current.get(column)?.abort();
    controllers.current.delete(column);
    setReads(({ [column]: _, ...rest }) => rest);
  }, []);

  useEffect(() => () => controllers.current.forEach((each) => each.abort()), []);
  return { reads, open: read, close, reload: (columns: readonly string[]) => Promise.all(columns.map(read)) };
}

/**
 * While `live`, re-read the route's loaders every `LIVE_MS`, then `after`
 * (the board's support) once the new list has rendered. Each refresh is
 * timed from the end of the last, so slow reads never overlap; pausing or
 * leaving stops the next one. `data` is the route's loader data, whose
 * change marks the new list rendered.
 */
export function useLive(live: boolean, data: unknown, after: () => Promise<unknown>) {
  const revalidator = useRevalidator();
  const version = useRef(0);
  const waiting = useRef<Array<() => void>>([]);
  useEffect(() => {
    version.current += 1;
    const resolved = waiting.current;
    waiting.current = [];
    for (const resolve of resolved) resolve();
  }, [data]);

  const latest = useRef({ revalidator, after });
  latest.current = { revalidator, after };

  useEffect(() => {
    if (!live) return;
    let stopped = false;
    let timer: ReturnType<typeof setTimeout>;
    const refresh = async () => {
      const seen = version.current;
      await latest.current.revalidator.revalidate();
      if (version.current === seen) await new Promise<void>((resolve) => waiting.current.push(resolve));
      if (!stopped) await latest.current.after();
    };
    const tick = () => {
      timer = setTimeout(() => void refresh().finally(() => stopped || tick()), LIVE_MS);
    };
    tick();
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [live]);
}

/** One rail of the facets read apart, in `columns` order; none when nothing has been counted yet. */
export function mergedRail(columns: readonly string[], read: Readonly<Record<string, FacetRailProps | undefined>>): FacetRailProps | undefined {
  const counted = columns.map((column) => read[column]).filter((f): f is FacetRailProps => f?.result.state === 'populated' || f?.result.state === 'empty');
  if (!counted.length) return undefined;
  const facets = counted.flatMap((f) => ('data' in f.result ? f.result.data.facets : []));
  return { input: { ...counted[0].input, facets: facets.map((f) => f.column) }, result: { state: 'populated', data: { facets } } };
}
