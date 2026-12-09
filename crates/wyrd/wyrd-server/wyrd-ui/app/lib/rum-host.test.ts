import { expect, test } from 'vitest';
import { readRum, rumHref, rumResolved } from './rum-host';

const FROM = '2026-11-30T12:00:00.000Z';
const TO = '2026-12-01T12:00:00.000Z';

test('a URL names only the state its tab can show', () => {
  // A page filter belongs to Sessions and a list cursor never to Performance.
  expect(readRum(new URLSearchParams(`app=shop&from=${FROM}&to=${TO}&tab=performance&page=/a&cursor=c`))).toEqual({ app: 'shop', range: '24h', from: FROM, to: TO, tab: 'performance', page: undefined, cursor: undefined, session: undefined, event_cursor: undefined, error: undefined });
  // A group is only an Errors type and message pair, and an open error wins over a session and its timeline page.
  const errors = readRum(new URLSearchParams('tab=errors&error_type=TypeError&message=&occurrence_cursor=o&session=s&event_cursor=e&error=x'));
  expect([errors.error_type, errors.message, errors.occurrence_cursor, errors.session, errors.event_cursor, errors.error]).toEqual(['TypeError', '', 'o', undefined, undefined, 'x']);
  expect(readRum(new URLSearchParams('tab=errors&error_type=TypeError')).error_type).toBeUndefined();
  expect(readRum(new URLSearchParams('tab=sessions&error_type=TypeError&message=m')).error_type).toBeUndefined();
  expect(readRum(new URLSearchParams('event_cursor=e')).event_cursor).toBeUndefined();
  expect(readRum(new URLSearchParams('range=2y&tab=nope')).range).toBe('24h');
});

test('a URL without a window resolves one at the instant it is opened, and keeps it after', () => {
  const now = Date.parse(TO);
  expect(rumResolved(new URL('http://ui.test/t/k/rum?app=shop&range=1h'), now)).toBe(`/t/k/rum?app=shop&range=1h&from=${encodeURIComponent('2026-12-01T11:00:00.000Z')}&to=${encodeURIComponent(TO)}`);
  expect(rumResolved(new URL(`http://ui.test/t/k/rum?from=${FROM}&to=${TO}`), now)).toBeNull();
  expect(rumHref('/t/k', { app: 'shop', range: '24h', from: FROM, to: TO, tab: 'sessions' })).toBe(`/t/k/rum?${new URLSearchParams({ app: 'shop', from: FROM, to: TO })}`);
});
