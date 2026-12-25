// @vitest-environment jsdom
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { afterEach, expect, test, vi } from 'vitest';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { createMemoryHistory, createRootRoute, createRouter, RouterProvider } from '@tanstack/react-router';
import type { StoredObject, StoredObjectPage } from '@spa/generated/contracts';
import { ManageStorage } from './ManageStorage';

vi.mock('@spa/routes/tenant/TenantLayout', () => ({ useTenantSession: () => ({ tenant: 'acme', principal_id: 'user-1' }) }));

const PENDING = 'Deleted · capacity refresh pending';
const STORED = '2026-07-01T00:00:00Z';
const DELETED = '2026-07-02T00:00:02Z';
const uploadId = (n: number) => `wyu_00000000-0000-7000-8000-00000000000${n}`;
const file = (n: number): StoredObject => ({ kind: 'file', upload_id: uploadId(n), sha256: String(n).repeat(64), size_bytes: n, recorded_at: STORED });
const owner = { kind: 'Prompt', name: 'answers', version: '1.0.0', uid: '00000000-0000-7000-8000-0000000000aa' } as const;

let unmount = () => {};
afterEach(() => {
  unmount();
  vi.unstubAllGlobals();
});

/** Opens Manage storage over a server that lists `items` until told otherwise and confirms every deletion. */
async function openStorage(items: StoredObject[], measuredAt: string | undefined) {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  const listing: StoredObjectPage = { items, searched_from: STORED, files_included: true, capacity_pending_until: null, next_cursor: null };
  const served = { current: listing };
  vi.stubGlobal(
    'fetch',
    vi.fn<typeof fetch>(async (_, init) =>
      init?.method === 'DELETE'
        ? new Response(null, { status: 204 })
        : new Response(JSON.stringify(served.current), { status: 200, headers: { 'content-type': 'application/json' } }),
    ),
  );
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const router = createRouter({
    routeTree: createRootRoute({ component: () => <ManageStorage measuredAt={measuredAt} /> }),
    history: createMemoryHistory({ initialEntries: ['/'] }),
  });
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  unmount = () => {
    act(() => root.unmount());
    container.remove();
    unmount = () => {};
  };
  await act(async () => {
    await router.load();
    root.render(
      <QueryClientProvider client={client}>
        <RouterProvider router={router} />
      </QueryClientProvider>,
    );
  });
  const button = (name: string) => {
    const found = [...document.querySelectorAll('button')].find((each) => (each.getAttribute('aria-label') ?? each.textContent ?? '').startsWith(name));
    if (!found) throw new Error(`no button ${name}: ${document.body.textContent}`);
    return found;
  };
  const press = (name: string) => act(async () => button(name).click());
  await press('Manage storage');
  await vi.waitFor(() => act(async () => expect(document.querySelector('table')).not.toBeNull()));
  /** Serves `next` and reads the listing again. */
  const refresh = async (next: Partial<StoredObjectPage>, settled: () => void) => {
    served.current = { ...listing, ...next };
    await act(() => client.refetchQueries());
    await vi.waitFor(() => act(async () => settled()));
  };
  return { button, press, refresh };
}

const rows = () => document.querySelectorAll('tbody tr').length;

test.each([
  ['nothing was ever measured', undefined, true],
  ['the measurement predates the deletion', '2026-07-01T12:00:00Z', true],
  ['a later measurement covers the deletion', '2026-07-03T00:00:00Z', false],
])('after the deleted File leaves the listing, when %s', async (_, measuredAt, pending) => {
  const { press, refresh } = await openStorage([file(1), file(2)], measuredAt);
  await press('Delete sha256:111');
  await press('Delete File');
  await vi.waitFor(() => act(async () => expect(document.body.textContent).toContain(PENDING)));

  await refresh({ items: [file(2)], capacity_pending_until: DELETED }, () => expect(rows()).toBe(1));
  expect(document.body.textContent?.includes(PENDING)).toBe(pending);
});

test('focus stays on the same File when a refresh moves its row', async () => {
  const { button, refresh } = await openStorage([file(1), file(2)], undefined);
  const focused = button('Delete sha256:222');
  act(() => focused.focus());

  await refresh({ items: [file(3), file(1), file(2)] }, () => expect(rows()).toBe(3));
  expect(document.activeElement).toBe(focused);
  expect(document.activeElement?.getAttribute('aria-label')).toContain('sha256:222');
});

test('a Card item opens its exact Card, and one without a Card opens nothing', async () => {
  const at = { size_bytes: 1, recorded_at: STORED };
  await openStorage([{ kind: 'card_file', path: 'notes.txt', owner, ...at }, { kind: 'card_definition', owner: null, ...at }], undefined);
  const links = [...document.querySelectorAll<HTMLAnchorElement>('tbody a')];
  expect(links.map(({ textContent }) => textContent)).toEqual(['Open Card']);
  const url = new URL(links[0].href);
  expect(url.pathname).toBe('/t/acme/cards/detail');
  expect(Object.fromEntries(url.searchParams)).toEqual(owner);
});
