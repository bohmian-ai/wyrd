/**
 * The supporting reads of the Observe and Verify boards: everything beside
 * the list that counts the same population. The first HTML reads them in the
 * page load; a client navigation or refresh reads them from the page's
 * `support` route instead, which the browser cancels by closing its request.
 */
import type { RequestEvent } from '@sveltejs/kit';
import {
  loadExecutionCharts,
  loadFacetRail,
  loadLogTimeline,
  loadMetricNames,
  loadTraceOverview,
  verifierLabels,
  type ChartProps,
  type ExecutionChartsProps,
  type FacetRailInput,
  type Filter,
  type FacetRailProps,
  type LoadContext
} from 'wyrd-ai-ui/loaders';
import type { ObserveState } from '$lib/observe-host';

/**
 * Observe's overview, timeline and metric names for `state`'s signal, under
 * the rail's checked filter, each read independently. Only Metrics counts
 * its rail here, for its Service and Card choices; a Traces or Logs facet is
 * read on its own when the reader opens it.
 */
export async function observeSupport(state: ObserveState, rail: FacetRailInput, context: LoadContext) {
  const filter = { where: rail.where, where_sql: rail.where_sql };
  const [overview, timeline, facets, metrics] = await Promise.all([
    state.signal === 'traces' ? loadTraceOverview(filter, context) : undefined,
    state.signal === 'logs' ? loadLogTimeline(filter, context) : undefined,
    state.signal === 'metrics' ? loadFacetRail(rail, context) : undefined,
    state.signal === 'metrics' ? loadMetricNames(filter, context) : undefined
  ]);
  return { overview, timeline, facets, metrics };
}

/** The Verifier UIDs the counted facets and the ranked chart show. */
function shownVerifiers(facets: readonly FacetRailProps[], charts?: ExecutionChartsProps): unknown[] {
  const counted = facets.flatMap((facet) => (facet.result.state === 'populated' || facet.result.state === 'empty' ? facet.result.data.facets : []));
  const verifiers = counted.filter((facet) => facet.column === 'verifier_card_uid').flatMap((facet) => facet.values.rows.map((row) => row[0]));
  return [...verifiers, ...(charts?.verifierSeries.top ?? [])];
}

/** Verify's facets by column, each its own read under the same population, with the Verifiers they show named. */
export type VerifyFacets = { readonly facets: Readonly<Record<string, FacetRailProps>>; readonly labels: Readonly<Record<string, string>> };

/**
 * Verify's charts over the population `where` selects and the facets `rails`
 * count over the same population, every
 * read independent, with the Verifiers they show named by one UID lookup
 * after them. Without `charts`, only the facets: what opening one reads.
 */
export async function verifySupport(where: readonly Filter[], rails: readonly FacetRailInput[], context: LoadContext): Promise<VerifyFacets & { readonly charts: VerifyCharts }>;
export async function verifySupport(where: readonly Filter[], rails: readonly FacetRailInput[], context: LoadContext, charts: false): Promise<VerifyFacets>;
export async function verifySupport(where: readonly Filter[], rails: readonly FacetRailInput[], context: LoadContext, charts = true): Promise<VerifyFacets & { readonly charts?: VerifyCharts }> {
  const [counted, drawn] = await Promise.all([Promise.all(rails.map((rail) => loadFacetRail(rail, context))), charts ? loadExecutionCharts({ where }, context) : undefined]);
  const labels = await verifierLabels(shownVerifiers(counted, drawn), context);
  const facets = Object.fromEntries(rails.map((rail, index) => [rail.facets[0], counted[index]]));
  if (!drawn) return { facets, labels };
  const verifierChart = ranked(drawn, labels);
  return { facets, charts: { verdicts: drawn.verdicts, verifiers: verifierChart.chart, verifierSeries: verifierChart.order, bucket: drawn.bucket }, labels };
}

/** Verify's two charts as the page draws them: the Verifier series named, in the server's rank order. */
export interface VerifyCharts {
  readonly verdicts: ChartProps;
  readonly verifiers: ChartProps;
  readonly verifierSeries: readonly string[];
  readonly bucket?: number;
}

/**
 * The Verifier chart with its series named: each Verifier the server ranked
 * among the largest reads its name, or its name and version when two of them
 * share a name, or its Card UID when the host could not name it; the others
 * read as one `N more` series. `order` is the server's rank order.
 */
function ranked(charts: ExecutionChartsProps, names: Readonly<Record<string, string>>): { readonly chart: ChartProps; readonly order: readonly string[] } {
  const { verifiers: chart, verifierSeries } = charts;
  const read = chart.result;
  if (read.state !== 'populated') return { chart, order: [] };
  const top = verifierSeries.top.map((uid) => names[uid] ?? uid);
  const short = top.map((name) => name.split('@')[0]);
  const series = new Map(verifierSeries.top.map((uid, index) => [uid, short.indexOf(short[index]) === short.lastIndexOf(short[index]) ? short[index] : top[index]]));
  const rest = verifierSeries.more ? `${verifierSeries.more} more` : undefined;
  const verifier = read.data.columns.findIndex((column) => column.name === 'verifier');
  const rows = read.data.rows.map((row) => row.map((value, index) => (index === verifier ? (value === null ? rest : series.get(String(value))) : value)));
  return { chart: { ...chart, result: { ...read, data: { ...read.data, rows } } }, order: [...series.values(), ...(rest ? [rest] : [])] };
}

/** The connection a request arrived on, as the Node adapter exposes it. */
interface Connection {
  once(event: 'close', listener: () => void): unknown;
  off(event: 'close', listener: () => void): unknown;
}

/**
 * Run `read` with a signal that aborts when the browser closes the request's
 * connection, as it does when it cancels the fetch. The Node adapter aborts
 * `request.signal` only while the request body is still arriving, so a GET
 * the browser abandons would otherwise read to the end. The listener is
 * removed once `read` settles, so a kept-alive connection gathers none.
 */
export async function untilDeparted<T>(event: Pick<RequestEvent, 'request' | 'platform'>, read: (signal: AbortSignal) => Promise<T>): Promise<T> {
  const departed = new AbortController();
  const socket = (event.platform as { req?: { socket?: Connection } } | undefined)?.req?.socket;
  const leave = () => departed.abort(new DOMException('The browser closed the request.', 'AbortError'));
  socket?.once('close', leave);
  try {
    return await read(AbortSignal.any([event.request.signal, departed.signal]));
  } finally {
    socket?.off('close', leave);
  }
}
