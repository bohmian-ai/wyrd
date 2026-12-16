/**
 * Settings reads only what a change needs: Account reads no access counts,
 * a Gateway page or expiration policy change keeps them, an access change
 * reads them again, and Account's key paging reads one key page alone.
 */
import { beforeEach, expect, test, vi } from 'vitest';
import type { LoaderFunctionArgs, ShouldRevalidateFunctionArgs } from 'react-router';

/** Every `/v1` path the loaders read. */
let reads: string[] = [];

vi.mock('~/server/session', () => ({
  requireTenantSession: async (_tenant: string, request: Request) => ({
    url: new URL(request.url),
    jar: { cookies: {} },
    session: {
      tenantKey: 'acme',
      tenantName: 'Acme',
      principalId: 'user-1',
      async api(_method: string, path: string) {
        reads.push(path);
        if (path === '/access/counts') return Response.json({ people: { active: 2, suspended: 1 }, services: { active: 1, suspended: 0 }, roles: 4 });
        return Response.json({ credentials: [{ id: 'key-51' }], next_cursor: null });
      },
    },
  }),
  tenantAction: vi.fn(),
}));

const layout = await import('./tenant-settings-layout');
const account = await import('./tenant-settings-account');

const args = (path: string) => ({ params: { tenantKey: 'acme' }, request: new Request(`http://ui.test${path}`), context: {} }) as unknown as LoaderFunctionArgs;

beforeEach(() => {
  reads = [];
});

test('account reads no access counts', async () => {
  expect(await layout.loader(args('/t/acme/settings/account'))).toEqual({ tenantKey: 'acme', viewer: 'user-1', counts: null });
  expect(await layout.loader(args('/t/acme/settings/account/'))).toEqual({ tenantKey: 'acme', viewer: 'user-1', counts: null });
  expect(reads).toEqual([]);
  expect(await layout.loader(args('/t/acme/settings/people'))).toEqual({ tenantKey: 'acme', viewer: 'user-1', counts: { people: 3, services: 1, roles: 4 } });
  expect(reads).toEqual(['/access/counts']);
});

test('gateway paging and expiration changes keep the counts', () => {
  const revalidates = (from: string, change: Partial<ShouldRevalidateFunctionArgs>) =>
    layout.shouldRevalidate({ currentUrl: new URL(`http://ui.test${from}`), nextUrl: new URL(`http://ui.test${from}`), defaultShouldRevalidate: true, ...change } as ShouldRevalidateFunctionArgs);
  const posted = (action: string, intent: string) => {
    const formData = new FormData();
    formData.set('intent', intent);
    return { formMethod: 'POST' as const, formAction: action, formData };
  };
  expect(revalidates('/t/acme/settings/gateway', posted('/t/acme/settings/gateway?tab=controls', 'more'))).toBe(false);
  expect(revalidates('/t/acme/settings/expiration', posted('/t/acme/settings/expiration', 'set'))).toBe(false);
  expect(revalidates('/t/acme/settings/expiration', posted('/t/acme/settings/expiration', 'clear'))).toBe(false);
  expect(revalidates('/t/acme/settings/expiration/', posted('/t/acme/settings/expiration/', 'clear'))).toBe(false);
  expect(revalidates('/t/acme/settings/gateway', posted('/t/acme/settings/gateway', 'limits'))).toBe(true);
  expect(revalidates('/t/acme/settings/people', posted('/t/acme/settings/people', 'more'))).toBe(true);
  expect(revalidates('/t/acme/settings/gateway', { nextUrl: new URL('http://ui.test/t/acme/settings/gateway?tab=controls') })).toBe(false);
  expect(revalidates('/t/acme/settings/gateway', { nextUrl: new URL('http://ui.test/t/acme/settings/people') })).toBe(true);
  expect(revalidates('/t/acme/settings/gateway', { nextUrl: new URL('http://ui.test/t/beta/settings/gateway'), nextParams: { tenantKey: 'beta' } })).toBe(true);
});

test('account key paging reads one key page alone', async () => {
  expect(await account.loader(args('/t/acme/settings/account?only=keys&after=cursor-50'))).toEqual({
    page: { tenant: 'acme', principal: 'user-1', after: 'cursor-50', keys: { credentials: [{ id: 'key-51' }], next_cursor: null } },
  });
  expect(reads).toEqual(['/principals/user-1/credentials?limit=50&cursor=cursor-50']);
  const cursor = (from: string, to: string, formMethod?: 'POST') =>
    account.shouldRevalidate({ currentUrl: new URL(`http://ui.test${from}`), nextUrl: new URL(`http://ui.test${to}`), formMethod, defaultShouldRevalidate: true } as ShouldRevalidateFunctionArgs);
  expect(cursor('/t/acme/settings/account', '/t/acme/settings/account?after=cursor-50')).toBe(false);
  expect(cursor('/t/acme/settings/account?after=cursor-50', '/t/acme/settings/account')).toBe(false);
  expect(cursor('/t/acme/settings/account?after=cursor-50', '/t/acme/settings/account?after=cursor-50', 'POST')).toBe(true);
  expect(cursor('/t/acme/settings/account', '/t/beta/settings/account?after=cursor-50')).toBe(true);
});
