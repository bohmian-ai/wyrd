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

async function settle() {
  await act(async () => {
    for (let i = 0; i < 10; i += 1) await Promise.resolve();
  });
}

/**
 * Mount the tenant shell signed in as `viewer` at `path`, as one document
 * load in this tab: sessionStorage persists between mounts until a test ends.
 * `renders` holds what Recent listed in every committed render, so a test can
 * require that no render ever showed another scope's entries.
 */
async function mount(path: string, viewer = 'principal-1') {
  /** The Account action holds the logout until `submitLogout` lets it answer, as the server's response would. */
  let answerLogout = () => {};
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
              await new Promise<void>((resolve) => (answerLogout = resolve));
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
  const renders: { tenant: string; recent: string[] }[] = [];
  const record = () => renders.push({ tenant: TENANTS[router.state.location.pathname.split('/')[2]], recent: recent(container) });
  await act(async () =>
    root.render(
      <Profiler id="shell" onRender={record}>
        <RouterProvider router={router} />
      </Profiler>,
    ),
  );
  await settle();

  /** Submit one sign-out button, require every Recent scope cleared before the redirect, then let the redirect land. */
  const submitLogout = async (button: HTMLButtonElement) => {
    await act(async () => button.click());
    await settle();
    expect(Object.keys(sessionStorage).filter((key) => key.startsWith('wyrd-recent:'))).toEqual([]);
    await act(async () => answerLogout());
    await settle();
  };
  const submitButton = (scope: ParentNode, label: string) => [...scope.querySelectorAll<HTMLButtonElement>('button[type="submit"]')].find((each) => each.textContent?.includes(label))!;

  return {
    router,
    container,
    renders,
    recent: () => recent(container),
    recentHrefs: () => recentLinks(container).map((link) => link.getAttribute('href')),
    go: async (to: string) => {
      await act(async () => router.navigate(to));
      await settle();
    },
    /** The identity menu's Sign out. */
    signOutThroughMenu: async () => {
      await act(async () => container.querySelector<HTMLButtonElement>('button[aria-label^="Signed in as"]')!.click());
      await submitLogout(submitButton(document, 'Sign out'));
    },
    /** The Account page's Session form. */
    signOutThroughAccount: () => submitLogout(submitButton(container, 'End this session')),
    unmount: () => act(() => root.unmount()),
  };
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
  const shell = await mount('/t/acme/cards?kind=Experiment');
  expect(navigation(shell.container)).toMatchObject({ rail: ['Registry'], destination: ['Experiments'] });
  expect(navigation(shell.container).destinationLink('Experiments')).toBe('/t/acme/cards?kind=Experiment');
  await shell.go('/t/acme/cards/detail?kind=Experiment&name=churn&version=1&tab=runs');
  expect(navigation(shell.container)).toMatchObject({ rail: ['Registry'], destination: ['Experiments'] });
  await shell.go('/t/acme/cards');
  expect(navigation(shell.container)).toMatchObject({ rail: ['Registry'], destination: ['Cards'] });
  await shell.go('/t/acme/cards/detail?kind=Model&name=churn-model&version=1');
  expect(navigation(shell.container)).toMatchObject({ rail: ['Registry'], destination: ['Cards'] });
  await shell.go('/t/acme/verify');
  expect(navigation(shell.container)).toMatchObject({ rail: ['Verify'], destination: ['Executions'] });
});

test('exact Verifier stays current without an inventory filter', async () => {
  const shell = await mount('/t/acme/cards/detail?kind=Verifier&name=check&version=1');
  let shown = navigation(shell.container);
  expect(shown).toMatchObject({ rail: ['Verify'], destination: ['Verifiers'] });
  expect(shown.railLink('Verify')).toBe('/t/acme/verify');
  expect(shown.destinationLink('Executions')).toBe('/t/acme/verify');
  expect(shown.destinationLink('Verifiers')).toBe('/t/acme/cards?kind=Verifier');

  await shell.go('/t/acme/cards/detail?kind=Experiment&name=churn&version=1');
  shown = navigation(shell.container);
  expect(shown).toMatchObject({ rail: ['Registry'], destination: ['Experiments'] });
  expect(shown.railLink('Registry')).toBe('/t/acme/cards');

  await shell.go('/t/acme/cards');
  expect(navigation(shell.container)).toMatchObject({ rail: ['Registry'], destination: ['Cards'] });

  await shell.go('/t/acme/settings/gateway?tab=controls');
  shown = navigation(shell.container);
  expect(shown).toMatchObject({ rail: ['Gateway'], destination: ['Controls'] });
  expect(shown.railLink('Gateway')).toBe('/t/acme/settings/gateway');
  expect(shown.railLink('Settings')).toBe('/t/acme/settings/people');
});

const EXECUTION = '01JFE4XY0000000000096BD7';
/** Acme's five newest records after the visits below, newest first. */
const ACME_RECENT = ['support-desk.request', 'churn-model@2', 'policy-check · 01JFE4XY…96BD7', 'wyrd-example-py #214', 'wyrd-example-py'];

test('recent follows viewer tenant and record', async () => {
  // Six records opened in Acme, then an execution, a Card and a trace reopened at another node, tab and span.
  const tab = await mount('/t/acme');
  expect(tab.container.textContent).not.toContain('Recent');
  for (const to of [
    '/t/acme/cards/detail?kind=Verifier&name=check&version=1',
    '/t/acme/cards/detail?kind=Model&name=churn-model&version=2&tab=files',
    `/t/acme/verify/executions/${EXECUTION}`,
    '/t/acme/observe/traces/trace-1',
    '/t/acme/repositories/wyrd-example-py',
    '/t/acme/repositories/wyrd-example-py/pulls/214?host=github.com&repository_id=77',
    `/t/acme/verify/executions/${EXECUTION}?node=draft`,
    '/t/acme/cards/detail?kind=Model&name=churn-model&version=2&tab=yaml',
    '/t/acme/observe/traces/trace-1?span=s2',
  ]) {
    await tab.go(to);
  }
  // Five distinct records by loaded name; a reopened record moves to the front at its latest href.
  expect(tab.recent()).toEqual(ACME_RECENT);
  expect(tab.recentHrefs().slice(0, 3)).toEqual([
    '/t/acme/observe/traces/trace-1?span=s2',
    '/t/acme/cards/detail?kind=Model&name=churn-model&version=2&tab=yaml',
    `/t/acme/verify/executions/${EXECUTION}?node=draft`,
  ]);

  // Switching to Beta shows only Beta's records; switching back restores Acme's. No render ever mixes them.
  await tab.go('/t/beta');
  expect(tab.recent()).toEqual([]);
  await tab.go('/t/beta/observe/dashboards/d1');
  expect(tab.recent()).toEqual(['Failures by Prompt version']);
  await tab.go('/t/acme');
  expect(tab.recent()).toEqual(ACME_RECENT);
  const shownIn = (tenant: string) => tab.renders.filter((each) => each.tenant === tenant).flatMap((each) => each.recent);
  expect(shownIn('Beta')).not.toContain(ACME_RECENT[0]);
  expect(shownIn('Acme')).not.toContain('Failures by Prompt version');
  tab.unmount();

  // Another viewer with the same display name, loading this tab, never sees the first viewer's records.
  const otherViewer = await mount('/t/acme', 'principal-2');
  expect(otherViewer.renders.flatMap((each) => each.recent)).toEqual([]);
  otherViewer.unmount();

  // The first viewer's records survive the reload; signing out and back in empties every tenant's.
  const reloaded = await mount('/t/acme');
  expect(reloaded.recent()).toEqual(ACME_RECENT);
  await reloaded.signOutThroughMenu();
  expect(reloaded.container.textContent).toContain('Sign in');
  await reloaded.go('/t/acme');
  expect(reloaded.recent()).toEqual([]);
  await reloaded.go('/t/beta');
  expect(reloaded.recent()).toEqual([]);
});

test.each(['signOutThroughMenu', 'signOutThroughAccount'] as const)('either sign out clears all tab recents: %s', async (signOut) => {
  sessionStorage.setItem('wyrd-theme', 'dark');
  const tab = await mount('/t/beta/verify/executions/B1');
  await tab.go('/t/acme/verify/executions/A1');
  expect(tab.recent()).toEqual(['policy-check · A1']);
  await tab.go('/t/beta');
  expect(tab.recent()).toEqual(['policy-check · B1']);

  await tab.go('/t/acme/settings/account');
  await tab[signOut]();
  expect(tab.container.textContent).toContain('Sign in');

  await tab.go('/t/acme');
  expect(tab.recent()).toEqual([]);
  await tab.go('/t/beta');
  expect(tab.recent()).toEqual([]);
  // Other tab storage is untouched.
  expect(sessionStorage.getItem('wyrd-theme')).toBe('dark');
});
