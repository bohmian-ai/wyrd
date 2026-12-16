// @vitest-environment jsdom
/**
 * The execution page keeps what the reader chose in its link: a cleared graph
 * selection, the report and finding a reader followed to its producer, and a
 * direct run's attempted progress all survive a reload and Back.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { RouterProvider, createMemoryRouter } from 'react-router';
import { afterEach, beforeAll, beforeEach, expect, test, vi } from 'vitest';
import type { WireRequest, WireResult } from 'wyrd-ai-ui/contract';
import { findingFeedback, reviewedDetails } from '$lib/ui-fixtures';

let answers: Record<string, () => WireResult>;

vi.mock('~/server/session', () => ({
  requireTenantSession: async (_tenant: string, request: Request) => ({ session: { client: () => ({}), api: async () => new Response() }, url: new URL(request.url) }),
}));
vi.mock('wyrd-ai-ui/node', () => ({
  nodeExecutor: () => ({ run: async (requests: readonly WireRequest[]) => requests.map((request) => answers[request.op]()) }),
}));
// The graph's own canvas is React Flow's; the page owns what a cleared selection means.
vi.mock('~/components/verify/VerifierGraph', () => ({
  VerifierGraph: ({ onSelect }: { onSelect: (key: string) => void }) => (
    <button type="button" data-pane onClick={() => onSelect('')}>
      graph background
    </button>
  ),
}));

const route = await import('./tenant-verify-execution');

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

const ok = (value: unknown): WireResult => ({ ok: true, value }) as WireResult;
const verifier = { kind: 'Verifier', name: 'reviewer', version: '1.0.0', uid: 'uid-1' };
const code = (entrypoint: string) => ({ kind: 'code', entrypoint, source: { inline: `def ${entrypoint}(): ...` } });
/** A completed direct execution of a Verifier whose `review` step returned a code review report. */
const completed = {
  execution_id: 'ex-1',
  status: 'completed',
  dispatches: [],
  result: { execution_id: 'ex-1', verifier, run_id: 'run-1', subject: { kind: 'Model', name: 'ranker', version: '1' }, outcome: { verdict: 'failed', requirements: [{ id: 'tone', outcome: 'passed' }] } },
};
const notQueued = { ok: false, problem: { code: 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND', title: 'Execution not found', status: 404 } } as WireResult;

beforeEach(() => {
  answers = {
    'verification.get_execution': () => ok(completed),
    'cards.get_by_ref': () =>
      ok({ card: { kind: 'Verifier', metadata: verifier, spec: { steps: [{ id: 'read', action: code('read') }, { id: 'review', action: code('review') }], requirements: [{ id: 'tone', statement: 'Kind', check: { kind: 'assert', path: 'steps.review.output.summary', operator: 'is_non_empty' } }] } } }),
    'verification.list_invocations': () => ok({ items: [], next_cursor: null, history: { pending: 0, failed: 0 } }),
    'verification.list_publications': () => ok({ items: [], next_cursor: null }),
    'verification.get_execution_details': () => ok(reviewedDetails),
    'verification.get_finding_feedback': () => ok(findingFeedback),
  };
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
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  document.body.innerHTML = '';
  vi.unstubAllGlobals();
});

const PAGE = '/t/dev/verify/executions/ex-1';

/** Let the loader's reads and React's commit finish. */
const settle = () =>
  act(async () => {
    for (let i = 0; i < 10; i += 1) await new Promise((resolve) => setTimeout(resolve));
  });

/** Open the execution page at `search`, as a fresh load or a reload of that link does. */
async function open(search: string) {
  const router = createMemoryRouter(
    [
      { path: '/t/:tenantKey/verify/executions/:executionId', Component: route.default, loader: route.loader, shouldRevalidate: route.shouldRevalidate },
      { path: '/t/:tenantKey/verify/executions/:executionId/feedback', loader: () => ({ state: 'populated', data: findingFeedback }) },
    ],
    { initialEntries: [`${PAGE}${search}`] },
  );
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));
  await settle();
  const link = () => new URLSearchParams(router.state.location.search);
  const reload = () => {
    document.body.innerHTML = '';
    return open(router.state.location.search);
  };
  const click = async (selector: string, text?: string) => {
    const target = [...container.querySelectorAll<HTMLElement>(selector)].find((each) => !text || each.textContent?.includes(text));
    expect(target, `${selector} ${text ?? ''}`).toBeDefined();
    await act(async () => target!.click());
    await settle();
  };
  const back = async () => {
    await act(async () => router.navigate(-1));
    await settle();
  };
  return { container, link, reload, click, back };
}

const inspected = (container: HTMLElement) => container.querySelector('[data-inspect]')?.getAttribute('data-inspect') ?? null;

test('a background click in the graph clears the selection through reload and Back', async () => {
  const page = await open('?tab=pipeline&node=step:read');
  expect(inspected(page.container)).toBe('step:read');
  await page.click('[data-tab="graph"]');
  await page.click('[data-pane]');
  expect(page.link().get('node')).toBe('none');
  expect(inspected(page.container)).toBeNull();

  const reloaded = await page.reload();
  expect(reloaded.link().get('node')).toBe('none');
  expect(inspected(reloaded.container)).toBeNull();

  await page.back();
  expect(inspected(page.container)).toBe('step:read');
});

test("a finding keeps the report through reload, and its producer keeps the finding's context", async () => {
  const page = await open('?node=report');
  await page.click('[data-finding="docstring"]');
  expect(page.link().get('node')).toBe('report');
  expect(page.link().get('finding')).toBe('docstring');

  const reloaded = await page.reload();
  expect(reloaded.container.querySelector('[data-finding="docstring"]')?.getAttribute('aria-current')).toBe('true');

  await reloaded.click('button', 'Producer step →');
  expect(reloaded.link().get('finding')).toBe('docstring');
  const producer = async (shown: HTMLElement) => {
    expect(inspected(shown)).toBe('step:review');
    expect(shown.querySelector('[data-inspect] [data-details]')?.textContent).toContain('The refund window disagrees with the 30-day policy.');
    expect([...shown.querySelectorAll('button')].some((each) => each.textContent === '← Back to finding docstring')).toBe(true);
  };
  await producer(reloaded.container);
  const again = await reloaded.reload();
  await producer(again.container);

  await again.click('button', '← Back to finding docstring');
  expect(again.link().get('node')).toBe('report');
  expect(again.container.querySelector('[data-finding="docstring"]')?.getAttribute('aria-current')).toBe('true');
});

test("a direct run's attempted progress is never offered as unread", async () => {
  answers['verification.list_invocations'] = () => notQueued;
  answers['verification.list_publications'] = () => notQueued;
  const page = await open('?tab=pipeline&node=step:read&view=declaration');
  expect(page.container.querySelector('[data-inspect]')?.textContent).toContain('This execution ran directly and records no invocation progress.');
  expect([...page.container.querySelectorAll('button')].some((each) => each.textContent === "Read this step's invocations and outputs")).toBe(false);
});
