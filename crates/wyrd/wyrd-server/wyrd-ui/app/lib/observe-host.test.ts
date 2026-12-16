/** Observe handoffs: a span's logs and the one tenant trace path. */
import { expect, test } from 'vitest';
import { readState, spanLogs, step, traceHref, type ObserveState } from './observe-host';

const list: ObserveState = {
  ...readState(new URLSearchParams()),
  signal: 'traces',
  mode: 'spans',
  last: '6h',
  at: '2026-12-16T09:00:00.000Z',
  live: true,
  where: [
    { column: 'service_name', value: 'api' },
    { column: 'name', value: 'GET /' },
    { column: 'span_id', value: 'aaaa', not: true },
    { column: 'trace_id', value: 'old' },
  ],
  where_sql: "name = 'x'",
  group: 'name',
  columns: ['name'],
  sort: { column: 'duration_nano', desc: true },
  page: { after: ['x'] },
};

test('a span opens its own logs over the same time with unrelated filters and Live kept', () => {
  const logs = spanLogs(list, 't1', 's1');
  expect(logs).toMatchObject({ signal: 'logs', last: '6h', at: '2026-12-16T09:00:00.000Z', live: true, where_sql: '' });
  // The Logs-readable Service filter stays; the span-only name filter and both opposite id filters go.
  expect(logs.where).toEqual([
    { column: 'service_name', value: 'api' },
    { column: 'trace_id', value: 't1' },
    { column: 'span_id', value: 's1' },
  ]);
  expect([logs.group, logs.columns, logs.page, logs.sort]).toEqual([undefined, undefined, undefined, undefined]);
  expect(step(list, { name: 'record.logs', input: { trace_id: 't1', span_id: 's1' } }, '')).toEqual({ state: logs });
});

test('every trace intent opens one encoded tenant path over fixed bounds returning to the exact list', () => {
  const back = '/t/acme%20co/observe?last=6h&at=2026-12-16T09%3A00%3A00.000Z&facets=name';
  const href = traceHref('/t/acme%20co', 'ab/cd', { from: '2026-12-16T03:00:00.000Z', to: '2026-12-16T09:00:00.000Z' }, back, 's1');
  const url = new URL(href, 'http://ui');
  expect(url.pathname).toBe('/t/acme%20co/observe/traces/ab%2Fcd');
  expect(Object.fromEntries(url.searchParams)).toEqual({ from: '2026-12-16T03:00:00.000Z', to: '2026-12-16T09:00:00.000Z', back, span: 's1' });
  expect(new URL(traceHref('/t/a', 't', { from: 'f', to: 't' }, '/t/a/observe'), 'http://ui').searchParams.has('span')).toBe(false);
});
