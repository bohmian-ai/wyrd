// @vitest-environment jsdom
/** Settings → Your account: a URL naming the keys-only read lands on the whole account. */
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { RouterProvider, createMemoryRouter } from 'react-router';
import { afterEach, beforeAll, expect, test, vi } from 'vitest';
import { HttpError } from '$lib/server/http';

vi.mock('~/server/session', () => ({
  requireTenantSession: async (_tenant: string, request: Request) => ({ session: { tenantKey: 'a', tenantName: 'A', principalId: 'p' }, url: new URL(request.url), jar: { cookies: [] } }),
  tenantAction: vi.fn(),
}));
vi.mock('$lib/server/admin', async (original) => ({ ...(await original<typeof import('$lib/server/admin')>()), read: async () => ({ data: [], next: null }) }));
vi.mock('$lib/server/profile', () => ({ currentProfile: async () => Promise.reject(new HttpError(503, { code: 'WYRD_UNAVAILABLE' })) }));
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
