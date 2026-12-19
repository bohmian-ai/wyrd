// @vitest-environment node
import { expect, test } from 'vitest';
import { computeWaves, type RecordedRequest } from '../app/lib/spa-recorder';

test('recorder wave computation detects an extra sequential request and a delayed sibling', () => {
  const parallel: RecordedRequest[] = [
    { id: 1, method: 'GET', path: '/v1/tenants/a/principals/me', startMs: 10, endMs: 50, status: 200, failed: false, cancelled: false },
    { id: 2, method: 'GET', path: '/v1/tenants/a/principals/u/credentials?limit=50', startMs: 12, endMs: 55, status: 200, failed: false, cancelled: false },
    { id: 3, method: 'GET', path: '/auth/browser/methods?tenant=a', startMs: 14, endMs: 48, status: 200, failed: false, cancelled: false },
    { id: 4, method: 'GET', path: '/auth/browser/session', startMs: 15, endMs: 52, status: 200, failed: false, cancelled: false },
  ];
  expect(computeWaves(parallel)).toHaveLength(1);
  expect(computeWaves(parallel)[0].requests).toHaveLength(4);

  // Adding a sequential extra request — even touching endMs === startMs — creates a second wave.
  const withExtra: RecordedRequest[] = [
    ...parallel,
    { id: 5, method: 'GET', path: '/v1/tenants/a/access/counts', startMs: 55, endMs: 110, status: 200, failed: false, cancelled: false },
  ];
  const extraWaves = computeWaves(withExtra);
  expect(extraWaves).toHaveLength(2);
  expect(extraWaves[1].requests[0].path).toBe('/v1/tenants/a/access/counts');

  // Deliberately delaying a sibling keeps it visibly stretched inside the wave until it finishes.
  const delayedSibling: RecordedRequest[] = [
    ...parallel.slice(0, 3),
    { id: 4, method: 'GET', path: '/auth/browser/session', startMs: 15, endMs: 450, status: 200, failed: false, cancelled: false },
  ];
  const delayedWaves = computeWaves(delayedSibling);
  expect(delayedWaves).toHaveLength(1);
  expect(delayedWaves[0].endMs - delayedWaves[0].startMs).toBeGreaterThanOrEqual(400);
});
