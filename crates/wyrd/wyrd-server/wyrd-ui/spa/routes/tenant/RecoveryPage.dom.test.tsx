// @vitest-environment jsdom
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { afterEach, expect, test, vi } from 'vitest';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import type { BrowserSessionView, WorkspaceDeletion } from '@spa/generated/contracts';
import { DAY_MS } from '@spa/lib/deletion';
import { queryKeys } from '@spa/lib/queries';
import type { SessionController } from '@spa/lib/session';
import { RecoveryPage } from './RecoveryPage';

const NOW = Date.parse('2027-01-03T14:00:00Z');
const PENDING: WorkspaceDeletion = {
  state: 'pending',
  requested_at: '2026-12-18T14:00:00Z',
  recover_until: '2027-01-17T14:00:00Z',
  recoverable: true,
  restored_at: null,
  removing_at: null,
  removed_at: null,
  copies_expire_at: null,
};

let unmount = async () => {};
afterEach(async () => {
  await unmount();
  vi.unstubAllGlobals();
});

/** The recovery page over `deletion`, as last read at `NOW`, on a deployment that sells plans or not and can email or not. */
async function shown(deletion: WorkspaceDeletion, hosted = false, emails = true) {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  vi.stubGlobal('fetch', () => new Promise(() => {}));
  const session = { tenant: 'northstar', tenant_name: 'Northstar', principal_id: 'user-1', hosted_billing: hosted } as BrowserSessionView;
  const client = new QueryClient();
  const status = { tenant_id: 'id', workspace_name: 'Northstar', recovery_days: 30, recent_login: false, emails_administrators: emails, deletion };
  client.setQueryData(queryKeys.deletion('northstar', 'user-1'), status, { updatedAt: NOW });
  const host = document.createElement('div');
  const root = createRoot(host);
  unmount = async () => {
    await act(async () => root.unmount());
    client.clear();
  };
  await act(async () =>
    root.render(
      <QueryClientProvider client={client}>
        <RecoveryPage session={session} controller={{} as SessionController} />
      </QueryClientProvider>,
    ),
  );
  return host;
}

const buttons = (host: HTMLElement) => [...host.querySelectorAll('button')].map((each) => each.textContent);

test('a pending deletion counts down to the server’s deadline and is restored only after a second press', async () => {
  const host = await shown(PENDING, true);
  expect(host.textContent).toContain('14 days remaining');
  expect(host.textContent).toContain('Restore before Jan 17, 2027 · 14:00 UTC');
  expect(host.textContent).toContain('won’t restart charges');
  expect(buttons(host)).toEqual(['Restore workspace']);
  await act(async () => host.querySelector('button')!.click());
  expect(host.querySelector('h1')!.textContent).toBe('Restore Northstar?');
  expect(buttons(host)).toEqual(['Go back', 'Confirm restore']);
});

test('the last hour is still one day, and billing is named only where plans are sold', async () => {
  const until = new Date(NOW + DAY_MS / 24).toISOString();
  const host = await shown({ ...PENDING, recover_until: until });
  expect(host.textContent).toContain('1 day remaining');
  expect(host.textContent).not.toContain('Subscription');
});

test('the admin is asked to tell the others only where nothing can email them', async () => {
  expect((await shown(PENDING)).textContent).not.toContain('can’t send email');
  await unmount();
  expect((await shown(PENDING, false, false)).textContent).toContain('This deployment can’t send email');
});

test.each<[string, Partial<WorkspaceDeletion>, string]>([
  ['the recovery ended', { recoverable: false }, 'Recovery window ended for Northstar'],
  ['removal began', { state: 'removing', recoverable: false }, 'Removing Northstar'],
  ['an operator erases it', { state: 'removing', recoverable: false, recover_until: null }, 'Removing Northstar'],
])('nothing offers a restore once %s', async (_, change, title) => {
  const host = await shown({ ...PENDING, ...change });
  expect(host.querySelector('h1')!.textContent).toBe(title);
  expect(buttons(host)).toEqual([]);
  expect(host.textContent).not.toMatch(/deleted|removed permanently|Invalid/);
});
