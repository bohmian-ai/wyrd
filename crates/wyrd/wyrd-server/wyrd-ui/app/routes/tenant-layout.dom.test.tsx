// @vitest-environment jsdom
/**
 * The tenant shell: the product rail and the current product's destinations
 * mark the page's product and destination, and Recent lists the records
 * this viewer opened in this tenant in this tab.
 */
import { Profiler, act, useEffect, useState } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { Form, Outlet, RouterProvider, createMemoryRouter, redirect, useOutletContext, useSearchParams, type ShouldRevalidateFunctionArgs } from 'react-router';
import { afterEach, beforeAll, beforeEach, expect, test, vi } from 'vitest';
import * as loaders from 'wyrd-ai-ui/loaders';
import type { ShellContext } from '~/components/Shell';
import TenantLayout, { shouldRevalidate as shellRevalidates } from './tenant-layout';
import { shouldRevalidate as cardsRevalidates } from './tenant-cards-detail';
import { shouldRevalidate as pullRevalidates } from './tenant-repository-pr';
import { shouldRevalidate as pinnedRevalidates } from './tenant-repository-pr-review';
import { shouldRevalidate as settingsRevalidates } from './tenant-settings-layout';
import { loader as pinnedLoader } from './tenant-repository-pr-review';
import { loader as accountLoader } from './tenant-settings-account';
import { loader as peopleLoader } from './tenant-settings-people';
import { loader as rolesLoader } from './tenant-settings-roles';
import { loader as verifyLoader } from './tenant-verify';

/** Who the session cookie signs in as; the real page loaders under test read it through the session. */
const cookie = vi.hoisted(() => ({ viewer: 'principal-1' }));
// Every `/v1` call a real page loader makes here answers unavailable.
const unavailable = { code: 'WYRD_TEST_503_UNAVAILABLE', status: 503, title: 'Unavailable' };
vi.mock('~/server/session', () => ({
  requireTenantSession: vi.fn(async (tenantKey: string, request: Request) => ({
    session: { principalId: cookie.viewer, tenantKey, client: () => ({}), api: async () => Response.json(unavailable, { status: 503 }) },
    url: new URL(request.url),
    jar: { cookies: [] },
  })),
}));
vi.mock('$lib/server/auth/browser-sessions', () => ({ browserSessions: { metadata: async () => ({ tenants: [] }), methods: async () => ({ email_discovery: false }) } }));
// Every read a real page loader makes here answers unavailable; the shell reads only the viewer it names.
vi.mock('wyrd-ai-ui/node', () => ({
  nodeExecutor: () => ({ run: async (reads: unknown[]) => reads.map(() => ({ ok: false, problem: { code: 'WYRD_TEST_503_UNAVAILABLE', status: 503, title: 'Unavailable' } })) }),
}));

// Counted, so a test can require the shell not to rebuild a trace's span tree on renders that change nothing it reads.
vi.mock('wyrd-ai-ui/loaders', async (original) => {
  const real = await original<typeof import('wyrd-ai-ui/loaders')>();
  return { ...real, spanTree: vi.fn(real.spanTree) };
});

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
      readonly headers: Headers;
      constructor(url: string | URL, init: { method?: string; signal?: AbortSignal; body?: unknown; headers?: HeadersInit } = {}) {
        this.url = String(url);
        this.method = init.method ?? 'GET';
        this.signal = init.signal;
        this.body = init.body;
        this.headers = new Headers(init.headers);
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
  pendingRunsFor.clear();
  holdCards.on = false;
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
    shouldRevalidate: pullRevalidates,
    // Pull request 404 retains no review, and 403 is refused its history: neither opened.
    loader: ({ params }: { params: { name?: string; number?: string } }) => ({
      name: params.name,
      number: Number(params.number),
      problem: undefined,
      reviews: { history: params.number === '404' ? { state: 'empty' } : params.number === '403' ? { state: 'error' } : populated },
    }),
    // As routes.ts mounts it: the pinned review is the index child, with its own loader.
    children: [{ index: true, shouldRevalidate: pinnedRevalidates, loader: pinnedLoader, Component: () => null }],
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
  /** Who the session cookie signs in as: every loader reads it, as each real loader reads the session. */
  const session = cookie;
  session.viewer = viewer;
  const reading = (loader: (args: never) => object | null) => (args: never) => {
    const data = loader(args);
    return data && { ...data, viewer: session.viewer };
  };
  const router = createMemoryRouter(
    [
      {
        path: '/t/:tenantKey',
        Component: TenantLayout,
        // The shell's own read stays settled within a tenant, as the real route's does.
        shouldRevalidate: shellRevalidates,
        loader: ({ params }) => ({ tenant: { key: params.tenantKey, name: TENANTS[params.tenantKey ?? ''] }, me: { name: 'Ada Lovelace', detail: null }, principalId: session.viewer }),
        children: [
          ...RECORDS.map(({ path, loader, shouldRevalidate, children }) => ({
            path,
            loader: reading(loader as never) as never,
            // The Card page holds its read while the Experiment workspace moves, as the real route does, once a test asks.
            shouldRevalidate: path === 'cards/detail' ? (args: ShouldRevalidateFunctionArgs) => (holdCards.on ? cardsRevalidates(args) : args.defaultShouldRevalidate) : shouldRevalidate,
            Component: path === 'cards/detail' ? ExperimentRun : () => null,
            ...(children ? { children: children.map((child) => ({ ...child, loader: child.loader as never })) } : {}),
          })),
          // Verify's own loader: a non-record page, which like every page loader under the tenant names its viewer.
          { path: 'verify', loader: verifyLoader as never, Component: () => null },
          {
            // As the real Settings layout, its read is held while a section pages or changes tab; each section reads as the session.
            path: 'settings',
            loader: reading(() => ({})) as never,
            shouldRevalidate: settingsRevalidates,
            Component: Outlet,
            children: [
              {
                path: 'account',
                loader: accountLoader as never,
                action: async ({ params }) => {
                  await new Promise<void>((resolve) => (answerLogout = resolve));
                  return redirect(`/t/${params.tenantKey}/login`);
                },
                Component: AccountSession,
              },
              { path: 'gateway', loader: reading(() => ({})) as never, Component: () => null },
              { path: 'people', loader: peopleLoader as never, Component: () => null },
              { path: 'roles', loader: rolesLoader as never, Component: () => null },
              { path: '*', Component: () => null },
            ],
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
    /** Another tab signs out and back in as `principal`; this tab's shell is not read again. */
    signInElsewhere: (principal: string) => void (session.viewer = principal),
  };
}

/** Viewers whose Run reads have not answered yet. */
const pendingRunsFor = new Set<string>();
/** Whether the Card page holds its read across workspace moves, as the real route does. */
const holdCards = { on: false };

/**
 * The Experiment workspace's report, as the real one makes it: each visit
 * reads the Run in the browser as whoever the session cookie names then, and
 * an answer names that viewer to the shell before the Run is reported. A Run
 * named `Run <id>` loads unless its id is `refused` or the viewer's read is
 * pending; null until then, and withdrawn when the page leaves.
 */
function ExperimentRun() {
  const shell = useOutletContext<ShellContext>();
  const [search] = useSearchParams();
  const run = search.get('kind') === 'Experiment' ? search.get('run') : null;
  const [loaded, setLoaded] = useState<string | null>(null);
  useEffect(() => {
    const readAs = cookie.viewer;
    if (!run || run === 'refused' || pendingRunsFor.has(readAs)) return setLoaded(null);
    shell.viewerSeen(readAs);
    setLoaded(run);
  }, [shell.viewerSeen, run, search.toString()]);
  useEffect(() => {
    shell.runOpened(loaded ? { run: loaded, label: `Run ${loaded}` } : null);
    return () => shell.runOpened(null);
  }, [shell.runOpened, loaded]);
  return null;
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
  expect(navigation(shell.container).destinationLink('Experiments')).toBeUndefined();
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
const ACME_RECENT = ['support-desk.request', 'churn-model@2', 'policy-check · 01JFE4XY…96BD7', 'wyrd-example-py #214', 'wyrd-example-py@3'];

test('recent follows viewer tenant and record', async () => {
  // Six records opened in Acme, then an execution, a Card and a trace reopened at another node, tab and span.
  const tab = await mount('/t/acme');
  expect(tab.container.textContent).not.toContain('Recent');
  for (const to of [
    '/t/acme/cards/detail?kind=Verifier&name=check&version=1',
    '/t/acme/cards/detail?kind=Model&name=churn-model&version=2&tab=files',
    `/t/acme/verify/executions/${EXECUTION}`,
    '/t/acme/observe/traces/trace-1',
    '/t/acme/repositories/wyrd-example-py?version=3',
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

test('recent keeps the pull request record its parent route opened', async () => {
  const tab = await mount('/t/acme');
  await tab.go('/t/acme/repositories/wyrd-example-py/pulls/214?host=github.com&repository_id=77');
  await tab.go('/t/acme/repositories/wyrd-example-py/pulls/215?host=github.com&repository_id=77&set=g1');
  expect(tab.recent()).toEqual(['wyrd-example-py #215', 'wyrd-example-py #214']);
  expect(tab.recentHrefs()[0]).toBe('/t/acme/repositories/wyrd-example-py/pulls/215?host=github.com&repository_id=77&set=g1');
});

test('recent follows the viewer the pages read as after another tab signs in', async () => {
  const tab = await mount('/t/acme');
  await tab.go(`/t/acme/verify/executions/${EXECUTION}`);
  expect(tab.recent()).toEqual(['policy-check · 01JFE4XY…96BD7']);
  const before = tab.renders.length;

  // Another tab signs out and back in as someone else; this shell's own read stays settled, but each page reads as the new viewer.
  tab.signInElsewhere('principal-2');
  await tab.go('/t/acme/cards/detail?kind=Model&name=churn-model&version=2');
  expect(tab.recent()).toEqual(['churn-model@2']);
  await tab.go('/t/acme/settings/people');
  expect(tab.recent()).toEqual(['churn-model@2']);
  expect(tab.renders.slice(before + 1).flatMap((each) => each.recent)).not.toContain('policy-check · 01JFE4XY…96BD7');
  expect(JSON.parse(sessionStorage.getItem('wyrd-recent:principal-1:acme')!).map((each: { label: string }) => each.label)).toEqual(['policy-check · 01JFE4XY…96BD7']);
});

test('a non-record page reconciles the viewer after another tab signs in', async () => {
  const tab = await mount('/t/acme');
  await tab.go(`/t/acme/verify/executions/${EXECUTION}`);
  expect(tab.recent()).toEqual(['policy-check · 01JFE4XY…96BD7']);
  const before = tab.renders.length;

  // Straight to Verify, no record page first: its own read names the new viewer, so the first viewer's Recent never shows.
  tab.signInElsewhere('principal-2');
  await tab.go('/t/acme/verify');
  expect(tab.recent()).toEqual([]);
  expect(tab.renders.slice(before + 1).flatMap((each) => each.recent)).toEqual([]);
});

test("a Run loaded for one viewer never enters another viewer's Recent", async () => {
  const run = '/t/acme/cards/detail?kind=Experiment&name=churn&version=1&run=r1';
  const tab = await mount(run);
  expect(tab.recent()).toEqual(['churn@1 · Run r1']);

  // The same Run page, still mounted, read as a new viewer whose Run read has not answered: the first viewer's Run is not theirs.
  tab.signInElsewhere('principal-2');
  pendingRunsFor.add('principal-2');
  const before = tab.renders.length;
  await tab.go(`${run}&tab=metrics`);
  expect(tab.recent()).toEqual([]);

  // Leaving and reopening it before their own read answers admits nothing either.
  await tab.go('/t/acme/verify');
  await tab.go(run);
  expect(tab.recent()).toEqual([]);
  expect(tab.renders.slice(before + 1).flatMap((each) => each.recent)).toEqual([]);
  expect(sessionStorage.getItem('wyrd-recent:principal-2:acme')).toBeNull();

  // Once their read answers, the Run enters their own Recent.
  pendingRunsFor.clear();
  await tab.go(`${run}&tab=overview`);
  expect(tab.recent()).toEqual(['churn@1 · Run r1']);
});

test('paging Account, People or Roles or changing a Gateway tab under the held Settings read reconciles the viewer', async () => {
  for (const [first, next] of [
    ['/t/acme/settings/account', '/t/acme/settings/account?after=k1'],
    ['/t/acme/settings/people', '/t/acme/settings/people?after=p1'],
    ['/t/acme/settings/roles', '/t/acme/settings/roles?after=r1'],
    ['/t/acme/settings/gateway?tab=overview', '/t/acme/settings/gateway?tab=controls'],
  ]) {
    const tab = await mount(`/t/acme/verify/executions/${EXECUTION}`);
    await tab.go(first);
    expect(tab.recent()).toEqual(['policy-check · 01JFE4XY…96BD7']);
    const before = tab.renders.length;

    // The Settings layout is not read again; the section's own read names the new viewer.
    tab.signInElsewhere('principal-2');
    await tab.go(next);
    expect(tab.recent(), next).toEqual([]);
    expect(tab.renders.slice(before + 1).flatMap((each) => each.recent), next).toEqual([]);
    await tab.unmount();
  }
});

test('choosing a pinned review reconciles the viewer while the pull request history is held', async () => {
  const pull = '/t/acme/repositories/wyrd-example-py/pulls/214?host=github.com&repository_id=77';
  const tab = await mount(pull);
  expect(tab.recent()).toEqual(['wyrd-example-py #214']);
  const before = tab.renders.length;

  // Pinning a review reads only the pin, as the new viewer; the first viewer's history and Recent are not theirs.
  tab.signInElsewhere('principal-2');
  await tab.go(`${pull}&set=g1`);
  expect(tab.recent()).toEqual([]);
  expect(tab.renders.slice(before + 1).flatMap((each) => each.recent)).toEqual([]);
  expect(sessionStorage.getItem('wyrd-recent:principal-2:acme')).toBeNull();
});

test('paging the pull request history under a held pinned review reconciles the viewer', async () => {
  const pinned = '/t/acme/repositories/wyrd-example-py/pulls/214?host=github.com&repository_id=77&set=g1';
  const tab = await mount(`/t/acme/verify/executions/${EXECUTION}`);
  await tab.go(pinned);
  expect(tab.recent()).toEqual(['wyrd-example-py #214', 'policy-check · 01JFE4XY…96BD7']);
  const before = tab.renders.length;

  // Paging the history reads only the history, as the new viewer; the pinned review read as the first viewer is held.
  tab.signInElsewhere('principal-2');
  await tab.go(`${pinned}&history=${encodeURIComponent(JSON.stringify([{ name: 'after', value: 'c1' }]))}`);
  expect(tab.recent()).toEqual(['wyrd-example-py #214']);
  expect(tab.renders.slice(before + 1).flatMap((each) => each.recent)).not.toContain('policy-check · 01JFE4XY…96BD7');
  expect(JSON.parse(sessionStorage.getItem('wyrd-recent:principal-2:acme')!).map((each: { label: string }) => each.label)).toEqual(['wyrd-example-py #214']);
});

test("a Run first read as a new viewer under the held Card page never enters the previous viewer's Recent", async () => {
  holdCards.on = true;
  const card = '/t/acme/cards/detail?kind=Experiment&name=churn&version=1';
  const tab = await mount(`${card}&run=r1`);
  expect(tab.recent()).toEqual(['churn@1 · Run r1']);
  const before = tab.renders.length;

  // The Card page is not read again; the workspace reads the new Run as the new viewer, who did not open this Card.
  tab.signInElsewhere('principal-2');
  await tab.go(`${card}&run=r2`);
  expect(tab.recent()).toEqual([]);
  expect(tab.renders.slice(before + 1).flatMap((each) => each.recent)).toEqual([]);
  expect(JSON.parse(sessionStorage.getItem('wyrd-recent:principal-1:acme')!).map((each: { label: string }) => each.label)).toEqual(['churn@1 · Run r1']);
  expect(sessionStorage.getItem('wyrd-recent:principal-2:acme')).toBeNull();
});

test('a pull request whose history is refused or empty never enters Recent', async () => {
  const tab = await mount('/t/acme');
  for (const number of ['404', '403', '214']) await tab.go(`/t/acme/repositories/wyrd-example-py/pulls/${number}?host=github.com&repository_id=77`);
  expect(tab.recent()).toEqual(['wyrd-example-py #214']);
});

test('recent tells Runs and Repository versions apart and admits only loaded Runs', async () => {
  const tab = await mount('/t/acme');
  for (const to of [
    '/t/acme/cards/detail?kind=Experiment&name=churn&version=1',
    '/t/acme/cards/detail?kind=Experiment&name=churn&version=1&run=r1&tab=metrics',
    '/t/acme/cards/detail?kind=Experiment&name=churn&version=1&run=refused',
    '/t/acme/repositories/wyrd-example-py?version=3',
    '/t/acme/repositories/wyrd-example-py?version=4',
    '/t/acme/repositories/github?version=1',
  ]) {
    await tab.go(to);
  }
  expect(tab.recent()).toEqual(['github@1', 'wyrd-example-py@4', 'wyrd-example-py@3', 'churn@1 · Run r1', 'churn@1']);
});

test('recent keeps only canonical record entries of this tenant', async () => {
  const entry = (key: string, href: string, label = key) => ({ key, href, label });
  sessionStorage.setItem(
    'wyrd-recent:principal-1:acme',
    JSON.stringify([
      entry('', '/t/acme/verify/executions/E0', 'no key'),
      entry('verify/executions/E1', '/t/acme/verify/executions/E1', 'kept'),
      entry('verify/executions/E1', '/t/acme/verify/executions/E1?node=x', 'duplicate'),
      entry('verify', '/t/acme/verify', 'not a record'),
      entry('verify/executions/E2', '/t/acme/../beta/verify/executions/E2', 'escapes'),
      entry('verify/executions/E3', '/t/acme/observe/traces/E3', 'other identity'),
      entry('observe/traces/T1', '/t/acme/observe/traces/T1', ''),
      entry('cards/detail?kind=Model&name=m&version=1', '/t/acme/cards/detail?kind=Model&name=m&version=1&tab=yaml', 'm@1'),
    ]),
  );
  const tab = await mount('/t/acme');
  expect(tab.recent()).toEqual(['kept', 'm@1']);
});

test('the shell builds a trace label once per loaded trace, not per keystroke', async () => {
  const tab = await mount('/t/acme/observe/traces/trace-1');
  expect(tab.recent()).toEqual(['support-desk.request']);
  const built = vi.mocked(loaders.spanTree).mock.calls.length;
  await act(async () => tab.container.querySelector<HTMLButtonElement>('button.mx-2')!.click());
  const input = document.querySelector<HTMLInputElement>('input[placeholder^="Jump to"]')!;
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!;
  for (const value of ['g', 'go', 'goq']) {
    await act(async () => {
      setter.call(input, value);
      input.dispatchEvent(new Event('input', { bubbles: true }));
    });
  }
  expect(vi.mocked(loaders.spanTree).mock.calls.length).toBe(built);
});

test('narrow navigation takes focus, dismisses in place and stays closed on Back', async () => {
  const tab = await mount('/t/acme/verify');
  const toggle = tab.container.querySelector<HTMLButtonElement>('button[aria-controls="tenant-nav"]')!;
  const nav = tab.container.querySelector<HTMLElement>('#tenant-nav')!;
  const open = async () => {
    await act(async () => toggle.click());
    expect(toggle.getAttribute('aria-expanded')).toBe('true');
    expect(nav.contains(document.activeElement)).toBe(true);
  };

  await open();
  await act(async () => nav.querySelector<HTMLButtonElement>('button[aria-label="Close navigation"]')!.click());
  expect(toggle.getAttribute('aria-expanded')).toBe('false');
  expect(document.activeElement).toBe(toggle);

  await open();
  await act(async () => tab.container.querySelector<HTMLElement>('[data-nav-backdrop]')!.click());
  expect(toggle.getAttribute('aria-expanded')).toBe('false');
  expect(document.activeElement).toBe(toggle);
  expect(tab.container.querySelector('[data-nav-backdrop]')).toBeNull();

  await open();
  await act(async () => [...nav.querySelectorAll<HTMLAnchorElement>('a')].find((link) => link.textContent === 'Registry')!.click());
  await settle();
  expect(tab.router.state.location.pathname).toBe('/t/acme/cards');
  expect(toggle.getAttribute('aria-expanded')).toBe('false');
  await act(async () => tab.router.navigate(-1));
  await settle();
  expect(tab.router.state.location.pathname).toBe('/t/acme/verify');
  expect(toggle.getAttribute('aria-expanded')).toBe('false');
});
