// @vitest-environment jsdom
/**
 * The Verify page scoped to one Service, as a Service's Verify link opens it:
 * a named, removable scope chip, the list without its Service column, and,
 * once the chip is removed, only that filter gone and the column back with
 * the reader's own column choices intact.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { RouterProvider, createMemoryRouter, type LoaderFunctionArgs } from 'react-router';
import { afterEach, beforeAll, beforeEach, expect, test, vi } from 'vitest';
import type { RecordTableProps } from 'wyrd-ai-ui/loaders';
import { readState } from '$lib/observe-host';
import { verifyInputs } from '$lib/verify-host';
import TenantVerify from './tenant-verify';

// The route's own loader is server code; this test replaces it, so its server modules are never called.
vi.mock('wyrd-ai-ui/node', () => ({ nodeExecutor: vi.fn() }));
vi.mock('~/server/session', () => ({ requireTenantSession: vi.fn() }));

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

beforeEach(() => {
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
  // The charts and facet counts stay pending: this test is about the list.
  vi.stubGlobal('fetch', () => new Promise<Response>(() => {}));
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  vi.unstubAllGlobals();
  document.body.innerHTML = '';
});

const range = { from: '2026-12-15T14:00:00.000Z', to: '2026-12-15T15:00:00.000Z' };
const columns = ['recorded_at', 'verifier_card_uid', 'subject_name', 'run_id', 'group_id', 'service_name', 'status', 'verdict'];
const row = ['2026-12-15T14:59:21.000Z', 'uid-1', 'support-agent@2.4.0', 'run-1', null, 'support-desk', 'completed', 'failed'];

/** The list as the real loader shapes it for the URL's state: one populated page under its filters. */
function loader({ request }: LoaderFunctionArgs) {
  const state = readState(new URL(request.url).searchParams);
  const list = { input: verifyInputs(state).list, result: { state: 'populated', data: { rows: { columns: columns.map((name) => ({ name })), rows: [row] } } } } as unknown as RecordTableProps;
  return { tenantKey: 'acme', state, range, problem: undefined, list };
}

const where = JSON.stringify([
  { column: 'service_name', value: 'support-desk' },
  { column: 'status', value: 'completed' },
]);
const headers = () => [...document.querySelectorAll('thead th')].map((th) => th.getAttribute('title'));
const chip = () => document.querySelector<HTMLAnchorElement>('a[aria-label="Remove Service scope support-desk"]');

test('service scope hides only the Verify service column', async () => {
  const router = createMemoryRouter([{ path: '/t/:tenantKey/verify', loader, Component: TenantVerify, HydrateFallback: () => null }], {
    initialEntries: [`/t/acme/verify?${new URLSearchParams({ ...range, where })}`],
  });
  const root = createRoot(document.body.appendChild(document.createElement('div')));
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));

  // Scoped: the chip names the Service and the list drops only its column.
  expect(document.querySelector('[data-scope="service"]')?.textContent).toContain('support-desk');
  // The chip is bounded for a narrow toolbar and keeps the full name for any reader, while the filter toolbar leaves the scope to it.
  const scoped = document.querySelector<HTMLElement>('[data-scope="service"]')!;
  expect(scoped.title).toBe('Service support-desk');
  expect(scoped.className).toContain('max-w-[min(240px,100%)]');
  expect(scoped.querySelector('b')!.className).toContain('truncate');
  expect(document.querySelector('a[aria-label^="Remove Service filter"]')).toBeNull();
  const clear = [...document.querySelectorAll('a')].find((a) => a.textContent === 'Clear')!;
  expect(JSON.parse(new URLSearchParams(clear.getAttribute('href')!.split('?')[1]).get('where')!)).toEqual([{ column: 'service_name', value: 'support-desk' }]);
  expect(headers()).toEqual(columns.filter((c) => c !== 'service_name' && c !== 'group_id'));

  // A column the reader hides stays hidden across the scope change.
  const columnsButton = [...document.querySelectorAll('button')].find((b) => b.textContent === 'Columns')!;
  await act(async () => columnsButton.click());
  const run = [...document.querySelectorAll('label')].find((l) => l.textContent === 'Run')!.querySelector('input')!;
  await act(async () => run.click());
  expect(headers()).not.toContain('run_id');

  // The chip is a focusable link, so Enter removes it as a click does.
  const remove = chip()!;
  remove.focus();
  expect(document.activeElement).toBe(remove);
  await act(async () => remove.click());

  const after = new URLSearchParams(router.state.location.search);
  expect(JSON.parse(after.get('where') ?? '[]')).toEqual([{ column: 'status', value: 'completed' }]);
  expect([after.get('from'), after.get('to')]).toEqual([range.from, range.to]);
  expect(chip()).toBeNull();
  expect(headers()).toEqual(columns.filter((c) => c !== 'run_id' && c !== 'group_id'));
});

test('an empty Verify list reports zero executions loaded', async () => {
  const empty = (args: LoaderFunctionArgs) => {
    const data = loader(args);
    return { ...data, list: { ...data.list, result: { state: 'empty', data: { rows: { columns: columns.map((name) => ({ name })), rows: [] } } } } as unknown as RecordTableProps };
  };
  const router = createMemoryRouter([{ path: '/t/:tenantKey/verify', loader: empty, Component: TenantVerify, HydrateFallback: () => null }], {
    initialEntries: [`/t/acme/verify?${new URLSearchParams(range)}`],
  });
  const root = createRoot(document.body.appendChild(document.createElement('div')));
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));
  expect(document.body.textContent).toContain('0 executions loaded');
});
