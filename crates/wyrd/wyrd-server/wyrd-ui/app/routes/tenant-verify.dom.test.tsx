// @vitest-environment jsdom
/**
 * The Verify board in a memory router: Apply always restarts the list and
 * clears the last refusal, Back restores the entry's applied SQL while Live
 * keeps an edit, a facet toggle edits only `facets` and rereads no list, and
 * a refused URL renders its malformed filters.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { RouterProvider, createMemoryRouter } from 'react-router';
import { afterEach, beforeAll, beforeEach, expect, test, vi } from 'vitest';
import { readState } from '$lib/observe-host';

vi.mock('~/server/session', () => ({ requireTenantSession: vi.fn() }));
const { default: TenantVerify, shouldRevalidate } = await import('./tenant-verify');

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

let lists: string[] = [];

beforeEach(() => {
  lists = [];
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
  // Support reads stay in flight; these tests watch the list and the URL.
  vi.stubGlobal('fetch', () => new Promise<Response>(() => undefined));
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  document.body.innerHTML = '';
  vi.unstubAllGlobals();
});

const RANGE = { from: '2026-12-16T08:00:00.000Z', to: '2026-12-16T09:00:00.000Z' };

async function render(path: string, problem?: { code: string; title: string; detail: string }) {
  const router = createMemoryRouter(
    [
      {
        path: '/t/:tenantKey/verify',
        Component: TenantVerify,
        shouldRevalidate,
        loader: ({ request }) => {
          const url = new URL(request.url);
          lists.push(url.search);
          return { tenantKey: 'a', principal: 'p', state: readState(url.searchParams), range: RANGE, problem, list: undefined, support: undefined };
        },
      },
    ],
    { initialEntries: [path] },
  );
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));
  await settle();
  return { container, router };
}

async function settle() {
  await act(async () => {
    for (let i = 0; i < 5; i += 1) await new Promise((resolve) => setTimeout(resolve, 0));
  });
}

const button = (container: HTMLElement, text: string) => [...container.querySelectorAll('button')].find((b) => b.textContent?.trim() === text)!;

async function typeWhere(container: HTMLElement, text: string) {
  const input = container.querySelector<HTMLInputElement>('#verify-where')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, text);
    input.dispatchEvent(new Event('input', { bubbles: true }));
  });
}

test('applying the SQL already applied clears the last refusal and returns to the first page', async () => {
  const after = encodeURIComponent(JSON.stringify(['2026-12-16T08:30:00Z', 'e-1']));
  const { container, router } = await render(`/t/a/verify?where_sql=${encodeURIComponent("verdict = 'failed'")}&after=${after}`);
  await typeWhere(container, 'verdict =');
  await act(async () => button(container, 'Apply').click());
  expect(container.querySelector('#verify-where-error')).not.toBeNull();

  await typeWhere(container, "verdict = 'failed'");
  await act(async () => button(container, 'Apply').click());
  await settle();
  expect(container.querySelector('#verify-where-error')).toBeNull();
  expect(new URLSearchParams(router.state.location.search).get('where_sql')).toBe("verdict = 'failed'");
  expect(router.state.location.search).not.toContain('after=');
});

test("Back restores the entry's applied SQL over an invalid draft, and a Live refresh keeps the draft", async () => {
  const sql = "verdict = 'failed'";
  const { container, router } = await render(`/t/a/verify?where_sql=${encodeURIComponent(sql)}`);
  const input = () => container.querySelector<HTMLInputElement>('#verify-where')!;
  // Another page of the same applied SQL, then an invalid draft refused there.
  await act(async () => router.navigate(`/t/a/verify?where_sql=${encodeURIComponent(sql)}&last=1h`));
  await settle();
  await typeWhere(container, 'verdict =');
  await act(async () => button(container, 'Apply').click());
  expect(container.querySelector('#verify-where-error')).not.toBeNull();

  // A Live refresh replaces the entry in place: the reader's draft and its refusal stay.
  await act(async () => router.navigate(`/t/a/verify?where_sql=${encodeURIComponent(sql)}&last=1h&at=2026-12-16T09%3A00%3A00.000Z`, { replace: true }));
  await settle();
  expect(input().value).toBe('verdict =');
  expect(container.querySelector('#verify-where-error')).not.toBeNull();

  await act(async () => router.navigate(-1));
  await settle();
  expect(router.state.location.search).toBe(`?where_sql=${encodeURIComponent(sql)}`);
  expect(input().value).toBe(sql);
  expect(container.querySelector('#verify-where-error')).toBeNull();
});

test('after Back to a pinned Live window, an invalid draft survives the Live tick and the next pin', async () => {
  const sql = "verdict = 'failed'";
  const pinned = `/t/a/verify?where_sql=${encodeURIComponent(sql)}&last=1h&at=2026-12-16T09%3A00%3A00.000Z`;
  const { container, router } = await render(pinned);
  const input = () => container.querySelector<HTMLInputElement>('#verify-where')!;
  await act(async () => router.navigate(`/t/a/verify?where_sql=${encodeURIComponent(sql)}&last=6h`));
  await settle();
  await act(async () => router.navigate(-1));
  await settle();
  expect(router.state.historyAction).toBe('POP');

  await typeWhere(container, 'verdict =');
  await act(async () => button(container, 'Apply').click());
  expect(container.querySelector('#verify-where-error')).not.toBeNull();

  // The Live tick unpins in place, then the next window pins in place: neither is a history restore.
  await act(async () => router.navigate(`/t/a/verify?where_sql=${encodeURIComponent(sql)}&last=1h`, { replace: true }));
  await settle();
  await act(async () => router.navigate(`/t/a/verify?where_sql=${encodeURIComponent(sql)}&last=1h&at=2026-12-16T09%3A01%3A00.000Z`, { replace: true }));
  await settle();
  expect(input().value).toBe('verdict =');
  expect(container.querySelector('#verify-where-error')).not.toBeNull();
});

test('opening and closing a facet edits only `facets`, keeping the list params in place, and rereads no list', async () => {
  const { container, router } = await render('/t/a/verify?group=run_id&last=6h&at=2026-12-16T09%3A00%3A00.000Z');
  expect(lists).toHaveLength(1);
  await act(async () => button(container, '+ Run').click());
  await settle();
  expect(router.state.location.search).toBe('?group=run_id&last=6h&at=2026-12-16T09%3A00%3A00.000Z&facets=run_id');
  await act(async () => button(container, '− Run').click());
  await settle();
  expect(router.state.location.search).toBe('?group=run_id&last=6h&at=2026-12-16T09%3A00%3A00.000Z');
  expect(lists).toHaveLength(1);
});

test('a refused URL with a malformed filter renders its refusal and the filter as written', async () => {
  const { container } = await render(`/t/a/verify?where=${encodeURIComponent('[null]')}`, { code: 'invalid_input', title: 'Verify', detail: 'where is malformed' });
  expect(container.textContent).toContain('Verify: where is malformed');
  expect(container.textContent).toContain('null ×');
});
