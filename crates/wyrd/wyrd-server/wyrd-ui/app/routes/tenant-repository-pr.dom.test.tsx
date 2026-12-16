// @vitest-environment jsdom
/**
 * A pull request page with a pinned review: its history and the pinned
 * review are read by two routes, either held while the other rereads, so a
 * page never draws one viewer's pinned members beside another viewer's
 * history.
 */
import { Profiler, act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { RouterProvider, createMemoryRouter, type LoaderFunctionArgs } from 'react-router';
import { afterEach, beforeAll, beforeEach, expect, test, vi } from 'vitest';
import TenantRepositoryPr, { shouldRevalidate } from './tenant-repository-pr';
import { shouldRevalidate as pinnedRevalidates } from './tenant-repository-pr-review';

// The routes' own loaders are server code; this test replaces them, so their server modules are never called.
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
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  vi.unstubAllGlobals();
  document.body.innerHTML = '';
});

const PULL = '/t/acme/repositories/wyrd-example-py/pulls/214?host=github.com&repository_id=77&set=g1';
const MEMBER = 'exec-of-principal-1';
const REFUSED = { code: 'WYRD_AUTH_403_FORBIDDEN', status: 403, title: 'Not allowed to read these reviews' };
const review = { generation: 'g1', observed_at: '2026-12-16T14:00:00Z', head_sha: 'abcdef0123', title: 'Fix churn', full_name: 'acme/wyrd-example-py', admission_cause: 'fresh_review' };

/** Mount the pull request at `PULL`; both loaders read as the session's viewer, and `principal-2` is refused the history. */
async function mount() {
  const session = { viewer: 'principal-1' };
  const history = vi.fn(({ params }: LoaderFunctionArgs) => ({
    tenantKey: 'acme',
    viewer: session.viewer,
    name: params.name!,
    number: Number(params.number),
    problem: undefined,
    reviews: {
      identity: { host: 'github.com', repository_id: '77' },
      historyCursor: undefined,
      history: session.viewer === 'principal-2' ? { state: 'denied', problem: REFUSED } : { state: 'populated', data: { reviews: [review] } },
      latest: undefined,
    },
  }));
  const pinned = vi.fn(() => ({
    viewer: session.viewer,
    generation: 'g1',
    membersCursor: undefined,
    selected:
      session.viewer === 'principal-2'
        ? { state: 'denied', problem: REFUSED }
        : {
            state: 'populated',
            data: {
              review,
              members: [{ execution_id: MEMBER, verifier: { kind: 'Verifier', name: 'policy-check', version: '1' }, admission_disposition: 'reserved', refusal_code: null, refusal_message: null }],
              executions: { state: 'populated', data: {} },
            },
          },
  }));
  const router = createMemoryRouter(
    [
      {
        path: '/t/:tenantKey/repositories/:name/pulls/:number',
        loader: history as never,
        shouldRevalidate,
        Component: TenantRepositoryPr,
        HydrateFallback: () => null,
        children: [{ index: true, id: 'routes/tenant-repository-pr-review', loader: pinned as never, shouldRevalidate: pinnedRevalidates, Component: () => null }],
      },
    ],
    { initialEntries: [PULL] },
  );
  const root = createRoot(document.body.appendChild(document.createElement('div')));
  mounted.push(root);
  /** What every committed render showed: the first viewer's pinned member, and the new viewer's refusal. */
  const renders: { member: boolean; refused: boolean }[] = [];
  await act(async () =>
    root.render(
      <Profiler id="pull" onRender={() => renders.push({ member: Boolean(member()), refused: Boolean(document.body.textContent?.includes(REFUSED.title)) })}>
        <RouterProvider router={router} />
      </Profiler>,
    ),
  );
  return { router, history, pinned, renders, signInElsewhere: (principal: string) => void (session.viewer = principal) };
}

/** The pinned review's member row link, by its execution id. */
const member = () => document.querySelector(`[title="${MEMBER}"]`);

test("paging the history as a new viewer never shows the previous viewer's pinned members beside their refusal", async () => {
  const page = await mount();
  expect(member()).not.toBeNull();
  expect(page.pinned).toHaveBeenCalledTimes(1);
  const before = page.renders.length;

  // Paging the history rereads only the history, as the new viewer; the pinned review read as the first viewer is held.
  page.signInElsewhere('principal-2');
  await act(async () => page.router.navigate(`${PULL}&history=${encodeURIComponent(JSON.stringify([{ name: 'after', value: 'c1' }]))}`));

  // The pinned review is read again as the new viewer, and the page shows only their refusal.
  expect(page.pinned).toHaveBeenCalledTimes(2);
  expect(document.body.textContent).toContain(REFUSED.title);
  expect(member()).toBeNull();
  // No render drew the first viewer's members beside the new viewer's refusal.
  expect(page.renders.slice(before).filter((each) => each.member && each.refused)).toEqual([]);
});
