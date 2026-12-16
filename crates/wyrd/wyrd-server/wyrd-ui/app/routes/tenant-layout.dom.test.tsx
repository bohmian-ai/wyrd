// @vitest-environment jsdom
/**
 * The tenant shell: the product rail and the current product's destinations
 * mark the page's product and destination, and Recent lists the records
 * this viewer opened in this tenant in this tab.
 */
import { Profiler, act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { Form, RouterProvider, createMemoryRouter, redirect } from 'react-router';
import { afterEach, beforeAll, beforeEach, expect, test, vi } from 'vitest';
import TenantLayout from './tenant-layout';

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
      readonly body?: unknown;
      constructor(url: string | URL, init: { method?: string; signal?: AbortSignal; body?: unknown } = {}) {
        this.url = String(url);
        this.method = init.method ?? 'GET';
        this.signal = init.signal;
        this.body = init.body;
      }
      async formData() {
        return this.body as FormData;
      }
    },
  );
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  document.body.innerHTML = '';
  sessionStorage.clear();
  vi.unstubAllGlobals();
});

const TENANTS: Record<string, string> = { acme: 'Acme', beta: 'Beta' };
const populated = { state: 'populated' };

/** Record routes whose loaders answer the shapes the real record loaders return. */
const RECORDS = [
  {
    path: 'cards/detail',
    loader: ({ request }: { request: Request }) => {
      const query = new URL(request.url).searchParams;
      return { cardRef: { kind: query.get('kind'), name: query.get('name'), version: query.get('version') }, header: { result: populated } };
    },
  },
  {
    path: 'verify/executions/:executionId',
    loader: ({ params }: { params: { executionId?: string } }) => ({
      executionId: params.executionId,
      problem: undefined,
      result: { state: 'populated', data: { definition: { state: 'populated', data: { ref: { kind: 'Verifier', name: 'policy-check', version: '1' } } } } },
    }),
  },
  {
    path: 'observe/traces/:traceId',
    loader: ({ params }: { params: { traceId?: string } }) => ({
      traceId: params.traceId,
      problem: undefined,
      waterfall: {
        result: {
          state: 'populated',
          data: {
            columns: ['span_id', 'parent_span_id', 'name', 'service_name', 'start_time_unix_nano', 'duration_nano', 'status_code'].map((name) => ({ name })),
            rows: [['s1', null, 'support-desk.request', 'support-desk', '1', '10', 0]],
          },
        },
      },
    }),
  },
  { path: 'repositories/:name', loader: ({ params }: { params: { name?: string } }) => ({ name: params.name, policy: { result: populated } }) },
  {
    path: 'repositories/:name/pulls/:number',
    loader: ({ params }: { params: { name?: string; number?: string } }) => ({ name: params.name, number: Number(params.number), problem: undefined, reviews: {} }),
  },
  { path: 'observe/dashboards/:id', loader: () => ({ asset: { title: 'Failures by Prompt version' }, dashboard: {} }) },
];

/** The signed-in viewer the shell's loader reports. */
let viewer = 'principal-1';

/** Every committed render's Recent: the tenant on screen and the labels it lists. */
let renders: { tenant: string | null; recent: string[] }[] = [];

/** Holds the Account action's logout until the test releases it, as the server's answer would. */
let releaseLogout = () => {};

async function settle() {
  await act(async () => {
    for (let i = 0; i < 10; i += 1) await Promise.resolve();
  });
}

async function mount(path: string) {
  const router = createMemoryRouter(
    [
      {
        path: '/t/:tenantKey',
        Component: TenantLayout,
        loader: ({ params }) => ({ tenant: { key: params.tenantKey, name: TENANTS[params.tenantKey ?? ''] }, me: { name: 'Ada Lovelace', detail: null }, principalId: viewer }),
        children: [
          ...RECORDS.map(({ path, loader }) => ({ path, loader: loader as never, Component: () => null })),
          {
            path: 'settings/account',
            action: async ({ params }) => {
              await new Promise<void>((resolve) => (releaseLogout = resolve));
              return redirect(`/t/${params.tenantKey}/login`);
            },
            Component: AccountSession,
          },
          { path: '*', Component: () => null },
        ],
      },
      { path: '/t/:tenantKey/login', Component: () => <p>Sign in</p> },
    ],
    { initialEntries: [path] },
  );
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  const observe = () => renders.push({ tenant: TENANTS[router.state.location.pathname.split('/')[2]] ?? null, recent: recent(container) });
  await act(async () =>
    root.render(
      <Profiler id="shell" onRender={observe}>
        <RouterProvider router={router} />
      </Profiler>,
    ),
  );
  await settle();
  return { router, container };
}

/** The Account page's own Session form. */
function AccountSession() {
  return (
    <Form method="post">
      <input type="hidden" name="intent" value="logout" />
      <button type="submit">End this session</button>
    </Form>
  );
}

const go = async (router: { navigate: (to: string) => Promise<void> }, to: string) => {
  await act(async () => router.navigate(to));
  await settle();
};

/** The current product's rail entry, its current destination, and the rail and destination links. */
function navigation(container: HTMLElement) {
  const rail = container.querySelector('nav[aria-label="Products"]')!;
  const destinations = container.querySelector('nav[aria-label$=" destinations"]')!;
  const current = (nav: Element) => [...nav.querySelectorAll('a[aria-current="page"]')].map((link) => link.textContent);
  const href = (nav: Element, label: string) => [...nav.querySelectorAll('a')].find((link) => link.textContent === label)?.getAttribute('href');
  return { rail: current(rail), destination: current(destinations), railLink: (label: string) => href(rail, label), destinationLink: (label: string) => href(destinations, label) };
}

/** The links listed under the sidebar's Recent heading; none when the heading is absent. */
function recentLinks(container: HTMLElement): HTMLAnchorElement[] {
  const heading = [...container.querySelectorAll('h4')].find((each) => each.textContent === 'Recent');
  if (!heading) return [];
  return [...heading.parentElement!.querySelectorAll('a')].filter((link) => heading.compareDocumentPosition(link) & Node.DOCUMENT_POSITION_FOLLOWING);
}

const recent = (container: HTMLElement) => recentLinks(container).map((link) => link.textContent ?? '');

test('Experiments links to the Experiment-filtered inventory and is current only on Experiment pages', async () => {
  const { router, container } = await mount('/t/acme/cards?kind=Experiment');
  expect(navigation(container)).toMatchObject({ rail: ['Registry'], destination: ['Experiments'] });
  expect(navigation(container).destinationLink('Experiments')).toBe('/t/acme/cards?kind=Experiment');
  await go(router, '/t/acme/cards/detail?kind=Experiment&name=churn&version=1&tab=runs');
  expect(navigation(container)).toMatchObject({ rail: ['Registry'], destination: ['Experiments'] });
  await go(router, '/t/acme/cards');
  expect(navigation(container)).toMatchObject({ rail: ['Registry'], destination: ['Cards'] });
  await go(router, '/t/acme/cards/detail?kind=Model&name=churn-model&version=1');
  expect(navigation(container)).toMatchObject({ rail: ['Registry'], destination: ['Cards'] });
  await go(router, '/t/acme/verify');
  expect(navigation(container)).toMatchObject({ rail: ['Verify'], destination: ['Executions'] });
});

test('exact Verifier stays current without an inventory filter', async () => {
  const { router, container } = await mount('/t/acme/cards/detail?kind=Verifier&name=check&version=1');
  let shown = navigation(container);
  expect(shown).toMatchObject({ rail: ['Verify'], destination: ['Verifiers'] });
  expect(shown.railLink('Verify')).toBe('/t/acme/verify');
  expect(shown.destinationLink('Executions')).toBe('/t/acme/verify');
  expect(shown.destinationLink('Verifiers')).toBe('/t/acme/cards?kind=Verifier');

  await go(router, '/t/acme/cards/detail?kind=Experiment&name=churn&version=1');
  shown = navigation(container);
  expect(shown).toMatchObject({ rail: ['Registry'], destination: ['Experiments'] });
  expect(shown.railLink('Registry')).toBe('/t/acme/cards');

  await go(router, '/t/acme/cards');
  expect(navigation(container)).toMatchObject({ rail: ['Registry'], destination: ['Cards'] });

  await go(router, '/t/acme/settings/gateway?tab=controls');
  shown = navigation(container);
  expect(shown).toMatchObject({ rail: ['Gateway'], destination: ['Controls'] });
  expect(shown.railLink('Gateway')).toBe('/t/acme/settings/gateway');
  expect(shown.railLink('Settings')).toBe('/t/acme/settings/people');
});

test('recent follows viewer tenant and record', async () => {
  renders = [];
  const { router, container } = await mount('/t/acme');
  expect(container.textContent).not.toContain('Recent');

  for (const to of [
    '/t/acme/cards/detail?kind=Verifier&name=check&version=1',
    '/t/acme/cards/detail?kind=Model&name=churn-model&version=2&tab=files',
    '/t/acme/verify/executions/01JFE4XY0000000000096BD7',
    '/t/acme/observe/traces/trace-1',
    '/t/acme/repositories/wyrd-example-py',
    '/t/acme/repositories/wyrd-example-py/pulls/214?host=github.com&repository_id=77',
    '/t/acme/verify/executions/01JFE4XY0000000000096BD7?node=draft',
    '/t/acme/cards/detail?kind=Model&name=churn-model&version=2&tab=yaml',
    '/t/acme/observe/traces/trace-1?span=s2',
  ]) {
    await go(router, to);
  }
  const acme = ['support-desk.request', 'churn-model@2', 'policy-check · 01JFE4XY…96BD7', 'wyrd-example-py #214', 'wyrd-example-py'];
  expect(recent(container)).toEqual(acme);
  const hrefs = recentLinks(container).map((link) => link.getAttribute('href'));
  expect(hrefs.slice(0, 3)).toEqual([
    '/t/acme/observe/traces/trace-1?span=s2',
    '/t/acme/cards/detail?kind=Model&name=churn-model&version=2&tab=yaml',
    '/t/acme/verify/executions/01JFE4XY0000000000096BD7?node=draft',
  ]);

  // Another tenant shows only its own records, and switching back restores this one's.
  await go(router, '/t/beta');
  expect(recent(container)).toEqual([]);
  await go(router, '/t/beta/observe/dashboards/d1');
  expect(recent(container)).toEqual(['Failures by Prompt version']);
  await go(router, '/t/acme');
  expect(recent(container)).toEqual(acme);
  expect(renders.filter((each) => each.tenant === 'Beta').flatMap((each) => each.recent)).not.toContain('support-desk.request');
  expect(renders.filter((each) => each.tenant === 'Acme').flatMap((each) => each.recent)).not.toContain('Failures by Prompt version');

  // Another viewer with the same display name in this tab sees none of them; the first viewer's survive a reload.
  for (const root of mounted.splice(0)) act(() => root.unmount());
  viewer = 'principal-2';
  renders = [];
  await mount('/t/acme');
  expect(renders.flatMap((each) => each.recent)).toEqual([]);
  for (const root of mounted.splice(0)) act(() => root.unmount());
  viewer = 'principal-1';
  const again = await mount('/t/acme');
  expect(recent(again.container)).toEqual(acme);

  // Signing out empties every scope this tab kept, and signing in again starts empty.
  await signOutThroughMenu(again.container);
  expect(again.container.textContent).toContain('Sign in');
  await go(again.router, '/t/acme');
  expect(recent(again.container)).toEqual([]);
  await go(again.router, '/t/beta');
  expect(recent(again.container)).toEqual([]);
});

test('either sign out clears all tab recents', async () => {
  for (const signOut of [signOutThroughMenu, signOutThroughAccount]) {
    sessionStorage.setItem('wyrd-theme-probe', 'kept');
    const { router, container } = await mount('/t/beta/verify/executions/B1');
    await go(router, '/t/acme/verify/executions/A1');
    expect(recent(container)).toEqual(['policy-check · A1']);
    await go(router, '/t/beta');
    expect(recent(container)).toEqual(['policy-check · B1']);
    await go(router, '/t/acme/settings/account');
    await signOut(container);
    expect(container.textContent).toContain('Sign in');
    await go(router, '/t/acme');
    expect(recent(container)).toEqual([]);
    await go(router, '/t/beta');
    expect(recent(container)).toEqual([]);
    expect(sessionStorage.getItem('wyrd-theme-probe')).toBe('kept');
    for (const root of mounted.splice(0)) act(() => root.unmount());
  }
});

/** Submit one button's form, require Recent storage cleared before the logout redirect, then let it finish. */
async function submitLogout(button: HTMLButtonElement) {
  await act(async () => button.click());
  await settle();
  expect(Object.keys(sessionStorage).filter((key) => key.startsWith('wyrd-recent:'))).toEqual([]);
  await act(async () => releaseLogout());
  await settle();
}

/** The identity menu's Sign out. */
async function signOutThroughMenu(container: HTMLElement) {
  await act(async () => container.querySelector<HTMLButtonElement>('button[aria-label^="Signed in as"]')!.click());
  await submitLogout([...document.querySelectorAll<HTMLButtonElement>('button[type="submit"]')].find((each) => each.textContent?.includes('Sign out'))!);
}

/** The Account page's Session form. */
async function signOutThroughAccount(container: HTMLElement) {
  await submitLogout([...container.querySelectorAll<HTMLButtonElement>('button[type="submit"]')].find((each) => each.textContent === 'End this session')!);
}
