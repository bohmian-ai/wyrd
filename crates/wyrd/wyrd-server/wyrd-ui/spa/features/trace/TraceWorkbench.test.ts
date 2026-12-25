import { expect, test } from 'vitest';
import type { TraceSpanSummary } from '@spa/generated/contracts';
import { defaultSpanId } from './TraceWorkbench';

const span = (id: string, parent: string | null, over: Partial<TraceSpanSummary> = {}) =>
  ({ span_id: id, parent_span_id: parent, status_code: 1, matched: false, ...over }) as TraceSpanSummary;

test('a trace opens on its search match, then its first error, then its root', () => {
  const failed = { status_code: 2 };
  const matched = { matched: true };
  // The child is listed before its parent, so list order alone would pick the wrong root.
  expect(defaultSpanId([span('child', 'root'), span('root', null)])).toBe('root');
  expect(defaultSpanId([span('root', null), span('bad', 'root', failed), span('worse', 'root', failed)])).toBe('bad');
  expect(defaultSpanId([span('root', null), span('bad', 'root', failed), span('hit', 'root', matched)])).toBe('hit');
  // A search matching every span singles out none.
  expect(defaultSpanId([span('root', null, matched), span('bad', 'root', { ...failed, ...matched })])).toBe('bad');
  expect(defaultSpanId([])).toBeUndefined();
});
