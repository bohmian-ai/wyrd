// @vitest-environment node
import { expect, test } from 'vitest';
import { explain } from './DeliveryHistory';

test('an unusable connection is never said to be removed when it may only not match', () => {
  expect(explain({ outcome: 'failed', reason: 'connection_unavailable' }, 'http')).toBe(
    'The connection is missing or disabled, or its settings no longer match this delivery. Nothing was sent. Wyrd will not retry it.',
  );
});

test.each(['retired_reason', 'constructor', null])('a recorded reason nobody defines (%s) says only that it failed', (reason) => {
  expect(explain({ outcome: 'failed', reason }, 'slack')).toBe('Delivery did not succeed. Wyrd will not retry it.');
});
