/** Verify host codecs: execution trace links. */
import { expect, test } from 'vitest';
import { executionTraceHref } from './verify-host';

test('an execution opens its trace on the tenant trace page with its span, never the list', () => {
  const now = Date.parse('2026-12-16T09:00:00.000Z');
  const href = new URL(executionTraceHref('/t/a', 't1', now, 's1'), 'http://ui');
  expect(href.pathname).toBe('/t/a/observe/traces/t1');
  expect(href.searchParams.get('span')).toBe('s1');
  expect([href.searchParams.get('from'), href.searchParams.get('to')]).toEqual(['2026-11-16T09:00:00.000Z', '2026-12-16T09:00:00.000Z']);
  expect(new URL(executionTraceHref('/t/a', 't1', now), 'http://ui').searchParams.has('span')).toBe(false);
});
