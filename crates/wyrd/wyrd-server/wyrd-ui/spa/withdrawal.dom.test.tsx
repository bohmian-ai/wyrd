// @vitest-environment jsdom
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { expect, test, vi } from 'vitest';
import { QueryClientProvider } from '@tanstack/react-query';
import { createMemoryHistory, RouterProvider } from '@tanstack/react-router';
import { querySession } from '@spa/features/query/session';
import { fallbackProblem } from '@spa/lib/problems';
import { analyticsAssetQueryOptions } from '@spa/lib/queries';
import { SessionController } from '@spa/lib/session';
import { createSpaRouter } from './router';

// Monaco needs a real browser; the editor shows its textarea until Monaco loads.
vi.mock('monaco-editor', () => new Promise(() => {}));

const [TENANT, VIEWER] = ['acme', 'user-1'];
const KEPT = '00000000-0000-4000-8000-000000000001';
const SOURCE = '00000000-0000-4000-8000-000000000002';
const CHART = '00000000-0000-4000-8000-000000000003';
const BOARD = '00000000-0000-4000-8000-000000000004';
const PANELS = '00000000-0000-4000-8000-000000000005';
const EXECUTE = `/analytics/dashboards/${PANELS}/execute`;
const PREVIEW = '/analytics/dashboards/execute';

const ASSETS: Readonly<Record<string, { readonly title: string; readonly definition: object }>> = {
  [KEPT]: { title: 'Kept query', definition: { kind: 'query', spec: { sql: 'SELECT 0' } } },
  [SOURCE]: { title: 'Source query', definition: { kind: 'query', spec: { sql: 'SELECT 1' } } },
  [CHART]: {
    title: 'Source chart',
    definition: {
      kind: 'chart',
      spec: { query: { saved: { id: SOURCE, revision: 1 } }, visualization: { type: 'table' }, unit: null },
    },
  },
  [BOARD]: {
    title: 'Service board',
    definition: { kind: 'dashboard', spec: { default_range: { last: '1h' }, variables: [], panels: [] } },
  },
  [PANELS]: {
    title: 'Panel board',
    definition: {
      kind: 'dashboard',
      spec: {
        default_range: { last: '1h' },
        variables: [],
        panels: [1, 2, 3, 4].map((n) => ({
          id: `p${n}`,
          title: `Panel ${n}`,
          layout: { x: 0, y: n * 4, w: 6, h: 4 },
          chart: { inline: { query: { inline: { sql: `SELECT ${n}` } }, visualization: { type: 'table' } } },
        })),
      },
    },
  },
};

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });

/** The whole console, opened on the kept query, over a server that answers saved assets until one is withdrawn. */
async function openConsole() {
  const withdrawn = new Map<string, number>();
  const refusals = new Map<string, number>();
  const executions: string[] = [];
  const session = {
    tenant: TENANT,
    tenant_id: 't1',
    tenant_name: 'Acme',
    principal_id: VIEWER,
    principal_kind: 'user',
    username: 'ada',
    credential: 'password',
    permissions: ['cards:read'],
    expires_at: '2030-01-01T00:00:00Z',
  };
  vi.stubGlobal(
    'fetch',
    vi.fn<typeof fetch>(async (input, init) => {
      const url = String(input);
      const path = url.slice(url.indexOf('/analytics'));
      if (path.endsWith('/execute')) executions.push(path);
      const refused = refusals.get(`${init?.method} ${path}`);
      if (refused !== undefined) return json(fallbackProblem(refused), refused);
      if (path === EXECUTE || path === PREVIEW) {
        const body = JSON.parse(String(init?.body)) as {
          definition?: { panels: { id: string }[] };
          selections: { range: object };
        };
        const ids = body.definition?.panels.map(({ id }) => id) ?? ['p1', 'p2', 'p3', 'p4'];
        const answer = body.definition ? 'previewed' : 'saved';
        // Any outcome does; this one shows its text without drawing a chart.
        const panels = ids.map((id) => ({ id, outcome: { state: 'schema_mismatch', problems: [`${answer} ${id}`] } }));
        return json({ bucket: '1 minute', range: body.selections.range, panels });
      }
      if (url.includes('/auth/browser/session')) return json({ sessions: [session] });
      const id = /\/analytics\/assets\/([\w-]+)/.exec(url)?.[1] ?? '';
      const asset = ASSETS[id];
      const refusal = asset ? withdrawn.get(id) : 503;
      if (refusal !== undefined) return json(fallbackProblem(refusal), refusal);
      const summary = { id, title: asset.title, revision: 1, access: { edit: true, manage: true } };
      return json({ ...asset, revision: 1, summary });
    }),
  );
  const controller = new SessionController();
  const router = createSpaRouter(controller);
  router.update({
    history: createMemoryHistory({ initialEntries: [`/t/${TENANT}/query?asset=${KEPT}`] }),
    context: router.options.context,
  });
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  act(() =>
    root.render(
      <QueryClientProvider client={controller.queryClient}>
        <RouterProvider router={router} />
      </QueryClientProvider>,
    ),
  );
  const recent = () => controller.recent.map(({ label }) => label);
  const opened = () => querySession(controller.queryClient, TENANT, VIEWER).state.opened.map(({ title }) => title);
  // Outside `act`, which would hold back the renders this waits for.
  const settle = (check: () => void) => vi.waitFor(check, { timeout: 10_000 });
  const console = {
    container,
    /** Every dashboard run sent, saved or previewed, by path. */
    executions,
    /** `METHOD /path` requests the server refuses, by status. */
    refusals,
    async click(label: string, within = 'body') {
      const named = () =>
        [...document.querySelectorAll<HTMLButtonElement>(`${within} button`)].find(
          (button) => !button.disabled && (button.getAttribute('aria-label') ?? button.textContent?.trim()) === label,
        );
      await settle(() => expect(named(), label).toBeDefined());
      named()?.click();
    },
    recent,
    opened,
    settle,
    /** The SQL on screen, or undefined while no definition is shown. */
    sql: () => container.querySelector('textarea')?.value,
    alert: () => container.querySelector('[role="alert"]'),
    async visit(path: string) {
      await router.navigate({ href: `/t/${TENANT}${path}` });
    },
    async open(path: string, title: string) {
      await console.visit(path);
      await settle(() => expect(recent()[0]).toBe(title));
    },
    /** The server withdraws an asset that is on screen, and its next read learns so. */
    async withdraw(id: string, revision: number | null, status: number) {
      withdrawn.set(id, status);
      const { queryKey } = analyticsAssetQueryOptions(TENANT, VIEWER, id, revision);
      await controller.queryClient.refetchQueries({ queryKey, exact: true });
    },
    close() {
      act(() => root.unmount());
      container.remove();
      controller.dispose();
      vi.unstubAllGlobals();
    },
  };
  await settle(() => expect(recent()).toEqual(['Kept query']));
  return console;
}

test('a withdrawn query and the chart that draws it leave both Recently opened and the shell Recent', async () => {
  const view = await openConsole();
  try {
    await view.open(`/query?asset=${SOURCE}`, 'Source query');
    await view.open(`/query?asset=${CHART}`, 'Source chart');
    expect(view.recent()).toEqual(['Source chart', 'Source query', 'Kept query']);
    expect(view.opened()).toEqual(['Source chart', 'Source query', 'Kept query']);

    // The chart pins revision 1 of the query, so that is the read that is refused.
    await view.withdraw(SOURCE, 1, 403);
    await view.settle(() => expect(view.recent()).toEqual(['Kept query']));
    expect(view.opened()).toEqual(['Kept query']);

    // The query's latest revision was read before the refusal. Passing through the kept
    // query clears the chart's own alert, so the next alert belongs to the reopened query.
    await view.visit(`/query?asset=${KEPT}`);
    await view.settle(() => expect(view.sql()).toBe('SELECT 0'));
    expect(view.alert()).toBeNull();
    await view.visit(`/query?asset=${SOURCE}`);
    await view.settle(() => expect(view.alert()).not.toBeNull());
    expect(view.sql()).toBeUndefined();
    expect(view.container.textContent).not.toContain('SELECT 1');
    expect(view.recent()).toEqual(['Kept query']);
    expect(view.opened()).toEqual(['Kept query']);
  } finally {
    view.close();
  }
}, 30_000);

test('a withdrawn query on screen leaves both lists', async () => {
  const view = await openConsole();
  try {
    expect(view.opened()).toEqual(['Kept query']);
    await view.withdraw(KEPT, null, 404);
    await view.settle(() => expect(view.recent()).toEqual([]));
    expect(view.opened()).toEqual([]);
  } finally {
    view.close();
  }
}, 30_000);

test('a withdrawn dashboard leaves the shell Recent and keeps the others', async () => {
  const view = await openConsole();
  try {
    await view.open(`/dashboards/${BOARD}`, 'Service board');
    expect(view.container.textContent).toContain('Service board');
    await view.withdraw(BOARD, null, 403);
    await view.settle(() => expect(view.recent()).toEqual(['Kept query']));
    await view.settle(() => expect(view.container.textContent).not.toContain('Service board'));
  } finally {
    view.close();
  }
}, 30_000);

test.each([
  ['Refresh', `POST ${EXECUTE}`],
  ['Save', `PUT /analytics/assets/${PANELS}`],
])('a dashboard refused on %s withdraws its draft and results until it is read again', async (action, request) => {
  const view = await openConsole();
  const text = () => view.container.textContent;
  try {
    await view.open(`/dashboards/${PANELS}`, 'Panel board');
    await view.settle(() => expect(text()).toContain('saved p1'));
    await view.click('Edit');
    await view.click('Configure Panel 1');
    await view.click('Remove panel');
    await view.settle(() => expect(text()).toContain('Unsaved changes'));

    view.refusals.set(request, 403);
    await view.click(action);
    await view.settle(() => expect(text()).toContain('Dashboard unavailable'));
    expect(view.container.querySelectorAll('[role="alert"]')).toHaveLength(1);
    expect(view.alert()?.textContent).toContain(fallbackProblem(403).title);
    await view.settle(() => expect(view.recent()).toEqual(['Kept query']));
    for (const gone of ['Panel board', 'Panel 2', 'saved p2', 'Unsaved changes']) expect(text()).not.toContain(gone);

    // Retry reads and runs the dashboard anew, without the draft that removed Panel 1.
    view.refusals.clear();
    view.executions.length = 0;
    await view.click('Retry');
    await view.settle(() => expect(text()).toContain('saved p1'));
    expect(view.executions).toEqual([EXECUTE]);
    expect(text()).not.toContain('Unsaved changes');
  } finally {
    view.close();
  }
}, 30_000);

test.each([1, 4])('a new range or a refresh runs the dashboard once after %i panel previews', async (count) => {
  const view = await openConsole();
  const text = () => view.container.textContent;
  const previewPanels = async () => {
    for (let n = 1; n <= count; n += 1) {
      await view.click(`Configure Panel ${n}`);
      await view.settle(() =>
        expect(view.container.querySelector<HTMLInputElement>('[aria-label="Panel settings"] input')?.value).toBe(`Panel ${n}`),
      );
      await view.click('Preview', '[aria-label="Panel settings"]');
      await view.settle(() => expect(text()).toContain(`previewed p${n}`));
    }
  };
  try {
    await view.open(`/dashboards/${PANELS}`, 'Panel board');
    await view.settle(() => expect(text()).toContain('saved p1'));
    await view.click('Edit');
    view.executions.length = 0;
    await previewPanels();
    expect(view.executions).toEqual(Array<string>(count).fill(PREVIEW));

    view.executions.length = 0;
    await view.visit(`/dashboards/${PANELS}?from=2026-01-01T00:00:00Z&to=2026-01-01T06:00:00Z`);
    await view.settle(() => expect(text()).toContain('saved p1'));
    expect(text()).not.toContain('previewed');
    expect(view.executions).toEqual([EXECUTE]);

    await previewPanels();
    view.executions.length = 0;
    await view.click('Refresh');
    await view.settle(() => expect(text()).not.toContain('previewed'));
    expect(view.executions).toEqual([EXECUTE]);
  } finally {
    view.close();
  }
}, 30_000);
