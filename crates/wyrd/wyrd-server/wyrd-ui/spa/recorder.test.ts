// @vitest-environment node
import { expect, test } from 'vitest';
import {
  assertIntervalsOverlap,
  assertRequestBudget,
  categorizeRequest,
  computeWaves,
  sanitizePath,
  type RecordedRequest,
} from '../tests/support/recorder';

function req(
  id: number,
  path: string,
  startMs: number,
  endMs: number,
  overrides: Partial<RecordedRequest> = {},
): RecordedRequest {
  const method = overrides.method ?? 'GET';
  return {
    id,
    method,
    path,
    category: overrides.category ?? categorizeRequest(method, path, overrides.resourceType ?? ''),
    resourceType: overrides.resourceType ?? 'fetch',
    redirectedFrom: overrides.redirectedFrom ?? false,
    startMs,
    endMs,
    status: overrides.status ?? 200,
    failed: overrides.failed ?? false,
    cancelled: overrides.cancelled ?? false,
  };
}

test('recorder separates JS module, static asset, selected-session, and product categories and redacts sensitive query params', () => {
  expect(categorizeRequest('GET', '/assets/AccountPage-abc123.js', 'script')).toBe('module');
  expect(categorizeRequest('GET', '/assets/AccountPage-abc123.js', '')).toBe('module');
  expect(categorizeRequest('GET', '/assets/index-abc123.css', 'stylesheet')).toBe('asset');
  expect(categorizeRequest('GET', '/assets/inter-latin-400.woff2', 'font')).toBe('asset');
  expect(categorizeRequest('GET', '/auth/browser/session?tenant=board-a', 'fetch')).toBe('session');
  expect(categorizeRequest('GET', '/auth/browser/session', 'fetch')).toBe('product');
  expect(categorizeRequest('GET', '/v1/tenants/board-a/principals/me', 'fetch')).toBe('product');
  expect(categorizeRequest('GET', '/favicon.ico', 'other')).toBe('other');

  expect(() =>
    assertIntervalsOverlap(
      req(1, '/auth/browser/session?tenant=a', 10, 40),
      req(2, '/assets/AccountPage-abc.js', 15, 60),
      'session and Account module',
    ),
  ).not.toThrow();
  expect(() =>
    assertIntervalsOverlap(
      req(1, '/auth/browser/session?tenant=a', 10, 40),
      req(2, '/assets/AccountPage-abc.js', 40, 80),
      'session and Account module',
    ),
  ).toThrow(/Expected session and Account module to overlap/);

  expect(sanitizePath('/auth/callback?code=secret-code&state=s1&tenant=board-a')).toBe(
    '/auth/callback?code=%3Credacted%3E&state=%3Credacted%3E&tenant=board-a',
  );
  expect(sanitizePath('/v1/tenants/board-a/principals/u1/credentials?limit=50&cursor=c1')).toBe(
    '/v1/tenants/board-a/principals/u1/credentials?limit=50&cursor=c1',
  );
});

test('recorder wave computation and budget assertions fail on extra requests, serialized siblings, and bridged serialization', () => {
  const parallel: RecordedRequest[] = [
    req(1, '/v1/tenants/a/principals/me', 10, 50),
    req(2, '/v1/tenants/a/principals/u/credentials?limit=50', 12, 55),
    req(3, '/auth/browser/methods?tenant=a', 14, 48),
    req(4, '/auth/browser/session', 15, 52),
  ];
  expect(computeWaves(parallel)).toHaveLength(1);
  expect(computeWaves(parallel)[0].requests).toHaveLength(4);
  expect(() =>
    assertRequestBudget(parallel, {
      maxRequests: 4,
      maxWaves: 1,
      requiredPaths: ['/v1/tenants/a/principals/me', '/auth/browser/session'],
      parallelPaths: ['/v1/tenants/a/principals/me', '/auth/browser/methods?tenant=a', '/auth/browser/session'],
      forbiddenSubstrings: ['/access/counts', '/query'],
    }),
  ).not.toThrow();

  // Negative control 1: extra sequential request fails maxRequests, maxWaves, and forbiddenSubstrings.
  const withExtra: RecordedRequest[] = [...parallel, req(5, '/v1/tenants/a/access/counts', 55, 110)];
  expect(() => assertRequestBudget(withExtra, { maxRequests: 4, maxWaves: 1 })).toThrow(/at most 4 requests/);
  expect(() => assertRequestBudget(withExtra, { maxWaves: 1 })).toThrow(/at most 1 sequential waves/);
  expect(() => assertRequestBudget(withExtra, { forbiddenSubstrings: ['/access/counts'] })).toThrow(/forbidden request/);

  // Negative control 2: serialized sibling fails maxWaves even with exact request count.
  const serialized: RecordedRequest[] = [
    req(1, '/v1/tenants/a/principals/me', 10, 40),
    req(2, '/v1/tenants/a/principals/u/credentials?limit=50', 45, 90),
    req(3, '/auth/browser/methods?tenant=a', 12, 38),
    req(4, '/auth/browser/session', 15, 39),
  ];
  expect(() => assertRequestBudget(serialized, { maxRequests: 4, maxWaves: 1 })).toThrow(/at most 1 sequential waves/);

  // Negative control 3: a long-running sibling bridges two sequential requests into one wave;
  // parallelPaths still catches the hidden serialization!
  const bridgedSequential: RecordedRequest[] = [
    req(1, '/v1/tenants/a/principals/me', 10, 40),
    req(2, '/auth/browser/methods?tenant=a', 45, 80),
    req(3, '/auth/browser/session', 12, 200),
  ];
  expect(computeWaves(bridgedSequential)).toHaveLength(1);
  expect(() =>
    assertRequestBudget(bridgedSequential, {
      maxWaves: 1,
      parallelPaths: ['/v1/tenants/a/principals/me', '/auth/browser/methods?tenant=a', '/auth/browser/session'],
    }),
  ).toThrow(/Expected parallel overlap/);
});
