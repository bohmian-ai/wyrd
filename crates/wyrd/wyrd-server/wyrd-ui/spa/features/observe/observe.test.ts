import { expect, test } from 'vitest';
import type { HomeServiceSummary } from '@spa/generated/contracts';
import { parseObserveSearch } from '@spa/lib/investigation';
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

test('each list accepts only its own columns', () => {
  expect(parseObserveSearch({ tab: 'traces', cols: ['start', 'errors'] })).toMatchObject({ ok: true });
  expect(parseObserveSearch({ tab: 'spans', cols: ['start', 'errors'] })).toMatchObject({ ok: false });
  expect(parseObserveSearch({ tab: 'logs', cols: ['body', 'time'] })).toMatchObject({ ok: true, value: { cols: ['body', 'time'] } });
});
