import { expect, test } from 'vitest';
import type { MetricsQueryResponse } from '@spa/generated/contracts';
import { linePlot, panelReads } from './performance';
import { SECTIONS, parsePerformanceSearch, parseServerTraceSearch } from './performance-search';

test('every view fits one batch: at most 16 panel reads and none repeated', () => {
  for (const { id } of SECTIONS) {
    for (const replica of [undefined, 'replica-b']) {
      const reads = panelReads(id, replica);
      expect(reads.length, `${id} ${replica}`).toBeLessThanOrEqual(16);
      expect(new Set(reads.map((read) => JSON.stringify(read))).size, `${id} ${replica}`).toBe(reads.length);
      expect(reads).toContainEqual({ panel: 'fleet_replicas' });
    }
  }
});

test('a selected replica scopes the charts and leaves every table fleet-wide', () => {
  const scoped = (section: (typeof SECTIONS)[number]['id']) =>
    panelReads(section, 'replica-b').flatMap(({ panel, replica }) => (replica ? [panel] : []));
  const tables = ['fleet_replicas', 'memory_pools', 'memory_pool_peaks', 'verification_failures', 'bifrost_refusals', 'gateway_failures'];
  for (const { id } of SECTIONS) {
    expect(scoped(id).length, id).toBeGreaterThan(0);
    expect(scoped(id).filter((panel) => tables.includes(panel)), id).toEqual([]);
    expect(panelReads(id, 'replica-b').map(({ panel }) => panel)).toEqual(expect.arrayContaining(panelReads(id, undefined).map(({ panel }) => panel)));
  }
});

test('a step without a sample is a gap, and the newest sample is inside the plot', () => {
  const series = { labels: { replica: 'replica-a' }, points: [{ t: 0, v: 4 }, { t: 120, v: 8 }] };
  const answer = { from: '1970-01-01T00:00:00Z', to: '1970-01-01T00:02:00Z', step_seconds: 60, panels: [] } as unknown as MetricsQueryResponse;
  const plot = linePlot(answer, [{ label: 'replica-a', series: series as never, color: 0 }], 2);
  expect(plot.series[0].points.map(({ value }) => value)).toEqual([2, null, 4]);
  expect(Date.parse(plot.to)).toBeGreaterThan(120_000);
});

test('an address keeps only what the page knows, and defaults are left out', () => {
  expect(parsePerformanceSearch({ section: 'overview', range: '6h', replica: '' })).toEqual({});
  expect(parsePerformanceSearch({ section: 'nowhere', range: '90d', replica: 42 })).toEqual({ replica: '42' });
  expect(parseServerTraceSearch({ section: 'bifrost', range: '1h', view: 'tree', span: 'ab' })).toEqual({
    section: 'bifrost',
    range: '1h',
    view: 'tree',
    span: 'ab',
  });
});
