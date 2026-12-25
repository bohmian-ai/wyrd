import { QueryClient } from '@tanstack/react-query';
import { expect, test } from 'vitest';
import type { HomeServiceSummary, ObserveMetricSeriesRequest, ObserveMetricSeriesResponse } from '@spa/generated/contracts';
import { pageRange, parseObserveSearch, parseUsageSearch } from '@spa/lib/investigation';
import { observeMetricSeriesQueryOptions } from '@spa/lib/queries';
import { pagesBefore, rumTabOf, trendIntervalMs, trendPoints } from './BrowserRumView';
import { aggregationsFor, plotQueries, plotRequests, seriesRequest, seriesSummary } from './MetricsView';
import { sortServices } from './OverviewView';
import { fmtInterval } from './shared';

const service = (service_name: string, error_percent: number, p95_ms: number | null): HomeServiceSummary => ({
  service_name,
  operations: 10,
  errors: 0,
  error_percent,
  p95_ms,
});

test('services sort by any column, with an unmeasured latency always last', () => {
  const services = [service('b', 0, null), service('a', 0, 20), service('c', 5, 10)];
  const names = (...sort: Parameters<typeof sortServices>) => sortServices(...sort).map((each) => each.service_name);
  expect(names(services, { key: 'error_percent', dir: 'desc' })).toEqual(['c', 'a', 'b']);
  expect(names(services, { key: 'p95_ms', dir: 'desc' })).toEqual(['a', 'c', 'b']);
  expect(names(services, { key: 'p95_ms', dir: 'asc' })).toEqual(['c', 'a', 'b']);
  expect(names(services, { key: 'service_name', dir: 'desc' })).toEqual(['c', 'b', 'a']);
});

test('bucket widths read in their largest whole unit', () => {
  expect([30_000, 90_000, 300_000, 3_600_000, 86_400_000, 250].map(fmtInterval)).toEqual([
    '30s',
    '90s',
    '5 min',
    '1 h',
    '1 d',
    '250 ms',
  ]);
});

test('a Browser RUM link opens the tab holding what it selects', () => {
  expect(rumTabOf({})).toBe('performance');
  expect(rumTabOf({ rumSession: 's' })).toBe('sessions');
  expect(rumTabOf({ rumError: '', rumErrorType: 'TypeError' })).toBe('errors');
  expect(rumTabOf({ rumTab: 'performance', rumSession: 's' })).toBe('performance');
});

test('a page filter belongs to sessions', () => {
  expect(parseObserveSearch({ tab: 'rum', rumTab: 'sessions', rumPage: '/cart' })).toMatchObject({ ok: true, value: { rumPage: '/cart' } });
  expect(parseObserveSearch({ tab: 'rum', rumTab: 'errors', rumPage: '/cart' })).toMatchObject({ ok: false });
});

test('a page knows its position only when its cursor was followed', () => {
  expect(pagesBefore([], undefined)).toBe(0);
  expect(pagesBefore(['a', 'b'], 'b')).toBe(2);
  expect(pagesBefore(['a'], 'linked')).toBeUndefined();
});

test('a page names its rows by position, or only counts them when its position is unknown', () => {
  expect(pageRange(31, 1, 81)).toBe('51–81 of 81');
  expect(pageRange(50, 0)).toBe('1–50');
  expect(pageRange(12, undefined)).toBe('12 rows');
  expect(pageRange(0, 0, 0)).toBe('0 of 0');
});

test('unmeasured trend buckets are gaps, not bridged lines', () => {
  const point = (at: string, p75: number) => ({ at, p75, measured_views: 1 });
  // Six hours are read in five-minute buckets, though these two points alone would suggest twenty.
  const range = { from: '2025-01-01T00:00:00.000Z', to: '2025-01-01T06:00:00.000Z' };
  const points = trendPoints([point('2025-01-01T00:20:00.000Z', 2), point('2025-01-01T00:40:00.000Z', 4)], range);
  expect(points.map(({ value }) => value)).toEqual([null, null, null, null, 2, null, null, null, 4]);
  expect(points[5]?.at).toBe('2025-01-01T00:25:00.000Z');
  expect(trendPoints([], range)).toEqual([]);
});

test('a trend uses the finest server bucket that divides its window into at most 200 whole buckets', () => {
  const start = Date.UTC(2025, 0, 1);
  const width = (minutes: number) =>
    trendIntervalMs({ from: new Date(start).toISOString(), to: new Date(start + minutes * 60_000).toISOString() }) / 60_000;
  // A partial 201st bucket does not widen them, as in the server's whole-number division.
  expect([60, 200.5, 201, 1_005, 3_015, 12_060, 72_360, 1_000_000].map(width)).toEqual([1, 1, 5, 15, 60, 360, 1_440, 1_440]);
});

test('a metric summary ignores intervals without samples', () => {
  const at = '2025-01-01T00:00:00Z';
  const points = [3, 0, 7, null].map((value) => ({ bucket_start: at, value, sample_count: 1 }));
  expect(seriesSummary(points)).toEqual({ latest: 7, min: 0, max: 7 });
  expect(seriesSummary(points.slice(3))).toBeNull();
});

test('a histogram offers no smallest or largest value', () => {
  expect(aggregationsFor('histogram')).not.toContain('min');
  expect(aggregationsFor('histogram')).toContain('p95');
  expect(aggregationsFor('gauge')).toContain('max');
});

test('only an ungrouped histogram without a chosen measure reads every percentile', () => {
  const range = { from: '2025-01-01T00:00:00Z', to: '2025-01-01T01:00:00Z' };
  const measures = (type: string | undefined, search = {}) =>
    plotRequests({ ...range, ...search }, 'latency', type).map(({ aggregation }) => aggregation);
  // The unnamed one is the server's default, the mean.
  expect(measures('histogram')).toEqual(['p95', 'p50', 'p99', undefined]);
  expect(measures('histogram', { agg: 'p99' })).toEqual(['p99']);
  expect(measures('histogram', { groupBy: ['service_name'] })).toEqual(['p95']);
  expect(measures('histogram', { groupBy: ['service_name'], agg: 'avg' })).toEqual(['avg']);
  expect(measures('gauge')).toEqual([undefined]);
  expect(measures(undefined)).toEqual([undefined]);
});

test('a metric linked by name takes its type only from its own scope, whichever instrument was viewed first', () => {
  const linked = { from: '2025-01-01T00:00:00Z', to: '2025-01-01T01:00:00Z', metric: 'latency' };
  const percentiles = ['p95', 'p50', 'p99', undefined];
  const histogram = { search: { ...linked, service: ['api'] }, metric_type: 'histogram', reads: percentiles };
  const gauge = { search: { ...linked, service: ['worker'] }, metric_type: 'gauge', reads: [undefined] };
  for (const order of [
    [histogram, gauge],
    [gauge, histogram],
  ]) {
    const client = new QueryClient();
    const measures = (search: Parameters<typeof plotQueries>[3]) =>
      plotQueries(client, 'acme', 'user', search).map(({ queryKey }) => (queryKey.at(-1) as ObserveMetricSeriesRequest).aggregation);
    for (const { search, metric_type, reads } of order) {
      // Until its own read answers, the type is unknown and only the default is read.
      expect(measures(search)).toEqual([undefined]);
      client.setQueryData(observeMetricSeriesQueryOptions('acme', 'user', seriesRequest(search, 'latency')).queryKey, {
        metric_name: 'latency',
        metric_type,
      } as ObserveMetricSeriesResponse);
      expect(measures(search)).toEqual(reads);
      // Another window is another scope, and a chosen identity names its own type.
      expect(measures({ ...search, to: '2025-01-01T02:00:00Z' })).toEqual([undefined]);
      expect(measures({ ...search, identity: { metric_name: 'latency', metric_type: 'gauge' } })).toEqual([undefined]);
      expect(measures({ ...search, identity: { metric_name: 'latency', metric_type: 'histogram' } })).toEqual(percentiles);
    }
    client.clear();
  }
});

test('each list accepts only its own columns', () => {
  expect(parseObserveSearch({ tab: 'traces', cols: ['start', 'errors'] })).toMatchObject({ ok: true });
  expect(parseObserveSearch({ tab: 'spans', cols: ['start', 'errors'] })).toMatchObject({ ok: false });
  expect(parseObserveSearch({ tab: 'logs', cols: ['body', 'time'] })).toMatchObject({ ok: true, value: { cols: ['body', 'time'] } });
});

test('a usage link names a real month and a known view, and nothing else', () => {
  expect(parseUsageSearch({ month: '2026-11', view: 'table' })).toMatchObject({ ok: true, value: { month: '2026-11', view: 'table' } });
  expect(parseUsageSearch({ billing: 'returned' })).toMatchObject({ ok: true, value: { billing: 'returned' } });
  for (const refused of [{ month: '2026-13' }, { month: 'november' }, { view: 'csv' }, { billing: 'paid' }, { source: 'logs' }]) {
    expect(parseUsageSearch(refused)).toMatchObject({ ok: false });
  }
});
