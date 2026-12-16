// @vitest-environment jsdom
/**
 * Settings → Your account: a URL naming the keys-only read lands on the whole
 * account, and a key page read for another User never shows beside the
 * profile the page read before.
 */
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { RouterProvider, createMemoryRouter } from 'react-router';
import { afterEach, beforeAll, expect, test, vi } from 'vitest';
import { HttpError } from '$lib/server/http';

/** The User the browser's session names now, and whether the profile read answers. */
const signedIn = vi.hoisted(() => ({ principal: 'p', profiled: false }));

vi.mock('~/server/session', () => ({
  requireTenantSession: async (_tenant: string, request: Request) => ({ session: { tenantKey: 'a', tenantName: 'A', principalId: signedIn.principal }, url: new URL(request.url), jar: { cookies: [] } }),
  tenantAction: vi.fn(),
}));
/** Each User's key pages: the newest, then one older page. */
vi.mock('$lib/server/admin', async (original) => ({
  ...(await original<typeof import('$lib/server/admin')>()),
  read: async (session: { principalId: string }, path: string) => {
    const older = path.includes('cursor=');
    return { credentials: [{ id: `${session.principalId}-${older ? 'old' : 'new'}`, name: `${session.principalId} ${older ? 'older' : 'newest'} key`, prefix: 'wk_', permission_ceiling: [], created_at: null, expires_at: null, last_used_at: null, revoked_at: null }], next_cursor: older ? null : 'c1' };
  },
}));
vi.mock('$lib/server/profile', () => ({
  currentProfile: async (session: { principalId: string }) =>
    signedIn.profiled ? { ok: true, profile: { display_name: `User ${session.principalId}`, authentication: 'google', permissions: [], tenant: 'a' } } : Promise.reject(new HttpError(503, { code: 'WYRD_UNAVAILABLE' })),
}));
vi.mock('$lib/server/auth/browser-sessions', () => ({ browserSessions: { metadata: async () => Promise.reject(new Error('none')), methods: async () => ({ email_discovery: false }) } }));

const { default: TenantSettingsAccount, loader, shouldRevalidate } = await import('./tenant-settings-account');

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  // The memory router builds its loader requests with jsdom's AbortSignal, which Node's Request refuses.
  vi.stubGlobal(
    'Request',
    class {
      readonly url: string;
      readonly method: string;
      readonly signal?: AbortSignal;
      constructor(url: string | URL, init: { method?: string; signal?: AbortSignal } = {}) {
        this.url = String(url);
        this.method = init.method ?? 'GET';
        this.signal = init.signal;
      }
    },
  );
});

afterEach(() => {
  document.body.innerHTML = '';
  Object.assign(signedIn, { principal: 'p', profiled: false });
});

const settled = () =>
  act(async () => {
    for (let i = 0; i < 20; i += 1) await new Promise((resolve) => setTimeout(resolve, 0));
  });

test('a URL naming the keys-only read lands on the whole account at the same key page', async () => {
  const router = createMemoryRouter([{ path: '/t/:tenantKey/settings/account', Component: TenantSettingsAccount, loader, shouldRevalidate }], { initialEntries: ['/t/a/settings/account?only=keys&after=k1'] });
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  await act(async () => root.render(<RouterProvider router={router} />));
  await act(async () => {
    for (let i = 0; i < 20; i += 1) await new Promise((resolve) => setTimeout(resolve, 0));
  });
  expect(router.state.location.search).toBe('?after=k1');
  expect(container.textContent).toContain('Account settings are unavailable');
  act(() => root.unmount());
});

test("another User's key page never shows beside the profile read before it", async () => {
  Object.assign(signedIn, { principal: 'ada', profiled: true });
  const router = createMemoryRouter([{ path: '/t/:tenantKey/settings/account', Component: TenantSettingsAccount, loader, shouldRevalidate }], { initialEntries: ['/t/a/settings/account'] });
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  await act(async () => root.render(<RouterProvider router={router} />));
  await settled();
  const profile = () => container.querySelector('[data-testid="profile"]')?.textContent ?? '';
  expect(profile()).toContain('User ada');
  expect(container.textContent).toContain('ada newest key');

  // Another tab signs this browser in to the same workspace as another User, then this page asks for older keys.
  signedIn.principal = 'grace';
  const older = [...container.querySelectorAll('a')].find((link) => link.textContent === 'Older keys')!;
  await act(async () => older.click());
  await settled();
  expect(router.state.location.search).toBe('?after=c1');
  expect(profile()).toContain('User grace');
  expect(container.textContent).toContain('grace older key');
  expect(container.textContent).not.toContain('ada');
  act(() => root.unmount());
});
