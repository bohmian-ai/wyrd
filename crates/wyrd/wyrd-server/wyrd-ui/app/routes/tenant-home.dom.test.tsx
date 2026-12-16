// @vitest-environment jsdom
/**
 * Home in a memory router: a full sample of failures says it is a sample,
 * each grouped execution keeps its own link, each summary tells a refusal
 * from a failure, and while a created dashboard waits to be selected no
 * chart form creates another.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { RouterProvider, createMemoryRouter } from 'react-router';
import { afterEach, beforeAll, beforeEach, expect, test, vi } from 'vitest';
import { HOME_FAILURES } from '$lib/overview';

vi.mock('~/server/session', () => ({ requireTenantSession: vi.fn(), tenantAction: vi.fn() }));
vi.mock('~/components/observe/DashboardGrid', () => ({ DashboardGrid: () => null }));
const { default: TenantHome } = await import('./tenant-home');

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

beforeEach(() => {
  // The memory router builds its requests with jsdom's AbortSignal, which Node's Request refuses.
  vi.stubGlobal(
    'Request',
    class {
      readonly url: string;
      readonly method: string;
      readonly signal?: AbortSignal;
      readonly body?: unknown;
      constructor(url: string | URL, init: { method?: string; signal?: AbortSignal; body?: unknown } = {}) {
        this.url = String(url);
        this.method = init.method ?? 'GET';
        this.signal = init.signal;
        this.body = init.body;
      }
    },
  );
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  document.body.innerHTML = '';
  vi.unstubAllGlobals();
});

const COLUMNS = ['execution_id', 'verifier_card_uid', 'service_name', 'subject_kind', 'subject_name', 'subject_version', 'recorded_at'];
/** `count` failures of one Verifier on one subject, newest first. */
const failures = (count: number) => ({
  table: {
    result: {
      state: 'populated',
      data: { rows: { columns: COLUMNS.map((name) => ({ name })), rows: Array.from({ length: count }, (_, i) => [`exec-${i}`, 'uid-1', 'api', 'Model', 'm', '1.0.0', '2026-12-16T11:00:00Z']) } },
    },
  },
  labels: { 'uid-1': 'quality' },
});

/** The sections Home's loader streams; a test replaces one to refuse or fail it. */
type Sections = { failures?: Promise<unknown>; services?: Promise<unknown>; inventory?: Promise<unknown> };

async function render(count: number, sections: Sections = {}) {
  const router = createMemoryRouter(
    [
      {
        path: '/t/:tenantKey',
        Component: TenantHome,
        loader: () => ({
          tenantKey: 'a',
          range: { from: '2026-12-16T06:00:00Z', to: '2026-12-16T12:00:00Z' },
          last: '6h',
          checked: '2026-12-16T12:00:00Z',
          charts: Promise.resolve({ selected: { dashboard: null }, execution: { panels: [] } }),
          failures: Promise.resolve(failures(count)),
          services: Promise.resolve({ summary: { state: 'empty', data: [], query: { sql: '', params: [] } }, trends: null }),
          inventory: Promise.resolve({ state: 'populated', data: { counts: [], recent: [] } }),
          ...sections,
        }),
        action: () => ({ problem: { code: 'WYRD_UI_502_UPSTREAM', title: 'Upstream unavailable', status: 502 }, unselected: 'dash-1' }),
      },
    ],
    { initialEntries: ['/t/a'] },
  );
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));
  await settle();
  return container;
}

async function settle() {
  await act(async () => {
    for (let i = 0; i < 10; i += 1) await new Promise((resolve) => setTimeout(resolve, 0));
  });
}

test('a full sample of failures is labelled as the latest, and each grouped execution keeps its link', async () => {
  const container = await render(HOME_FAILURES);
  expect(container.querySelector('h1')?.textContent).toBe(`Latest ${HOME_FAILURES} failed verifications in the last 6h`);
  const links = [...container.querySelectorAll('ul[aria-label="Failed executions"] a')].map((a) => a.getAttribute('href'));
  expect(links).toEqual(Array.from({ length: HOME_FAILURES }, (_, i) => `/t/a/verify/executions/exec-${i}`));

  document.body.innerHTML = '';
  const fewer = await render(2);
  expect(fewer.querySelector('h1')?.textContent).toBe('2 failed verifications in the last 6h');
});

const problem = (status: number) => ({ code: status === 403 ? 'WYRD_AUTH_403_FORBIDDEN' : 'WYRD_UI_502_UPSTREAM', title: 'refused', status });
/** Every summary's read answered `state`, as a loaded section carries it. */
const unread = (state: 'denied' | 'error', status: number): Sections => ({
  failures: Promise.resolve({ table: { result: { state, problem: problem(status) } }, labels: {} }),
  services: Promise.resolve({ summary: { state, problem: problem(status) }, trends: null }),
  inventory: Promise.resolve({ state, problem: problem(status) }),
});
const summaries = (container: HTMLElement) => [container.querySelector('h1')?.textContent, container.querySelector('h1 + p')?.textContent];

test('each Home summary tells a refusal from a failure', async () => {
  expect(summaries(await render(0, unread('denied', 403)))).toEqual(['No access to failed verifications', 'No access to Services · No access to Cards']);
  document.body.innerHTML = '';
  expect(summaries(await render(0, unread('error', 502)))).toEqual(['Failed verifications could not be read', 'Services could not be read · Cards could not be read']);
  document.body.innerHTML = '';
  const lost = Promise.reject(new Error('disconnected'));
  lost.catch(() => undefined);
  expect(summaries(await render(0, { failures: lost, services: lost, inventory: lost }))).toEqual(['Failed verifications could not be read', 'Services could not be read · Cards could not be read']);
});

test('while a created dashboard waits to be selected, no chart form creates another', async () => {
  const container = await render(1);
  const removes = () => [...container.querySelectorAll<HTMLButtonElement>('[aria-label="Remove a chart"] button')];
  expect(removes().length).toBeGreaterThan(0);
  expect(removes().every((button) => !button.disabled)).toBe(true);

  await act(async () => removes()[0].click());
  await settle();
  expect(container.textContent).toContain('saved as dashboard dash-1');
  expect(removes().every((button) => button.disabled)).toBe(true);
  expect([...container.querySelectorAll('button')].find((b) => b.textContent === 'Select it again')?.disabled).toBe(false);
});
