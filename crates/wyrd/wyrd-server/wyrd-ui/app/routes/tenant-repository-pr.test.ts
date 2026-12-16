import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { MemoryRouter } from 'react-router';
import { beforeEach, expect, test, vi } from 'vitest';
import type { WireRequest, WireResult } from 'wyrd-ai-ui/contract';

/** Every Bifrost read, by what it reads: the history page, one generation's members, their executions or failed requirements. */
const recorded: string[] = [];

vi.mock('~/server/session', () => ({
  requireTenantSession: async (_tenant: string, request: Request) => ({ session: { client: () => ({}), api: async () => new Response() }, url: new URL(request.url) }),
}));
vi.mock('wyrd-ai-ui/node', () => ({
  nodeExecutor: () => ({
    run: async (requests: readonly WireRequest[]) =>
      requests.map((request): WireResult => {
        const sql = request.op === 'bifrost.query' ? request.sql : '';
        const params = request.op === 'bifrost.query' ? (request.params ?? []) : [];
        if (sql.startsWith('SELECT generation') && !sql.includes('verifier_ref')) {
          recorded.push('history');
          return table(['generation', 'observed_at', 'head_sha', 'title', 'full_name', 'admission_cause'], [GEN_NEW, '2026-12-02T00:00:00Z', 'h2', 'Fix', 'acme/policy', 'fresh_review'], [GEN_OLD, '2026-12-01T00:00:00Z', 'h1', 'Fix', 'acme/policy', 'fresh_review']);
        }
        if (sql.includes('verifier_ref, execution_id')) {
          recorded.push(`members ${params.find((value) => value === GEN_NEW || value === GEN_OLD)}${sql.includes('>') ? ' after' : ''}`);
          return table(['generation', 'observed_at', 'head_sha', 'title', 'full_name', 'admission_cause', 'verifier_card_uid', 'verifier_ref', 'execution_id', 'admission_disposition', 'refusal_code', 'refusal_message'], [GEN_NEW, '2026-12-02T00:00:00Z', 'h2', 'Fix', 'acme/policy', 'fresh_review', 'uid-1', JSON.stringify({ name: 'review', version: '1.0.0' }), 'ex-1', 'admitted', null, null]);
        }
        recorded.push('executions');
        return table(['execution_id', 'verifier_card_uid', 'status', 'verdict', 'result_id'], ['ex-1', 'uid-1', 'completed', 'passed', null]);
      }),
  }),
}));

const GEN_NEW = 'gen-new';
const GEN_OLD = 'gen-old';
const table = (names: string[], ...rows: unknown[][]): WireResult => ({ ok: true, value: { columns: names.map((name) => ({ name })), rows } }) as unknown as WireResult;

const parent = await import('./tenant-repository-pr');
const child = await import('./tenant-repository-pr-review');
const { latestReviewHref, pullHref } = await import('$lib/repositories-host');

const PULL = 'http://ui.test/t/dev/repositories/policy/pulls/7';
const identity = 'host=github.com&repository_id=r-1';
const url = (search: string) => new URL(`${PULL}?${search}`);
const params = { tenantKey: 'dev', name: 'policy', number: '7' };
const moved = (route: { shouldRevalidate: (args: never) => boolean }, from: string, to: string, extra = {}) =>
  route.shouldRevalidate({ currentUrl: url(from), nextUrl: url(to), defaultShouldRevalidate: true, ...extra } as never);

beforeEach(() => {
  recorded.length = 0;
});

test('pull request history is read once and reused for the latest review', async () => {
  // The first load reads the history, then the latest review it names, once.
  const data = await parent.loader({ params, request: new Request(url(identity)), context: {} } as never);
  expect(recorded).toEqual(['history', `members ${GEN_NEW}`, 'executions']);
  expect(data.reviews?.latest?.generation).toBe(GEN_NEW);

  // Pinning, unpinning and paging members keep the history; only its own identity and page reread it.
  expect(moved(parent, identity, `${identity}&set=${GEN_OLD}`)).toBe(false);
  expect(moved(parent, `${identity}&set=${GEN_OLD}`, identity)).toBe(false);
  expect(moved(parent, identity, `${identity}&members=${encodeURIComponent('["review","1.0.0","uid-1","ex-1"]')}`)).toBe(false);
  expect(moved(parent, identity, `${identity}&history=${encodeURIComponent(`["2026-12-02T00:00:00Z","${GEN_NEW}"]`)}`)).toBe(true);
  expect(moved(parent, identity, 'host=github.com&repository_id=r-2')).toBe(true);
  expect(moved(parent, identity, identity)).toBe(true);
  expect(moved(parent, identity, `${identity}&set=${GEN_OLD}`, { formMethod: 'POST' })).toBe(true);

  // The generation read follows a pinned review and its members; the history page alone reads nothing there.
  expect(moved(child, identity, `${identity}&set=${GEN_OLD}`)).toBe(true);
  expect(moved(child, `${identity}&set=${GEN_OLD}`, `${identity}&set=${GEN_OLD}&members=%5B%5D`)).toBe(true);
  expect(moved(child, identity, `${identity}&members=%5B%5D`)).toBe(false);
  expect(moved(child, `${identity}&set=${GEN_OLD}`, `${identity}&set=${GEN_OLD}&history=%5B%5D`)).toBe(false);
});

test('latest and pinned member pages read only the generation', async () => {
  const link = { repository: 'policy', number: 7, host: 'github.com', repository_id: 'r-1' };
  const cursor = ['review', '1.0.0', 'uid-1', 'ex-1'];
  const loaded = { generation: GEN_NEW, membersCursor: undefined };

  // The page the first load read is reused; anything else reads exactly the cached latest generation.
  expect(latestReviewHref('/t/dev', { ...link, first: GEN_NEW }, loaded)).toBeUndefined();
  const next = latestReviewHref('/t/dev', { ...link, first: GEN_NEW, members: cursor }, loaded);
  expect(next).toBe(`${pullHref('/t/dev', { ...link, generation: GEN_NEW, members: cursor }).replace('?', '?index&')}`);
  expect(latestReviewHref('/t/dev', { ...link, first: GEN_NEW }, undefined)).toContain(`set=${GEN_NEW}`);
  // A pinned review, or a continued history page without one, has no latest to read.
  expect(latestReviewHref('/t/dev', { ...link, first: GEN_NEW, generation: GEN_OLD }, loaded)).toBeUndefined();
  expect(latestReviewHref('/t/dev', { ...link }, loaded)).toBeUndefined();

  // That read is the generation's own: members, executions, never the history.
  const page = await child.loader({ params, request: new Request(new URL(`http://ui.test${next}`)), context: {} } as never);
  expect(recorded).toEqual([`members ${GEN_NEW} after`, 'executions']);
  expect(page?.generation).toBe(GEN_NEW);
});

test('member pagers keep the latest review unpinned and a pinned one pinned', async () => {
  const { ReviewSets } = await import('~/components/repositories/ReviewSets');
  const review = { generation: GEN_NEW, observed_at: '2026-12-02T00:00:00Z', head_sha: 'h2', title: 'Fix', full_name: 'acme/policy', admission_cause: 'fresh_review' };
  const selected = {
    state: 'populated',
    data: { review, members: [{ execution_id: 'ex-1', verifier: { kind: 'Verifier', name: 'review', version: '1.0.0', uid: 'uid-1' }, admission_disposition: 'admitted', refusal_code: null, refusal_message: null }], executions: { state: 'populated', data: {} }, next: ['review', '1.0.0', 'uid-1', 'ex-1'] },
  };
  const link = { repository: 'policy', number: 7, host: 'github.com', repository_id: 'r-1' };
  const draw = (generation?: string) =>
    renderToStaticMarkup(
      createElement(
        MemoryRouter,
        null,
        createElement(ReviewSets, {
          input: { host: 'github.com', repository_id: 'r-1', number: 7, ...(generation ? { generation } : {}), members: ['a', 'b', 'c', 'd'] },
          result: { state: 'populated', data: { history: { state: 'populated', data: { reviews: [review] } }, selected } },
          link: (intent: { name: string; input: unknown }) => (intent.name === 'review_set.open' ? pullHref('/t/dev', { ...link, ...(intent.input as object) }) : undefined),
        } as never),
      ),
    );
  const pagers = (html: string) => [...html.matchAll(/href="([^"]+)"[^>]*>(More members|First members)</g)].map(([, href, label]) => `${label}: ${href.replaceAll('&amp;', '&')}`);
  for (const each of pagers(draw())) expect(each, 'latest').not.toContain('set=');
  for (const each of pagers(draw(GEN_NEW))) expect(each, 'pinned').toContain(`set=${GEN_NEW}`);
  expect(pagers(draw())).toHaveLength(2);
});

test('following the latest review never shows another review while it is read', async () => {
  const { heldReview } = await import('$lib/repositories-host');
  const scope = (generation: string) => JSON.stringify(['repo', 7, 'github.com', 'r-1', null, generation]);
  const pinned = { scope: scope('gen-old'), value: { generation: 'gen-old', membersCursor: ['m-2'] } };
  expect(heldReview(pinned, scope('gen-new'))).toBeUndefined();
  expect(heldReview(pinned, undefined)).toBeUndefined();
  // The same review's next member page keeps the page shown last while it is read.
  expect(heldReview(pinned, scope('gen-old'))).toBe(pinned.value);
});
