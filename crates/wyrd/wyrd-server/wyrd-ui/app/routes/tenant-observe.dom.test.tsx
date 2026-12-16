// @vitest-environment jsdom
/**
 * The Observe page scoped to one Service: a named, removable scope chip the
 * WHERE toolbar and Clear leave alone, and a status line that reports the
 * rows actually loaded, zero included, apart from any range total.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { RouterProvider, createMemoryRouter, type LoaderFunctionArgs } from 'react-router';
import { afterEach, beforeAll, beforeEach, expect, test, vi } from 'vitest';
import type { RecordTableProps } from 'wyrd-ai-ui/loaders';
import { listInputs, readState } from '$lib/observe-host';
import TenantObserve from './tenant-observe';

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
  // The overview, timeline and facet counts stay pending: this test is about the list and its scope.
  vi.stubGlobal('fetch', () => new Promise<Response>(() => {}));
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  vi.unstubAllGlobals();
  document.body.innerHTML = '';
});

const range = { from: '2026-12-16T14:00:00.000Z', to: '2026-12-16T15:00:00.000Z' };

/** An empty first page of traces under the URL's filters, as the real loader shapes it. */
function loader({ request }: LoaderFunctionArgs) {
  const state = readState(new URL(request.url).searchParams);
  const list = { input: listInputs(state).list, result: { state: 'empty', data: { rows: { columns: [{ name: 'trace_id' }], rows: [] } } } } as unknown as RecordTableProps;
  return { tenantKey: 'acme', state, range, problem: undefined, list, series: undefined, waterfall: undefined, record: undefined, openTraceId: null, openSpanId: null, openLogKey: null };
}

test('observe names its Service scope apart from the filters and reports zero loaded', async () => {
  const where = JSON.stringify([
    { column: 'service_name', value: 'support-desk' },
    { column: 'name', value: 'tool.call' },
  ]);
  const router = createMemoryRouter([{ path: '/t/:tenantKey/observe', loader, Component: TenantObserve, HydrateFallback: () => null }], {
    initialEntries: [`/t/acme/observe?${new URLSearchParams({ ...range, where })}`],
  });
  const root = createRoot(document.body.appendChild(document.createElement('div')));
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));

  const chip = document.querySelector<HTMLElement>('[data-scope="service"]')!;
  expect(chip.title).toBe('Service support-desk');
  const remove = chip.querySelector<HTMLAnchorElement>('a[aria-label="Remove Service scope support-desk"]')!;
  expect(JSON.parse(new URLSearchParams(remove.getAttribute('href')!.split('?')[1]).get('where')!)).toEqual([{ column: 'name', value: 'tool.call' }]);

  const clear = [...document.querySelectorAll('a')].find((a) => a.textContent === 'Clear')!;
  expect(JSON.parse(new URLSearchParams(clear.getAttribute('href')!.split('?')[1]).get('where')!)).toEqual([{ column: 'service_name', value: 'support-desk' }]);
  expect([...document.querySelectorAll('a, button')].some((each) => each.textContent?.includes('support-desk') && !chip.contains(each))).toBe(false);

  expect(document.body.textContent).toContain('0 traces loaded');
});
