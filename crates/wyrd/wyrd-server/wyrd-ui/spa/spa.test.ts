// @vitest-environment node
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { expect, test } from 'vitest';
import { classifyHttpError, fallbackProblem, SpaHttpError } from './lib/problems';
import { CACHE_TIERS, MAX_TRANSIENT_READ_RETRIES, createSessionQueryClient, shouldRetryRead } from './lib/query';
import {
  isValidTenantKey,
  parseSessionBroadcast,
  safeNextPath,
  SessionController,
  tenantKeyOf,
} from './lib/session';

test('RT-4 cache tiers match the approved freshness and retention matrix', () => {
  expect(CACHE_TIERS.progress).toEqual({ staleTime: 60_000, gcTime: 300_000 });
  expect(CACHE_TIERS.analytical).toEqual({ staleTime: 300_000, gcTime: 300_000 });
  expect(CACHE_TIERS.settings).toEqual({ staleTime: 3_600_000, gcTime: 3_600_000 });
  expect(CACHE_TIERS.immutable).toEqual({
    staleTime: Number.POSITIVE_INFINITY,
    gcTime: Number.POSITIVE_INFINITY,
  });

  const client = createSessionQueryClient();
  const defaults = client.getDefaultOptions();
  expect(defaults.queries?.refetchOnWindowFocus).toBe(false);
  expect(defaults.queries?.refetchOnReconnect).toBe(false);
  expect(defaults.mutations?.retry).toBe(false);
  client.clear();
});

test('RT-4 retry policy retries only transient read failures up to twice', () => {
  expect(MAX_TRANSIENT_READ_RETRIES).toBe(2);
  const unavailable = new SpaHttpError(503, fallbackProblem(503), 'unavailable');
  expect(shouldRetryRead(0, unavailable)).toBe(true);
  expect(shouldRetryRead(1, unavailable)).toBe(true);
  expect(shouldRetryRead(2, unavailable)).toBe(false);

  for (const [status, kind] of [
    [0, 'aborted'],
    [400, 'ambiguous'],
    [400, 'client'],
    [401, 'unauthenticated'],
    [403, 'refused'],
    [404, 'refused'],
    [409, 'client'],
    [422, 'client'],
  ] as const) {
    expect(shouldRetryRead(0, new SpaHttpError(status, fallbackProblem(status), kind))).toBe(false);
  }
  expect(shouldRetryRead(0, new DOMException('aborted', 'AbortError'))).toBe(false);
});

test('error classification separates expiry, ambiguity, resource refusal, and unavailability', () => {
  expect(classifyHttpError(401, fallbackProblem(401))).toBe('unauthenticated');
  expect(
    classifyHttpError(400, {
      ...fallbackProblem(400),
      details: { reason: 'browser_session_ambiguous' },
    }),
  ).toBe('ambiguous');
  expect(classifyHttpError(400, fallbackProblem(400))).toBe('client');
  expect(classifyHttpError(403, fallbackProblem(403))).toBe('refused');
  expect(classifyHttpError(404, fallbackProblem(404))).toBe('refused');
  expect(classifyHttpError(503, fallbackProblem(503))).toBe('unavailable');
});

test('tenant key and next-path validation stay on the same origin and workspace', () => {
  expect(isValidTenantKey('acme')).toBe(true);
  expect(isValidTenantKey('team_1-a')).toBe(true);
  expect(isValidTenantKey('Bad!')).toBe(false);
  expect(tenantKeyOf('acme')).toBe('acme');
  expect(tenantKeyOf('https://wyrd.example/t/acme/settings/account')).toBe('acme');
  expect(tenantKeyOf('not valid')).toBeNull();

  expect(safeNextPath('/t/acme/settings/account?after=c1', 'acme', 'https://wyrd.example')).toBe(
    '/t/acme/settings/account?after=c1',
  );
  expect(safeNextPath('https://evil.test/t/acme/settings/account', 'acme', 'https://wyrd.example')).toBeNull();
  expect(safeNextPath('//evil.test/t/acme', 'acme', 'https://wyrd.example')).toBeNull();
  expect(safeNextPath('/t/other/settings/account', 'acme', 'https://wyrd.example')).toBeNull();
});

test('SessionController discards QueryClient and Recent on identity change and ignores invalid broadcasts', () => {
  const controller = new SessionController();
  const initialClient = controller.queryClient;
  controller.bindIdentity('acme', 'user-1');
  controller.queryClient.setQueryData(['tenant', 'acme', 'user-1', 'profile'], { username: 'alice' });
  controller.queryClient.setQueryData(['tenant', 'acme', 'user-1', 'credentials', ''], { credentials: [] });
  controller.recordRecent({ key: 'k1', href: '/t/acme', label: 'Home' });
  expect(controller.recent).toHaveLength(1);

  // Resource eviction removes only the refused query.
  controller.evictQuery(['tenant', 'acme', 'user-1', 'credentials', '']);
  expect(controller.queryClient.getQueryData(['tenant', 'acme', 'user-1', 'profile'])).toEqual({ username: 'alice' });
  expect(controller.queryClient.getQueryData(['tenant', 'acme', 'user-1', 'credentials', ''])).toBeUndefined();

  // Identity change hides view, clears Recent, and allocates a fresh QueryClient.
  controller.resetForIdentityChange({ tenant: 'acme', event: 'switch', broadcast: false });
  expect(controller.hidden).toBe(true);
  expect(controller.recent).toHaveLength(0);
  expect(controller.queryClient).not.toBe(initialClient);
  expect(initialClient.getQueryData(['tenant', 'acme', 'user-1', 'profile'])).toBeUndefined();

  // Malformed broadcast payloads are ignored.
  expect(parseSessionBroadcast(null)).toBeNull();
  expect(parseSessionBroadcast({ tenant: 'BAD', event: 'logout', nonce: 'n1' })).toBeNull();
  expect(parseSessionBroadcast({ tenant: 'acme', event: 'logout', nonce: 'n1' })).toEqual({
    tenant: 'acme',
    event: 'logout',
    nonce: 'n1',
  });
  controller.dispose();
});

function walkFiles(dir: string): string[] {
  const results: string[] = [];
  for (const entry of readdirSync(dir)) {
    const full = join(dir, entry);
    if (statSync(full).isDirectory()) results.push(...walkFiles(full));
    else if (/\.(ts|tsx)$/.test(entry) && !entry.endsWith('.test.ts') && !entry.endsWith('.test.tsx')) results.push(full);
  }
  return results;
}

test('SPA source tree and shared browser modules never import react-router, server modules, or the Node SDK', () => {
  const spaDir = resolve(import.meta.dirname);
  const uiRoot = resolve(spaDir, '..');
  const sharedBrowserModules = [
    'app/lib/browser-contracts.ts',
    'app/lib/problems.ts',
    'app/lib/tenant-navigation.ts',
    'app/lib/onboarding.ts',
    'app/lib/account.ts',
    'app/lib/theme.ts',
    'app/components/ui/core.tsx',
    'app/components/settings/controls.tsx',
    'app/components/settings/RecoveryEmail.tsx',
    'app/components/onboarding.tsx',
    'packages/ui/src/lib/tenant.ts',
  ].map((rel) => join(uiRoot, rel));
  const files = [...walkFiles(spaDir), ...sharedBrowserModules];
  expect(files.length).toBeGreaterThan(20);
  const forbidden = [
    /from\s+['"]react-router['"]/,
    /from\s+['"]@react-router\//,
    /from\s+['"]wyrd-ai['"]/,
    /from\s+['"]wyrd-ai-ui\/node['"]/,
    /from\s+['"](?:~\/server\/|\$lib\/server\/)/,
  ];
  for (const file of files) {
    const source = readFileSync(file, 'utf8');
    for (const pattern of forbidden) {
      expect(source, `${file} matched forbidden import ${pattern}`).not.toMatch(pattern);
    }
  }
});
