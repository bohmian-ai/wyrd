/**
 * Investigation console journeys in Chromium against one real Rust server and
 * its Bifrost. Each case seeds its own uniquely named evidence, so any case can
 * run alone or in any order. Faults and holds sit on the browser's side of the
 * wire; every successful answer comes from the server.
 */
import { execFileSync } from 'node:child_process';
import { mkdirSync, readdirSync, readFileSync } from 'node:fs';
import { readFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import type { Locator } from 'playwright';
import { expect, onTestFinished, test } from 'vitest';
import {
  ANSWER_CHECK,
  attributes,
  consolePath,
  deliveriesFixture,
  Journey,
  journey,
  loadFixture,
  newTraceId,
  recentBounds,
  reviewsFixture,
  runnerEvidence,
  serverGate,
  TenantApi,
  unique,
  verifyFixture,
  waitVisible,
  type Bounds,
  type LogSeed,
  type ReviewsFixture,
  type SpanSeed,
} from './support/board';
import {
  answerProblem,
  holdRequest,
  holdResponse,
  installBodyGate,
  intercept,
  loseReply,
  requestTo,
} from './support/holds';
import { exchangeApiKey } from './support/browser';
import { callModel, callsRecorded, each, startProvider } from './support/gateway';
import { assertIntervalsOverlap } from './support/recorder';
import { readSamples, type Sample } from './support/charts';
import { fmtBytes, fmtMoney, fmtNumber } from '@spa/lib/format';

const CASE_TIMEOUT = 150_000;

/* ── Shared page objects ───────────────────────────────────────────────── */

const verifyRows = (j: Journey) => j.page.locator('tbody tr[data-execution-id]');
const verifyIds = (j: Journey) => attributes(verifyRows(j), 'data-execution-id');
const logRows = (j: Journey) => j.page.locator('tbody tr[data-log-id]');
const alertWith = (j: Journey, text: string | RegExp) => j.page.getByRole('alert').filter({ hasText: text });
const button = (j: Journey, name: string) => j.page.getByRole('button', { name, exact: true });
/** Pick `option` from the menu whose button is named `menu` followed by its current value. */
async function pick(j: Journey, menu: string, option: string): Promise<void> {
  await j.page.getByRole('button', { name: new RegExp(`^${menu} `) }).click();
  await j.page.getByRole('option', { name: option, exact: true }).click();
}
/** Pick a preset from the toolbar's time range menu, whose button names the range it shows. */
async function pickRange(j: Journey, preset: string): Promise<void> {
  await j.page.getByRole('button', { name: /^Time range / }).click();
  await button(j, preset).click();
}
const facet = (j: Journey, field: string) => j.page.locator(`[data-facet-field="${field}"]`);
const editor = (j: Journey, label: string) => j.page.locator(`textarea[aria-label="${label}"]`);
const plot = (j: Journey, label: string) => j.page.locator(`[role="img"][aria-label="${label}"]`);
const readouts = (j: Journey) => j.page.locator('[data-plot-readout]:visible');

/** Every value a chart draws, sample by sample; gaps are left out. */
const drawnNumbers = async (chart: Locator) =>
  (await readSamples(chart)).flatMap(({ values }) => Object.values(values)).filter((value) => value !== null);
/** One series of samples already read, with its gaps. */
const seriesValues = (samples: readonly Sample[], key: string) => samples.map(({ values }) => values[key] ?? null);
/** The keys of the series a chart names in its legend. */
const legendKeys = (chart: Locator) => attributes(chart.locator('xpath=../..').locator('[data-legend-series]'), 'data-legend-series');

/** Require `shown` to fit at every supported width in both themes, leaving a screenshot of each when asked to. */
async function captureEverywhere(j: Journey, name: string, shown: Locator, scrolls = false): Promise<void> {
  const shots = process.env.WYRD_UI_VISUAL_OUT_DIR;
  for (const theme of ['light', 'dark'] as const) {
    await j.page.evaluate((mode) => document.documentElement.classList.toggle('dark', mode === 'dark'), theme);
    for (const [width, height] of [
      [1440, 900],
      [1280, 800],
      [390, 844],
    ] as const) {
      await j.page.setViewportSize({ width, height });
      const at = `${name} ${theme} ${width}`;
      await waitVisible(shown);
      // The shell swaps its layout just after the resize, so wait for the settled one.
      await expect
        .poll(
          async () => {
            const page = await j.page.evaluate(() => document.documentElement.scrollWidth);
            const box = (await shown.first().boundingBox())!;
            return [page <= width, box.x >= 0, scrolls || box.x + box.width <= width];
          },
          { message: at },
        )
        .toEqual([true, true, true]);
      await shown.first().scrollIntoViewIfNeeded();
      if (shots) await j.page.screenshot({ path: `${shots}/${name}-${theme}-${width}.png`, animations: 'disabled' });
    }
  }
  await j.page.setViewportSize({ width: 1440, height: 900 });
}

async function expectVerifyIds(j: Journey, expected: readonly string[]): Promise<void> {
  await expect.poll(() => verifyIds(j), { timeout: 15_000 }).toEqual(expected);
}

/** A Verifier, a subject, and `outcomes.length` direct executions, returned newest first. */
async function seedExecutions(api: TenantApi, label: string, outcomes: readonly boolean[]) {
  const subjectName = unique(`${label}-prompt`);
  const [subject, verifier] = await Promise.all([api.prompt(subjectName), api.verifier(unique(`${label}-verifier`))]);
  const oldestFirst: string[] = [];
  for (const pass of outcomes) oldestFirst.push(await api.execute(verifier, subject, pass));
  await expect
    .poll(async () => (await api.newestExecutions(subject)).length, { timeout: 30_000, interval: 250 })
    .toBe(Math.min(outcomes.length, 50));
  return { subjectName, subject, verifier, newestFirst: oldestFirst.toReversed() };
}

/* ── Execution ─────────────────────────────────────────────────────────── */

test(
  'Execution snapshot preserves recorded member identity',
  async () => {
    const fixture = loadFixture();
    const group = runnerEvidence(fixture, 'group');
    const api = await TenantApi.open(fixture);
    // The absent member finished after the snapshot, so a page that looked it up now would find a result.
    const current = await api.ok('GET', `/verification/executions/${group.absentExecutionId}`);
    expect(current.result_id).toEqual(expect.any(String));
    const admin = await api.user('snapshot-admin');

    await journey(fixture, async (j) => {
      const tenant = api.tenant.key;
      await j.signIn(
        admin.username,
        consolePath(tenant, `/verify/executions/${group.executionId}`, { tab: 'group', slot: group.slot }),
      );
      for (const load of ['first', 'reload'] as const) {
        if (load === 'reload') await j.page.reload();
        const recorded = j.page.locator(`li[data-member-execution="${group.recordedExecutionId}"]`);
        await waitVisible(recorded);
        expect(await recorded.getAttribute('data-member-result')).toBe(group.recordedResultId);
        expect(await recorded.getByRole('link').getAttribute('href')).toContain(
          `/verify/executions/${group.recordedExecutionId}?result_id=${group.recordedResultId}`,
        );

        const absent = j.page.locator(`li[data-member-execution="${group.absentExecutionId}"]`);
        expect(await absent.getAttribute('data-member-result')).toBe('');
        expect(await absent.locator('[data-recorded-absence="true"]').count()).toBe(1);
        expect(await absent.textContent()).toContain('No result recorded at cutoff');
        expect(await absent.getByRole('link').count()).toBe(0);
      }

      const before = j.page.url();
      await j.page.locator(`li[data-member-execution="${group.absentExecutionId}"] [data-recorded-absence]`).click();
      await j.recorder.waitForSettled();
      expect(j.page.url()).toBe(before);
      expect(j.recorder.all().filter((each) => each.path.includes(group.absentExecutionId))).toEqual([]);
    });
  },
  CASE_TIMEOUT,
);

test(
  'Execution projection restores authored evidence and findings',
  async () => {
    const fixture = loadFixture();
    const report = runnerEvidence(fixture, 'report');
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const verifier = await api.card('Verifier', unique('graph-verifier'), {
      inputs: { answer: { type: 'json' } },
      steps: [
        { id: 'left', action: { kind: 'approval', message: 'Approve the left branch.' } },
        { id: 'right', action: { kind: 'approval', message: 'Approve the right branch.' } },
        {
          id: 'release',
          depends_on: { any_succeeded: ['left', 'right'] },
          action: { kind: 'approval', message: 'Approve the release.' },
          requirements: [{ ...ANSWER_CHECK, id: 'release-answer' }],
        },
      ],
    });
    const execution = await api.enqueue(verifier, await api.prompt(unique('graph-prompt')));
    const admin = await api.user('projection-admin');

    await journey(fixture, async (j) => {
      await j.signIn(admin.username, consolePath(tenant, `/verify/executions/${execution}`));
      const graph = plot(j, 'Authored Verifier definition graph');
      await waitVisible(graph);
      expect(new Set(await attributes(j.page.locator('[data-graph-node^="step:"]'), 'data-graph-node'))).toEqual(
        new Set(['step:left', 'step:right', 'step:release']),
      );
      expect(await graph.locator('g[data-edge-label="any succeeded"]').count()).toBe(2);
      const step = j.page.locator('[data-graph-node="step:release"]');
      expect(await attributes(step.locator('[data-step-requirement]'), 'data-step-requirement')).toEqual(['release-answer']);
      await step.locator('[data-step-requirement="release-answer"]').click();
      await expect.poll(() => j.param('requirement')).toBe('release-answer');

      // 205 attempts share one step, so only the exact producer coordinate tells them apart.
      await j.open(
        consolePath(tenant, `/verify/executions/${fixture.boardExecution.executionId}`, {
          tab: 'invocations',
          invStep: 'batch',
          invAttempt: '3',
        }),
      );
      const selected = j.page.locator('tr[data-invocation-step][data-selected="true"]');
      await waitVisible(selected);
      expect(await attributes(selected, 'data-invocation-coord')).toEqual(['batch:::3']);

      await j.open(consolePath(tenant, `/verify/executions/${report.executionId}`));
      await button(j, 'Inspect report').click();
      await waitVisible(j.page.locator(`[data-report-source-step="${report.sourceStep}"]`));
      await waitVisible(j.page.getByText(`${report.sourceStep}[${report.sourceItem}]`, { exact: true }));
      expect(await j.page.getByText(report.decoyFindingTitle).count()).toBe(0);
      const finding = j.page.locator(`[data-finding-button="${report.findingId}"]`);
      expect((await finding.textContent())?.trim()).toBe(report.findingTitle);
      j.recorder.reset();
      await finding.click();
      await waitVisible(j.page.locator(`[data-selected-finding="${report.findingId}"] [data-feedback-panel="ready"]`));
      const feedback = j.requests('GET', `/executions/${report.executionId}/feedback`);
      expect(feedback).toHaveLength(1);
      expect(decodeURIComponent(feedback[0]?.path ?? '')).toContain(report.findingId);
    });
  },
  CASE_TIMEOUT,
);

test(
  'Execution publication selects exact producers and downloads',
  async () => {
    const fixture = loadFixture();
    const publications = runnerEvidence(fixture, 'publications');
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const { executionId } = fixture.boardExecution;
    const [admin, denied] = await Promise.all([api.user('publication-admin'), api.user('publication-denied', [])]);
    const publication = (attempt: string) =>
      consolePath(tenant, `/verify/executions/${executionId}`, {
        tab: 'publications',
        pubStep: 'emit',
        pubName: 'report',
        pubItem: '0',
        pubIter: '0',
        pubAttempt: attempt,
      });

    await journey(fixture, async (j) => {
      await j.page.addInitScript(() => {
        const opened: string[] = [];
        Object.assign(window, { openedUrls: opened });
        window.open = (url) => {
          opened.push(String(url));
          return null;
        };
      });
      const lastOpened = async (count: number) => {
        const read = () => j.page.evaluate(() => (window as Window & { openedUrls?: string[] }).openedUrls ?? []);
        await expect.poll(async () => (await read()).length).toBe(count);
        const url = (await read()).at(-1) ?? '';
        const cookie = (await j.context.cookies(fixture.server))
          .map((each) => `${each.name}=${each.value}`)
          .join('; ');
        const response = await fetch(new URL(url, fixture.server), {
          headers: cookie ? { cookie } : {},
        });
        expect(response.status).toBe(200);
        return response.text();
      };
      const downloads: Array<{ attempt: number; item_index: number; iteration_index: number; path?: string }> = [];
      j.page.on('request', (request) => {
        if (request.method() !== 'POST') return;
        const url = new URL(request.url());
        if (!url.pathname.endsWith('/download')) return;
        const entryPath = url.searchParams.get('path');
        downloads.push({
          attempt: Number(url.searchParams.get('attempt')),
          item_index: Number(url.searchParams.get('item_index')),
          iteration_index: Number(url.searchParams.get('iteration_index')),
          ...(entryPath !== null ? { path: entryPath } : {}),
        });
      });

      await j.signIn(admin.username, publication('2'));
      for (const load of ['first', 'reload'] as const) {
        if (load === 'reload') await j.page.reload();
        await waitVisible(j.page.getByText('Attempt 2 exact payload'));
        expect(await j.page.getByText('Attempt 1 payload').count()).toBe(0);
        const selected = j.page.locator('[data-publication-coord][data-selected="true"]');
        expect(await attributes(selected, 'data-publication-coord')).toEqual(['emit:0:0:2:report']);
      }
      await button(j, 'Download file').click();
      expect(await lastOpened(1)).toBe('Attempt 2 exact payload\n');
      expect(downloads).toEqual([{ attempt: 2, item_index: 0, iteration_index: 0 }]);

      // An unknown coordinate never falls back to a publication that exists.
      await j.open(publication('99'));
      await waitVisible(j.page.getByText('WYRD_VERIFICATION_404_PUBLICATION_NOT_FOUND'));
      expect(await j.page.getByText(/Attempt \d (exact )?payload/).count()).toBe(0);

      // A link taken on the second invocation page returns to that page and producer.
      await j.open(consolePath(tenant, `/verify/executions/${executionId}`, { tab: 'invocations' }));
      const invocations = j.page.locator('tr[data-invocation-step]');
      await expect.poll(() => invocations.count()).toBe(200);
      const firstPage = await attributes(invocations, 'data-invocation-coord');
      await button(j, 'Next').click();
      await expect.poll(() => invocations.count()).toBe(7);
      const secondPage = await attributes(invocations, 'data-invocation-coord');
      expect(new Set([...firstPage, ...secondPage]).size).toBe(207);
      await invocations.last().click();
      const chosen = secondPage.at(-1);
      const selectedInvocation = () =>
        attributes(j.page.locator('tr[data-invocation-step][data-selected="true"]'), 'data-invocation-coord');
      await expect.poll(selectedInvocation).toEqual([chosen]);
      const link = await j.share();
      await j.page.goto(link);
      for (const load of ['first', 'reload'] as const) {
        if (load === 'reload') await j.page.reload();
        await expect.poll(() => attributes(invocations, 'data-invocation-coord')).toEqual(secondPage);
        expect(await selectedInvocation()).toEqual([chosen]);
        expect(j.page.url()).toBe(link);
      }

      // JSON is shown without a download; one directory entry downloads its exact bytes.
      const { json, directory } = publications;
      j.recorder.reset();
      const at = (each: { step: string; name: string; attempt: number }) =>
        consolePath(tenant, `/verify/executions/${publications.executionId}`, {
          tab: 'publications',
          pubStep: each.step,
          pubName: each.name,
          pubItem: '0',
          pubIter: '0',
          pubAttempt: String(each.attempt),
        });
      await j.open(at(json));
      const preview = j.page.locator('[data-publication-kind="json"] pre');
      await waitVisible(preview);
      expect(JSON.parse((await preview.textContent()) ?? '')).toEqual(json.value);
      expect(j.requests('POST', '/download')).toEqual([]);
      await j.open(at(directory));
      const entry = j.page.locator(`li[data-directory-entry="${directory.path}"]`);
      await waitVisible(entry);
      await entry.getByRole('button', { name: 'Download' }).click();
      expect(await lastOpened(1)).toBe(directory.text);
      expect(downloads.at(-1)).toEqual({ attempt: directory.attempt, item_index: 0, iteration_index: 0, path: directory.path });

      // A reader without a grant sees neither the evidence nor that it exists.
      await j.signOut(tenant);
      await j.signIn(denied.username, publication('2'));
      await waitVisible(j.page.getByRole('heading', { name: 'Execution unavailable' }));
      expect(await j.page.getByText(/Attempt \d (exact )?payload/).count()).toBe(0);
      expect(await j.page.locator('[data-publication-coord]').count()).toBe(0);
    });
  },
  CASE_TIMEOUT,
);

test(
  'Execution recovery distinguishes unknown and terminal outcomes',
  async () => {
    const fixture = loadFixture();
    const expired = runnerEvidence(fixture, 'expired');
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const [subject, verifier] = await Promise.all([api.prompt(unique('recovery-prompt')), api.verifier(unique('recovery-verifier'))]);
    const [lost, unknown, foreign] = [
      await api.enqueue(verifier, subject),
      await api.enqueue(verifier, subject),
      await api.enqueue(verifier, subject),
    ];
    const [admin, viewer] = await Promise.all([
      api.user('recovery-admin'),
      api.user('recovery-viewer', [{ role: 'viewer', scope: 'all' }]),
    ]);
    const detail = (id: string) => consolePath(tenant, `/verify/executions/${id}`);

    await journey(fixture, async (j) => {
      const mutations = (id: string, path: string) => j.requests('POST', `/executions/${id}${path}`);
      const readbacks = (id: string) => j.requests('GET', `/verification/executions/${id}`);
      await j.signIn(admin.username, detail(lost));
      await waitVisible(button(j, 'Cancel execution'));
      await j.page.clock.install();

      // The reply is lost after the server cancelled: one mutation, one readback, no poll beside it.
      await intercept(j.page, requestTo('POST', `/executions/${lost}/cancel`), loseReply, 1);
      j.recorder.reset();
      const readback = await holdResponse(j.page, requestTo('GET', `/verification/executions/${lost}`));
      await button(j, 'Cancel execution').click();
      expect((await readback.fetched).status).toBe(200);
      await j.page.clock.runFor(20_000);
      expect(readbacks(lost)).toHaveLength(1);
      readback.release();
      await waitVisible(j.page.getByText('Confirmed via readback: execution cancelled.'));
      expect(await readback.outcome).toBe('received');
      expect(mutations(lost, '/cancel')).toHaveLength(1);
      await waitVisible(j.page.getByText('Cancelled (no verdict)'));
      j.recorder.reset();
      await j.page.clock.runFor(120_000);
      expect(readbacks(lost)).toEqual([]);

      // The request never arrived and the readback failed too: unknown until a check finds a terminal state.
      await j.open(detail(unknown));
      await waitVisible(button(j, 'Cancel execution'));
      j.recorder.reset();
      await intercept(j.page, requestTo('POST', `/executions/${unknown}/cancel`), (route) => route.abort('failed'), 1);
      await intercept(j.page, requestTo('GET', `/verification/executions/${unknown}`), (route) => route.abort('failed'), 1);
      await button(j, 'Cancel execution').click();
      const banner = j.page.locator('[data-recovery-state="unknown"]');
      await waitVisible(banner);
      await button(j, 'Check status').click();
      await waitVisible(j.page.getByText(/check status rather than replaying/));
      await waitVisible(banner);
      await api.ok('POST', `/verification/executions/${unknown}/cancel`);
      await button(j, 'Check status').click();
      await waitVisible(j.page.getByText('Cancelled (no verdict)'));
      await expect.poll(() => banner.count()).toBe(0);
      expect(mutations(unknown, '/cancel')).toHaveLength(1);

      // A foreign origin is refused before the session is considered, and changes nothing.
      const cookie = (await j.context.cookies(fixture.server)).map((each) => `${each.name}=${each.value}`).join('; ');
      const refused = await fetch(`${fixture.server}${api.path(`/verification/executions/${foreign}/cancel`)}`, {
        method: 'POST',
        headers: { origin: 'https://foreign.example', cookie },
      });
      expect(refused.status).toBe(403);
      expect(((await refused.json()) as { code?: string }).code).toBe('WYRD_AUTH_403_ORIGIN_REFUSED');
      await j.open(detail(foreign));
      await waitVisible(button(j, 'Cancel execution'));
      j.recorder.reset();
      await button(j, 'Cancel execution').click();
      await waitVisible(j.page.getByText('Execution status: cancelled.'));
      expect(mutations(foreign, '/cancel').map((each) => each.status)).toEqual([200]);

      // A viewer may not decide; an administrator's decision survives a lost reply.
      const { executionId, approvalId } = fixture.boardExecution;
      const login = await fetch(`${fixture.server}/auth/browser/password/login`, {
        method: 'POST',
        headers: { 'content-type': 'application/json', origin: fixture.origin },
        body: JSON.stringify({ tenant, username: viewer.username, password: fixture.humanPassword }),
      });
      expect(login.status).toBe(200);
      const decision = await fetch(
        `${fixture.server}${api.path(`/verification/executions/${executionId}/approvals/${approvalId}`)}`,
        {
          method: 'POST',
          headers: {
            'content-type': 'application/json',
            origin: fixture.origin,
            cookie: login.headers.getSetCookie().map((each) => each.split(';')[0]).join('; '),
          },
          body: JSON.stringify({ decision: 'approved', reason: 'A viewer must be refused' }),
        },
      );
      expect(decision.status).toBe(403);
      await j.open(detail(executionId));
      await waitVisible(j.page.getByText('Ship this verified release?'));
      await j.page.getByLabel('Approval reason').fill('Approved after a browser check');
      await intercept(j.page, requestTo('POST', `/approvals/${approvalId}`), loseReply, 1);
      j.recorder.reset();
      await button(j, 'Approve').click();
      await waitVisible(j.page.getByText('Confirmed via readback: approval approved.'));
      expect(mutations(executionId, `/approvals/${approvalId}`)).toHaveLength(1);

      await j.open(detail(expired.executionId));
      await waitVisible(j.page.getByText('Timed out (no verdict)'));
      j.recorder.reset();
      await j.page.clock.runFor(120_000);
      expect(readbacks(expired.executionId)).toEqual([]);
    });
  },
  CASE_TIMEOUT,
);

/* ── Workbench, Dashboards, Home and Sharing ───────────────────────────── */

type Layout = { readonly x: number; readonly y: number; readonly w: number; readonly h: number };

/** SQL that reads a real table and always answers one `total`. */
const constantSql = (total: number) => `SELECT ${total} + 0 * count(*) AS total FROM bifrost.traces.spans`;
const queryDefinition = (sql: string) => ({ kind: 'query', spec: { sql } });

function statPanel(id: string, title: string, total: number, layout: Layout) {
  return {
    id,
    title,
    layout,
    chart: { inline: { query: { inline: { sql: constantSql(total) } }, visualization: { type: 'stat', y: 'total' } } },
  };
}

function dashboardDefinition(...panels: readonly unknown[]) {
  return { kind: 'dashboard', spec: { default_range: { last: '6h' }, variables: [], panels } };
}

/** Panel p1 showing `total` beside panel p2 showing 99. */
function twoPanels(total: number, height = 4) {
  return dashboardDefinition(
    statPanel('p1', 'Panel One', total, { x: 0, y: 0, w: 6, h: height }),
    statPanel('p2', 'Panel Two', 99, { x: 6, y: 0, w: 6, h: 4 }),
  );
}

const panel = (j: Journey, id: string) => j.page.locator(`article[data-panel-id="${id}"]`);
const panelShows = (j: Journey, id: string, total: number) =>
  waitVisible(panel(j, id).getByText(String(total), { exact: true }));
const panelLayout = (j: Journey, id: string) => panel(j, id).getAttribute('data-layout');

/** Resize p1 with one key and save it as `revision`. */
async function saveLayout(j: Journey, key: string, revision: number): Promise<void> {
  await button(j, 'Edit').click();
  await panel(j, 'p1').focus();
  await j.page.keyboard.press(key);
  await j.page.keyboard.press('Enter');
  await button(j, 'Save').click();
  await waitVisible(j.page.getByText(`Saved revision ${revision}`));
}

async function saveRevision(j: Journey, title?: string): Promise<void> {
  await button(j, 'Save revision').click();
  const dialog = j.page.getByRole('dialog');
  if (title !== undefined) await dialog.getByLabel('Name').fill(title);
  await dialog.getByRole('button', { name: 'Save', exact: true }).click();
}

test(
  'Workbench target isolation and refusal',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const sentinel = unique('sentinel');
    const [first, second] = [
      await api.asset(unique('Query A'), queryDefinition(`SELECT '${sentinel}' AS k, count(*) AS v FROM bifrost.traces.spans`)),
      await api.asset(unique('Query B'), queryDefinition(constantSql(7))),
    ];
    const [admin, denied] = await Promise.all([api.user('target-admin'), api.user('target-denied', [])]);
    const target = (asset: string) => consolePath(tenant, '/query', { asset });

    await journey(fixture, async (j) => {
      const sql = editor(j, 'SQL editor');
      const effects = () => [...j.requests('POST', '/analytics/execute'), ...j.requests('POST', '/short-links')];
      await j.signIn(admin.username, target(first));
      await expect.poll(() => sql.inputValue()).toContain(sentinel);
      const sameDocument = await j.markDocument();

      j.recorder.reset();
      const hold = await holdResponse(j.page, requestTo('GET', `/analytics/assets/${second}`));
      await j.follow(target(second));
      expect((await hold.fetched).status).toBe(200);
      await waitVisible(j.page.getByText('Loading saved definition…'));
      expect(await sql.count()).toBe(0);
      expect(await j.page.content()).not.toContain(sentinel);
      for (const name of ['Run query', 'Save', 'Share']) expect(await button(j, name).isDisabled()).toBe(true);
      expect(effects()).toEqual([]);
      hold.release();
      await expect.poll(() => sql.inputValue()).toBe(constantSql(7));

      // A target that cannot be read shows only its refusal, never the previous draft.
      const missing = crypto.randomUUID();
      await j.follow(target(missing));
      await waitVisible(button(j, 'New draft'));
      await waitVisible(j.page.getByRole('alert'));
      expect(await sql.count()).toBe(0);
      expect(effects()).toEqual([]);
      expect(await sameDocument()).toBe(true);

      await j.signOut(tenant);
      j.recorder.reset();
      await j.signIn(denied.username, target(first));
      await waitVisible(j.page.getByRole('alert'));
      expect(await sql.count()).toBe(0);
      expect(await j.page.content()).not.toContain(sentinel);
      expect(effects()).toEqual([]);
    });
  },
  CASE_TIMEOUT,
);

test(
  'Workbench definition and chart round trip',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const parameters = [
      { binding: 'range_start' },
      { binding: 'range_end' },
      { binding: 'bucket' },
      { binding: 'environment' },
      { binding: 'service' },
      { binding: 'variable', name: 'minimum', value_type: 'integer', default: 3 },
    ];
    const boundSql =
      'SELECT date_bin($3::interval, start_time_unix_nano, $1::timestamptz) AS at, count(*) AS n ' +
      'FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz ' +
      'AND deployment_environment = $4 AND service_name = $5 GROUP BY 1 HAVING count(*) >= $6 ORDER BY at';
    const bound = await api.asset(unique('Bound query'), { kind: 'query', spec: { sql: boundSql, parameters } });

    const pairs = (alpha: number) =>
      `SELECT 'alpha' AS k, ${alpha} + 0 * count(*) AS v FROM bifrost.traces.spans ` +
      "UNION ALL SELECT 'beta' AS k, 99 + 0 * count(*) AS v FROM bifrost.traces.spans ORDER BY k ASC";
    const queryTitle = unique('Pinned query');
    const query = await api.asset(queryTitle, queryDefinition(pairs(1)));
    await api.revise(query, 1, queryTitle, queryDefinition(pairs(42)));
    const visualization = { type: 'bar', x: 'k', y: ['v'] };
    const chart = await api.asset(unique('Pinned chart'), {
      kind: 'chart',
      spec: { query: { saved: { id: query, revision: 2 } }, visualization },
    });
    const admin = await api.user('roundtrip-admin');

    await journey(fixture, async (j) => {
      await j.signIn(admin.username, consolePath(tenant, '/query', { asset: bound }));
      const inputs = j.page.locator('ol[aria-label="Query parameters"] > li');
      await expect.poll(() => inputs.count()).toBe(parameters.length);
      const renamed = unique('Renamed query');
      await saveRevision(j, renamed);
      await waitVisible(j.page.getByText('Saved revision 2'));
      const saved = await api.ok('GET', `/analytics/assets/${bound}`);
      expect(saved).toMatchObject({ revision: 2, title: renamed, definition: { spec: { sql: boundSql } } });
      expect((saved.definition as { spec: { parameters: unknown } }).spec.parameters).toEqual(parameters);
      await j.page.reload();
      await waitVisible(j.page.getByText('r2', { exact: true }));
      expect(await inputs.count()).toBe(parameters.length);
      await waitVisible(j.page.getByText('Nothing has run yet'));

      // Editing the chart advances the chart and leaves its query pin alone.
      await j.open(consolePath(tenant, '/query', { asset: chart }));
      await waitVisible(j.page.getByText('Pinned query ref · rev 2'));
      await j.page.getByLabel('Unit').fill('ms');
      await saveRevision(j);
      await waitVisible(j.page.getByText('Saved revision 2'));
      expect(await api.ok('GET', `/analytics/assets/${chart}`)).toMatchObject({
        revision: 2,
        definition: { spec: { query: { saved: { id: query, revision: 2 } }, visualization, unit: 'ms' } },
      });
      expect((await api.ok('GET', `/analytics/assets/${query}`)).revision).toBe(2);
      await j.page.reload();
      await waitVisible(j.page.getByText('r2', { exact: true }));
      expect(await j.page.getByLabel('Unit').inputValue()).toBe('ms');
      await button(j, 'Run query').click();
      await expect.poll(() => drawnNumbers(j.page.locator('[role="group"] > [role="img"]'))).toEqual([42, 99]);

      // A draft keeps the statement's own row order, and saving it never runs it.
      await j.open(consolePath(tenant, '/query', { sql: pairs(42) }));
      await button(j, 'Run query').click();
      const cells = j.page.locator('table tbody td');
      await expect.poll(() => cells.allTextContents()).toEqual(['alpha', '42', 'beta', '99']);
      const created = unique('New query');
      j.recorder.reset();
      await button(j, 'Save').click();
      await j.page.getByRole('dialog').getByLabel('Name').fill(created);
      await j.page.getByRole('dialog').getByRole('button', { name: 'Save', exact: true }).click();
      await waitVisible(j.page.getByText(`Created ${created} (rev 1)`));
      expect(j.param('asset')).toBeTruthy();
      expect(j.requests('POST', '/analytics/execute')).toEqual([]);
    });
  },
  CASE_TIMEOUT,
);

test(
  'Workbench obsolete completion and conflict',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const [titleA, titleB] = [unique('Late query A'), unique('Late query B')];
    const [first, second] = [
      await api.asset(titleA, queryDefinition(constantSql(4141))),
      await api.asset(titleB, queryDefinition(constantSql(7))),
    ];
    const admin = await api.user('conflict-admin');
    const target = (asset: string) => consolePath(tenant, '/query', { asset });

    await journey(fixture, async (j) => {
      const sql = editor(j, 'SQL editor');
      const showsOnlyB = async () => {
        await expect.poll(() => sql.inputValue()).toBe(constantSql(7));
        await j.recorder.waitForSettled();
        expect(j.param('asset')).toBe(second);
        expect(await j.page.getByText('4141', { exact: true }).count()).toBe(0);
      };
      await j.signIn(admin.username, target(first));
      await expect.poll(() => sql.inputValue()).toBe(constantSql(4141));

      const run = await holdResponse(j.page, requestTo('POST', '/analytics/execute'));
      await button(j, 'Run query').click();
      expect((await run.fetched).body).toContain('4141');
      await j.follow(target(second));
      run.release();
      expect(await run.outcome).toBe('aborted');
      await showsOnlyB();

      const save = await holdResponse(j.page, requestTo('PUT', `/analytics/assets/${first}`));
      await j.follow(target(first));
      await expect.poll(() => sql.inputValue()).toBe(constantSql(4141));
      await saveRevision(j);
      expect((await save.fetched).status).toBe(200);
      await j.follow(target(second));
      await expect.poll(() => sql.inputValue()).toBe(constantSql(7));
      const recent = await j.page.getByTestId('sidebar-recent').textContent();
      save.release();
      await showsOnlyB();
      expect(await j.page.getByText(/Saved revision/).count()).toBe(0);
      expect(await j.page.getByTestId('sidebar-recent').textContent()).toBe(recent);

      // The same person signing in again never receives the previous session's run.
      await j.follow(target(first));
      await expect.poll(() => sql.inputValue()).toBe(constantSql(4141));
      const late = await holdResponse(j.page, requestTo('POST', '/analytics/execute'));
      await button(j, 'Run query').click();
      expect((await late.fetched).body).toContain('4141');
      await j.signOut(tenant);
      late.release();
      expect(await late.outcome).toBe('aborted');
      await j.signIn(admin.username, target(second));
      await showsOnlyB();

      const [edited, theirs] = [constantSql(55), constantSql(66)];
      await sql.fill(edited);
      await api.revise(second, 1, titleB, queryDefinition(theirs));
      await saveRevision(j);
      const dialog = j.page.getByRole('dialog');
      await waitVisible(dialog.getByRole('alert'));
      await waitVisible(dialog.getByRole('button', { name: 'Reload latest and discard edits' }));
      await dialog.getByRole('button', { name: 'Cancel' }).click();
      expect(await sql.inputValue()).toBe(edited);
      expect(await api.ok('GET', `/analytics/assets/${second}`)).toMatchObject({
        revision: 2,
        definition: { spec: { sql: theirs } },
      });
    });
  },
  CASE_TIMEOUT,
);

test(
  'Dashboard immutable pinned and latest revisions',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const [title, pinnedTitle] = [unique('History dashboard'), unique('Pinned dashboard')];
    const [history, pinned] = [await api.asset(title, twoPanels(42)), await api.asset(pinnedTitle, twoPanels(42))];
    const admin = await api.user('revision-admin');
    const at = (id: string, revision?: number) =>
      consolePath(tenant, `/dashboards/${id}`, { revision: revision === undefined ? undefined : String(revision) });

    await journey(fixture, async (j) => {
      const executions = () => j.requests('POST', '/execute');
      await j.signIn(admin.username, at(history, 1));
      await panelShows(j, 'p1', 42);
      const sameDocument = await j.markDocument();
      await api.revise(history, 1, title, twoPanels(77));
      await j.follow(at(history));
      await panelShows(j, 'p1', 77);
      await saveLayout(j, 'Shift+ArrowDown', 3);

      j.recorder.reset();
      await j.page.goBack();
      await panelShows(j, 'p1', 42);
      expect(await panelLayout(j, 'p1')).toBe('0,0,6,4');
      await j.page.goForward();
      await panelShows(j, 'p1', 77);
      expect(await panelLayout(j, 'p1')).toBe('0,0,6,5');
      await j.recorder.waitForSettled();
      expect(executions()).toEqual([]);
      expect(await sameDocument()).toBe(true);

      // Saving from the pinned view creates revision 2 and leaves revision 1 as it was.
      await j.follow(at(pinned, 1));
      await waitVisible(j.page.getByRole('heading', { name: pinnedTitle }));
      await panelShows(j, 'p1', 42);
      await saveLayout(j, 'Shift+ArrowDown', 2);
      for (const [revision, layout] of [[1, '0,0,6,4'], [2, '0,0,6,5'], [undefined, '0,0,6,5']] as const) {
        await j.follow(at(pinned, revision));
        await expect.poll(() => panelLayout(j, 'p1')).toBe(layout);
      }
      await j.open(at(pinned, 1));
      await expect.poll(() => panelLayout(j, 'p1')).toBe('0,0,6,4');
    });
  },
  CASE_TIMEOUT,
);

test(
  'Dashboard layout equivalence and navigation',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const id = await api.asset(unique('Layout dashboard'), twoPanels(42));
    const admin = await api.user('layout-admin');

    await journey(fixture, async (j) => {
      const execute = `/dashboards/${id}/execute`;
      await j.signIn(admin.username, consolePath(api.tenant.key, `/dashboards/${id}`));
      await panelShows(j, 'p1', 42);
      await panelShows(j, 'p2', 99);

      // Escape restores the saved bounds and writes nothing.
      j.recorder.reset();
      await button(j, 'Edit').click();
      await panel(j, 'p1').focus();
      await j.page.keyboard.press('Shift+ArrowRight');
      expect(await panelLayout(j, 'p1')).toBe('0,0,7,4');
      await j.page.keyboard.press('Escape');
      expect(await panelLayout(j, 'p1')).toBe('0,0,6,4');
      await button(j, 'Discard').click();
      expect(j.requests('PUT', `/analytics/assets/${id}`)).toEqual([]);

      // Layout is not part of what a panel reads, whether its last read succeeded, is running, or failed.
      await saveLayout(j, 'Shift+ArrowDown', 2);
      expect(j.requests('POST', execute)).toEqual([]);
      await panelShows(j, 'p1', 42);

      const pending = await holdResponse(j.page, requestTo('POST', execute));
      await pickRange(j, 'Last 1h');
      expect((await pending.fetched).status).toBe(200);
      j.recorder.reset();
      await saveLayout(j, 'Shift+ArrowDown', 3);
      expect(j.requests('POST', execute)).toEqual([]);
      pending.release();
      expect(await pending.outcome).toBe('received');
      await panelShows(j, 'p1', 42);

      const failure = await intercept(j.page, requestTo('POST', execute), answerProblem(400, 'WYRD_VALA_400_QUERY_INVALID_SQL'));
      await pickRange(j, 'Last 7d');
      await waitVisible(j.page.getByText('WYRD_VALA_400_QUERY_INVALID_SQL'));
      expect(failure.hits()).toBe(1);
      j.recorder.reset();
      await saveLayout(j, 'Shift+ArrowUp', 4);
      await j.recorder.waitForSettled();
      expect(j.requests('POST', execute)).toEqual([]);
      await failure.stop();

      await j.page.reload();
      await expect.poll(() => panelLayout(j, 'p1')).toBe('0,0,6,5');
    });
  },
  CASE_TIMEOUT,
);

test(
  'Dashboard resize and range execution',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const service = unique('range-service');
    const now = Date.now();
    await api.spans(
      service,
      Array.from({ length: 12 }, (_, index) => ({
        traceId: newTraceId(),
        spanId: (index + 1).toString(16).padStart(16, '0'),
        name: 'tick',
        startMs: now - (index + 1) * 20 * 60_000,
        durationMs: 5,
      })),
    );
    const timeline = {
      id: 'p1',
      title: 'Ticks',
      layout: { x: 0, y: 0, w: 6, h: 6 },
      chart: {
        inline: {
          query: {
            inline: {
              sql:
                'SELECT date_bin($3::interval, start_time_unix_nano, $1::timestamptz) AS at, count(*) AS ticks ' +
                'FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz ' +
                `AND start_time_unix_nano < $2::timestamptz AND service_name = '${service}' GROUP BY 1 ORDER BY at`,
              parameters: [{ binding: 'range_start' }, { binding: 'range_end' }, { binding: 'bucket' }],
            },
          },
          visualization: { type: 'timeseries', x: 'at', y: ['ticks'] },
        },
      },
    };
    const id = await api.asset(
      unique('Range dashboard'),
      dashboardDefinition(timeline, statPanel('p2', 'Panel Two', 99, { x: 6, y: 0, w: 6, h: 4 })),
    );
    const admin = await api.user('range-admin');

    await journey(fixture, async (j) => {
      const execute = `/dashboards/${id}/execute`;
      const bodies = j.bodies<{ revision: number; selections: { range: Bounds } }>(execute);
      const asset = await holdResponse(j.page, requestTo('GET', `/analytics/assets/${id}`));
      await j.signIn(admin.username, consolePath(api.tenant.key, `/dashboards/${id}`));
      expect((await asset.fetched).status).toBe(200);
      await waitVisible(j.page.getByText('Loading dashboard…'));
      asset.release();
      await waitVisible(plot(j, 'Ticks'));

      // The grid mounted late still measures itself: width follows the window, positions do not.
      const width = async () => (await panel(j, 'p1').boundingBox())?.width ?? 0;
      const wide = await width();
      await j.page.setViewportSize({ width: 1100, height: 900 });
      await expect.poll(width).toBeLessThan(wide - 20);
      expect([await panelLayout(j, 'p1'), await panelLayout(j, 'p2')]).toEqual(['0,0,6,6', '6,0,6,4']);
      await j.page.setViewportSize({ width: 1440, height: 900 });
      await expect.poll(width).toBeCloseTo(wide, 0);

      // One request covers every panel, and the last chosen range wins over a held older one.
      j.recorder.reset();
      const stale = await holdResponse(j.page, requestTo('POST', execute));
      await pickRange(j, 'Last 1h');
      expect((await stale.fetched).status).toBe(200);
      await pickRange(j, 'Last 24h');
      await expect.poll(() => j.requests('POST', execute).length).toBe(2);
      stale.release();
      expect(await stale.outcome).toBe('aborted');
      await panelShows(j, 'p2', 99);
      const chosen = bodies.at(-1)?.selections.range;
      expect(Date.parse(chosen?.to ?? '') - Date.parse(chosen?.from ?? '')).toBe(24 * 3_600_000);

      await saveLayout(j, 'Shift+ArrowUp', 2);
      j.recorder.reset();
      await j.brush(plot(j, 'Ticks'), 0.3, 0.7);
      await expect.poll(() => j.requests('POST', execute).length).toBe(1);
      const brushed = bodies.at(-1);
      expect(brushed?.revision).toBe(2);
      const [from, to] = [Date.parse(brushed?.selections.range.from ?? ''), Date.parse(brushed?.selections.range.to ?? '')];
      expect(from).toBeGreaterThan(Date.parse(chosen?.from ?? ''));
      expect(to).toBeLessThan(Date.parse(chosen?.to ?? ''));
      expect((to - from) / (24 * 3_600_000)).toBeCloseTo(0.4, 1);
      expect([j.param('from'), j.param('to')]).toEqual([brushed?.selections.range.from, brushed?.selections.range.to]);

      // Reset restores the pre-brush range and reuses its loaded answer without another execution.
      j.recorder.reset();
      await button(j, 'Reset zoom').click();
      expect([j.param('from'), j.param('to')]).toEqual([chosen?.from, chosen?.to]);
      await j.recorder.waitForSettled();
      expect(j.requests('POST', execute)).toEqual([]);
    });
  },
  CASE_TIMEOUT,
);

test(
  'Home independent sections and selection recovery',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const service = unique('home-service');
    await api.spans(service, [
      { traceId: newTraceId(), spanId: '0000000000000001', name: 'home-op', startMs: Date.now() - 60_000, durationMs: 5 },
    ]);
    const { newestFirst } = await seedExecutions(api, 'home', [false]);
    const admin = await api.user('home-admin');

    await journey(fixture, async (j) => {
      const section = (name: string) => j.page.locator(`[aria-label="${name}"]`);
      const inventory = await holdRequest(j.page, requestTo('GET', '/cards/inventory'));
      await intercept(
        j.page,
        requestTo('POST', '/analytics/home/services'),
        async (route) => {
          const response = await route.fetch();
          const answer = (await response.json()) as Record<string, unknown>;
          await route.fulfill({
            response,
            json: {
              ...answer,
              trends_problem: { code: 'WYRD_SERVER_503_UNAVAILABLE', status: 503, title: 'Trends fault', detail: 'Injected' },
            },
          });
        },
        1,
      );
      await j.signIn(admin.username, consolePath(tenant, ''));
      await inventory.arrived;
      const failed = section('Failed verifications').locator(`a[href*="/verify/executions/${newestFirst[0]}"]`);
      await waitVisible(failed);
      expect(await failed.first().getAttribute('href')).toContain('result_id=');
      await waitVisible(section('Observed services').getByText(service));
      await waitVisible(section('Observed services').getByText('Service trends unavailable'));
      await waitVisible(j.page.getByText('Loading registered Cards…'));

      j.recorder.reset();
      await section('Observed services').getByRole('button', { name: 'Retry' }).click();
      await waitVisible(plot(j, `${service} spans over time`));
      expect(j.analytical().map((each) => each.path.split('?')[0])).toEqual([api.path('/analytics/home/services')]);
      inventory.release();
      await expect.poll(() => j.page.getByText('Loading registered Cards…').count()).toBe(0);

      // The dashboard was created but not selected: retrying selects it without creating another.
      const title = unique('Empty Home');
      await button(j, 'Customize home').click();
      await j.page.getByLabel('Name').fill(title);
      const selection = await intercept(
        j.page,
        requestTo('PUT', '/analytics/home'),
        answerProblem(503, 'WYRD_SERVER_503_UNAVAILABLE'),
        1,
      );
      j.recorder.reset();
      await button(j, 'Save & select').click();
      await waitVisible(j.page.getByText('Dashboard created, not yet your Home'));
      expect(selection.hits()).toBe(1);
      await button(j, 'Retry selection').click();
      await waitVisible(j.page.getByText('Your saved layout is empty.'));
      expect(j.requests('POST', '/analytics/assets')).toHaveLength(1);
      expect(j.recorder.all().filter((each) => each.method === 'PUT' && each.path.includes('/analytics/assets/'))).toEqual([]);
      expect(j.requests('PUT', '/analytics/home').map((each) => each.status)).toEqual([503, 204]);

      const dashboardExecutions = () => j.requests('POST', '/execute');
      j.recorder.reset();
      await j.page.reload();
      await waitVisible(j.page.getByText('Your saved layout is empty.'));
      await j.recorder.waitForSettled();
      expect(dashboardExecutions()).toEqual([]);

      // An unreadable Home is a refusal, not a reason to run the starters.
      j.recorder.reset();
      await j.open(consolePath(tenant, '', { dashboard: crypto.randomUUID() }));
      await waitVisible(j.page.getByRole('alert'));
      await j.recorder.waitForSettled();
      expect(dashboardExecutions()).toEqual([]);
      expect(await section('Charts').getByText('Starters', { exact: true }).count()).toBe(0);

      await j.open(consolePath(tenant, ''));
      await button(j, 'Reset to starters').click();
      await waitVisible(section('Charts').getByText('Starters', { exact: true }));
    });
  },
  CASE_TIMEOUT,
);

test(
  'Sharing exclusive targets and reauthorization',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const id = await api.asset(unique('Shared query'), queryDefinition(constantSql(5)));
    const sql = constantSql(5);
    const draft = { route_kind: 'query', source: 'draft', sql };
    for (const [shape, target] of Object.entries({
      'both sources': { ...draft, asset_id: id, revision: 1 },
      'neither source': { route_kind: 'query' },
      'half a range': { ...draft, range: { from: recentBounds().from } },
      'revision zero': { route_kind: 'query', source: 'saved', asset_id: id, revision: 0 },
    })) {
      expect((await api.call('POST', '/short-links', { target })).status, shape).toBe(400);
    }

    // Each filter alone would admit another execution, so losing any one of them changes the rows.
    const bounds = recentBounds();
    const seeded = await seedExecutions(api, 'share', [false, true, false]);
    const [otherVerifier, otherSubject] = await Promise.all([api.verifier(unique('share-other')), api.prompt(unique('share-other'))]);
    await api.execute(otherVerifier, seeded.subject, false);
    await api.execute(seeded.verifier, otherSubject, false);
    const where = `verifier_card_uid = '${seeded.verifier}'`;
    const filters = { verdicts: ['failed'], subject_names: [seeded.subjectName], where_sql: where };
    const search = (without?: keyof typeof filters) => ({
      ...bounds,
      limit: 50,
      filters: Object.fromEntries(Object.entries(filters).filter(([name]) => name !== without)),
    });
    await api.readable('/verification/search', search('subject_names'), 3);
    await api.readable('/verification/search', search('verdicts'), 3);
    await api.readable('/verification/search', search('where_sql'), 3);
    const expected = [seeded.newestFirst[0], seeded.newestFirst[2]].map(String);
    const [admin, denied] = await Promise.all([api.user('share-admin'), api.user('share-denied', [])]);

    await journey(fixture, async (j) => {
      await j.signIn(
        admin.username,
        consolePath(tenant, '/verify', { ...bounds, verdict: ['failed'], subject: [seeded.subjectName], where }),
      );
      await expectVerifyIds(j, expected);
      const link = await j.share();
      expect(new URL(link).pathname).toMatch(new RegExp(`^/t/${tenant}/s/[^/]+$`));
      expect(new URL(link).search).toBe('');
      await j.page.goto(link);
      for (const load of ['first', 'reload'] as const) {
        if (load === 'reload') await j.page.reload();
        await expectVerifyIds(j, expected);
        expect(j.page.url()).toBe(link);
      }

      await j.signOut(tenant);
      j.recorder.reset();
      await j.signIn(denied.username, new URL(link).pathname);
      await waitVisible(j.page.getByRole('alert'));
      await j.recorder.waitForSettled();
      expect(await verifyRows(j).count()).toBe(0);
      const text = await j.page.content();
      for (const secret of [seeded.subjectName, seeded.verifier, ...expected]) expect(text).not.toContain(secret);
    });
  },
  CASE_TIMEOUT,
);

/* ── Investigation lifecycle and facets ────────────────────────────────── */

test(
  'Investigation validated routes and calendar precision',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const bounds = recentBounds();
    const suffix = unique('precise');
    const services = [`checkout-${suffix}`, `east,blue-${suffix}`];
    const at = Date.now() - 10 * 60_000;
    for (const service of services) await api.logs(service, [{ atMs: at, body: `line from ${service}` }]);
    const precise = {
      from: new Date(at - 60_000).toISOString().replace(/\.\d{3}Z$/, '.123456789Z'),
      to: new Date(at + 60_000).toISOString().replace(/\.\d{3}Z$/, '.987654321Z'),
    };
    await api.readable('/observe/logs/search', { ...precise, filters: { services }, limit: 50 }, 2);
    const admin = await api.user('route-admin');

    await journey(
      fixture,
      async (j) => {
        await j.signIn(admin.username, consolePath(tenant, '/settings/account'));
        const refusals: ReadonlyArray<readonly [string, string, RegExp]> = [
          ['revision', consolePath(tenant, `/dashboards/${crypto.randomUUID()}`, { revision: '0' }), /Invalid link parameter/],
          ['enum', consolePath(tenant, '/verify', { ...bounds, sort: 'mood' }), /Invalid link parameter/],
          ['unknown Verify parameter', consolePath(tenant, '/verify', { q: 'alpha' }), /Invalid link parameter/],
          ['unknown Observe parameter', consolePath(tenant, '/observe', { ...bounds, q: 'alpha' }), /Invalid link parameter/],
          ['tuple', consolePath(tenant, '/observe', { ...bounds, tab: 'logs', log: { row_id: 'only-half' } }), /Invalid link parameter/],
          ['comma list', consolePath(tenant, '/verify', { ...bounds, facets: 'verdict,status' }), /Invalid link parameter/],
          ['reversed bounds', consolePath(tenant, '/verify', { from: bounds.to, to: bounds.from }), /Invalid time range/],
          ['oversized predicate', consolePath(tenant, '/verify', { ...bounds, where: `status = 'ok'${' '.repeat(8_200)}` }), /8192 raw UTF-8 bytes/],
        ];
        for (const [name, path, problem] of refusals) {
          j.recorder.reset();
          await j.open(path);
          await waitVisible(alertWith(j, problem));
          await j.recorder.waitForSettled();
          expect(j.analytical(), name).toEqual([]);
        }

        // A comma inside a value, two services and nanosecond bounds survive reload and Back unchanged.
        const bodies = j.bodies<Bounds & { filters: { services: string[] } }>('/observe/logs/search');
        await j.open(consolePath(tenant, '/observe', { tab: 'logs', ...precise, service: services, facets: [] }));
        await expect.poll(() => logRows(j).count()).toBe(2);
        const url = j.page.url();
        expect(bodies.at(-1)).toMatchObject({ ...precise, filters: { services } });
        await j.page.reload();
        await expect.poll(() => logRows(j).count()).toBe(2);
        expect(bodies.at(-1)).toMatchObject({ ...precise, filters: { services } });
        await j.page.getByRole('link', { name: 'Open in Query' }).click();
        await expect.poll(() => j.location().pathname).toBe(`/t/${tenant}/query`);
        await j.page.goBack();
        await expect.poll(() => j.page.url()).toBe(url);
        await expect.poll(() => logRows(j).count()).toBe(2);

        // Changing the display zone moves no instant and reads nothing.
        const rangeMenu = j.page.getByRole('button', { name: /^Time range / });
        const zone = j.page.getByRole('button', { name: /^Timezone/ });
        await j.recorder.waitForSettled();
        j.recorder.reset();
        await rangeMenu.click();
        for (let turn = 0; turn < 2; turn += 1) {
          const before = await zone.getAttribute('aria-label');
          await zone.click();
          await expect.poll(() => zone.getAttribute('aria-label')).not.toBe(before);
          expect(j.page.url()).toBe(url);
        }
        await j.recorder.waitForSettled();
        expect(j.analytical()).toEqual([]);

        // New York loses an hour on 8 March 2026 and gains one on 1 November.
        if ((await zone.getAttribute('aria-label')) !== 'Timezone LOCAL') await zone.click();
        for (const [day, next, hours] of [
          ['2026-03-08', '2026-03-09', 23],
          ['2026-11-01', '2026-11-02', 25],
        ] as const) {
          if ((await button(j, 'Custom time range').count()) === 0) await rangeMenu.click();
          await button(j, 'Custom time range').click();
          await j.page.getByLabel(/^From \(LOCAL\)/).fill(`${day}T00:00`);
          await j.page.getByLabel(/^To \(LOCAL\)/).fill(`${next}T00:00`);
          await button(j, 'Apply range').click();
          await expect
            .poll(() => (Date.parse(j.param('to') ?? '') - Date.parse(j.param('from') ?? '')) / 3_600_000)
            .toBe(hours);
          expect(Date.parse(j.param('from') ?? '')).toBe(Date.parse(`${day}T00:00:00${hours === 23 ? '-05:00' : '-04:00'}`));
        }
      },
      { timezoneId: 'America/New_York' },
    );
  },
  CASE_TIMEOUT,
);

test(
  'Investigation candidate cancellation and refusal',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const bounds = recentBounds();
    const seeded = await seedExecutions(api, 'candidate', [false, true, false]);
    const [thirdFailed, secondPassed, firstFailed] = seeded.newestFirst.map(String);
    const admin = await api.user('candidate-admin');

    await journey(fixture, async (j) => {
      const where = editor(j, 'Verify WHERE filter');
      const applyWhere = async (predicate: string) => {
        await where.fill(predicate);
        await button(j, 'Apply').click();
      };
      await j.signIn(
        admin.username,
        consolePath(api.tenant.key, '/verify', { ...bounds, subject: [seeded.subjectName], facets: ['verdict'] }),
      );
      await expectVerifyIds(j, [thirdFailed, secondPassed, firstFailed]);
      const committed = j.page.url();

      // Until a candidate's rows are readable, the old rows and the old URL stay.
      const late = await holdResponse(j.page, requestTo('POST', '/verification/search', "verdict = 'failed'"));
      await applyWhere("verdict = 'failed'");
      expect((await late.fetched).body).toContain(thirdFailed);
      await waitVisible(j.page.getByText('Applying… showing the previous results.'));
      expect(await verifyIds(j)).toHaveLength(3);
      expect(j.page.url()).toBe(committed);

      await applyWhere("verdict = 'passed'");
      await expectVerifyIds(j, [secondPassed]);
      late.release();
      expect(await late.outcome).toBe('aborted');
      await j.recorder.waitForSettled();
      expect(await verifyIds(j)).toEqual([secondPassed]);
      expect(j.param('where')).toBe("verdict = 'passed'");
      await waitVisible(j.page.getByText('1 executions', { exact: true }));
      await waitVisible(facet(j, 'verdict').locator('label', { hasText: 'passed' }));
      expect(await facet(j, 'verdict').locator('label', { hasText: 'failed' }).count()).toBe(0);

      const kept = j.page.url();
      await applyWhere("lower(status, status) = 'x'");
      await waitVisible(alertWith(j, 'WYRD_VALA_400_QUERY_INVALID_SQL'));
      expect(await verifyIds(j)).toEqual([secondPassed]);
      expect(j.page.url()).toBe(kept);
      await button(j, 'Clear filter').click();
      await expectVerifyIds(j, [thirdFailed, secondPassed, firstFailed]);
    });
  },
  CASE_TIMEOUT,
);

test(
  'Investigation Live hold and brush',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const bounds = recentBounds();
    const seeded = await seedExecutions(api, 'live', Array.from({ length: 52 }, () => true));
    const newest = seeded.newestFirst.slice(0, 50);
    const admin = await api.user('live-admin');

    await journey(fixture, async (j) => {
      const searches = j.bodies<Bounds & { cursor?: string }>('/verification/search');
      const summaries = j.bodies<Bounds>('/verification/summary');
      const values = j.bodies<Bounds>('/verification/values');
      const searchCount = () => j.requests('POST', '/verification/search').length;
      const held = (text: string) =>
        expect
          .poll(
            async () => {
              await j.page.clock.runFor(10_000);
              return j.page.getByText(/^Held/).first().textContent();
            },
            { timeout: 20_000, interval: 500 },
          )
          .toBe(text);

      await j.signIn(admin.username, consolePath(api.tenant.key, '/verify', { ...bounds, subject: [seeded.subjectName] }));
      await expectVerifyIds(j, newest);
      await j.page.clock.install();
      await button(j, 'Older').click();
      await expectVerifyIds(j, seeded.newestFirst.slice(50));
      expect(j.param('cursor')).toBeTruthy();

      // Live always follows the first page.
      await button(j, 'Live').click();
      await expectVerifyIds(j, newest);
      expect(j.param('cursor')).toBeNull();
      expect(searches.at(-1)?.cursor).toBeUndefined();
      await j.recorder.waitForSettled();

      // A slow cycle is never overtaken, and its three reads share one window.
      const counts = [searches.length, summaries.length, values.length];
      const slow = await holdRequest(j.page, requestTo('POST', '/verification/search'));
      await j.page.clock.runFor(10_000);
      await slow.arrived;
      await j.page.clock.runFor(20_000);
      expect([searches.length, summaries.length, values.length]).toEqual(counts.map((count) => count + 1));
      const windows = [searches, summaries, values].map((bodies) => ({ from: bodies.at(-1)?.from, to: bodies.at(-1)?.to }));
      expect(windows[1]).toEqual(windows[0]);
      expect(windows[2]).toEqual(windows[0]);
      slow.release();
      await j.recorder.waitForSettled();

      // Rows under the pointer do not move; a repeated arrival counts once.
      await verifyRows(j).first().hover();
      const first = await api.execute(seeded.verifier, seeded.subject, true);
      await held('Held · 1 new');
      await held('Held · 1 new');
      const second = await api.execute(seeded.verifier, seeded.subject, true);
      await held('Held · 2 new');
      expect(await verifyIds(j)).toEqual(newest);
      await button(j, 'Resume').click();
      await expectVerifyIds(j, [second, first, ...newest.slice(0, 48)]);

      await button(j, 'Pause live').click();
      await j.recorder.waitForSettled();
      j.recorder.reset();
      await j.page.clock.runFor(35_000);
      expect(searchCount()).toBe(0);

      // Brushing fixes the window, so it also stops Live.
      await button(j, 'Live').click();
      const original = { from: j.param('from'), to: j.param('to') };
      await j.brush(plot(j, 'Verify executions timeline'), 0.5, 0.99);
      await waitVisible(button(j, 'Reset zoom'));
      expect(await button(j, 'Pause live').count()).toBe(0);
      expect(Date.parse(j.param('from') ?? '')).toBeGreaterThan(Date.parse(original.from ?? ''));
      await j.recorder.waitForSettled();
      j.recorder.reset();
      await j.page.clock.runFor(35_000);
      expect(searchCount()).toBe(0);
    });
  },
  CASE_TIMEOUT,
);

test(
  'Facets independent cache and continuation',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const bounds = recentBounds();
    const seeded = await seedExecutions(api, 'facet', [true, false]);
    const prefix = unique('facet-service');
    const services = Array.from({ length: 12 }, (_, index) => `${prefix}-${String(index).padStart(2, '0')}`);
    for (const service of services) await api.logs(service, [{ atMs: Date.now() - 60_000, body: 'facet line' }]);
    await api.readable('/observe/logs/search', { ...bounds, filters: { services }, limit: 50 }, services.length);
    const admin = await api.user('facet-admin');

    await journey(fixture, async (j) => {
      type ValuesBody = { fields: string[]; search?: string; cursors?: Record<string, string> };
      const reads = j.bodies<ValuesBody>('/verification/values');
      const toggle = (field: string) => facet(j, field).locator('> button').click();

      // One field's failure stays in that field.
      await intercept(
        j.page,
        requestTo('POST', '/verification/values'),
        async (route) => {
          const response = await route.fetch();
          const answer = (await response.json()) as { facets: Array<Record<string, unknown>> };
          const problem = { code: 'WYRD_SERVER_503_UNAVAILABLE', status: 503, title: 'Facet fault', detail: 'Injected' };
          await route.fulfill({
            response,
            json: { ...answer, facets: answer.facets.map((each) => (each.field === 'verdict' ? { ...each, values: [], problem } : each)) },
          });
        },
        3,
      );
      await j.signIn(
        admin.username,
        consolePath(tenant, '/verify', { ...bounds, subject: [seeded.subjectName], facets: ['status', 'verdict'] }),
      );
      await waitVisible(facet(j, 'verdict').getByRole('alert'));
      await waitVisible(facet(j, 'status').getByRole('checkbox'));
      expect(await facet(j, 'status').getByRole('alert').count()).toBe(0);
      expect(await verifyRows(j).count()).toBe(2);
      expect(new Set(reads[0]?.fields)).toEqual(new Set(['status', 'verdict']));
      await j.open(j.page.url());
      await waitVisible(facet(j, 'verdict').getByRole('checkbox'));

      // Closing reads nothing, opening reads only the new field, and reopening uses what is cached.
      await j.recorder.waitForSettled();
      reads.length = 0;
      j.recorder.reset();
      await toggle('status');
      await expect.poll(() => j.param('facets')).toBe('["verdict"]');
      await j.recorder.waitForSettled();
      expect(j.analytical()).toEqual([]);
      await toggle('service_name');
      await expect.poll(() => reads.length).toBe(1);
      await j.recorder.waitForSettled();
      expect(reads.map((each) => each.fields)).toEqual([['service_name']]);
      expect(j.analytical()).toHaveLength(1);
      await toggle('status');
      await waitVisible(facet(j, 'status').getByRole('checkbox'));
      await j.recorder.waitForSettled();
      expect(reads).toHaveLength(1);

      // Explicitly closing every field survives reload without falling back to the defaults.
      await j.open(consolePath(tenant, '/verify', { ...bounds, subject: [seeded.subjectName], facets: [] }));
      await expect.poll(() => verifyRows(j).count()).toBe(2);
      reads.length = 0;
      await j.page.reload();
      await expect.poll(() => verifyRows(j).count()).toBe(2);
      await j.recorder.waitForSettled();
      expect(j.param('facets')).toBe('[]');
      expect(reads).toEqual([]);

      // A continuation asks for one field from the exact cursor and appends to the first page.
      const logReads = j.bodies<ValuesBody>('/observe/values');
      await j.open(consolePath(tenant, '/observe', { ...bounds, tab: 'logs', facets: ['service_name'] }));
      await waitVisible(facet(j, 'service_name').getByRole('checkbox'));
      const names = () => attributes(facet(j, 'service_name').locator('label [title]'), 'title');
      const firstAnswer = j.page.waitForResponse(
        (response) => requestTo('POST', '/observe/values', `"search":"${prefix}"`)(response.request()),
      );
      await j.page.getByLabel('Filter facet values').fill(prefix);
      const { facets } = (await (await firstAnswer).json()) as { facets: Array<{ next_cursor: string }> };
      await expect.poll(async () => (await names()).length).toBe(10);
      const firstPage = await names();
      expect(firstPage.every((name) => services.includes(name))).toBe(true);
      await button(j, 'More values…').click();
      await expect.poll(async () => (await names()).length).toBe(12);
      expect((await names()).slice(0, 10)).toEqual(firstPage);
      expect(new Set(await names())).toEqual(new Set(services));
      expect(logReads.at(-1)).toMatchObject({
        fields: ['service_name'],
        search: prefix,
        cursors: { service_name: facets[0]?.next_cursor },
      });
    });
  },
  CASE_TIMEOUT,
);

test(
  'Facets autocomplete and off-page selections',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const bounds = recentBounds();
    const prefix = unique('auto');
    const services = Array.from({ length: 12 }, (_, index) => `${prefix}-${String(index).padStart(2, '0')}`);
    for (const service of services) {
      await api.logs(service, [{ atMs: Date.now() - 60_000, body: `line ${service}`, severity: 'WARN' }]);
    }
    await api.readable('/observe/logs/search', { ...bounds, filters: { services }, limit: 50 }, services.length);
    const admin = await api.user('autocomplete-admin');

    await journey(fixture, async (j) => {
      const search = j.page.getByLabel('Filter facet values');
      const field = facet(j, 'service_name');
      const names = () => attributes(field.locator('label [title]'), 'title');
      const discoveries = () => j.requests('POST', '/observe/values');
      await j.signIn(admin.username, consolePath(tenant, '/observe', { ...bounds, tab: 'logs', facets: ['service_name'] }));
      await waitVisible(field.getByRole('checkbox'));
      await j.recorder.waitForSettled();

      // Typing settles for 300 ms before one request.
      await j.page.clock.install();
      await j.page.clock.pauseAt(new Date(Date.now() + 5_000));
      // Query results reach the page through a timer, so a paused clock must advance to show them.
      const shownNames = async () => {
        await j.page.clock.runFor(20);
        return names();
      };
      j.recorder.reset();
      await search.fill(prefix);
      await j.page.clock.runFor(299);
      expect(discoveries()).toEqual([]);
      await j.page.clock.runFor(1);
      await expect.poll(() => discoveries().length).toBe(1);
      await expect.poll(async () => (await shownNames()).length).toBe(10);

      // A reply for text no longer in the box changes nothing.
      const stale = await holdResponse(j.page, requestTo('POST', '/observe/values', `"search":"${prefix}-0"`));
      await search.fill(`${prefix}-0`);
      await j.page.clock.runFor(300);
      expect((await stale.fetched).body).toContain(`${prefix}-05`);
      await search.fill(`${prefix}-11`);
      await j.page.clock.runFor(300);
      await expect.poll(shownNames).toEqual([`${prefix}-11`]);
      stale.release();
      expect(await stale.outcome).toBe('aborted');
      expect(await shownNames()).toEqual([`${prefix}-11`]);
      await j.page.clock.resume();

      // A value found on the second page stays selected, visible and removable on the first.
      await search.fill(prefix);
      await expect.poll(async () => (await names()).length).toBe(10);
      const firstPage = await names();
      await button(j, 'More values…').click();
      await expect.poll(async () => (await names()).length).toBe(12);
      const offPage = (await names()).find((name) => !firstPage.includes(name)) ?? '';
      expect(services).toContain(offPage);
      await field.locator('label', { hasText: offPage }).click();
      await expect.poll(() => j.param('service')).toBe(JSON.stringify([offPage]));
      await expect.poll(() => logRows(j).count()).toBe(1);
      await waitVisible(logRows(j).getByText(`line ${offPage}`));
      await j.page.reload();
      const selected = field.locator('label', { hasText: offPage });
      await waitVisible(selected);
      expect(await selected.getByRole('checkbox').isChecked()).toBe(true);

      // Broken discovery leaves the typed predicate usable.
      const fault = await intercept(
        j.page,
        requestTo('POST', '/observe/values'),
        answerProblem(503, 'WYRD_SERVER_503_UNAVAILABLE'),
      );
      await editor(j, 'Observe WHERE filter').fill("severity_text = 'WARN'");
      await button(j, 'Apply').click();
      await expect.poll(() => j.param('where')).toBe("severity_text = 'WARN'");
      await waitVisible(field.getByRole('alert'));
      expect(fault.hits()).toBeGreaterThan(0);
      expect(await logRows(j).count()).toBe(1);
      await fault.stop();
      await field.getByRole('button', { name: 'Retry' }).click();
      await expect.poll(() => field.getByRole('alert').count()).toBe(0);
      await selected.click();
      await expect.poll(() => j.param('service')).toBeNull();
    });
  },
  CASE_TIMEOUT,
);

/* ── Verify, Logs, Trace and RUM ───────────────────────────────────────── */

const promptScope = (name: string) => ({ card: { family: { kind: 'Prompt', name } } });

test(
  'Verify population authorization and restoration',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const bounds = recentBounds();
    const kept = await seedExecutions(api, 'kept', Array.from({ length: 52 }, (_, index) => index % 5 !== 0));
    const revoked = await seedExecutions(api, 'revoked', [true]);
    const [admin, reader] = await Promise.all([
      api.user('population-admin'),
      api.user('population-reader', [
        { role: 'viewer', scope: promptScope(kept.subjectName) },
        { role: 'viewer', scope: promptScope(revoked.subjectName) },
      ]),
    ]);
    const newest = kept.newestFirst.slice(0, 50);

    await journey(fixture, async (j) => {
      const path = consolePath(tenant, '/verify', { ...bounds, subject: [kept.subjectName] });
      await j.signIn(admin.username, path);
      await expectVerifyIds(j, newest);
      const hrefs = await attributes(verifyRows(j).locator('a[href*="/verify/executions/"]'), 'href');
      for (const id of newest) {
        expect(hrefs.some((href) => href.startsWith(`/t/${tenant}/verify/executions/${id}?result_id=`)), id).toBe(true);
      }

      await button(j, 'Older').click();
      await expectVerifyIds(j, kept.newestFirst.slice(50));
      await j.page.reload();
      await expectVerifyIds(j, kept.newestFirst.slice(50));
      await button(j, 'Newer').click();
      await expectVerifyIds(j, newest);
      await j.page.goBack();
      await expectVerifyIds(j, kept.newestFirst.slice(50));

      // One predicate reaches the rows, the totals and the facets, and a reload restores it.
      const reads = ['search', 'summary', 'values'].map((name) => j.bodies<{ filters: { where_sql?: string } }>(`/verification/${name}`));
      const failed = kept.newestFirst.filter((_, index) => (51 - index) % 5 === 0);
      await editor(j, 'Verify WHERE filter').fill("verdict = 'failed'");
      await button(j, 'Apply').click();
      await expectVerifyIds(j, failed);
      await expect.poll(() => reads.map((bodies) => bodies.at(-1)?.filters.where_sql)).toEqual(Array(3).fill("verdict = 'failed'"));
      await j.page.reload();
      await expectVerifyIds(j, failed);
      await waitVisible(j.page.getByText(`${failed.length} executions`, { exact: true }));

      // Removing one grant removes only that subject; the reader stays signed in.
      await j.signOut(tenant);
      const both = consolePath(tenant, '/verify', { ...bounds, subject: [revoked.subjectName, kept.subjectName].toSorted() });
      await j.signIn(reader.username, both);
      await expectVerifyIds(j, [...revoked.newestFirst, ...newest.slice(0, 49)]);
      const { grants } = (await api.ok('GET', `/principals/${reader.principalId}/access`)) as {
        grants: Array<{ binding_id: string; scope: unknown }>;
      };
      const grant = grants.find((each) => JSON.stringify(each).includes(revoked.subjectName));
      if (!grant) throw new Error('the reader holds no grant on the subject to revoke');
      await api.ok('DELETE', `/access/bindings/${grant.binding_id}`);
      await expect
        .poll(
          async () => {
            await j.page.reload();
            await waitVisible(verifyRows(j));
            return verifyIds(j);
          },
          { timeout: 30_000, interval: 500 },
        )
        .toEqual(newest);
      expect(j.location().pathname).toBe(`/t/${tenant}/verify`);
      await j.open(consolePath(tenant, `/verify/executions/${revoked.newestFirst[0]}`));
      await waitVisible(j.page.getByRole('heading', { name: 'Execution unavailable' }));
      await j.open(consolePath(tenant, `/verify/executions/${newest[0]}`));
      await waitVisible(j.page.getByText(`execution · ${newest[0]}`));
    });
  },
  CASE_TIMEOUT,
);

test(
  'Logs selected detail and history',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const bounds = recentBounds();
    const service = unique('log-service');
    const now = Date.now();
    const records: LogSeed[] = Array.from({ length: 52 }, (_, index) => ({
      atMs: now - (60 + index) * 1_000,
      body: `${service} line ${index}`,
      severity: index % 4 === 0 ? 'ERROR' : 'INFO',
    }));
    await api.logs(service, records);
    await api.readable('/observe/logs/search', { ...bounds, filters: { services: [service] }, limit: 50 }, 50);
    const admin = await api.user('logs-admin');

    await journey(fixture, async (j) => {
      const bodiesShown = async () => (await logRows(j).allTextContents()).map((text) => /line (\d+)/.exec(text)?.[1]);
      const lines = (from: number, to: number) => Array.from({ length: to - from }, (_, index) => String(from + index));
      await j.signIn(admin.username, consolePath(tenant, '/observe', { ...bounds, tab: 'logs', service: [service], facets: [] }));
      await expect.poll(bodiesShown).toEqual(lines(0, 50));
      await button(j, 'Older').click();
      await expect.poll(bodiesShown).toEqual(lines(50, 52));
      await button(j, 'Newer').click();
      await expect.poll(bodiesShown).toEqual(lines(0, 50));

      // Presentation lives in the URL and reads nothing.
      await j.recorder.waitForSettled();
      j.recorder.reset();
      const headings = j.page.locator('thead th');
      expect(await headings.allTextContents()).toEqual(['Time', 'Level', 'Service', 'Message', 'Trace']);
      await button(j, 'Columns').click();
      await button(j, 'Flip columns').click();
      await expect.poll(() => j.param('cols')).toBe('["trace","body","service","severity","time"]');
      await expect.poll(() => headings.allTextContents()).toEqual(['Trace', 'Message', 'Service', 'Level', 'Time']);
      await j.page.keyboard.press('Escape');
      await button(j, 'Wrap').click();
      await expect.poll(() => j.param('wrap')).toBe('1');
      expect(j.analytical()).toEqual([]);

      // One selected record opens from its row, its URL, Back and Forward.
      const drawer = j.page.locator('aside[aria-label="Log record"]');
      await logRows(j).nth(7).click();
      await waitVisible(drawer.getByText(`${service} line 7`));
      const selected = JSON.parse(j.param('log') ?? 'null') as { row_id: string } | null;
      expect(await logRows(j).nth(7).getAttribute('data-log-id')).toContain(selected?.row_id ?? 'no selected log');
      await j.page.reload();
      await waitVisible(drawer.getByText(`${service} line 7`));
      await j.page.goBack();
      await expect.poll(() => drawer.count()).toBe(0);
      expect(j.param('log')).toBeNull();
      await j.page.goForward();
      await waitVisible(drawer.getByText(`${service} line 7`));
      await j.page.keyboard.press('Escape');
      await expect.poll(() => drawer.count()).toBe(0);

      await j.page.getByRole('link', { name: 'Open in Query' }).click();
      await expect.poll(() => j.param('sql') ?? '').toContain('bifrost.logs.records');
      expect(j.requests('POST', '/analytics/execute')).toEqual([]);
    });
  },
  CASE_TIMEOUT,
);

const spanId = (value: number) => value.toString(16).padStart(16, '0');

/**
 * Eleven spans in start order: a tree, one span whose parent was never
 * recorded, two spans that parent each other, and a child of that cycle.
 */
function malformedTrace(traceId: string, startMs: number): SpanSeed[] {
  const span = (id: number, parent: number | null, name: string, offset: number, durationMs: number): SpanSeed => ({
    traceId,
    spanId: spanId(id),
    ...(parent === null ? {} : { parentSpanId: spanId(parent) }),
    name,
    startMs: startMs + offset,
    durationMs,
  });
  return [
    { ...span(1, null, 'root-op', 0, 500), attributes: { 'gen_ai.request.model': 'gpt-4o', 'http.request.method': 'POST' } },
    span(2, 1, 'shared-op', 50, 200),
    span(4, 2, 'leaf-a', 60, 90),
    { ...span(3, 1, 'shared-op', 100, 180), failed: true },
    span(5, 3, 'leaf-b', 120, 80),
    span(6, 0x99, 'orphan-span', 150, 60),
    span(7, 8, 'cycle-a', 200, 70),
    span(8, 7, 'cycle-b', 210, 50),
    span(11, 7, 'cycle-child', 220, 20),
    span(9, 1, 'child-c', 260, 100),
    span(10, 9, 'child-d', 280, 40),
  ];
}

test(
  'Trace origin and exact correlated logs',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const bounds = recentBounds();
    const [service, traceId, otherTrace] = [unique('trace-service'), newTraceId(), newTraceId()];
    const start = Date.now() - 60_000;
    await api.spans(service, [
      ...malformedTrace(traceId, start),
      { traceId: otherTrace, spanId: spanId(10), name: 'foreign-op', startMs: start, durationMs: 500 },
    ]);
    // Both traces use span id 10, and only one of them owns each log.
    const log = (body: string, owner: string, span: number, offset: number): LogSeed => ({
      atMs: start + offset,
      body: `${service} ${body}`,
      traceId: owner,
      spanId: spanId(span),
    });
    await api.logs(service, [
      log('own-1', traceId, 10, 285),
      log('own-2', traceId, 10, 300),
      log('sibling', traceId, 9, 300),
      log('foreign', otherTrace, 10, 300),
    ]);
    await api.readable(`/observe/traces/${traceId}/spans`, { limit: 50 }, 11);
    await api.readable('/observe/logs/search', { ...bounds, filters: { services: [service] }, limit: 50 }, 4);
    const admin = await api.user('trace-admin');

    await journey(fixture, async (j) => {
      const spanReads = j.bodies<{ highlight_from: string; highlight_to: string; highlight_filters: unknown }>(`/traces/${traceId}/spans`);
      const origin = consolePath(tenant, '/observe', {
        tab: 'spans',
        ...bounds,
        service: [service],
        model: ['gpt-4o'],
        facets: ['gen_ai_request_model'],
      });
      await j.signIn(admin.username, origin);
      const rootLink = j.page.locator('tbody a', { hasText: 'root-op' });
      await waitVisible(rootLink);
      // Traces and Spans share one summary and one set of facets, so switching reads only the other list.
      await j.recorder.waitForSettled();
      j.recorder.reset();
      await j.page.getByRole('button', { name: /^Traces \d/ }).click();
      await waitVisible(j.page.locator(`tr[data-trace-id="${traceId}"]`));
      await j.recorder.waitForSettled();
      expect(j.requests('POST', '/observe/traces/search')).toHaveLength(1);
      expect(j.analytical()).toHaveLength(1);
      await j.page.getByRole('button', { name: /^Spans \d/ }).click();
      await waitVisible(rootLink);
      const originUrl = j.location();
      await rootLink.first().click();
      await expect.poll(() => j.location().pathname).toBe(`/t/${tenant}/observe/traces/${traceId}`);
      await expect.poll(() => spanReads.length).toBeGreaterThan(0);
      expect(spanReads[0]).toMatchObject({
        highlight_from: bounds.from,
        highlight_to: bounds.to,
        highlight_filters: { services: [service], gen_ai_models: ['gpt-4o'] },
      });
      const spans = j.page.locator('button[data-span-id]');
      await expect.poll(() => spans.count()).toBe(11);
      expect(await attributes(j.page.locator('button[data-matched="true"]'), 'data-span-id')).toEqual([spanId(1)]);

      // The same spans, drawn another way, need no new read.
      await j.recorder.waitForSettled();
      j.recorder.reset();
      for (const view of ['Tree', 'Graph', 'Waterfall']) {
        await button(j, view).click();
        await expect.poll(() => spans.count()).toBe(11);
      }
      await j.recorder.waitForSettled();
      expect(j.analytical()).toEqual([]);

      await j.page.getByRole('link', { name: 'Back to results' }).click();
      await expect.poll(() => j.location().pathname).toBe(originUrl.pathname);
      expect(Object.fromEntries(j.location().searchParams)).toMatchObject(Object.fromEntries(originUrl.searchParams));

      // A span beyond the loaded page still resolves its own logs, by trace and span together.
      await intercept(j.page, requestTo('POST', `/traces/${traceId}/spans`), async (route) => {
        const body = route.request().postDataJSON() as Record<string, unknown>;
        await route.continue({ postData: JSON.stringify({ ...body, limit: 5 }) });
      });
      const logReads = j.bodies<{ filters: unknown }>('/observe/logs/search');
      await j.open(consolePath(tenant, `/observe/traces/${traceId}`, { span: spanId(10) }));
      await expect.poll(() => spans.count()).toBe(5);
      const inspector = j.page.locator('aside[aria-label="Span inspector"]');
      await waitVisible(inspector.getByText('child-d'));
      await inspector.getByRole('button', { name: 'Logs', exact: true }).click();
      const logs = inspector.locator('button[aria-pressed]', { hasText: service });
      const logNames = async () => (await logs.allTextContents()).map((text) => /(own-\d|sibling|foreign)/.exec(text)?.[1]).toSorted();
      await expect.poll(logNames).toEqual(['own-1', 'own-2']);
      expect(logReads.at(-1)?.filters).toEqual({ trace_id: traceId, span_id: spanId(10) });
      await inspector.getByRole('button', { name: 'Whole trace' }).click();
      await expect.poll(logNames).toEqual(['own-1', 'own-2', 'sibling']);
      expect(logReads.at(-1)?.filters).toEqual({ trace_id: traceId });
    });
  },
  CASE_TIMEOUT,
);

test(
  'Trace tied pagination and malformed hierarchy',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const [service, malformed, tied] = [unique('tied-service'), newTraceId(), newTraceId()];
    const start = Date.now() - 60_000;
    const last = 10_001;
    await api.spans(service, malformedTrace(malformed, start));
    // 10,001 spans share one start time, so only the span id orders the page boundary.
    await api.spans(
      service,
      Array.from({ length: last }, (_, index) => ({
        traceId: tied,
        spanId: spanId(index + 1),
        ...(index === last - 1 ? { parentSpanId: 'f'.repeat(16) } : index > 0 ? { parentSpanId: spanId(1) } : {}),
        name: index === last - 1 ? 'last-tied-span' : `tied-op-${index}`,
        startMs: start,
        durationMs: 50,
      })),
    );
    await api.readable(`/observe/traces/${malformed}/spans`, { limit: 50 }, 11);
    await expect
      .poll(
        async () => {
          const { json } = await api.call('POST', `/observe/traces/${tied}/spans`, { limit: 10_000 });
          return [(json.items as unknown[] | undefined)?.length, Boolean(json.next_cursor)];
        },
        { timeout: 60_000, interval: 500 },
      )
      .toEqual([10_000, true]);
    const admin = await api.user('hierarchy-admin');

    await journey(fixture, async (j) => {
      await j.signIn(admin.username, consolePath(tenant, `/observe/traces/${malformed}`, { view: 'graph' }));
      const spans = j.page.locator('button[data-span-id]');
      await expect.poll(() => spans.count()).toBe(11);
      const marked = (label: string) =>
        attributes(spans.filter({ has: j.page.getByText(label, { exact: true }) }), 'data-span-id');
      expect(new Set(await marked('cycle'))).toEqual(new Set([spanId(7), spanId(8)]));
      expect(await marked('orphan')).toEqual([spanId(6)]);
      const cycleEdges = j.page.locator('path[data-edge-cycle="true"]');
      expect(new Set(await attributes(cycleEdges, 'data-edge-source'))).toEqual(new Set([spanId(7), spanId(8)]));
      expect(await j.page.locator(`path[data-edge-source="${spanId(7)}"][data-edge-target="${spanId(11)}"]`).count()).toBe(1);
      await button(j, 'Tree').click();
      await expect.poll(async () => new Set(await attributes(spans, 'data-span-id')).size).toBe(11);
      expect(await spans.count()).toBe(11);
      expect(new Set(await marked('cycle'))).toEqual(new Set([spanId(7), spanId(8)]));

      const list = j.page.locator('[aria-label="Trace spans list"]');
      const mounted = () => list.locator('button[data-span-id]').count();
      const fault = await intercept(
        j.page,
        requestTo('POST', `/traces/${tied}/spans`, '"cursor":"'),
        answerProblem(503, 'WYRD_SERVER_503_UNAVAILABLE'),
      );
      await j.open(consolePath(tenant, `/observe/traces/${tied}`, { span: spanId(last) }));
      await waitVisible(j.page.getByText(/10000 spans loaded \(more available\)/), 30_000);
      await waitVisible(j.page.locator('aside[aria-label="Span inspector"]').getByText('last-tied-span'));
      expect(await mounted()).toBeGreaterThan(5);
      expect(await mounted()).toBeLessThan(120);
      // Until every page is loaded, a missing parent may simply be on a later one.
      expect(await list.getByText('orphan', { exact: true }).count()).toBe(0);

      await button(j, 'Load more spans').click();
      await waitVisible(button(j, 'Retry load more'));
      expect(fault.hits()).toBe(3);
      await waitVisible(j.page.getByText(/10000 spans loaded \(more available\)/));
      await fault.stop();
      await button(j, 'Retry load more').click();
      await waitVisible(j.page.getByText(/10,001 spans/), 30_000);
      await list.evaluate((element) => {
        element.scrollTop = element.scrollHeight;
      });
      const final = list.locator(`button[data-span-id="${spanId(last)}"]`);
      await waitVisible(final.getByText('last-tied-span'));
      await waitVisible(final.getByText('orphan', { exact: true }));
      expect(await mounted()).toBeLessThan(120);
    });
  },
  CASE_TIMEOUT,
);

/** A version 7 UUID, which RUM batches and events carry. */
function uuidV7(): string {
  const time = Date.now().toString(16).padStart(12, '0');
  const random = crypto.randomUUID();
  return `${time.slice(0, 8)}-${time.slice(8)}-7${random.slice(15)}`;
}

test(
  'RUM retained continuation and page labels',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const [service, app] = [unique('rum-service'), unique('rum-app')];
    await api.card('Service', service, { description: 'RUM service' });
    await api.ok('PUT', `/rum/applications/${app}`, { service, environments: ['prod'] });
    const sessions = Array.from({ length: 51 }, uuidV7);
    const at = Date.now() - 120_000;
    const failure = (session: string, sequence: number) => ({
      event_id: uuidV7(),
      session_id: session,
      sequence,
      client_time: new Date(at + sequence * 100).toISOString(),
      kind: 'error',
      error: { source: 'error', type: 'TypeError', message: 'checkout failed' },
    });
    const busiest = sessions[0] ?? '';
    await api.ok('POST', `/rum/applications/${app}/batches`, {
      batch_id: uuidV7(),
      release: '1.0.0',
      environment: 'prod',
      sample_rate: 1,
      sdk: { name: 'board', version: '1.0.0' },
      events: [...sessions.map((session) => failure(session, 0)), ...Array.from({ length: 50 }, (_, index) => failure(busiest, index + 1))],
    });
    const bounds = recentBounds();
    const admin = await api.user('rum-admin');
    type Explorer = {
      sessions?: { sessions: Array<{ session_id: string }>; next_cursor?: string | null };
      timeline?: { events: Array<{ event: { event_id: string } }>; next_cursor?: string | null };
    };
    const explorer = new URLSearchParams({ app, applications: 'true', tab: 'sessions', ...bounds });
    await expect
      .poll(async () => ((await api.call('GET', `/rum/explorer?${explorer}`)).json as Explorer).sessions?.next_cursor ?? null, {
        timeout: 30_000,
        interval: 250,
      })
      .toEqual(expect.any(String));

    await journey(fixture, async (j) => {
      const answer = async (act: () => Promise<unknown>) => {
        const response = j.page.waitForResponse((each) => new URL(each.url()).pathname.endsWith('/rum/explorer'));
        await act();
        const received = await response;
        return { asked: new URL(received.url()).searchParams, data: (await received.json()) as Explorer };
      };
      const list = (name: string) => j.page.getByRole('table', { name, exact: true }).locator('tbody tr');
      const dock = (name: string) => j.page.getByRole('complementary', { name, exact: true });
      const ids = (data: Explorer) => (data.sessions?.sessions ?? []).map((each) => each.session_id);

      const fresh = await answer(() =>
        j.signIn(admin.username, consolePath(tenant, '/observe', { ...bounds, tab: 'rum', rumApp: app })),
      );
      expect(fresh.asked.get('tab')).toBe('performance');
      const first = await answer(() => button(j, 'Sessions').click());
      await waitVisible(j.page.getByText('1–50', { exact: true }));
      const second = await answer(() => button(j, 'Next page').click());
      expect(second.asked.get('cursor')).toBe(first.data.sessions?.next_cursor);
      await waitVisible(j.page.getByText('51–51', { exact: true }));
      expect(j.param('rumCursor')).toBe(first.data.sessions?.next_cursor);
      expect(new Set([...ids(first.data), ...ids(second.data)])).toEqual(new Set(sessions));
      // A reloaded page keeps its rows but not its position.
      await j.page.reload();
      await waitVisible(j.page.getByText('1 rows', { exact: true }));
      await button(j, 'First page').click();
      await waitVisible(j.page.getByText('1–50', { exact: true }));
      expect(j.param('rumCursor')).toBeNull();

      const events = await answer(() =>
        j.open(consolePath(tenant, '/observe', { ...bounds, tab: 'rum', rumApp: app, rumSession: busiest })),
      );
      const timeline = dock('Session timeline');
      await waitVisible(timeline.getByText('1–50', { exact: true }));
      const moreEvents = await answer(() => timeline.getByRole('button', { name: 'Next page' }).click());
      expect(moreEvents.asked.get('event_cursor')).toBe(events.data.timeline?.next_cursor);
      expect(moreEvents.asked.get('session')).toBe(busiest);
      await waitVisible(timeline.getByText('51–51', { exact: true }));
      // Turning the event page keeps the session page beside it.
      expect(await list('Sessions').count()).toBe(50);
      await timeline.getByRole('button', { name: 'Close inspector' }).click();
      await expect.poll(() => timeline.count()).toBe(0);
      expect(await list('Sessions').count()).toBe(50);

      await button(j, 'Errors').click();
      await list('Error groups').filter({ hasText: 'checkout failed' }).click();
      const occurrences = dock('Error occurrences');
      await waitVisible(occurrences.getByText('1–50', { exact: true }));
      const occurrence = await answer(() => list('Occurrences').first().locator('td').first().click());
      expect(occurrence.asked.get('error')).toEqual(expect.any(String));
      await waitVisible(occurrences.getByRole('heading', { name: 'Stack trace' }));
    });
  },
  CASE_TIMEOUT,
);

/* ── Overview, Metrics and authored charts ─────────────────────────────── */

/**
 * One hundred operations in twelve traces, ten of them failed: fifty at each of
 * two instants an hour apart, all lasting 250 ms.
 */
function overviewSpans(startMs: number): SpanSeed[] {
  const traces = Array.from({ length: 12 }, newTraceId);
  return Array.from({ length: 100 }, (_, index) => {
    const failed = index % 10 === 0;
    // The two traces at the front hold every failure.
    const trace = failed ? (index % 20 === 0 ? 0 : 1) : 2 + Math.floor(index / 10);
    return {
      traceId: traces[trace] ?? '',
      spanId: spanId(index + 1),
      name: failed ? `charge-${index}` : 'browse',
      startMs: startMs + (index < 50 ? 0 : 3_600_000),
      durationMs: 250,
      ...(failed ? { failed, message: `card ${index} declined` } : {}),
    };
  });
}

test(
  'Overview filtered analytical quantities',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const bounds = recentBounds();
    const service = unique('overview-service');
    const start = Date.now() - 90 * 60_000;
    await api.spans(service, overviewSpans(start));
    await api.logs(
      service,
      Array.from({ length: 37 }, (_, index) => ({ atMs: start + index, body: 'line', severity: index < 3 ? 'ERROR' : 'INFO' })),
    );
    // The same service elsewhere and another service here: either one leaks if a filter is dropped.
    await api.spans(service, overviewSpans(start), 'staging');
    await api.logs(service, [{ atMs: start, body: 'staging', severity: 'ERROR' }], 'staging');
    await api.spans(unique('overview-other'), overviewSpans(start));
    const filters = { services: [service], environments: ['prod'] };
    await api.readable('/observe/traces/search', { ...bounds, filters, limit: 50 }, 12);
    await api.readable('/observe/logs/search', { ...bounds, filters, limit: 50 }, 37);
    const admin = await api.user('overview-admin');

    await journey(fixture, async (j) => {
      const bodies = j.bodies<{ section: string; filters: unknown }>('/observe/overview/section');
      await j.signIn(
        admin.username,
        consolePath(api.tenant.key, '/observe', { ...bounds, tab: 'overview', service: [service], env: ['prod'] }),
      );
      const volume = plot(j, 'Request volume');
      await waitVisible(volume);
      await j.recorder.waitForSettled();
      expect(new Set(bodies.map((each) => each.section)).size).toBe(7);
      expect(bodies).toHaveLength(7);
      for (const body of bodies) expect(body, body.section).toMatchObject({ ...bounds, filters });
      expect(j.requests('POST', '/observe/overview/selectors')).toEqual([]);

      const requests = seriesValues(await readSamples(volume), 'requests');
      expect(requests.filter((value) => value !== 0)).toEqual([50, 50]);
      // Empty buckets count zero requests but have no rate and no latency.
      expect(requests.filter((value) => value === 0).length).toBeGreaterThan(0);
      for (const [title, key, value] of [
        ['Error rate', 'error_rate', 10],
        ['Latency', 'p95', 250],
      ] as const) {
        const series = seriesValues(await readSamples(plot(j, title)), key);
        const values = series.filter((each) => each !== null);
        expect(values, title).toHaveLength(2);
        for (const each of values) expect(each, title).toBeCloseTo(value, 0);
        const [first, last] = [series.indexOf(values[0]), series.lastIndexOf(values[1])];
        expect(series.slice(first + 1, last), title).toContain(null);
      }
      const trends = j.page.locator('section[aria-label="Trends"]');
      for (const text of ['100', '10.00%']) await waitVisible(trends.getByText(text, { exact: true }));
      const totals = j.page.locator('section[aria-label="Totals"]');
      for (const text of ['10 failed requests', '1 service', '37 logs', '3 error logs']) await waitVisible(totals.getByText(text));
      const row = j.page.locator('tr', { has: j.page.locator(`td[title="${service}"]`) });
      expect(await row.locator('td').allTextContents()).toEqual([service, '100', '10', '10.00%', '250 ms']);
    });
  },
  CASE_TIMEOUT,
);

test(
  'Overview independent service and failure sections',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const bounds = recentBounds();
    const service = unique('section-service');
    const start = Date.now() - 10 * 60_000;
    const [traceId, failing] = [newTraceId(), spanId(2)];
    await api.spans(service, [
      { traceId, spanId: spanId(1), name: 'checkout', startMs: start, durationMs: 100 },
      { traceId, spanId: failing, parentSpanId: spanId(1), name: 'charge', startMs: start, durationMs: 50, failed: true, message: 'card declined' },
    ]);
    await api.readable(`/observe/traces/${traceId}/spans`, { limit: 10 }, 2);
    const admin = await api.user('section-admin');

    await journey(fixture, async (j) => {
      const section = '/observe/overview/section';
      const services = await holdRequest(j.page, requestTo('POST', section, '"section":"services"'));
      const failures = await intercept(
        j.page,
        requestTo('POST', section, '"section":"failures"'),
        answerProblem(503, 'WYRD_SERVER_503_UNAVAILABLE'),
        3,
      );
      await j.signIn(admin.username, consolePath(tenant, '/observe', { ...bounds, tab: 'overview', service: [service] }));
      await services.arrived;
      const failurePanel = j.page.locator('section').filter({ has: j.page.getByRole('heading', { name: 'Recent failures' }) });
      await waitVisible(failurePanel.getByRole('alert'));
      expect(failures.hits()).toBe(3);
      await waitVisible(plot(j, 'Request volume'));
      await waitVisible(j.page.locator('section[aria-label="Totals"]').getByText('1 service', { exact: true }));
      const row = j.page.locator(`td[title="${service}"]`);
      expect(await row.count()).toBe(0);

      const retried = j.bodies<{ section: string }>(section);
      await failurePanel.getByRole('button', { name: 'Retry' }).click();
      const link = failurePanel.getByRole('link', { name: 'charge' });
      await waitVisible(link);
      await waitVisible(failurePanel.getByText('card declined'));
      expect(retried.map((each) => each.section)).toEqual(['failures']);
      expect(await row.count()).toBe(0);
      services.release();
      await waitVisible(row);

      const href = new URL((await link.getAttribute('href')) ?? '', fixture.server);
      expect(href.pathname).toBe(`/t/${tenant}/observe/traces/${traceId}`);
      expect(href.searchParams.get('span')).toBe(failing);
      expect(JSON.parse(href.searchParams.get('origin') ?? 'null')).toMatchObject({ ...bounds, tab: 'spans', filters: { services: [service] } });

      // The selectors are read only once someone opens them.
      expect(j.requests('POST', '/observe/overview/selectors')).toEqual([]);
      await waitVisible(button(j, `Service ${service}`));
      await button(j, 'Environment All environments').click();
      await waitVisible(j.page.getByRole('checkbox', { name: 'prod' }));
      expect(j.requests('POST', '/observe/overview/selectors')).toHaveLength(1);
    });
  },
  CASE_TIMEOUT,
);

const metricChart = (j: Journey, metric: string) => plot(j, `Metric ${metric}`);
const metricButton = (j: Journey, metric: string) => j.page.locator('button[aria-pressed]', { hasText: metric });
const metricsPath = (tenant: string, search: Readonly<Record<string, unknown>>) =>
  consolePath(tenant, '/observe', { tab: 'metrics', ...search });
const seriesPath = '/observe/metrics/series';

/** The group values of every drawn series. */
const drawnGroups = async (j: Journey, metric: string) =>
  (
    await attributes(metricChart(j, metric).locator('xpath=ancestor::section[1]').locator('[data-legend-series]'), 'data-legend-series')
  ).map((key) => JSON.parse(key) as unknown);
const drawnValues = (j: Journey, metric: string) => drawnNumbers(metricChart(j, metric));

/** Opens the grouping menu, which stays open while keys are chosen. */
async function openGrouping(j: Journey): Promise<Locator> {
  await j.page.getByRole('button', { name: /^Group by / }).click();
  return j.page.getByRole('dialog', { name: 'Group metric series by' });
}
const groupKey = (menu: Locator, key: string) => menu.getByRole('checkbox', { name: key, exact: true });

async function metricReadable(api: TenantApi, bounds: Bounds, service: string, metric: string, points: number): Promise<void> {
  await expect
    .poll(
      async () => {
        const { json } = await api.call('POST', '/observe/metrics/names', { ...bounds, filters: { services: [service] }, limit: 100 });
        const items = (json.items ?? []) as Array<{ metric_name: string; point_count: number }>;
        return items.find((each) => each.metric_name === metric)?.point_count ?? 0;
      },
      { timeout: 30_000, interval: 250 },
    )
    .toBe(points);
}

test(
  'Metric values identity grouping and overflow',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const bounds = recentBounds();
    const [service, metric, crowded] = [unique('group-service'), unique('grouped.latency'), unique('crowded.latency')];
    const at = Date.now() - 60_000;
    await api.gauges(service, {
      [metric]: [
        { atMs: at, value: 10, attributes: { region: 'us-east', runtime: 'node' } },
        { atMs: at, value: 20, attributes: { region: 'us-east', runtime: 'python' } },
        { atMs: at, value: 30, attributes: { region: '(none)', runtime: 'node' } },
        { atMs: at, value: 40, attributes: { runtime: 'node' } },
      ],
      [crowded]: Array.from({ length: 21 }, (_, group) =>
        // Later groups report more points, so the ten most active are 11 to 20.
        Array.from({ length: group + 1 }, (_unused, point) => ({
          atMs: at - point * 1_000,
          value: group,
          attributes: { region: `region-${String(group).padStart(2, '0')}` },
        })),
      ).flat(),
    });
    await metricReadable(api, bounds, service, crowded, 231);
    const admin = await api.user('grouping-admin');

    await journey(fixture, async (j) => {
      const bodies = j.bodies<{ group_by?: string[] }>(seriesPath);
      const [region, runtime] = ['attributes.region', 'attributes.runtime'];
      await j.signIn(admin.username, metricsPath(tenant, { ...bounds, service: [service], metric }));
      await expect.poll(() => drawnGroups(j, metric)).toEqual([{}]);
      expect(j.requests('POST', '/observe/metrics/group-keys')).toEqual([]);
      const menu = await openGrouping(j);
      for (const key of [region, runtime]) await waitVisible(groupKey(menu, key));
      expect(j.requests('POST', '/observe/metrics/group-keys')).toHaveLength(1);
      await groupKey(menu, region).click();
      await expect.poll(async () => (await drawnGroups(j, metric)).length).toBe(3);
      await groupKey(menu, runtime).click();
      await expect.poll(async () => (await drawnGroups(j, metric)).length).toBe(4);
      expect(j.param('groupBy')).toBe(JSON.stringify([region, runtime]));
      expect(bodies.at(-1)?.group_by).toEqual([region, runtime]);
      // An absent region and a region called "(none)" are two different groups.
      const groups = await drawnGroups(j, metric);
      for (const group of [
        { [region]: 'us-east', [runtime]: 'node' },
        { [region]: 'us-east', [runtime]: 'python' },
        { [region]: '(none)', [runtime]: 'node' },
        { [region]: null, [runtime]: 'node' },
      ]) {
        expect(groups).toContainEqual(group);
      }
      expect((await drawnValues(j, metric)).toSorted()).toEqual([10, 20, 30, 40]);
      await waitVisible(j.page.getByText(`${region}: ∅ (null) · ${runtime}: node`));
      await waitVisible(j.page.getByText(`${region}: (none) · ${runtime}: node`));
      expect(await j.page.getByText('Not every series is shown').count()).toBe(0);
      await groupKey(menu, region).click();
      await expect.poll(() => drawnGroups(j, metric)).toHaveLength(2);

      // Hiding a series is presentation: its line goes, its legend entry stays, and nothing is read.
      const read = bodies.length;
      const shownBefore = await drawnValues(j, metric);
      const python = j.page.locator('[data-legend-series]', { hasText: 'python' });
      await python.click();
      expect(await python.getAttribute('aria-pressed')).toBe('false');
      await expect.poll(async () => (await drawnValues(j, metric)).length).toBe(shownBefore.length - 1);
      expect(await drawnGroups(j, metric)).toHaveLength(2);
      expect(bodies).toHaveLength(read);

      await j.open(metricsPath(tenant, { ...bounds, service: [service], metric: crowded, groupBy: [region] }));
      await waitVisible(j.page.getByText('Not every series is shown'));
      const expected = Array.from({ length: 10 }, (_, index) => ({ [region]: `region-${index + 11}` }));
      const shown = await drawnGroups(j, crowded);
      expect(shown).toHaveLength(10);
      expect(shown).toEqual(expect.arrayContaining(expected));
    });
  },
  CASE_TIMEOUT,
);

test(
  'Metric values histogram percentiles',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const bounds = recentBounds();
    const [service, metric, region] = [unique('histogram-service'), unique('request.duration'), 'attributes.region'];
    const atMs = Date.now() - 60_000;
    await api.histogram(service, metric, [
      { atMs, value: 0.05, attributes: { region: 'us-east' } },
      { atMs, value: 0.7, attributes: { region: 'eu-west' } },
    ]);
    await metricReadable(api, bounds, service, metric, 2);
    const admin = await api.user('histogram-admin');

    await journey(fixture, async (j) => {
      const bodies = j.bodies<{ aggregation?: string }>(seriesPath);
      const measures = () => bodies.map(({ aggregation }) => aggregation ?? 'avg').toSorted();
      await j.signIn(admin.username, metricsPath(api.tenant.key, { ...bounds, service: [service] }));

      // With nothing selected, a recorded point selects its own metric.
      await j.page.getByRole('table', { name: 'Recorded points' }).getByRole('button', { name: metric }).first().click();
      await expect.poll(() => drawnGroups(j, metric)).toEqual(['p95', 'p50', 'p99', 'avg']);
      expect(measures()).toEqual(['avg', 'p50', 'p95', 'p99']);
      expect(await j.page.locator('table[aria-label="Series"] tbody tr').count()).toBe(4);
      await waitVisible(button(j, 'Metric aggregation Percentiles'));

      const menu = await openGrouping(j);
      await groupKey(menu, region).click();
      await expect.poll(async () => (await drawnGroups(j, metric)).length).toBe(2);
      await waitVisible(button(j, 'Metric aggregation p95'));
      expect(bodies.slice(4)).toMatchObject([{ aggregation: 'p95', group_by: [region] }]);

      // A link naming only the metric learns its type from the mean, which is not read twice.
      const read = bodies.length;
      await j.open(metricsPath(api.tenant.key, { ...bounds, service: [service], metric }));
      await expect.poll(() => drawnGroups(j, metric)).toEqual(['p95', 'p50', 'p99', 'avg']);
      expect(bodies).toHaveLength(read + 4);
    });
  },
  CASE_TIMEOUT,
);

test(
  'Metric values discovery selection and reset',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const bounds = recentBounds();
    const [service, prefix] = [unique('names-service'), unique('names')];
    const names = Array.from({ length: 101 }, (_, index) => `${prefix}.${String(index).padStart(3, '0')}`);
    const at = Date.now() - 120_000;
    const filters = { services: [service] };
    await api.gauges(service, Object.fromEntries(names.map((name) => [name, [{ atMs: at, value: 1 }]])));
    await api.readable('/observe/metrics/names', { ...bounds, filters, limit: 100 }, 100);
    const discovered = await api.ok('POST', '/observe/metrics/names', { ...bounds, filters, limit: 100 });
    const listed = new Set((discovered.items as Array<{ metric_name: string }>).map((each) => each.metric_name));
    // The one name the first hundred leave out, then given enough points for a second page.
    const outside = names.find((name) => !listed.has(name)) ?? '';
    expect(outside).not.toBe('');
    const paged = unique('paged.metric');
    const pagedService = unique('paged-service');
    await api.gauges(pagedService, {
      [paged]: Array.from({ length: 60 }, (_, index) => ({ atMs: at + index * 1_000, value: index, attributes: { region: 'us-east' } })),
      [`${paged}.other`]: [{ atMs: at, value: 7 }],
    });
    await metricReadable(api, bounds, pagedService, paged, 60);
    const admin = await api.user('discovery-admin');

    await journey(fixture, async (j) => {
      const series = j.bodies(seriesPath);
      const points = j.bodies('/observe/metrics/points');
      await j.signIn(admin.username, metricsPath(tenant, { ...bounds, service: [service], metric: outside }));
      await waitVisible(j.page.getByText('Selected; not in this list'));
      await expect.poll(() => drawnValues(j, outside)).toEqual([1]);
      await j.page.getByRole('button', { name: /^Time range / }).click();
      await button(j, 'Last 6h').click();
      await expect.poll(() => series.length).toBe(2);
      await expect.poll(() => drawnValues(j, outside)).toEqual([1]);
      expect(points.length).toBeGreaterThan(1);
      for (const body of [...series, ...points]) expect(body).toMatchObject({ metric_name: outside, filters });
      await j.page.getByLabel('Search metrics').fill(outside);
      await waitVisible(metricButton(j, outside));
      expect(await metricButton(j, outside).getAttribute('aria-pressed')).toBe('true');
      expect(await j.page.getByText('Selected; not in this list').count()).toBe(0);

      const pointValues = async () =>
        (await j.page.locator('table[aria-label="Recorded points"] tbody tr td:nth-child(4)').allTextContents()).map(Number);
      await j.open(
        metricsPath(tenant, { ...bounds, service: [pagedService], metric: paged, agg: 'max', groupBy: ['attributes.region'] }),
      );
      await button(j, 'Recorded points').click();
      await waitVisible(j.page.getByText('1–50', { exact: true }));
      const firstPage = await pointValues();
      await button(j, 'Older').click();
      await waitVisible(j.page.getByText('51–60', { exact: true }));
      expect(new Set([...firstPage, ...(await pointValues())])).toEqual(new Set(Array.from({ length: 60 }, (_, index) => index)));
      await button(j, 'Newer').click();
      await waitVisible(j.page.getByText('1–50', { exact: true }));
      expect(await pointValues()).toEqual(firstPage);

      // Another metric starts from its own defaults.
      await metricButton(j, `${paged}.other`).click();
      await expect.poll(() => drawnValues(j, `${paged}.other`)).toEqual([7]);
      expect([j.param('metric'), j.param('agg'), j.param('groupBy')]).toEqual([`${paged}.other`, null, null]);
      expect(JSON.parse(j.param('identity') ?? 'null')).toMatchObject({ metric_name: `${paged}.other` });
      expect(series.at(-1)).not.toHaveProperty('group_by');
      expect(series.at(-1)).not.toHaveProperty('aggregation');
    });
  },
  CASE_TIMEOUT,
);

test(
  'Charts authored series gaps and brushing',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const hour = 3_600_000;
    const top = Math.floor(Date.now() / hour) * hour;
    const instants = [top - 4 * hour, top - 3 * hour, top - 2 * hour].map((ms) => new Date(ms).toISOString());
    const bounds = { from: new Date(top - 6 * hour).toISOString(), to: new Date(top).toISOString() };
    const constantRows = (rows: readonly string[]) =>
      rows.map((columns) => `SELECT ${columns} FROM bifrost.traces.spans`).join(' UNION ALL ');
    // An aggregate makes each arm answer exactly one row, however many spans exist.
    const value = (constant: number) => `${constant} + 0 * count(*)`;
    const authored = (id: string, title: string, y: number, sql: string, visualization: unknown) => ({
      id,
      title,
      layout: { x: 0, y, w: 12, h: 5 },
      chart: { inline: { query: { inline: { sql } }, visualization } },
    });
    const definition = dashboardDefinition(
      authored(
        'lines',
        'Two measures',
        0,
        constantRows([
          `'${instants[0]}'::timestamptz AS at, ${value(10)} AS a, ${value(1)} AS b`,
          `'${instants[1]}'::timestamptz AS at, CAST(NULL AS BIGINT) AS a, ${value(2)} AS b`,
          `'${instants[2]}'::timestamptz AS at, ${value(30)} AS a, ${value(3)} AS b`,
        ]),
        { type: 'timeseries', x: 'at', y: ['a', 'b'] },
      ),
      authored(
        'groups',
        'Grouped measure',
        5,
        `${constantRows([
          `'${instants[0]}'::timestamptz AS at, 'east' AS region, ${value(5)} AS n`,
          `'${instants[1]}'::timestamptz AS at, 'west' AS region, ${value(6)} AS n`,
        ])} ORDER BY at`,
        { type: 'timeseries', x: 'at', y: ['n'], series: 'region', mark: 'bar' },
      ),
      authored(
        'bars',
        'Categories',
        10,
        constantRows([`'alpha' AS k, ${value(4)} AS a, ${value(-2)} AS b`]),
        { type: 'bar', x: 'k', y: ['a', 'b'] },
      ),
    );
    const id = await api.asset(unique('Authored charts'), definition);
    const admin = await api.user('chart-admin');

    await journey(fixture, async (j) => {
      const execute = `/dashboards/${id}/execute`;
      const bodies = j.bodies<{ selections: { range: Bounds } }>(execute);
      await j.signIn(admin.username, consolePath(api.tenant.key, `/dashboards/${id}`, bounds));
      const lines = plot(j, 'Two measures');
      await waitVisible(lines);
      expect(await legendKeys(lines)).toEqual(['a', 'b']);
      const samples = await readSamples(lines);
      expect(seriesValues(samples, 'a')).toEqual([10, null, 30]);
      expect(seriesValues(samples, 'b')).toEqual([1, 2, 3]);
      expect(samples.map(({ atMs }) => atMs)).toEqual(instants.map((at) => Date.parse(at)));

      const groups = plot(j, 'Grouped measure');
      expect((await legendKeys(groups)).map((key) => JSON.parse(key) as unknown)).toEqual([['east', 'n'], ['west', 'n']]);
      expect(await drawnNumbers(groups)).toEqual([5, 6]);
      expect((await readSamples(plot(j, 'Categories'))).map(({ values }) => values)).toEqual([{ a: 4 }, { b: -2 }]);

      // The null sample reads as a dash beside its sibling's value.
      await lines.scrollIntoViewIfNeeded();
      const box = await lines.boundingBox();
      if (!box) throw new Error('the authored chart is not laid out');
      const [middle, across] = [box.x + box.width / 2, box.y + box.height / 2];
      const readout = readouts(j);
      await j.page.mouse.move(middle, across);
      await expect.poll(() => readout.textContent()).toMatch(/a—b2$/);

      // A drag in progress shows only its range, and Escape abandons it without a read.
      j.recorder.reset();
      await j.page.mouse.down();
      await j.page.mouse.move(middle + 60, across, { steps: 3 });
      await expect.poll(() => readout.count()).toBe(0);
      await j.page.keyboard.press('Escape');
      await j.page.mouse.up();
      await j.page.mouse.move(0, 0);
      expect(j.requests('POST', execute)).toHaveLength(0);

      // The keyboard reads the same samples; a stack adds its total.
      const placed = await panelLayout(j, 'groups');
      await panel(j, 'groups').getByRole('group', { name: /^Grouped measure/ }).focus();
      await j.page.keyboard.press('ArrowRight');
      await expect.poll(() => readout.textContent()).toMatch(/east5west—Total5$/);
      await j.page.keyboard.press('ArrowRight');
      await expect.poll(() => readout.textContent()).toMatch(/east—west6Total6$/);
      expect(await panelLayout(j, 'groups')).toBe(placed);
      await j.page.keyboard.press('Escape');
      await expect.poll(() => readout.count()).toBe(0);

      j.recorder.reset();
      await j.brush(lines, 0.4, 0.6);
      await expect.poll(() => j.requests('POST', execute).length).toBe(1);
      const range = bodies.at(-1)?.selections.range ?? { from: '', to: '' };
      expect((Date.parse(range.to) - Date.parse(range.from)) / (6 * hour)).toBeCloseTo(0.2, 1);
      await expect.poll(async () => seriesValues(await readSamples(plot(j, 'Two measures')), 'b')).toEqual([2]);
    });
  },
  CASE_TIMEOUT,
);

/* ── Request lifecycle ─────────────────────────────────────────────────── */

const REGION = 'attributes.region';

/** A gauge reporting 10 in us-east and 20 in eu-west at one instant, and a plain ungrouped view of it. */
async function seedRegions(api: TenantApi, bounds: Bounds) {
  const [service, metric] = [unique('regional-service'), unique('regional.latency')];
  const atMs = Date.now() - 60_000;
  await api.gauges(service, {
    [metric]: [
      { atMs, value: 10, attributes: { region: 'us-east' } },
      { atMs, value: 20, attributes: { region: 'eu-west' } },
    ],
  });
  await metricReadable(api, bounds, service, metric, 2);
  return { service, metric, atMs };
}

async function openRegional(j: Journey, username: string, tenant: string, bounds: Bounds, service: string, metric: string) {
  await j.signIn(username, metricsPath(tenant, { ...bounds, service: [service] }));
  await metricButton(j, metric).click();
  await expect.poll(() => drawnGroups(j, metric)).toEqual([{}]);
  const menu = await openGrouping(j);
  await waitVisible(groupKey(menu, REGION));
  return menu;
}

function regionsIn(body: string | null): unknown[] {
  const { series } = JSON.parse(body ?? '{}') as { series?: Array<{ group_values: Record<string, unknown> }> };
  return (series ?? []).map((each) => each.group_values[REGION]).toSorted();
}

test(
  'Metrics lifecycle successful late body completion',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const bounds = recentBounds();
    const { service, metric } = await seedRegions(api, bounds);
    const admin = await api.user('late-admin');

    await journey(fixture, async (j) => {
      const gate = await installBodyGate(j.page, {
        path: api.path(seriesPath),
        bodyParts: [`"metric_name":"${metric}"`, `"${REGION}"`],
      });
      const menu = await openRegional(j, admin.username, api.tenant.key, bounds, service, metric);
      const sameDocument = await j.markDocument();
      const ungrouped = await drawnValues(j, metric);
      j.recorder.reset();

      // Chromium receives and reads the whole genuine answer; only the page's parser is still waiting.
      await groupKey(menu, REGION).click();
      await expect.poll(async () => (await gate.state()).body, { timeout: 15_000 }).not.toBeNull();
      const consumed = await gate.state();
      expect(consumed).toMatchObject({ matched: 1, status: 200, abortedAtBody: false, error: null, released: false, parsed: false });
      expect(JSON.parse(consumed.requestBody ?? '{}')).toMatchObject({ ...bounds, metric_name: metric, group_by: [REGION] });
      expect(regionsIn(consumed.body)).toEqual(['eu-west', 'us-east']);
      await expect.poll(() => j.requests('POST', seriesPath).map((each) => [each.status, each.failed])).toEqual([[200, false]]);

      await metricButton(j, metric).click();
      await expect.poll(() => j.param('groupBy')).toBeNull();
      await expect.poll(() => drawnGroups(j, metric)).toEqual([{}]);

      // The obsolete answer now completes successfully, and changes nothing on screen or in the cache.
      await gate.release();
      await expect.poll(async () => (await gate.state()).parsed).toBe(true);
      expect((await gate.state()).error).toBeNull();
      await j.recorder.waitForSettled();
      expect(await drawnGroups(j, metric)).toEqual([{}]);
      expect(await drawnValues(j, metric)).toEqual(ungrouped);
      expect(j.param('groupBy')).toBeNull();
      expect(await j.page.getByText(/us-east|eu-west/).count()).toBe(0);
      expect(await sameDocument()).toBe(true);
      const reads = j.requests('POST', seriesPath).length;
      await j.follow(consolePath(api.tenant.key, '/settings/account'));
      await waitVisible(j.page.getByRole('heading', { name: 'Your account' }));
      await j.page.goBack();
      await expect.poll(() => drawnGroups(j, metric)).toEqual([{}]);
      expect(await drawnValues(j, metric)).toEqual(ungrouped);
      expect(j.requests('POST', seriesPath)).toHaveLength(reads);
      expect(await sameDocument()).toBe(true);
    });
  },
  CASE_TIMEOUT,
);

test(
  'Metrics lifecycle confirmed transport cancellation',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const bounds = recentBounds();
    const { service, metric } = await seedRegions(api, bounds);
    const admin = await api.user('cancel-admin');

    await journey(fixture, async (j) => {
      // The probe only reports what the page's own fetch saw; this answer never reaches its body gate.
      const probe = await installBodyGate(j.page, {
        path: api.path(seriesPath),
        bodyParts: [`"metric_name":"${metric}"`, `"${REGION}"`],
      });
      const menu = await openRegional(j, admin.username, api.tenant.key, bounds, service, metric);
      const sameDocument = await j.markDocument();
      const hold = await holdResponse(j.page, requestTo('POST', seriesPath, `"${REGION}"`));
      j.recorder.reset();
      await groupKey(menu, REGION).click();
      const answer = await hold.fetched;
      expect(answer.status).toBe(200);
      expect(regionsIn(answer.body)).toEqual(['eu-west', 'us-east']);
      expect((await probe.state()).signalAborted).toBe(false);

      await menu.getByRole('button', { name: 'None' }).click();
      // Chromium's own events and the page's signal both report the abort before the answer is released.
      expect(await hold.outcome).toBe('aborted');
      expect(await probe.state()).toMatchObject({ matched: 1, signalAborted: true, error: 'AbortError', status: null, body: null });
      hold.release();
      await j.recorder.waitForSettled();
      expect(j.requests('POST', seriesPath).map((each) => [each.status, each.cancelled])).toEqual([[null, true]]);
      expect(await drawnGroups(j, metric)).toEqual([{}]);
      expect(await sameDocument()).toBe(true);

      // A delivery that breaks without an abort is reported as a failure, not as a cancellation.
      j.recorder.reset();
      await intercept(j.page, requestTo('POST', seriesPath), (route) => route.abort('failed'), 1);
      await pick(j, 'Metric aggregation', 'Max');
      await expect.poll(() => j.requests('POST', seriesPath).map((each) => [each.failed, each.cancelled])).toContainEqual([true, false]);
      await expect.poll(() => drawnValues(j, metric)).toEqual([20]);
    });
  },
  CASE_TIMEOUT,
);

test(
  'Metrics lifecycle Account workspace replacement',
  async () => {
    const fixture = loadFixture();
    const [apiA, apiB] = await Promise.all([TenantApi.open(fixture, 0), TenantApi.open(fixture, 1)]);
    const bounds = recentBounds();
    const regional = await seedRegions(apiA, bounds);
    const [serviceB, metricB] = [unique('beta-service'), unique('beta.latency')];
    await apiB.gauges(serviceB, { [metricB]: [{ atMs: Date.now() - 60_000, value: 4 }] });
    await metricReadable(apiB, bounds, serviceB, metricB, 1);
    const [adminA, adminB] = await Promise.all([apiA.user('switch-a'), apiB.user('switch-b')]);

    await journey(fixture, async (j) => {
      // Sign in to B in another tab first, so Account can switch to it.
      const other = new Journey(fixture, j.context, await j.context.newPage());
      await other.signIn(adminB.username, consolePath(apiB.tenant.key, '/settings/account'));
      await other.page.close();

      const query = await apiA.asset(unique('A only query'), queryDefinition(constantSql(1)));
      await j.signIn(adminA.username, consolePath(apiA.tenant.key, '/query', { asset: query }));
      await expect.poll(() => j.page.getByTestId('sidebar-recent').textContent()).toContain('A only query');
      await j.follow(metricsPath(apiA.tenant.key, { ...bounds, service: [regional.service], metric: regional.metric }));
      await expect.poll(() => drawnGroups(j, regional.metric)).toEqual([{}]);
      const seriesA = await holdResponse(j.page, requestTo('POST', seriesPath, `"${REGION}"`));
      await groupKey(await openGrouping(j), REGION).click();
      expect(regionsIn((await seriesA.fetched).body)).toEqual(['eu-west', 'us-east']);

      const sameDocument = await j.markDocument();
      await j.page.getByRole('button', { name: /Signed in as/ }).click();
      await j.page.getByRole('dialog', { name: 'Account menu' }).getByRole('link', { name: 'Account' }).click();
      await waitVisible(j.page.getByText('Switch workspace'));
      expect(await sameDocument()).toBe(true);
      // Leaving the page cancelled A's read while its document was still alive.
      expect(await seriesA.outcome).toBe('aborted');

      const namesB = await holdResponse(
        j.page,
        (request) => new URL(request.url()).pathname === apiB.path('/observe/metrics/names'),
      );
      await j.page.locator('section[aria-label="Session"] button:not([aria-current="true"])', { hasNotText: 'Sign out' }).first().click();
      await expect.poll(() => j.location().pathname).toMatch(new RegExp(`^/t/${apiB.tenant.key}(/|$)`));
      await waitVisible(j.page.getByRole('navigation', { name: 'Products' }));
      // Switching replaces the document, separately from the cancellation above.
      expect(await sameDocument()).toBe(false);

      await j.follow(metricsPath(apiB.tenant.key, bounds));
      expect((await namesB.fetched).status).toBe(200);
      seriesA.release();
      await waitVisible(j.page.getByText('Loading metrics…'));
      const text = await j.page.content();
      for (const fromA of [regional.metric, regional.service, 'us-east', 'eu-west', 'A only query']) expect(text).not.toContain(fromA);
      expect(await j.page.locator('[data-legend-series]').count()).toBe(0);
      expect(await j.page.getByTestId('sidebar-recent').textContent()).toContain('No recent items');

      namesB.release();
      expect(await namesB.outcome).toBe('received');
      await j.page.getByLabel('Search metrics').fill(metricB);
      await metricButton(j, metricB).click();
      await expect.poll(() => drawnValues(j, metricB)).toEqual([4]);
      expect(await drawnGroups(j, metricB)).toEqual([{}]);
      expect(await j.page.content()).not.toContain(regional.metric);
    });
  },
  CASE_TIMEOUT,
);

test(
  'Metrics lifecycle same-user relogin',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const bounds = recentBounds();
    const { service, metric, atMs } = await seedRegions(api, bounds);
    const query = await api.asset(unique('Before relogin'), queryDefinition(constantSql(1)));
    const admin = await api.user('relogin-admin');
    const path = metricsPath(tenant, { ...bounds, service: [service], metric, agg: 'max' });

    await journey(fixture, async (j) => {
      const bodies = j.bodies(seriesPath);
      await j.signIn(admin.username, consolePath(tenant, '/query', { asset: query }));
      await expect.poll(() => j.page.getByTestId('sidebar-recent').textContent()).toContain('Before relogin');
      await j.follow(path);
      await expect.poll(() => drawnValues(j, metric)).toEqual([20]);
      expect(bodies).toHaveLength(1);

      // The same request now has a different answer, so a reused cache would show the old one.
      await api.gauges(service, { [metric]: [{ atMs, value: 30, attributes: { region: 'us-east' } }] });
      await metricReadable(api, bounds, service, metric, 3);
      await j.signOut(tenant);
      const next = await holdResponse(j.page, requestTo('POST', seriesPath));
      await j.signIn(admin.username, path);
      expect((await next.fetched).status).toBe(200);
      expect(await metricChart(j, metric).count()).toBe(0);
      expect(await j.page.getByTestId('sidebar-recent').textContent()).toContain('No recent items');
      next.release();
      await expect.poll(() => drawnValues(j, metric)).toEqual([30]);
      expect(bodies).toHaveLength(2);
      expect(bodies[1]).toEqual(bodies[0]);
    });
  },
  CASE_TIMEOUT,
);

test(
  'Metrics lifecycle cross-tab logout and Back',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const bounds = recentBounds();
    const { service, metric } = await seedRegions(api, bounds);
    const admin = await api.user('tabs-admin');

    await journey(fixture, async (j) => {
      const heard: Array<Record<string, unknown>> = [];
      await j.page.exposeFunction('__recordWyrdSessionEvent', (data: Record<string, unknown>) => {
        heard.push(data);
      });
      await j.page.addInitScript(() => {
        new BroadcastChannel('wyrd-session-events').addEventListener('message', (event) => {
          const record = (window as Window & { __recordWyrdSessionEvent?: (data: unknown) => void })
            .__recordWyrdSessionEvent;
          if (record && event.data && typeof event.data === 'object') {
            record(event.data);
          }
        });
      });
      await j.signIn(admin.username, consolePath(tenant, '/settings/account'));
      const path = metricsPath(tenant, { ...bounds, service: [service], metric });
      await j.follow(path);
      await expect.poll(() => drawnGroups(j, metric)).toEqual([{}]);
      const held = await holdResponse(j.page, requestTo('POST', seriesPath, '"aggregation":"max"'));
      await pick(j, 'Metric aggregation', 'Max');
      expect((await held.fetched).status).toBe(200);

      const second = await j.context.newPage();
      await second.goto(new URL(consolePath(tenant, '/settings/account'), fixture.server).href);
      await second.getByRole('button', { name: /Signed in as/ }).click();
      await second.getByRole('dialog', { name: 'Account menu' }).getByRole('button', { name: 'Sign out' }).click();
      await expect.poll(() => new URL(second.url()).pathname).toBe(`/t/${tenant}/login`);

      // The first tab hears that the session ended, never a credential, and drops everything it held.
      expect(await held.outcome).toBe('aborted');
      held.release();
      await waitVisible(j.page.getByLabel('Username'));
      expect(heard.length).toBeGreaterThan(0);
      for (const event of heard) {
        expect(Object.keys(event).toSorted()).toEqual(['event', 'nonce', 'tenant']);
      }
      expect(heard.at(-1)).toMatchObject({ tenant, event: 'logout' });
      const hidden = async () => {
        await waitVisible(j.page.getByLabel('Username'));
        expect(await metricChart(j, metric).count()).toBe(0);
        // The login page may carry its return path, but no rendered evidence.
        expect(await j.page.locator('body').innerText()).not.toContain(metric);
      };
      await hidden();
      await j.page.goBack();
      await j.recorder.waitForSettled();
      await hidden();
      await second.close();
    });
  },
  CASE_TIMEOUT,
);

test(
  'Investigation transport retries and cancellation',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const bounds = recentBounds();
    const seeded = await seedExecutions(api, 'retry', [true, false]);
    const queued = await api.enqueue(seeded.verifier, seeded.subject);
    const admin = await api.user('retry-admin');
    const path = consolePath(tenant, '/verify', { ...bounds, subject: [seeded.subjectName], verdict: ['failed', 'passed'] });

    await journey(fixture, async (j) => {
      const search = '/verification/search';
      await j.signIn(admin.username, consolePath(tenant, '/settings/account'));

      // Cold load: the route's code is requested while the session answer is still outstanding.
      const session = await holdRequest(j.page, (request) => new URL(request.url()).pathname === '/auth/browser/session');
      const faults = await intercept(j.page, requestTo('POST', search), answerProblem(503, 'WYRD_SERVER_503_UNAVAILABLE'), 3);
      j.recorder.reset();
      await j.open(path);
      await session.arrived;
      const routeModule = () => j.recorder.byCategory('module').find((each) => /(VerifyPage|TenantLayout)-/.test(each.path));
      await expect.poll(routeModule).toBeDefined();
      session.release();

      // Three automatic attempts at the first, +250 ms and +500 ms, then nothing until someone asks.
      const attempts = () => j.requests('POST', search);
      await expect.poll(() => attempts().length, { timeout: 10_000 }).toBe(3);
      const rows = verifyRows(j);
      await waitVisible(j.page.getByRole('button', { name: 'Retry' }));
      await j.recorder.waitForSettled(2_000);
      expect(faults.hits()).toBe(3);
      expect(attempts().map((each) => each.status)).toEqual([503, 503, 503]);
      const starts = attempts().map((each) => each.startMs);
      expect((starts[1] ?? 0) - (starts[0] ?? 0)).toBeGreaterThanOrEqual(240);
      expect((starts[2] ?? 0) - (starts[1] ?? 0)).toBeGreaterThanOrEqual(490);
      expect(await rows.count()).toBe(0);
      const sessionRead = j.recorder.byCategory('session')[0];
      const lazyModule = routeModule();
      if (!sessionRead || !lazyModule) throw new Error('the cold load made no session or route module request');
      assertIntervalsOverlap(sessionRead, lazyModule, 'the session read and the lazy route module');

      await button(j, 'Retry').first().click();
      await expectVerifyIds(j, seeded.newestFirst);
      expect(attempts().map((each) => each.status)).toEqual([503, 503, 503, 200]);

      // Leaving the page cancels its read all the way to the server.
      await serverGate(fixture, 'reset');
      try {
        await serverGate(fixture, 'arm', { pathContains: search, method: 'POST' });
        await editor(j, 'Verify WHERE filter').fill("verdict = 'failed'");
        await button(j, 'Apply').click();
        await expect.poll(async () => (await serverGate(fixture, 'status')).inFlight).toBe(1);
        await j.follow(consolePath(tenant, '/settings/account'));
        await expect.poll(async () => (await serverGate(fixture, 'status')).cancelledCount, { timeout: 15_000 }).toBe(1);
        expect(attempts().at(-1)?.cancelled).toBe(true);
      } finally {
        await serverGate(fixture, 'reset');
      }

      // A foreign origin with a browser-session cookie (valid or dead) is refused before session resolution;
      // without any credential at all, the protected route rejects as unauthenticated.
      const cookie = (await j.context.cookies(fixture.server)).map((each) => `${each.name}=${each.value}`).join('; ');
      const deadCookie = cookie.replace(/=[^;]*/, '=bogus-dead-session');
      for (const headers of [
        { origin: 'https://foreign.example', cookie },
        { origin: 'https://foreign.example', cookie: deadCookie },
      ]) {
        const refused = await fetch(`${fixture.server}${api.path(`/verification/executions/${queued}/cancel`)}`, {
          method: 'POST',
          headers,
        });
        expect(refused.status).toBe(403);
        expect(((await refused.json()) as { code?: string }).code).toBe('WYRD_AUTH_403_ORIGIN_REFUSED');
      }
      const unauthenticated = await fetch(`${fixture.server}${api.path(`/verification/executions/${queued}/cancel`)}`, {
        method: 'POST',
        headers: { origin: 'https://foreign.example' },
      });
      expect(unauthenticated.status).toBe(401);
      expect(((await unauthenticated.json()) as { code?: string }).code).toBe('WYRD_AUTH_401_UNAUTHENTICATED');
      expect((await api.ok('GET', `/verification/executions/${queued}`)).status).toBe('pending');
    });
  },
  CASE_TIMEOUT,
);

test(
  'Verify budgets independent support and probe sensitivity',
  async () => {
    const { fixture, verify } = verifyFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const bounds = recentBounds();
    const seeded = await seedExecutions(api, 'budget', Array.from({ length: 52 }, (_, index) => index % 2 === 0));
    const newest = seeded.newestFirst.slice(0, 50);
    // One Verifier judged two subjects, three times and twice; the restricted reader may see only the first.
    const visible = await seedExecutions(api, 'visible', [true, true, true]);
    const hiddenSubject = await api.prompt(unique('hidden-prompt'));
    const hidden = [
      await api.execute(visible.verifier, hiddenSubject, true),
      await api.execute(visible.verifier, hiddenSubject, true),
    ].toReversed();
    const where = `verifier_card_uid = '${visible.verifier}'`;
    await api.readable('/verification/search', { ...bounds, filters: { where_sql: where }, limit: 50 }, 5);
    const [admin, restricted] = await Promise.all([
      api.user('budget-admin'),
      api.user('budget-restricted', [{ role: 'viewer', scope: promptScope(visible.subjectName) }, verify.summary]),
    ]);
    expect(await api.newestExecutions(seeded.subject)).toEqual(newest);

    await journey(fixture, async (j) => {
      const [search, summary, values] = ['/verification/search', '/verification/summary', '/verification/values'];
      const sessions = () => j.recorder.byCategory('session');
      const reads = () => j.recorder.byCategory('product').map((each) => each.path);
      const paths = (...names: string[]) => names.map((name) => api.path(name)).toSorted();
      /** Open `path` in this document with the next read of each of `names` held, and return once all are waiting. */
      const openHeld = async (path: string, ...names: string[]) => {
        await j.recorder.waitForSettled();
        j.recorder.reset();
        const held = await Promise.all(names.map((name) => holdRequest(j.page, requestTo('POST', name))));
        await j.follow(path);
        await Promise.all(held.map(({ arrived }) => arrived));
        return held.map(({ release }) => release);
      };

      // A cold document asks for the session once; nothing below asks again.
      await j.signIn(admin.username, consolePath(tenant, '/settings/account'));
      await j.recorder.waitForSettled();
      j.recorder.reset();
      await j.open(consolePath(tenant, '/settings/account'));
      await waitVisible(j.page.getByRole('button', { name: /Signed in as/ }));
      await j.recorder.waitForSettled();
      expect(sessions()).toHaveLength(1);

      // With every facet closed, the rows and the summary are all there is to read, together.
      const earlier = new Date(Date.parse(bounds.from) - 60_000).toISOString();
      const subject = [seeded.subjectName];
      const closed = await openHeld(
        consolePath(tenant, '/verify', { ...bounds, from: earlier, subject, facets: [] }),
        search,
        summary,
      );
      for (const release of closed) release();
      await expectVerifyIds(j, newest);
      await j.recorder.waitForSettled();
      expect(reads().toSorted()).toEqual(paths(search, summary));
      expect(sessions()).toEqual([]);

      const facetReads = j.bodies<{ fields: string[] }>(values);
      const opened = consolePath(tenant, '/verify', { ...bounds, subject, facets: ['status', 'verdict'] });
      // All three reads are outstanding together, so none waits for another.
      const [releaseRows, ...releaseSupport] = await openHeld(opened, search, summary, values);
      expect(await verifyRows(j).count()).toBe(0);
      releaseRows?.();
      await expectVerifyIds(j, newest);
      const supports = () => [...j.requests('POST', summary), ...j.requests('POST', values)];
      expect(supports().map((each) => each.endMs)).toEqual([null, null]);
      await waitVisible(j.page.getByText('Loading timeline…'));
      for (const release of releaseSupport) release();
      const timeline = plot(j, 'Verify executions timeline');
      await waitVisible(timeline);
      for (const field of ['status', 'verdict']) await waitVisible(facet(j, field).getByRole('checkbox'));
      await j.recorder.waitForSettled();
      expect(reads().toSorted()).toEqual(paths(search, summary, values));
      expect(facetReads.map(({ fields }) => fields.toSorted())).toEqual([['status', 'verdict']]);
      expect(sessions()).toEqual([]);
      for (const support of supports()) {
        const rows = j.requests('POST', search)[0];
        if (!rows) throw new Error('the recorder missed the rows read');
        assertIntervalsOverlap(rows, support, 'the rows read and its support');
      }

      // The probe that counted three reads would also have counted a fourth.
      await j.page.evaluate(
        async ({ path, body }) => {
          const response = await fetch(path, {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify(body),
          });
          await response.text();
        },
        { path: api.path(search), body: { ...bounds, limit: 1 } },
      );
      await expect.poll(() => j.requests('POST', search).length).toBe(2);

      // Each move reads what it changes and nothing else; what was read before is not read again.
      const costs = async (act: () => Promise<void>, shown: () => Promise<void>, ...names: string[]) => {
        await j.recorder.waitForSettled();
        j.recorder.reset();
        await act();
        await shown();
        await j.recorder.waitForSettled();
        expect(reads()).toEqual(paths(...names));
        expect(sessions()).toEqual([]);
      };
      const toggle = (field: string) => facet(j, field).locator('> button').click();
      const counted = (field: string) => waitVisible(facet(j, field).locator('label').first());
      await costs(() => button(j, 'Older').click(), () => expectVerifyIds(j, seeded.newestFirst.slice(50)), search);
      await costs(
        () => j.page.getByRole('columnheader', { name: /^Time/ }).getByRole('button').click(),
        () => expectVerifyIds(j, seeded.newestFirst.toReversed().slice(0, 50)),
        search,
      );
      await costs(
        () => pick(j, 'Group executions by', 'Group by Subject'),
        () => waitVisible(j.page.getByText(`${seeded.subjectName} (50)`)),
        search,
      );
      await costs(() => toggle('verifier_card_uid'), () => counted('verifier_card_uid'), values);
      await costs(() => toggle('status'), () => expect.poll(() => facet(j, 'status').locator('label').count()).toBe(0));
      await costs(() => toggle('status'), () => counted('status'));
      await j.follow(opened);
      await expectVerifyIds(j, newest);
      await waitVisible(timeline);

      // Support for a brushed window that arrives after Reset cannot replace the original.
      const original = [j.param('from'), j.param('to')];
      const drawn = await readSamples(timeline);
      const late = await holdResponse(j.page, requestTo('POST', summary));
      await j.brush(timeline, 0.2, 0.5);
      expect((await late.fetched).status).toBe(200);
      await expect.poll(() => verifyRows(j).count()).toBe(0);
      await button(j, 'Reset zoom').click();
      await expectVerifyIds(j, newest);
      late.release();
      await late.outcome;
      await j.recorder.waitForSettled();
      expect([j.param('from'), j.param('to')]).toEqual(original);
      expect(await readSamples(timeline)).toEqual(drawn);
      expect(await verifyIds(j)).toEqual(newest);

      // Six visits and one return keep five distinct entries, newest first, without a single read of their own.
      const recent = () => attributes(j.page.getByTestId('sidebar-recent').locator('a'), 'href');
      const visited = newest.slice(0, 6);
      const list = j.page.url();
      for (const id of [...visited, visited[2] ?? '']) {
        await j.follow(list);
        await verifyRows(j).and(j.page.locator(`[data-execution-id="${id}"]`)).getByRole('link').first().click();
        await waitVisible(j.page.getByText(`execution · ${id}`));
        await expect.poll(async () => (await recent())[0]).toContain(id);
      }
      const order = [visited[2], visited[5], visited[4], visited[3], visited[1]];
      const entries = await recent();
      expect(entries).toHaveLength(5);
      entries.forEach((href, index) => expect(href).toContain(order[index]));
      expect(j.recorder.all().filter((each) => /recent/i.test(each.path) && each.category === 'product')).toEqual([]);

      // Rows, totals and facets all count only what each reader may see.
      const population = consolePath(tenant, '/verify', { ...bounds, where, facets: ['verdict'] });
      const visibleIds = visible.newestFirst;
      await j.open(population);
      await expectVerifyIds(j, [...hidden, ...visibleIds]);
      await waitVisible(j.page.getByText('5 executions', { exact: true }));
      await waitVisible(facet(j, 'verdict').getByText('5', { exact: true }));
      await j.signOut(tenant);
      await j.signIn(restricted.username, population);
      await expectVerifyIds(j, visibleIds);
      await waitVisible(j.page.getByText('3 executions', { exact: true }));
      await waitVisible(facet(j, 'verdict').getByText('3', { exact: true }));
    });
  },
  CASE_TIMEOUT,
);

/** The records of a CSV file whose every cell is quoted, the heading first. */
function parseCsv(text: string): string[][] {
  const records: string[][] = [[]];
  let end = 0;
  for (const cell of text.matchAll(/"((?:[^"]|"")*)"(,|\n|$)/g)) {
    // Anything between two cells would be a cell that was not quoted.
    if (cell.index !== end) throw new Error(`malformed CSV at ${end}: ${text.slice(end, end + 40)}`);
    end += cell[0].length;
    records.at(-1)?.push(String(cell[1]).replaceAll('""', '"'));
    if (cell[2] === '\n') records.push([]);
  }
  if (end !== text.length) throw new Error(`malformed CSV at ${end}: ${text.slice(end, end + 40)}`);
  return records;
}

test(
  'Verify carries one authorized selection through Query to CSV',
  async () => {
    const { fixture, verify } = verifyFixture();
    const api = await TenantApi.open(fixture);
    const { running, ended, hidden } = verify;
    const bounds = recentBounds();
    // Running work shows no progress yet, so its published lifecycle is all either page can read.
    const everyId = [...running, ...ended.map((each) => each.execution_id), hidden.running, hidden.ended];
    const listed = everyId.map((id) => `'${id}'`).join(', ');
    const recorded = await api.rows(
      `SELECT DISTINCT execution_id FROM bifrost.verification.execution_history WHERE kind = 'progress' AND execution_id IN (${listed})`,
    );
    expect(recorded.map(([id]) => String(id)).toSorted()).toEqual(
      [...ended.map((each) => each.execution_id), hidden.ended].toSorted(),
    );
    const published = await api.rows(
      `SELECT execution_id FROM bifrost.verification.executions WHERE execution_id IN (${listed})`,
    );
    expect(published.map(([id]) => String(id)).toSorted()).toEqual(everyId.toSorted());

    await journey(fixture, async (j) => {
      const withheld = [hidden.running, hidden.ended, hidden.cardUid, hidden.service];
      const holdsNothingWithheld = (text: string) => {
        for (const secret of withheld) expect(text).not.toContain(secret);
      };
      // The storage's own selection stays private even to every column.
      const holdsNothingPrivate = (text: string) => {
        holdsNothingWithheld(text);
        for (const name of ['input_digest', 'accepted_revision', 'accepted_digest']) expect(text).not.toContain(name);
      };
      const searched = j.page.waitForResponse((response) => requestTo('POST', '/verification/search')(response.request()));
      await j.signIn(verify.reader, consolePath(api.tenant.key, '/verify', { ...bounds, status: ['running'] }));
      const found = await (await searched).text();
      holdsNothingPrivate(found);
      const { executed_params: binds } = JSON.parse(found) as { executed_params: unknown[] };
      expect(binds).toHaveLength(3);
      await expectVerifyIds(j, running);
      await waitVisible(j.page.getByText(`${running.length} executions`, { exact: true }));
      holdsNothingWithheld(await j.page.content());

      await j.page.getByRole('link', { name: 'Open in Query' }).click();
      const sql = editor(j, 'SQL editor');
      await expect.poll(() => sql.inputValue()).toContain('bifrost.verification.executions');
      const opened = await sql.inputValue();

      /** Run what the editor holds under Verify's own binds, and return the answer once the page shows its executions. */
      const run = async (expected: readonly string[]) => {
        const answered = j.page.waitForResponse((response) => requestTo('POST', '/analytics/execute')(response.request()));
        await button(j, 'Run query').click();
        const response = await answered;
        const { target, selections } = response.request().postDataJSON() as {
          target: { definition: { spec: { parameters: Array<{ name: string; default: unknown }> } } };
          selections: { variables?: Record<string, unknown> };
        };
        const submitted = target.definition.spec.parameters.map((each) => ({ [each.name]: each.default }));
        expect({ ...Object.assign({}, ...submitted), ...selections.variables }).toEqual(
          Object.fromEntries(binds.map((bind, index) => [`p${index + 1}`, bind])),
        );
        const text = await response.text();
        holdsNothingPrivate(text);
        const { executed, outcome } = JSON.parse(text) as {
          executed: { params: unknown[] };
          outcome: { state: string; result: { columns: Array<{ name: string }>; rows: unknown[][] } };
        };
        expect(outcome.state, text).toBe('populated');
        expect(executed.params).toEqual(binds);
        const { rows } = outcome.result;
        const columns = outcome.result.columns.map(({ name }) => name);
        const of = (name: string) => rows.map((row) => row[columns.indexOf(name)]);
        expect(of('execution_id')).toEqual(expected);
        const shown = j.page.getByRole('region', { name: 'Result rows' }).locator('tbody tr');
        await expect
          .poll(() => shown.locator(`td:nth-child(${columns.indexOf('execution_id') + 2})`).allTextContents())
          .toEqual(expected);
        return { columns, rows, of };
      };
      const first = await run(running);
      expect(new Set(first.of('status'))).toEqual(new Set(['running']));

      // Edited to every column and the other statuses, under the binds it arrived with, it finds what ended.
      const [from, to] = ['admission_at >= $1::timestamptz', 'admission_at < $2::timestamptz'];
      for (const bind of [`i.${from}`, `i.${to}`, 'status IN ($3)']) expect(opened).toContain(bind);
      await sql.fill(
        `SELECT * FROM bifrost.verification.executions WHERE ${from} AND ${to} AND status NOT IN ($3) ` +
          'ORDER BY admission_at DESC, execution_id DESC',
      );
      await waitVisible(j.page.getByText('Edited since last run'));
      const rerun = await run(ended.map((each) => each.execution_id));
      for (const field of ['status', 'verdict', 'result_id'] as const) {
        expect(rerun.of(field), field).toEqual(ended.map((each) => each[field]));
      }

      const downloading = j.page.waitForEvent('download');
      await button(j, 'Download CSV').click();
      const file = await readFile(await (await downloading).path(), 'utf8');
      holdsNothingPrivate(file);
      const [heading, ...cells] = parseCsv(file);
      expect(heading).toEqual(rerun.columns);
      const written = (cell: unknown) =>
        cell === null ? '' : typeof cell === 'object' ? JSON.stringify(cell) : String(cell);
      expect(cells).toEqual(rerun.rows.map((row) => row.map(written)));
      holdsNothingWithheld(await j.page.content());
    });
  },
  CASE_TIMEOUT,
);

/* ── Registry ──────────────────────────────────────────────────────────── */

const cardPath = (tenant: string, card: Readonly<Record<string, string>>) => consolePath(tenant, '/cards/detail', card);
const openedCard = (j: Journey) => j.page.locator('article[data-card-uid]');
const bindingRows = (j: Journey) => j.page.locator('tr[data-binding]');

/** Wait for the page of exactly this version. */
async function expectCard(j: Journey, uid: string, version: string): Promise<void> {
  await expect.poll(() => attributes(openedCard(j), 'data-card-uid'), { timeout: 15_000 }).toEqual([uid]);
  await waitVisible(j.page.getByRole('button', { name: `Version ${version}`, exact: true }));
}

/** One Drift Verifier spec a schedule can start: it judges recorded samples. */
const LATENCY_DRIFT = {
  inputs: { samples: { type: 'samples', features: ['latency_ms'] } },
  requirements: [
    {
      id: 'latency-stable',
      statement: 'Latency keeps its baseline',
      check: {
        kind: 'drift',
        on: 'inputs.samples',
        method: 'Custom',
        signal: { kind: 'Metric', name: 'latency_ms' },
        condition: { kind: 'Statistical' },
        profile: { kind: 'Custom', metric_name: 'latency_ms', baseline_value: 100, alert_threshold: 10 },
      },
    },
  ],
};

test(
  'Registry exact Card links and version bindings',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const bounds = recentBounds();
    const names = {
      prompt: unique('reg-prompt'),
      verifier: unique('reg-check'),
      drift: unique('reg-drift'),
      agent: unique('reg-agent'),
      repository: unique('reg-repository'),
      data: unique('reg-data'),
      mcp: unique('reg-mcp'),
    };
    const answer = { inputs: { answer: { type: 'json' } }, requirements: [ANSWER_CHECK] };
    const ref = (kind: string, name: string, version = '1.0.0') => ({ kind, name, version });

    await api.prompt(names.prompt);
    const verifier = await api.card('Verifier', names.verifier, answer);
    await api.card('Verifier', names.verifier, answer, '2.0.0');
    await api.card('Verifier', names.verifier, answer, '3.0.0-rc.1');
    await api.card('Verifier', names.drift, LATENCY_DRIFT);
    await api.card('Data', names.data, {
      interface: { kind: 'Sql', meta: { dialect: 'postgres' } },
      schema: { columns: [{ name: 'order_total', dtype: 'float64' }] },
      stats: { row_count: 7, col_count: 1, byte_count: 56, sha256: 'ab'.repeat(32) },
      sql: { queries: { orders: 'SELECT order_total FROM orders' }, default_query: 'orders' },
    });
    await api.card('Mcp', names.mcp, { transport: 'http', url: 'https://example.com/mcp', scopes: ['issues:read', 'issues:write'] });
    await api.card('Repository', names.repository, { provider: 'github', repository_id: '836214729', verified_by: [] });
    const agent = (verified_by: unknown) => ({
      prompt: ref('Prompt', names.prompt),
      execution_route: { kind: 'wyrd_gateway', deployment: 'openai' },
      run_config: { max_iterations: 6 },
      verified_by,
    });
    const override = 'Check {{subject_ref}} before release.';
    const first = await api.card(
      'Agent',
      names.agent,
      agent([
        {
          verifier: ref('Verifier', names.verifier),
          on_failure: [{ kind: 'destination', destination: 'board-alerts', message: override }],
        },
        { verifier: ref('Verifier', names.drift), runs_on: { kind: 'schedule', cron: '0 2 * * *', tz: 'Europe/Berlin' } },
      ]),
    );
    const second = await api.card(
      'Agent',
      names.agent,
      agent([
        { verifier: ref('Verifier', names.verifier, '2.0.0'), on_failure: [{ kind: 'destination', destination: 'board-alerts' }] },
      ]),
      '2.0.0',
    );
    const execution = await api.execute(verifier, first, true);
    await expect.poll(async () => (await api.newestExecutions(first)).length, { timeout: 30_000, interval: 250 }).toBe(1);
    const admin = await api.user('registry-admin');

    await journey(fixture, async (j) => {
      // Home names exact versions: the kind link lists prereleases, and a recent registration opens itself.
      await j.signIn(admin.username, consolePath(tenant, ''));
      const cards = j.page.locator('[aria-label="Cards by kind"]');
      await cards.getByRole('link', { name: names.agent, exact: true }).first().click();
      await expectCard(j, second, '2.0.0');
      await waitVisible(j.page.getByRole('heading', { level: 1, name: names.agent }));
      await j.page.goBack();
      await cards.getByRole('link', { name: /^Verifier/ }).click();
      await j.page.getByLabel('Filter Cards').fill(names.verifier);
      const listed = j.page.locator('table[aria-label="Cards"] tbody tr');
      await expect.poll(() => listed.allInnerTexts().then((rows) => rows.map((row) => /\d+\.\d+\.\d+\S*/.exec(row)?.[0]))).toEqual([
        '1.0.0',
        '2.0.0',
        '3.0.0-rc.1',
      ]);
      expect([j.param('kind'), j.param('prerelease')]).toEqual(['Verifier', '1']);

      // Verify and the execution both open the version that ran, though two newer ones exist.
      await j.open(consolePath(tenant, '/verify', { ...bounds, subject: [names.agent] }));
      await expectVerifyIds(j, [execution]);
      const ran = () => j.page.getByRole('link', { name: 'v1.0.0', exact: true }).first();
      await ran().click();
      await expectCard(j, verifier, '1.0.0');
      await waitVisible(j.page.getByText('Answer equals 1'));
      await waitVisible(j.page.getByRole('region', { name: 'Metadata' }).getByText(verifier));
      await j.page.goBack();
      await expectVerifyIds(j, [execution]);
      await j.open(consolePath(tenant, `/verify/executions/${execution}`));
      await ran().click();
      await expectCard(j, verifier, '1.0.0');

      // Its relationships lead to the Agent version that binds it, and only that one.
      const usedBy = j.page.getByRole('region', { name: 'Used by' });
      await waitVisible(usedBy.getByRole('link'));
      expect(await usedBy.getByRole('link').allInnerTexts()).toEqual([`${names.agent} v1.0.0`]);
      await usedBy.getByRole('link').click();
      await expectCard(j, first, '1.0.0');
      const uses = j.page.getByRole('region', { name: 'Uses' });
      expect((await uses.getByRole('link').allInnerTexts()).toSorted()).toEqual(
        [`${names.prompt} v1.0.0`, `${names.verifier} v1.0.0`, `${names.drift} v1.0.0`].toSorted(),
      );
      await waitVisible(j.page.getByRole('region', { name: 'Prompt', exact: true }).getByText('{{name}}'));

      // Each binding shows what this version declared, and the open one survives a reload.
      const checkKey = `${names.verifier}@1.0.0`;
      const driftKey = `${names.drift}@1.0.0`;
      expect(await attributes(bindingRows(j), 'data-binding')).toEqual([checkKey, driftKey]);
      const binding = (key: string) => j.page.getByRole('region', { name: `Binding ${key}` });
      await button(j, names.drift).click();
      await waitVisible(binding(driftKey).getByText('0 2 * * * · Europe/Berlin'));
      await button(j, names.verifier).click();
      await waitVisible(binding(checkKey).getByText('Override'));
      expect(await binding(checkKey).innerText()).toContain(override);
      expect(await binding(checkKey).innerText()).toContain('board-alerts');
      await j.page.reload();
      await waitVisible(binding(checkKey).getByText('Override'));

      // Another version drops the selection and shows its own binding; Back returns to the first.
      await button(j, 'Version 1.0.0').click();
      await button(j, 'v2.0.0').click();
      await expectCard(j, second, '2.0.0');
      expect(j.param('binding')).toBeNull();
      expect(await attributes(bindingRows(j), 'data-binding')).toEqual([`${names.verifier}@2.0.0`]);
      expect(await j.page.getByText(override).count()).toBe(0);
      await button(j, names.verifier).click();
      await waitVisible(binding(`${names.verifier}@2.0.0`).getByText('Default', { exact: true }));
      await j.page.goBack();
      await j.page.goBack();
      await expectCard(j, first, '1.0.0');
      await waitVisible(binding(checkKey).getByText('Override'));

      // A stale selection and a UID of another version are named, never silently repaired.
      const agentLink = { kind: 'Agent', name: names.agent };
      await j.open(cardPath(tenant, { ...agentLink, version: '2.0.0', binding: checkKey }));
      await waitVisible(j.page.getByText(`This version declares no binding ${checkKey}.`));
      await j.open(cardPath(tenant, { ...agentLink, version: '2.0.0', uid: first }));
      await waitVisible(alertWith(j, 'This link contradicts itself'));
      expect(await openedCard(j).count()).toBe(0);

      // Versions compares two declarations.
      await j.open(cardPath(tenant, { ...agentLink, version: '2.0.0', tab: 'versions', compare: '1.0.0' }));
      await waitVisible(j.page.locator('pre[aria-label="Spec changes"]').getByText(override));

      // Each kind shows its own declaration: source, variables, scopes and Repository identity.
      const shows = async (kind: string, name: string, ...texts: string[]) => {
        await j.open(cardPath(tenant, { kind, name, version: '1.0.0' }));
        for (const text of texts) await expect.poll(() => openedCard(j).innerText().catch(() => ''), { timeout: 15_000 }).toContain(text);
      };
      await shows('Data', names.data, 'SELECT order_total FROM orders', 'float64');
      await shows('Mcp', names.mcp, 'https://example.com/mcp', 'issues:read', 'issues:write');
      await shows('Prompt', names.prompt, 'gpt-4o', 'hello {{name}}');
      await shows('Repository', names.repository, '836214729', 'acme/board');
    });
  },
  CASE_TIMEOUT,
);

test(
  'Registry edits one binding and keeps its sibling and prior version',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const [prompt, check, drift, agent] = [unique('edit-prompt'), unique('edit-check'), unique('edit-drift'), unique('edit-agent')];
    const ref = (kind: string, name: string) => ({ kind, name, version: '1.0.0' });
    await api.prompt(prompt);
    await api.card('Verifier', check, { inputs: { answer: { type: 'json' } }, requirements: [ANSWER_CHECK] });
    await api.card('Verifier', drift, LATENCY_DRIFT);
    /** The Agent with `message` on its first binding; the second never changes. */
    const declare = (version: string, message: string) =>
      api.card(
        'Agent',
        agent,
        {
          prompt: ref('Prompt', prompt),
          execution_route: { kind: 'wyrd_gateway', deployment: 'openai' },
          run_config: { max_iterations: 6 },
          verified_by: [
            { verifier: ref('Verifier', check), on_failure: [{ kind: 'destination', destination: 'board-alerts', message }] },
            {
              verifier: ref('Verifier', drift),
              runs_on: { kind: 'schedule', cron: '0 2 * * *', tz: 'Europe/Berlin' },
              on_failure: [{ kind: 'destination', destination: 'board-alerts' }],
            },
          ],
        },
        version,
      );
    const [before, after] = ['Before the edit {{subject_ref}}.', 'After the edit {{subject_ref}}.'];
    const [checkKey, driftKey] = [`${check}@1.0.0`, `${drift}@1.0.0`];
    const first = await declare('1.0.0', before);
    const admin = await api.user('binding-editor');

    await journey(fixture, async (j) => {
      const binding = (key: string) => j.page.getByRole('region', { name: `Binding ${key}` });
      const card = { kind: 'Agent', name: agent };
      const shows = async (uid: string, version: string, effective: string, other: string) => {
        await expectCard(j, uid, version);
        expect(await attributes(bindingRows(j), 'data-binding')).toEqual([checkKey, driftKey]);
        await waitVisible(binding(checkKey).getByText('Override'));
        expect(await binding(checkKey).innerText()).toContain(effective);
        expect(await binding(checkKey).innerText()).not.toContain(other);
        await button(j, drift).click();
        await waitVisible(binding(driftKey).getByText('0 2 * * * · Europe/Berlin'));
        await waitVisible(binding(driftKey).getByText('Default', { exact: true }));
        await button(j, check).click();
        await waitVisible(binding(checkKey).getByText('Override'));
      };
      await j.signIn(admin.username, cardPath(tenant, { ...card, version: '1.0.0', binding: checkKey }));
      await shows(first, '1.0.0', before, after);

      // A Card version never changes, so an edit is the next version with one message replaced.
      const second = await declare('2.0.0', after);
      await j.page.reload();
      await shows(first, '1.0.0', before, after);
      await button(j, 'Version 1.0.0').click();
      await button(j, 'v2.0.0').click();
      await expectCard(j, second, '2.0.0');
      await button(j, check).click();
      await shows(second, '2.0.0', after, before);
      await j.page.reload();
      await shows(second, '2.0.0', after, before);

      // The comparison holds the one edited message and nothing of the sibling.
      await j.open(cardPath(tenant, { ...card, version: '2.0.0', tab: 'versions', compare: '1.0.0' }));
      const changes = j.page.locator('pre[aria-label="Spec changes"]');
      await waitVisible(changes.getByText(before));
      const edited = (await changes.innerText()).split('\n').filter((line) => /^[+-] /.test(line));
      expect(edited.map((line) => line.includes(before) || line.includes(after))).toEqual([true, true]);
    });
  },
  CASE_TIMEOUT,
);

test(
  'Registry file previews and downloads',
  async () => {
    const fixture = loadFixture();
    const [api, foreign] = await Promise.all([TenantApi.open(fixture), TenantApi.open(fixture, 1)]);
    const tenant = api.tenant.key;
    const spec = {
      interface: { kind: 'Custom', meta: { framework_version: '0.1.0', loader_module: 'risk', loader_class: 'Risk' } },
      task_type: 'BinaryClassification',
      signature: {
        inputs: [{ name: 'order_total', dtype: 'float32' }],
        outputs: [{ name: 'will_return', dtype: 'bool' }],
      },
    };
    const files = {
      'notes.txt': new TextEncoder().encode('threshold 0.5\n<script>document.title = "ran"</script>\n'),
      'weights.bin': Uint8Array.from({ length: 512 }, (_, index) => (index * 37) % 256),
    };
    const [model, agentName, promptName] = [unique('reg-model'), unique('reg-reader'), unique('reg-hidden')];
    const uid = await api.card('Model', model, spec, '1.0.0', files);
    await api.card('Model', model, spec, '2.0.0');
    const foreignUid = await foreign.card('Model', model, spec, '1.0.0', files);
    await api.prompt(promptName);
    const agent = await api.card('Agent', agentName, {
      prompt: { kind: 'Prompt', name: promptName, version: '1.0.0' },
      execution_route: { kind: 'native' },
    });
    const [admin, ungranted, reader] = await Promise.all([
      api.user('files-admin'),
      api.user('files-ungranted', []),
      api.user('files-reader', [{ role: 'viewer', scope: { card: { family: { kind: 'Agent', name: agentName } } } }]),
    ]);
    const link = { kind: 'Model', name: model, version: '1.0.0' };

    await journey(fixture, async (j) => {
      /** Press Download and return the bytes Chromium saved, after checking the headers it was served. */
      const download = async () => {
        const served = j.context.waitForEvent('response', (response) => /\/cards\/.*(notes\.txt|weights\.bin)/.test(decodeURIComponent(response.url())));
        const saved = j.page.waitForEvent('download');
        await button(j, 'Download').click();
        const [response, file] = await Promise.all([served, saved]);
        expect(response.status()).toBe(200);
        expect(await response.headerValue('x-content-type-options')).toBe('nosniff');
        expect(await response.headerValue('content-disposition')).toMatch(/^attachment/);
        expect(file.url()).toBe(response.url());
        return new Uint8Array(await readFile(await file.path()));
      };

      await j.signIn(admin.username, cardPath(tenant, link));
      await expectCard(j, uid, '1.0.0');
      expect(await attributes(j.page.locator('tr[data-field]'), 'data-field')).toEqual(['order_total', 'will_return']);
      await button(j, 'Files').click();
      await j.page.getByRole('button', { name: /^notes\.txt/ }).click();
      const text = j.page.getByRole('region', { name: 'File notes.txt' });
      await waitVisible(text.locator('pre'));
      const shown = (await text.locator('pre').innerText()).trimEnd();
      expect(shown).toBe(new TextDecoder().decode(files['notes.txt']).trimEnd());
      expect(await j.page.title()).not.toBe('ran');
      expect(await download()).toEqual(files['notes.txt']);

      // A binary file is refused as a preview and still downloads whole.
      const previewed = j.page.waitForResponse((response) => response.url().endsWith('/cards/preview'));
      await j.open(cardPath(tenant, { ...link, tab: 'files', file: 'weights.bin' }));
      const binary = j.page.getByRole('region', { name: 'File weights.bin' });
      await waitVisible(binary.getByText('No preview'));
      const preview = await previewed;
      expect(preview.status()).toBe(200);
      const { content, limitations } = (await preview.json()) as { content: unknown; limitations: string[] };
      expect(content).toBeNull();
      expect(limitations).toEqual([expect.stringContaining('unknown format')]);
      await waitVisible(binary.getByText(limitations.join(' ')));
      expect(await binary.locator('pre, table, img').count()).toBe(0);
      expect(await download()).toEqual(files['weights.bin']);

      // The version without files offers none of the other's.
      await j.open(cardPath(tenant, { ...link, version: '2.0.0', tab: 'files', file: 'notes.txt' }));
      await waitVisible(j.page.getByText('This version stores no files.'));

      // Another workspace's UID is unknown here, and this session cannot ask there.
      await j.open(cardPath(tenant, { kind: 'Model', uid: foreignUid }));
      await waitVisible(j.page.getByText('Model unavailable'));
      const ask = async (workspace: string, action: 'preview' | 'download/init', card_uid: string) => {
        const response = await j.context.request.post(`${fixture.server}/v1/tenants/${workspace}/cards/${action}`, {
          headers: { origin: fixture.server },
          data: { card_uid, relative_path: 'notes.txt', ...(action === 'preview' && { selection: 'auto' }) },
        });
        expect(await response.text()).not.toContain('threshold');
        return response.status();
      };
      expect([await ask(tenant, 'preview', foreignUid), await ask(tenant, 'download/init', foreignUid)]).toEqual([404, 404]);
      expect(await ask(foreign.tenant.key, 'preview', foreignUid)).toBe(401);

      // A reader of the Agent alone sees it, but not the Prompt it links or the Model's files.
      await j.signOut(tenant);
      await j.signIn(reader.username, cardPath(tenant, { kind: 'Agent', name: agentName, version: '1.0.0' }));
      await expectCard(j, agent, '1.0.0');
      await waitVisible(alertWith(j, 'Prompt unavailable'));
      expect(await openedCard(j).innerText()).not.toContain('hello');
      expect([await ask(tenant, 'preview', uid), await ask(tenant, 'download/init', uid)]).toEqual([404, 404]);
      await j.open(cardPath(tenant, { ...link, tab: 'files' }));
      await waitVisible(j.page.getByText('Model unavailable'));

      // A person without any Card permission is refused outright.
      await j.signOut(tenant);
      await j.signIn(ungranted.username, cardPath(tenant, { ...link, tab: 'files' }));
      await waitVisible(j.page.getByRole('alert'));
      expect(await j.page.getByText('notes.txt').count()).toBe(0);
      expect([await ask(tenant, 'preview', uid), await ask(tenant, 'download/init', uid)]).toEqual([403, 403]);
    });
  },
  CASE_TIMEOUT,
);

test(
  'Registry Service charts and scoped Verify',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const [service, other] = [unique('reg-service'), unique('reg-other')];
    const count = (name: string, sql: string) => ({
      name,
      title: name,
      chart: { visualization: { type: 'stat', y: 'n' }, query: { inline: { sql, parameters: [] } } },
    });
    const spans = 'SELECT count(*) AS n FROM bifrost.traces.spans';
    const verifierName = unique('reg-service-check');
    const verifier = await api.verifier(verifierName);
    const uid = await api.card('Service', service, {
      service_type: 'agent',
      charts: [count('all-spans', spans), count('broken', 'SELECT missing AS n FROM bifrost.traces.spans'), count('same-spans', spans)],
      verified_by: [{ verifier: { kind: 'Verifier', name: verifierName, version: '1.0.0' } }],
    });
    const otherUid = await api.card('Service', other, { service_type: 'agent' });
    const at = Date.now() - 10 * 60_000;
    const seed = (index: number) => ({
      traceId: newTraceId(),
      spanId: newTraceId().slice(0, 16),
      name: 'answer',
      startMs: at + index * 1_000,
      durationMs: 40,
    });
    await api.spans(service, [seed(0), seed(1), seed(2)]);
    await api.spans(other, [seed(3)]);
    const ran = await (await api.asService(service, uid)).execute(verifier, uid, false);
    await (await api.asService(other, otherUid)).execute(verifier, otherUid, true);
    for (const subject of [uid, otherUid]) {
      await expect.poll(async () => (await api.newestExecutions(subject)).length, { timeout: 30_000, interval: 250 }).toBe(1);
    }
    await expect
      .poll(async () => Number((await api.rows(`${spans} WHERE service_name = '${service}'`))[0]?.[0]), { timeout: 30_000, interval: 250 })
      .toBe(3);
    const admin = await api.user('charts-admin');
    const link = { kind: 'Service', name: service, version: '1.0.0' };

    await journey(fixture, async (j) => {
      const panel = (id: string) => j.page.locator(`[data-panel="${id}"]`);
      const runs = () => j.requests('POST', '/analytics/dashboards/execute').length;
      const cardReads = () => j.requests('GET', '/cards/by-ref').length + j.requests('GET', `/cards/by-uid/Service/${uid}`).length;

      await j.signIn(admin.username, cardPath(tenant, link));
      await expectCard(j, uid, '1.0.0');
      expect(runs()).toBe(0);
      await j.page.getByRole('region', { name: 'Uses' }).getByRole('link', { name: verifierName }).click();
      await expectCard(j, verifier, '1.0.0');
      await j.page.goBack();
      await expectCard(j, uid, '1.0.0');

      // Back restores the list a binding was opened in, and then the list without it.
      const bindingKey = `${verifierName}@1.0.0`;
      const opened = openedCard(j).getByRole('region', { name: `Binding ${bindingKey}` });
      const noComponents = openedCard(j).getByText('This version declares no components.');
      await openedCard(j).getByRole('button', { name: /^Verification/ }).click();
      await button(j, verifierName).click();
      await waitVisible(opened);
      await openedCard(j).getByRole('button', { name: /^Components/ }).click();
      await waitVisible(noComponents);
      expect(j.param('binding')).toBeNull();
      await j.page.goBack();
      await waitVisible(opened);
      expect(j.param('binding')).toBe(bindingKey);
      await j.page.goBack();
      await expect.poll(() => opened.count()).toBe(0);
      expect(await attributes(bindingRows(j), 'data-binding')).toEqual([bindingKey]);
      await j.page.goBack();
      await waitVisible(noComponents);
      const before = cardReads();
      const answered = j.page.waitForResponse((response) => response.url().endsWith('/analytics/dashboards/execute'));
      await button(j, 'Charts').click();
      await waitVisible(panel('verification'));
      expect(await attributes(j.page.locator('[data-panel]'), 'data-panel')).toEqual([
        'all-spans',
        'broken',
        'same-spans',
        'operations',
        'errors',
        'duration',
        'verification',
      ]);
      // One chart fails alone; every other chart holds this Service's rows and no other's.
      for (const id of ['all-spans', 'same-spans']) await waitVisible(panel(id).getByText('3', { exact: true }));
      expect(await panel('broken').getByRole('alert').count()).toBe(1);
      for (const id of ['operations', 'errors', 'duration', 'verification']) {
        expect(await panel(id).getByRole('alert').count(), id).toBe(0);
        await waitVisible(panel(id).locator('[role="img"], canvas, svg'));
      }
      expect([runs(), cardReads()]).toEqual([1, before]);

      // A chart hands Query the SQL and binds that ran; nothing runs until asked, and then it runs as is.
      const { family } = (await (await answered).json()) as {
        family: { panels: Array<{ id: string; executed: { sql: string; params: unknown[] } }> };
      };
      const ranChart = family.panels.find(({ id }) => id === 'operations')?.executed;
      expect(ranChart?.params).toHaveLength(3);
      await panel('operations').getByRole('link', { name: /^Open in Query/ }).click();
      await waitVisible(button(j, 'Run query'));
      expect(j.param('sql')).toBe(ranChart?.sql);
      // The router writes this JSON text as a JSON string.
      expect(JSON.parse(JSON.parse(j.param('params') ?? 'null') as string)).toEqual(ranChart?.params);
      await j.recorder.waitForSettled();
      expect(j.requests('POST', '/analytics/execute')).toEqual([]);
      const rerun = j.page.waitForResponse((response) => response.url().endsWith('/analytics/execute'));
      await button(j, 'Run query').click();
      expect(await (await rerun).json()).toMatchObject({ outcome: { state: 'populated' } });
      await j.page.goBack();
      await waitVisible(panel('operations'));

      // The Service's own results, over the range on screen.
      await j.page.getByRole('link', { name: 'View verification' }).click();
      await expectVerifyIds(j, [ran]);
      expect(j.param('service')).toBe(JSON.stringify([service]));
      await j.page.goBack();
      await waitVisible(panel('operations'));

      // Once the family saves a dashboard, it replaces the starters.
      await api.asset(`${service} board`, {
        kind: 'dashboard',
        spec: {
          default_range: { last: '1h' },
          panels: [
            {
              id: 'saved-spans',
              title: 'Saved spans',
              layout: { x: 0, y: 0, w: 12, h: 4 },
              chart: { inline: count('saved', spans).chart },
            },
          ],
        },
      }, { service_family: { name: service } });
      await j.page.reload();
      await waitVisible(panel('saved-spans').getByText('3', { exact: true }));
      expect(await panel('operations').count()).toBe(0);
      await waitVisible(j.page.getByRole('link', { name: 'Open revision 1' }));

      // Overview reaches the same results without a chart read.
      await j.open(cardPath(tenant, link));
      await expectCard(j, uid, '1.0.0');
      await j.page.getByRole('link', { name: 'View verification' }).click();
      await expectVerifyIds(j, [ran]);
    });
  },
  CASE_TIMEOUT,
);

/* ── Gateway ───────────────────────────────────────────────────────────── */

const gatewayPath = (tenant: string, search: Readonly<Record<string, unknown>>) => consolePath(tenant, '/settings/gateway', search);
const usageSummary = '/admin/gateway/usage/summary';
const usageModels = '/admin/gateway/usage/models';
/** Every request from now on whose URL contains `part`, in order. */
function urlsWith(j: Journey, part: string): string[] {
  const urls: string[] = [];
  j.page.on('request', (request) => {
    if (request.url().includes(part)) urls.push(request.url());
  });
  return urls;
}

/** The JSON of every answer from now on to a request whose URL contains `part`, in order. */
function answersTo<T>(j: Journey, part: string): T[] {
  const answers: T[] = [];
  j.page.on('response', async (response) => {
    if (response.url().includes(part) && response.ok()) answers.push((await response.json()) as T);
  });
  return answers;
}

type ChoicePage = { readonly choices: ReadonlyArray<{ principal_id: string; kind: string; label: string }>; readonly next: string | null };

/** A new Service account holding `roles`, with its first API key. */
async function serviceAccount(api: TenantApi, name: string, roles: readonly string[] = []) {
  const created = await api.ok('POST', '/principals', { name, assignments: roles.map((role) => ({ role, scope: 'all' })) });
  return { id: String(created.principal_id), key: String(created.credential) };
}

test(
  'Gateway overview frozen window and independent sections',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const provider = await startProvider();
    try {
      const deployment = unique('usage');
      await provider.deploy(api, deployment);
      const models = Array.from({ length: 50 }, (_, index) => `m${String(index).padStart(2, '0')}`);
      await api.ok('POST', '/admin/gateway/model-prices', {
        model: { deployment, model: 'm00' },
        currency: 'USD',
        effective_at: '2020-01-01T00:00:00Z',
        rates: [
          { dimension: 'input_tokens', unit: '1m_tokens', price: '1000000' },
          { dimension: 'output_tokens', unit: '1m_tokens', price: '2000000' },
        ],
      });
      // 50 answered models, one of them priced, and a failed one that sorts after the first page of 50.
      await each(models, 10, async (model) => expect((await callModel(api, `${deployment}/${model}`)).status).toBe(200));
      expect((await callModel(api, `${deployment}/z-down`)).status).toBeGreaterThanOrEqual(500);
      await callsRecorded(api, deployment, 51);
      const admin = await api.user('gateway-overview');

      await journey(fixture, async (j) => {
        type Read = { from: string; to: string; section?: string; deployment?: string; cursor?: string };
        const summaries = j.bodies<Read>(usageSummary);
        const pages = j.bodies<Read>(usageModels);
        const pageAnswers = answersTo<{ next: string | null }>(j, usageModels);
        const views = urlsWith(j, '/admin/gateway/views/');
        const model = (name: string) => j.page.locator(`tr[data-model="${deployment}/${name}"]`);
        const total = (label: string) => j.page.getByRole('region', { name: 'Totals' }).locator('div', { has: j.page.getByText(label, { exact: true }) }).locator('dd');

        const costs = await holdRequest(j.page, requestTo('POST', usageSummary, '"costs"'));
        const table = await holdRequest(j.page, requestTo('POST', usageModels));
        const latency = await intercept(j.page, requestTo('POST', usageSummary, '"latency"'), answerProblem(403, 'WYRD_VALA_403_QUERY_FORBIDDEN'), 1);
        await j.signIn(admin.username, gatewayPath(tenant, { tab: 'overview', deployment }));
        await Promise.all([costs.arrived, table.arrived]);

        // Two reads are still held and one is refused; everything else is already drawn.
        await expect.poll(() => total('Requests').textContent()).toBe('51');
        expect(await total('Unpriced calls').textContent()).toBe('49');
        expect(await total('Failed').textContent()).toBe('1.96%1 call');
        await waitVisible(plot(j, 'Successful calls'));
        await waitVisible(plot(j, 'Failures and refusals'));
        await waitVisible(alertWith(j, 'Latency unavailable for this window'));
        expect(latency.hits()).toBe(1);
        await waitVisible(j.page.getByLabel('Loading Known cost'));
        await waitVisible(j.page.getByText('Loading deployment models…'));

        // The model table settles while the cost total is still held.
        table.release();
        await waitVisible(model('m00'));
        expect(await model('m49').count()).toBe(1);
        expect(await model('z-down').count()).toBe(0);
        expect(await model('m00').innerText()).toContain('$19.00');
        expect(await model('m01').innerText()).toContain('Unknown');
        expect(await j.page.getByLabel('Loading Known cost').count()).toBe(1);
        costs.release();
        await expect.poll(() => total('Known cost · USD').textContent()).toBe('$19.00');

        // The refused section recovers alone, over the same bounds.
        await alertWith(j, 'Latency unavailable').getByRole('button', { name: 'Retry' }).click();
        await waitVisible(plot(j, 'Latency'));
        expect(summaries.map(({ section }) => section).toSorted()).toEqual(['costs', 'counts', 'latency', 'latency', 'outcomes']);
        const [{ from, to }] = pages;
        for (const read of [...summaries, ...pages]) expect(read).toMatchObject({ from, to, deployment });
        expect([j.param('from'), j.param('to')]).toEqual([from, to]);
        expect(views).toHaveLength(1);

        // The next page of models reads that page alone; Back reads nothing.
        const next = button(j, 'Next models');
        await next.click();
        await waitVisible(model('z-down'));
        expect(await model('m00').count()).toBe(0);
        await j.recorder.waitForSettled();
        expect([summaries.length, pages.length, views.length]).toEqual([5, 2, 1]);
        expect(pages[1]).toMatchObject({ from, to, deployment, cursor: pageAnswers[0].next });
        expect(pages[1].cursor).toBeTruthy();
        await j.page.goBack();
        await waitVisible(model('m00'));
        expect(await model('z-down').count()).toBe(0);
        await j.recorder.waitForSettled();
        expect([summaries.length, pages.length, views.length]).toEqual([5, 2, 1]);

        // A page that answers after the window changed belongs to the window left behind.
        await j.open(gatewayPath(tenant, { tab: 'overview', deployment, from, to }));
        await waitVisible(model('m00'));
        const late = await holdResponse(j.page, requestTo('POST', usageModels, '"cursor"'));
        await next.click();
        expect((await late.fetched).status).toBe(200);
        await button(j, '24h').click();
        await expect.poll(() => j.param('cursor')).toBeNull();
        await waitVisible(model('m00'));
        late.release();
        await late.outcome;
        await j.recorder.waitForSettled();
        expect(await model('m00').count()).toBe(1);
        expect(await model('z-down').count()).toBe(0);
        expect(Date.parse(j.param('to') ?? '') - Date.parse(j.param('from') ?? '')).toBe(24 * 3_600_000);
      });
    } finally {
      await provider.close();
    }
  },
  CASE_TIMEOUT,
);

test(
  'Gateway controls independent drafts and principal budgets',
  async () => {
    const fixture = loadFixture();
    // The other workspace, whose policies no other case reads.
    const api = await TenantApi.open(fixture, 1);
    const tenant = api.tenant.key;
    const provider = await startProvider();
    try {
      const deployment = unique('budget');
      const target = `${deployment}/m`;
      await provider.deploy(api, deployment, ['m', 'spare']);
      await api.ok('POST', '/admin/gateway/model-prices', {
        model: { deployment, model: 'm' },
        currency: 'USD',
        effective_at: '2020-01-01T00:00:00Z',
        rates: [
          { dimension: 'input_tokens', unit: '1m_tokens', price: '1000000' },
          { dimension: 'output_tokens', unit: '1m_tokens', price: '0' },
        ],
      });
      const all = (amount: string, on_exhaustion?: string) => ({
        subject: 'tenant',
        target: 'all',
        period: 'calendar_month_utc',
        amount,
        currency: 'USD',
        ...(on_exhaustion && { on_exhaustion }),
      });
      await api.ok('PATCH', '/admin/gateway/governance-policy', { limits: [], budgets: [all('10')], unknown_cost: 'allow_unpriced' });
      await api.ok('PUT', '/admin/gateway/fallback-policy', { rules: [] });
      // The first call spends $11 of $10: a budget that only reports never refuses the second.
      for (let call = 0; call < 2; call += 1) expect((await callModel(api, target)).status).toBe(200);
      const controls = () => api.ok('GET', '/admin/gateway/views/controls');
      await expect.poll(async () => ((await controls()).quotas as Array<{ consumed: string }>)[0]?.consumed, { timeout: 15_000 }).toBe('22');
      await each(Array.from({ length: 101 }, (_, index) => index), 8, () => api.user('gateway-viewer', [{ role: 'viewer', scope: 'all' }]));
      const admin = await api.user('gateway-controls');
      const caller = `${tenant}-admin`;
      // Budgeted below, and holding no Role that may call a model.
      const outsiderName = unique('gateway-outsider');
      const outsider = await serviceAccount(api, outsiderName);
      // A server shows no refresh time before it has loaded what others spent.
      const quotas = async () => (await controls()).quotas as Array<{ scope: { budget?: { subject: unknown } }; consumed: string; refreshed_at: string | null }>;
      await expect.poll(async () => (await quotas()).every(({ refreshed_at }) => refreshed_at), { timeout: 20_000 }).toBe(true);

      await journey(fixture, async (j) => {
        const patches = j.bodies('/admin/gateway/governance-policy');
        const fallbacks = j.bodies('/admin/gateway/fallback-policy');
        const reads = urlsWith(j, '/v1/tenants/');
        const people = answersTo<ChoicePage>(j, '/principals/choices');
        const views = answersTo<{ quotas: Array<{ refreshed_at: string }> }>(j, '/admin/gateway/views/controls');
        const section = (name: string) => j.page.getByRole('region', { name, exact: true });
        const openSection = (name: string) => section(name).getByRole('button', { name: new RegExp(`^${name}`) }).click();
        const dialog = j.page.getByRole('dialog', { name: /budget$/ });
        const within = (name: string) => dialog.getByRole('button', { name, exact: true });

        await j.signIn(admin.username, gatewayPath(tenant, { tab: 'controls' }));
        const workspace = j.page.getByRole('row', { name: /Whole workspace/ });
        await waitVisible(workspace);
        expect(await workspace.innerText()).toMatch(/\$10\.00[\s\S]*\$22\.00[\s\S]*220%[\s\S]*Report only[\s\S]*Exhausted · still allowing calls/);
        await j.recorder.waitForSettled();
        const oldest = views[0].quotas.map(({ refreshed_at }) => refreshed_at).toSorted()[0];
        expect(await section('Budgets').innerText()).toContain(`Refreshed at ${new Date(oldest).toISOString().slice(11, 16)} UTC`);

        // Another page of people reads that page alone and offers exactly its Users with those before.
        reads.length = 0;
        await button(j, 'Add budget').click();
        expect(await dialog.getByRole('radio', { name: /Report only/ }).isChecked()).toBe(true);
        await within('User').click();
        await within('More people and service accounts').click();
        await expect.poll(() => people.length).toBe(2);
        await j.recorder.waitForSettled();
        expect(reads).toHaveLength(1);
        expect(new URL(reads[0]).searchParams.get('after')).toBe(people[0].next);
        expect(people[0].next).toBeTruthy();
        const users = people.flatMap(({ choices }) => choices).filter(({ kind }) => kind === 'user');
        const appended = people[1].choices.findLast(({ kind }) => kind === 'user')!;
        await dialog.getByRole('button', { name: /^User / }).click();
        expect((await j.page.getByRole('option').allInnerTexts()).toSorted()).toEqual(users.map(({ label }) => label).toSorted());
        await j.page.getByRole('option', { name: appended.label, exact: true }).click();
        await dialog.getByLabel('Amount · USD').fill('0');
        await within('Apply to draft').click();
        await waitVisible(dialog.getByText('Enter an amount above zero, such as 500 or 0.25.'));
        await dialog.getByLabel('Amount · USD').fill('3');
        await within('Apply to draft').click();
        await expect.poll(() => dialog.count()).toBe(0);

        await button(j, 'Add budget').click();
        await within('Role').click();
        await dialog.getByRole('button', { name: /^Role / }).click();
        await j.page.getByRole('option', { name: 'viewer', exact: true }).click();
        await dialog.getByLabel('Amount · USD').fill('4');
        await dialog.getByRole('radio', { name: /Reject/ }).check();
        await waitVisible(dialog.getByText('Other eligible fallbacks can still run.'));
        await within('Apply to draft').click();
        await expect.poll(() => dialog.count()).toBe(0);

        const addServiceBudget = async (name: string, amount: string) => {
          await button(j, 'Add budget').click();
          await within('Service account').click();
          await dialog.getByRole('button', { name: /^Service account / }).click();
          // Users are never offered as service accounts.
          expect(await j.page.getByRole('option', { name: appended.label }).count()).toBe(0);
          await j.page.getByRole('option', { name, exact: true }).click();
          await within('Deployment').click();
          await dialog.getByRole('button', { name: /^Deployment / }).click();
          await j.page.getByRole('option', { name: deployment, exact: true }).click();
          await dialog.getByLabel('Amount · USD').fill(amount);
          await within('Apply to draft').click();
          await expect.poll(() => dialog.count()).toBe(0);
        };
        await addServiceBudget(caller, '5');
        await addServiceBudget(outsiderName, '6');
        const budget = j.page.getByRole('row', { name: new RegExp(caller) });
        expect(await budget.innerText()).toContain('Shown after saving');

        // The same identity, target and period cannot be budgeted twice.
        await button(j, 'Add budget').click();
        await dialog.getByLabel('Amount · USD').fill('7');
        await within('Apply to draft').click();
        await waitVisible(alertWith(j, 'A budget already covers this identity, target and period.'));
        await within('Cancel').click();

        // A fallback draft is checked where it is wrong, and survives the budget save beside it.
        await openSection('Fallback');
        await button(j, 'Add rule').click();
        await j.page.getByLabel('Requested model').fill(target);
        await j.page.getByLabel('Candidate 1', { exact: true }).fill(target);
        await button(j, 'Save fallback').click();
        await waitVisible(alertWith(j, 'A model cannot fall back to itself.'));
        await j.page.getByLabel('Candidate 1', { exact: true }).fill(`${deployment}/spare`);
        await button(j, 'Add candidate').click();
        await j.page.getByLabel('Candidate 2', { exact: true }).fill('elsewhere/m');
        await button(j, 'Move candidate 2 up').click();
        await j.page.getByRole('link', { name: 'Pricing', exact: true }).click();
        await waitVisible(j.page.getByRole('heading', { name: 'Model prices' }));
        await j.page.getByRole('link', { name: 'Controls', exact: true }).click();
        await waitVisible(section('Fallback').getByText('Unsaved', { exact: true }));

        // A refused save keeps its draft; the retry sends budgets alone.
        await intercept(j.page, requestTo('PATCH', '/admin/gateway/governance-policy'), answerProblem(403, 'WYRD_PERMISSION_403_DENIED_RBAC', 'Not permitted'), 1);
        await button(j, 'Save budgets').click();
        await waitVisible(alertWith(j, 'Nothing was changed'));
        expect(await budget.count()).toBe(1);
        expect(((await controls()).budgets as unknown[]).length).toBe(1);
        await button(j, 'Save budgets').click();
        await expect.poll(async () => ((await controls()).budgets as unknown[]).length).toBe(5);
        await waitVisible(section('Budgets').getByText('Saved', { exact: true }));
        expect(patches).toHaveLength(2);
        const callerId = people.flatMap(({ choices }) => choices).find(({ label }) => label === caller)!.principal_id;
        const held = (subject: unknown, amount: string, change = {}) => ({ ...all(amount, 'allow_and_report'), subject, ...change });
        const inDeployment = { target: { deployment: { deployment } } };
        const saved = [
          all('10', 'allow_and_report'),
          held({ principal: { principal_id: appended.principal_id } }, '3'),
          held({ role: { role_name: 'viewer' } }, '4', { on_exhaustion: 'reject' }),
          held({ principal: { principal_id: callerId } }, '5', inDeployment),
          held({ principal: { principal_id: outsider.id } }, '6', inDeployment),
        ];
        expect(patches[1]).toEqual({ unknown_cost: 'allow_unpriced', budgets: saved });
        expect((await controls()).budgets).toEqual(expect.arrayContaining(saved));
        // A budget never gives anyone access to a model.
        expect(await callModel(api, target, outsider.key)).toMatchObject({ status: 403 });
        expect(fallbacks).toEqual([]);
        await waitVisible(section('Fallback').getByText('Unsaved', { exact: true }));
        await openSection('Fallback');
        await button(j, 'Save fallback').click();
        await expect.poll(async () => (await controls()).fallback).toEqual({
          rules: [
            {
              scope: { model: { model: { deployment, model: 'm' } } },
              candidates: [
                { deployment: 'elsewhere', model: 'm' },
                { deployment, model: 'spare' },
              ],
            },
          ],
        });
        await expect.poll(() => section('Fallback').getByText('Unsaved', { exact: true }).count()).toBe(0);
        expect(patches).toHaveLength(2);
        await api.ok('PUT', '/admin/gateway/fallback-policy', { rules: [] });

        // Overspending the reporting budget refuses nothing until it is switched to Reject.
        const spent = async () => (await quotas()).find(({ scope }) => JSON.stringify(scope.budget?.subject).includes(callerId));
        await expect
          .poll(async () => (await callModel(api, target)).status === 200 && Number((await spent())?.consumed) > 5, { timeout: 20_000, interval: 500 })
          .toBe(true);
        await j.open(gatewayPath(tenant, { tab: 'controls' }));
        await waitVisible(budget);
        expect(await budget.innerText()).toContain('Exhausted · still allowing calls');
        await budget.getByRole('button', { name: /^Edit/ }).click();
        await dialog.getByRole('radio', { name: /Reject/ }).check();
        await within('Apply to draft').click();
        await button(j, 'Save budgets').click();
        await waitVisible(section('Budgets').getByText('Saved', { exact: true }));
        const answers: Array<{ status: number; code?: string }> = [];
        await expect
          .poll(async () => answers.push(await callModel(api, target)) && answers.at(-1), { timeout: 20_000, interval: 250 })
          .toMatchObject({ status: 429, code: 'WYRD_GATEWAY_429_BUDGET_EXCEEDED' });
        await j.open(gatewayPath(tenant, { tab: 'controls' }));
        await waitVisible(budget);
        expect(await budget.innerText()).toContain('Exhausted · refusing calls');
        expect(await workspace.innerText()).toContain('Exhausted · still allowing calls');
        // A phone still reaches every budget's editor without scrolling sideways.
        await j.page.setViewportSize({ width: 390, height: 844 });
        const edit = await budget.getByRole('button', { name: /^Edit/ }).boundingBox();
        expect(edit!.x + edit!.width).toBeLessThanOrEqual(390);
      });
    } finally {
      await api.ok('PATCH', '/admin/gateway/governance-policy', { limits: [], budgets: [] });
      await provider.close();
    }
  },
  CASE_TIMEOUT,
);

test(
  'Gateway controls two waves, exact amounts and newer edits',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture, 1);
    const tenant = api.tenant.key;
    const numbers = (count: number) => Array.from({ length: count }, (_, index) => index);
    const fill = unique('fill');
    // Choices page by age: these fill the first page, and the stored policies name only later accounts.
    await each(numbers(100), 8, (index) => serviceAccount(api, `${fill}-first-${index}`));
    const limited: string[] = [];
    await each(numbers(101), 8, async (index) => {
      limited.push((await serviceAccount(api, `${fill}-later-${index}`)).id);
    });
    // The newest of all, so a batch cut at 100 names would lose this User.
    const person = await api.user('gateway-person', [{ role: 'viewer', scope: 'all' }]);
    const admin = await api.user('gateway-waves');
    const first = (await api.ok('GET', '/principals/choices?limit=100')) as unknown as ChoicePage;
    expect(first.choices.filter(({ principal_id }) => [person.principalId, ...limited].includes(principal_id))).toEqual([]);
    const small = {
      subject: { principal: { principal_id: person.principalId } },
      target: 'all',
      period: 'calendar_month_utc',
      amount: '0.000001',
      currency: 'USD',
      on_exhaustion: 'allow_and_report',
    };
    try {
      await api.ok('PATCH', '/admin/gateway/governance-policy', {
        limits: limited.map((principal_id) => ({ subject: { principal: { principal_id } }, target: 'all', requests_per_minute: 1000 })),
        budgets: [small],
        unknown_cost: 'allow_unpriced',
      });
      const stored = () => api.ok('GET', '/admin/gateway/views/controls');

      await journey(fixture, async (j) => {
        const isNames = (url: string) => new URL(url).searchParams.has('ids');
        const reads: string[] = [];
        const answered: string[] = [];
        const kind = (url: string) =>
          isNames(url) ? 'names' : /(views\/controls|principals\/choices|usage\/summary)$/.exec(new URL(url).pathname)?.[1];
        j.page.on('request', (request) => kind(request.url()) && reads.push(kind(request.url())!));
        j.page.on('requestfinished', (request) => kind(request.url()) && answered.push(kind(request.url())!));
        const configuration = await holdRequest(j.page, requestTo('GET', '/admin/gateway/views/controls'));
        const names = await holdRequest(j.page, (request) => isNames(request.url()));
        const namesUrl = urlsWith(j, 'ids=');
        const patches = j.bodies('/admin/gateway/governance-policy');

        // The independent reads finish while configuration is still held; only names wait for it.
        await j.signIn(admin.username, gatewayPath(tenant, { tab: 'controls' }));
        await configuration.arrived;
        await expect.poll(() => answered.toSorted()).toEqual(['principals/choices', 'usage/summary']);
        expect(reads.toSorted()).toEqual(['principals/choices', 'usage/summary', 'views/controls']);
        configuration.release();
        await names.arrived;
        const params = new URL(namesUrl[0]).searchParams;
        expect(params.get('limit')).toBe('200');
        expect(params.get('ids')!.split(',')).toHaveLength(102);

        // Until the principal is known the editor calls it neither a User nor a Service account.
        const dialog = j.page.getByRole('dialog', { name: 'Edit budget' });
        const applies = dialog.getByRole('group', { name: 'Budget applies to' });
        const budget = j.page.locator(`[data-budget="principal:${person.principalId}"]`);
        await waitVisible(budget);
        expect(await budget.innerText()).toContain('$0.000001');
        await budget.getByRole('button', { name: /^Edit/ }).click();
        await waitVisible(dialog.getByText('Identifying the current principal…'));
        expect(await applies.getByRole('button', { pressed: true }).count()).toBe(0);
        names.release();
        await expect.poll(() => applies.getByRole('button', { pressed: true }).allInnerTexts()).toEqual(['User']);
        await waitVisible(dialog.getByRole('button', { name: new RegExp(person.username) }));
        expect(await budget.innerText()).toContain(person.username);
        await j.recorder.waitForSettled();
        expect(reads.toSorted()).toEqual(['names', 'principals/choices', 'usage/summary', 'views/controls']);

        // The untouched amount and identity are saved as they were stored.
        expect(await dialog.getByLabel('Amount · USD').inputValue()).toBe('0.000001');
        await dialog.getByRole('radio', { name: /Reject/ }).check();
        await dialog.getByRole('button', { name: 'Apply to draft' }).click();
        const reply = await holdResponse(j.page, requestTo('PATCH', '/admin/gateway/governance-policy'));
        await button(j, 'Save budgets').click();
        expect((await reply.fetched).status).toBeLessThan(300);
        const rejecting = { ...small, on_exhaustion: 'reject' };
        expect(patches).toEqual([{ unknown_cost: 'allow_unpriced', budgets: [rejecting] }]);

        // An edit made before that reply arrives is newer than what was stored, so it stays.
        const refuse = j.page.getByRole('radio', { name: 'Refuse unpriced calls' });
        await refuse.check();
        reply.release();
        expect(await reply.outcome).toBe('received');
        await waitVisible(j.page.getByText('Unsaved changes'));
        await j.recorder.waitForSettled();
        expect(await refuse.isChecked()).toBe(true);
        expect(await stored()).toMatchObject({ unknown_cost: 'allow_unpriced', budgets: [rejecting] });
        await button(j, 'Save budgets').click();
        await waitVisible(j.page.getByRole('region', { name: 'Budgets', exact: true }).getByText('Saved', { exact: true }));
        expect(await stored()).toMatchObject({ unknown_cost: 'reject', budgets: [rejecting] });

        // A save not yet sent stays under way across sections and pages: nothing else is sent before it.
        const section = (name: string) => j.page.getByRole('region', { name, exact: true });
        const save = button(j, 'Save budgets');
        const link = (name: string) => j.page.getByRole('link', { name, exact: true }).first().click();
        const allow = j.page.getByRole('radio', { name: /^Allow unless/ });
        const older = await holdRequest(j.page, requestTo('PATCH', '/admin/gateway/governance-policy'));
        await allow.check();
        await save.click();
        await older.arrived;
        await section('Limits').getByRole('button', { name: /^Limits/ }).click();
        await expect.poll(() => save.count()).toBe(0);
        await link('Deployments');
        await expect.poll(() => section('Budgets').count()).toBe(0);
        await link('Controls');
        await waitVisible(save);
        await refuse.check();
        await waitVisible(section('Budgets').getByText('Saving…', { exact: true }));
        expect(await save.isDisabled()).toBe(true);
        const sent = patches.length;
        older.release();
        await waitVisible(j.page.getByText('Unsaved changes'));
        expect(await refuse.isChecked()).toBe(true);
        expect(await stored()).toMatchObject({ unknown_cost: 'allow_unpriced' });
        await save.click();
        await waitVisible(section('Budgets').getByText('Saved', { exact: true }));
        expect(await stored()).toMatchObject({ unknown_cost: 'reject' });
        expect(patches).toHaveLength(sent + 1);

        // Leaving Gateway drops the drafts, but a save made after returning still waits for the older one.
        const oldest = await holdRequest(j.page, requestTo('PATCH', '/admin/gateway/governance-policy'));
        await allow.check();
        await save.click();
        await oldest.arrived;
        await link('Registry');
        await expect.poll(() => save.count()).toBe(0);
        await link('Gateway');
        await link('Controls');
        await budget.getByRole('button', { name: /^Edit/ }).click();
        await dialog.getByLabel('Amount · USD').fill('2');
        await dialog.getByRole('button', { name: 'Apply to draft' }).click();
        await save.click();
        await waitVisible(section('Budgets').getByText('Saving…', { exact: true }));
        await j.page.waitForTimeout(500);
        expect(patches).toHaveLength(sent + 2);
        oldest.release();
        await waitVisible(section('Budgets').getByText('Saved', { exact: true }));
        expect(await stored()).toMatchObject({ unknown_cost: 'reject', budgets: [{ ...rejecting, amount: '2' }] });
        expect(patches).toHaveLength(sent + 3);

        // Every stored limit has its account's name.
        await j.page.getByRole('button', { name: /^Limits/ }).click();
        await expect.poll(() => j.page.getByRole('row', { name: new RegExp(`^${fill}-later-`) }).count()).toBe(101);
      });
    } finally {
      await api.ok('PATCH', '/admin/gateway/governance-policy', { limits: [], budgets: [], unknown_cost: 'allow_unpriced' });
    }
  },
  CASE_TIMEOUT,
);

test(
  'Gateway capture records exactly the chosen content of later calls',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture, 1);
    const tenant = api.tenant.key;
    const provider = await startProvider();
    const store = (mode: string) => api.ok('PUT', '/admin/gateway/capture-policy', { mode, payload_fields: [] });
    try {
      const deployment = unique('capture');
      const prompt = unique('prompt');
      const secret = unique('sk');
      await provider.deploy(api, deployment, ['m']);
      const call = async () => {
        const extra = { messages: [{ role: 'user', content: prompt }], metadata: { api_key: secret } };
        expect((await callModel(api, `${deployment}/m`, undefined, extra)).status).toBe(200);
      };
      await store('disabled');
      const admin = await api.user('gateway-capture');

      await journey(fixture, async (j) => {
        const writes = j.bodies('/admin/gateway/capture-policy');
        const section = j.page.getByRole('region', { name: 'Capture', exact: true });
        const request = section.getByRole('checkbox', { name: 'Include request content' });
        const response = section.getByRole('checkbox', { name: 'Include response content' });
        const save = async () => {
          await button(j, 'Save capture').click();
          await waitVisible(section.getByText('Saved', { exact: true }));
        };
        await j.signIn(admin.username, gatewayPath(tenant, { tab: 'controls', section: 'capture' }));
        await waitVisible(request);
        // Disabled reads as metadata only, and an undone choice is nothing to save.
        await waitVisible(section.getByRole('button', { name: /^Capture.*Metadata only/ }));
        await request.check();
        await waitVisible(section.getByText('Unsaved', { exact: true }));
        await request.uncheck();
        expect(await button(j, 'Save capture').isDisabled()).toBe(true);

        // An unsaved choice records nothing.
        await request.check();
        await call();
        await save();
        await call();
        await response.check();
        await button(j, 'Discard').click();
        expect([await request.isChecked(), await response.isChecked()]).toEqual([true, false]);
        await request.uncheck();
        await response.check();
        await save();
        await call();
        await response.uncheck();
        await save();
        await call();
        expect(writes).toEqual([
          { mode: 'payload', payload_fields: ['request'] },
          { mode: 'payload', payload_fields: ['response'] },
          { mode: 'metadata', payload_fields: [] },
        ]);
        await j.open(gatewayPath(tenant, { tab: 'controls', section: 'capture' }));
        await waitVisible(section.getByRole('button', { name: /^Capture.*Metadata only/ }));
      });

      await callsRecorded(api, deployment, 4);
      const calls = `FROM bifrost.gateway.calls WHERE requested_deployment = '${deployment}'`;
      const content = `SELECT request_payload, response_payload ${calls} ORDER BY started_at`;
      const rows = await api.rows(content);
      expect(rows.map((row) => row.map((value) => value !== null))).toEqual([
        [false, false],
        [true, false],
        [false, true],
        [false, false],
      ]);
      const [asked, answered] = [JSON.stringify(rows[1][0]), JSON.stringify(rows[2][1])];
      expect(asked).toContain(prompt);
      expect(asked).toContain('[REDACTED]');
      expect(asked).not.toContain(secret);
      expect(answered).toContain('chatcmpl-1');

      // Reading calls does not grant their content, and a platform operator reads neither.
      const viewer = await serviceAccount(api, unique('capture-viewer'), ['viewer']);
      const reader = api.withToken(await exchangeApiKey(fixture.server, viewer.key));
      const read = (as: TenantApi, sql: string) =>
        as.call('POST', '/analytics/execute', { target: { definition: { kind: 'query', spec: { sql } } } });
      expect(await reader.rows(`SELECT outcome ${calls}`)).toHaveLength(4);
      const refused = await read(reader, content);
      expect(JSON.stringify(refused.json)).toContain('WYRD_VALA_403');
      expect(JSON.stringify(refused.json)).not.toContain(prompt);
      const operator = api.withToken(fixture.platformToken);
      for (const sql of [content, `SELECT outcome ${calls}`]) expect([401, 403]).toContain((await read(operator, sql)).status);
      expect([401, 403]).toContain((await operator.call('GET', '/admin/gateway/capture-policy')).status);
    } finally {
      await store('metadata');
      await provider.close();
    }
  },
  CASE_TIMEOUT,
);

test(
  'Gateway pages at every width and theme',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture, 1);
    const tenant = api.tenant.key;
    const provider = await startProvider();
    try {
      const deployment = unique('visual');
      const address = `${deployment}/m`;
      // A name with nowhere to break must not widen the narrow list.
      await provider.deploy(api, unique('visualinternalevaluationprovider'));
      await provider.deploy(api, deployment, ['m', 'spare', 'z-down']);
      await api.ok('POST', '/admin/gateway/model-prices', {
        model: { deployment, model: 'm' },
        currency: 'USD',
        effective_at: '2020-01-01T00:00:00Z',
        rates: [
          { dimension: 'input_tokens', unit: '1m_tokens', price: '1000000' },
          { dimension: 'output_tokens', unit: '1m_tokens', price: '2000000' },
        ],
      });
      await api.ok('PATCH', '/admin/gateway/governance-policy', {
        limits: [],
        budgets: [
          { subject: 'tenant', target: 'all', period: 'calendar_month_utc', amount: '5000', currency: 'USD' },
          { subject: { role: { role_name: 'viewer' } }, target: { deployment: { deployment } }, period: 'calendar_day_utc', amount: '25', currency: 'USD', on_exhaustion: 'reject' },
        ],
      });
      for (const model of ['m', 'spare', 'z-down']) await callModel(api, `${deployment}/${model}`);
      await callsRecorded(api, deployment, 3);
      const admin = await api.user('gateway-visual');

      await journey(fixture, async (j) => {
        // The model table alone may scroll sideways, inside its own box.
        const capture = (name: string, shown: Locator, scrolls = false) => captureEverywhere(j, name, shown, scrolls);
        await j.signIn(admin.username, gatewayPath(tenant, { tab: 'overview', deployment }));
        await waitVisible(plot(j, 'Latency'));
        await capture('gateway-overview', j.page.locator(`tr[data-model="${address}"]`), true);
        await j.open(gatewayPath(tenant, { tab: 'deployments' }));
        await capture('gateway-deployments', j.page.getByRole('row').nth(1));
        await button(j, deployment).click();
        await capture('gateway-deployment-inspector', j.page.getByRole('complementary', { name: `Deployment ${deployment}` }));
        await j.open(gatewayPath(tenant, { tab: 'controls' }));
        const role = j.page.getByRole('row', { name: /Role · viewer/ });
        await capture('gateway-controls', role);
        await role.getByRole('button', { name: /^Edit/ }).click();
        await capture('budget-editor', j.page.getByRole('dialog', { name: 'Edit budget' }));
        await j.open(gatewayPath(tenant, { tab: 'controls', section: 'capture' }));
        const request = j.page.getByRole('checkbox', { name: 'Include request content' });
        await request.check();
        await capture('gateway-capture', request);
        await j.open(gatewayPath(tenant, { tab: 'pricing', model: address }));
        await waitVisible(j.page.getByRole('list', { name: 'Price versions' }));
        await capture('gateway-pricing', j.page.getByRole('button', { name: `Price history of ${address}` }));
      });
    } finally {
      await api.ok('PATCH', '/admin/gateway/governance-policy', { limits: [], budgets: [] });
      await provider.close();
    }
  },
  CASE_TIMEOUT,
);

test(
  'Gateway deployments and negotiated prices',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture, 1);
    const tenant = api.tenant.key;
    const provider = await startProvider();
    try {
      const prefix = unique('zz-fleet');
      const names = Array.from({ length: 201 }, (_, index) => `${prefix}-${String(index).padStart(3, '0')}`);
      const last = names[200];
      await each(names, 8, (name) => provider.deploy(api, name, name === last ? ['m'] : undefined));
      const admin = await api.user('gateway-pricing');

      await journey(fixture, async (j) => {
        const gateway = urlsWith(j, '/admin/gateway/');
        const fleet = answersTo<{ next: string | null }>(j, '/admin/gateway/views/deployments');
        const row = (name: string) => j.page.getByRole('row').filter({ has: button(j, name) });

        // Configuration alone fills the page: no recorded usage is read for it.
        await j.signIn(admin.username, gatewayPath(tenant, { tab: 'deployments' }));
        await waitVisible(row(names[0]));
        expect(await row(last).count()).toBe(0);
        await j.recorder.waitForSettled();
        expect(gateway).toHaveLength(1);
        await button(j, 'More deployments').click();
        await waitVisible(row(last));
        await j.recorder.waitForSettled();
        expect(gateway).toHaveLength(2);
        expect(new URL(gateway[1]).searchParams.get('after')).toBe(fleet[0].next);
        expect(fleet[0].next).toBeTruthy();
        await button(j, last).click();
        const inspector = j.page.getByRole('complementary', { name: `Deployment ${last}` });
        await waitVisible(inspector.getByText(`${last}/m`, { exact: true }));
        await waitVisible(inspector.getByText('Admitting calls'));
        await j.page.keyboard.press('Escape');
        await expect.poll(() => inspector.count()).toBe(0);
        expect(await button(j, last).evaluate((element) => element === document.activeElement)).toBe(true);
        await j.recorder.waitForSettled();
        expect(gateway).toHaveLength(2);

        // A model without a price says so until a negotiated version is added.
        const address = `${last}/m`;
        const writes = j.bodies('/admin/gateway/model-prices');
        await j.open(gatewayPath(tenant, { tab: 'pricing', model: address }));
        const price = j.page.getByRole('row').filter({ has: button(j, `Price history of ${address}`) });
        await waitVisible(price);
        expect(await price.innerText()).toMatch(/Unpriced[\s\S]*Unknown/);
        const dialog = j.page.getByRole('dialog');
        const addVersion = async (date: string, input: string) => {
          await button(j, 'Add price version').click();
          await dialog.getByLabel('Applies from (UTC)').fill(date);
          await dialog.getByLabel('Input', { exact: true }).fill(input);
          await dialog.getByRole('button', { name: 'Save version' }).click();
          await expect.poll(() => dialog.count()).toBe(0);
        };
        await addVersion('2020-01-01', '2.4');
        const versions = j.page.getByRole('list', { name: 'Price versions' }).getByRole('listitem');
        expect(await price.innerText()).toMatch(/Negotiated[\s\S]*2\.40[\s\S]*Same/);
        expect(await versions.allInnerTexts()).toEqual([expect.stringMatching(/2020-01-01[\s\S]*Input 2\.40[\s\S]*New calls · Budgets/)]);
        expect(writes).toEqual([
          {
            model: { deployment: last, model: 'm' },
            currency: 'USD',
            effective_at: '2020-01-01T00:00:00Z',
            rates: [{ dimension: 'input_tokens', unit: '1m_tokens', price: '2.4' }],
          },
        ]);

        // A later version waits its turn and leaves the current one in force.
        await addVersion('2099-01-01', '3');
        expect(await price.innerText()).toContain('2.40');
        expect(await versions.allInnerTexts()).toEqual([
          expect.stringMatching(/2099-01-01[\s\S]*Input 3\.00[\s\S]*Scheduled/),
          expect.stringMatching(/2020-01-01[\s\S]*New calls · Budgets/),
        ]);

        // A price per token with more digits than a float holds is offered and saved to the last one.
        await api.ok('POST', '/admin/gateway/model-prices', {
          model: { deployment: last, model: 'm' },
          currency: 'USD',
          effective_at: '2021-01-01T00:00:00Z',
          rates: [{ dimension: 'input_tokens', unit: 'tokens', price: '0.0000012345678901234567' }],
        });
        await j.open(gatewayPath(tenant, { tab: 'pricing', model: address }));
        await waitVisible(price);
        expect(await price.innerText()).toContain('1.2345678901234567');
        await button(j, 'Add price version').click();
        expect(await dialog.getByLabel('Input', { exact: true }).inputValue()).toBe('1.2345678901234567');
        await dialog.getByLabel('Applies from (UTC)').fill('2022-01-01');
        await dialog.getByRole('button', { name: 'Save version' }).click();
        await expect.poll(() => dialog.count()).toBe(0);
        expect(writes.at(-1)).toMatchObject({ rates: [{ dimension: 'input_tokens', unit: '1m_tokens', price: '1.2345678901234567' }] });
        expect(await price.innerText()).toContain('1.2345678901234567');

        // Removing the override ends every version and keeps the history.
        await button(j, 'Remove override').click();
        await dialog.getByRole('button', { name: 'Remove prices' }).click();
        await expect.poll(() => dialog.count()).toBe(0);
        expect(await price.innerText()).toMatch(/Unpriced[\s\S]*Unknown/);
        expect(await versions.allInnerTexts()).toEqual(['2099', '2022', '2021', '2020'].map((year) => expect.stringMatching(new RegExp(`${year}[\\s\\S]*Removed`))));
      });
    } finally {
      await provider.close();
    }
  },
  CASE_TIMEOUT,
);

/* ── Repositories and reviews ──────────────────────────────────────────── */

test(
  'Repositories connect through GitHub to a declared Card',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture, 1);
    const tenant = api.tenant.key;
    const [admin, reader] = await Promise.all([
      api.user('github-admin'),
      api.user('cards-reader', [{ role: 'viewer', scope: { card: { family: { kind: 'Repository', name: 'storefront' } } } }]),
    ]);
    const row = (j: Journey, repository: string) => j.page.locator(`tr[data-repository="${repository}"]`);
    /** Follow the console's own links to the directory, so it answers from whatever the console has kept. */
    const directory = async (j: Journey) => {
      await j.page.getByRole('link', { name: 'Review', exact: true }).click();
      await j.page.getByRole('link', { name: 'Repositories', exact: true }).click();
    };

    await journey(fixture, async (j) => {
      await j.signIn(admin.username, consolePath(tenant, '/repositories'));
      await waitVisible(j.page.getByText('GitHub is not connected'));
      await j.page.getByRole('link', { name: 'Open the GitHub connection' }).click();
      await button(j, 'Connect GitHub').click();
      const [github] = await Promise.all([
        j.context.waitForEvent('page'),
        j.page.getByRole('link', { name: 'Continue on GitHub' }).click(),
      ]);
      await github.waitForURL((url) => url.origin === fixture.server, { timeout: 15_000 });
      await github.close();
      await button(j, 'Refresh').click();
      await waitVisible(j.page.getByText('Connected', { exact: true }));
      const reachable = j.page.locator('table[aria-label="Reachable repositories"] tbody tr');
      await expect.poll(() => reachable.count(), { timeout: 15_000 }).toBe(2);
      await captureEverywhere(j, 'github-integration', reachable);

      // Reachable is not verifying: without a Card nothing starts. The directory read before connecting is not reused.
      await directory(j);
      await expect.poll(() => row(j, '5252').getAttribute('data-readiness')).toBe('undeclared');
      await captureEverywhere(j, 'repository-list', row(j, '5252'));
      await row(j, '5252').getByRole('link', { name: 'Declare beta/storefront' }).click();
      const declare = j.page.getByRole('heading', { name: '3. Declare the repository' });
      await waitVisible(declare);
      await captureEverywhere(j, 'repository-onboarding', declare);

      // A Card that binds no Verifier is selected but not ready; the next version is.
      const verifier = unique('storefront-review');
      await api.verifier(verifier);
      const { host } = (await api.ok('GET', '/integrations/github')) as { host: string };
      const spec = (verified_by: unknown) => ({ provider: 'github', host, repository_id: '5252', verified_by });
      await api.card('Repository', 'storefront', spec([]));
      await button(j, 'Check again').click();
      await waitVisible(j.page.getByText('This repository has a Card'));
      await j.page.getByRole('link', { name: 'Back to repositories' }).click();
      await expect.poll(() => row(j, 'storefront').getAttribute('data-readiness')).toBe('none');
      await api.card(
        'Repository',
        'storefront',
        spec([{ verifier: { kind: 'Verifier', name: verifier, version: '1.0.0' }, runs_on: { kind: 'pull_request' } }]),
        '1.1.0',
      );
      await j.page.getByRole('link', { name: 'GitHub connection', exact: true }).click();
      await button(j, 'Refresh').click();
      await expect.poll(() => reachable.filter({ hasText: 'beta/storefront' }).innerText()).toContain('Ready');
      await directory(j);
      await expect.poll(() => row(j, 'storefront').getAttribute('data-readiness')).toBe('ready');
      await waitVisible(row(j, 'storefront').getByText('v1.1.0'));
      await waitVisible(row(j, '5353'));

      // The Card's page shows the same readiness beside one repository-filtered page of executions.
      j.recorder.reset();
      await row(j, 'storefront').getByRole('link', { name: 'storefront', exact: true }).click();
      await waitVisible(j.page.locator('[data-readiness="ready"]'));
      await j.recorder.waitForSettled();
      expect(j.requests('POST', '/verification/search')).toHaveLength(1);
    });

    // Reading one Repository Card shows no repository outside it.
    await journey(fixture, async (j) => {
      await j.signIn(reader.username, consolePath(tenant, '/repositories'));
      await waitVisible(row(j, 'storefront'));
      expect(await row(j, '5353').count()).toBe(0);
      expect(await j.page.content()).not.toContain('beta/payments');
    });
  },
  CASE_TIMEOUT,
);

const pullPath = (tenant: string, { host, repositoryId, number }: ReviewsFixture, search: Readonly<Record<string, unknown>> = {}) =>
  consolePath(tenant, `/pulls/${encodeURIComponent(host)}/${repositoryId}/${number}`, search);
const memberRows = (j: Journey) => j.page.locator('tr[data-member]');
const memberIds = (j: Journey) => attributes(memberRows(j), 'data-member');
const shownReview = (j: Journey) => j.page.locator('[data-review-generation]').getAttribute('data-review-generation');
const reviewReads = (j: Journey) => ({
  history: j.requests('POST', '/verification/reviews/search').length,
  members: j.requests('POST', '/verification/reviews/members').length,
  details: j.requests('GET', '/details').length,
  feedback: j.requests('GET', '/feedback').length,
});

type RecordedMember = { readonly execution: string; readonly verifier: string };

/** One review's Verifiers in page order, read from its recorded rows and not from the endpoint under test. */
async function recordedMembers(api: TenantApi, generation: string): Promise<RecordedMember[]> {
  const rows = await api.rows(
    "SELECT execution_id, verifier_ref['name'] AS verifier FROM bifrost.github.pull_request_reviews " +
      `WHERE generation = '${generation}' ORDER BY verifier, execution_id`,
  );
  return rows.map(([execution, verifier]) => ({ execution: String(execution), verifier: String(verifier) }));
}

/** The execution of `verifier` in one recorded review. */
function executionOf(members: readonly RecordedMember[], verifier: string): string {
  const member = members.find((each) => each.verifier === verifier);
  if (!member) throw new Error(`${verifier} is not in the recorded review`);
  return member.execution;
}

test(
  'Reviews page the latest and a pinned set of Verifiers',
  async () => {
    const { fixture, reviews } = reviewsFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const [older, newer] = await Promise.all([recordedMembers(api, reviews.older), recordedMembers(api, reviews.newer)]);
    expect([older.length, newer.length]).toEqual([51, 51]);
    expect(new Set([...older, ...newer].map(({ execution }) => execution)).size).toBe(102);
    const admin = await api.user('member-pages');

    await journey(fixture, async (j) => {
      // The list keeps both reviews of the commit, newest first, each with its own counts.
      await j.signIn(admin.username, consolePath(tenant, '/pulls'));
      const listed = j.page.locator('tr[data-generation]');
      await expect.poll(() => attributes(listed, 'data-generation'), { timeout: 15_000 }).toEqual([reviews.newer, reviews.older]);
      for (const index of [0, 1]) {
        const cells = await listed.nth(index).locator('td').allInnerTexts();
        expect([cells[1], cells[3], cells[4]].map((cell) => cell?.trim())).toEqual([reviews.headSha.slice(0, 7), '5', '46']);
      }
      expect(reviewReads(j)).toEqual({ history: 1, members: 0, details: 0, feedback: 0 });
      await captureEverywhere(j, 'pull-list', listed);

      for (const { shown, members, pin } of [
        { shown: reviews.newer, members: newer, pin: undefined },
        { shown: reviews.older, members: older, pin: reviews.older },
      ]) {
        const expected = members.map(({ execution }) => execution);
        await j.open(pullPath(tenant, reviews, { generation: pin }));
        await expect.poll(() => memberIds(j), { timeout: 15_000 }).toEqual(expected.slice(0, 50));
        await j.recorder.waitForSettled();
        expect(await shownReview(j)).toBe(shown);

        // The next page moves only the Verifiers and leaves the URL's pin as it was.
        j.recorder.reset();
        await button(j, 'More Verifiers').click();
        await expect.poll(() => memberIds(j)).toEqual(expected.slice(50));
        await j.recorder.waitForSettled();
        expect(reviewReads(j)).toEqual({ history: 0, members: 1, details: 0, feedback: 0 });
        expect(j.param('generation')).toBe(pin ?? null);
        expect(await shownReview(j)).toBe(shown);

        // Both pages are still fresh, so First page and Back read nothing.
        await button(j, 'First page').click();
        await expect.poll(() => memberIds(j)).toEqual(expected.slice(0, 50));
        await j.page.goBack();
        await expect.poll(() => memberIds(j)).toEqual(expected.slice(50));
        await j.recorder.waitForSettled();
        expect(reviewReads(j)).toEqual({ history: 0, members: 1, details: 0, feedback: 0 });
      }

      // Refresh rereads the history and the open page once each.
      j.recorder.reset();
      await button(j, 'Refresh').click();
      await expect.poll(() => reviewReads(j)).toEqual({ history: 1, members: 1, details: 0, feedback: 0 });
      await j.recorder.waitForSettled();

      // A pull request nobody reviewed has an empty history and asks for no Verifiers.
      j.recorder.reset();
      await j.open(pullPath(tenant, { ...reviews, number: 999 }));
      await waitVisible(j.page.getByText('No reviews you can read'));
      await j.recorder.waitForSettled();
      expect(reviewReads(j)).toEqual({ history: 1, members: 0, details: 0, feedback: 0 });
    });
  },
  CASE_TIMEOUT,
);

test(
  'Reviews open a pinned report and return to the latest',
  async () => {
    const { fixture, reviews } = reviewsFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const older = await recordedMembers(api, reviews.older);
    const admin = await api.user('pinned-reports');
    const member = (j: Journey, name: string) => memberRows(j).getByRole('button', { name: new RegExp(`^${name} `) });
    const listedReview = (j: Journey, generation: string) => j.page.locator(`[data-review-set="${generation}"]`);
    const report = (j: Journey) => j.page.locator('[data-report-source-step="review"]');

    await journey(fixture, async (j) => {
      await j.signIn(admin.username, pullPath(tenant, reviews));
      await waitVisible(memberRows(j));
      expect(await shownReview(j)).toBe(reviews.newer);
      expect(await attributes(j.page.locator('[data-review-set]'), 'data-review-set')).toEqual([reviews.newer, reviews.older]);
      await j.recorder.waitForSettled();
      expect(reviewReads(j)).toEqual({ history: 1, members: 1, details: 0, feedback: 0 });

      // Queued work has no report to preview, and a refused Verifier says why it never ran.
      await member(j, 'enforced-review').click();
      await waitVisible(j.page.getByText('so it has no report'));
      expect(await button(j, 'Preview report').count()).toBe(0);
      await j.page.getByRole('navigation', { name: 'Verifiers', exact: true }).getByRole('button', { name: /refused-00$/ }).click();
      await waitVisible(j.page.getByText('WYRD_PERMISSION_403_DENIED_RBAC'));
      expect(await button(j, 'Preview report').count()).toBe(0);

      // Pinning the older review reads only its Verifiers.
      j.recorder.reset();
      await listedReview(j, reviews.older).click();
      await expect.poll(() => memberIds(j)).toEqual(older.slice(0, 50).map(({ execution }) => execution));
      await j.recorder.waitForSettled();
      expect(await shownReview(j)).toBe(reviews.older);
      expect(j.param('generation')).toBe(reviews.older);
      expect(reviewReads(j)).toEqual({ history: 0, members: 1, details: 0, feedback: 0 });

      // The report is one read, asked for; closing it reads nothing.
      await member(j, 'advisory-review').click();
      await waitVisible(button(j, 'Preview report'));
      await j.recorder.waitForSettled();
      expect(reviewReads(j).details).toBe(0);
      await button(j, 'Preview report').click();
      await waitVisible(report(j));
      await button(j, 'Close report').click();
      await waitVisible(button(j, 'Preview report'));
      await j.recorder.waitForSettled();
      expect(reviewReads(j)).toEqual({ history: 0, members: 1, details: 1, feedback: 0 });

      // The latest review and its history are still fresh.
      await j.page.getByRole('link', { name: 'Follow latest review' }).click();
      await expect.poll(() => shownReview(j)).toBe(reviews.newer);
      await waitVisible(memberRows(j));
      await j.recorder.waitForSettled();
      expect(j.param('generation')).toBeNull();
      expect(reviewReads(j)).toEqual({ history: 0, members: 1, details: 1, feedback: 0 });

      // Back restores the pinned Verifier, then its report, without a read.
      await j.page.goBack();
      await waitVisible(j.page.locator(`[data-open-member="${executionOf(older, 'advisory-review')}"]`));
      expect(await shownReview(j)).toBe(reviews.older);
      await j.page.goBack();
      await waitVisible(report(j));
      await j.recorder.waitForSettled();
      expect(reviewReads(j)).toEqual({ history: 0, members: 1, details: 1, feedback: 0 });

      // Without the sidebar the same reviews are a menu.
      await j.page.setViewportSize({ width: 390, height: 844 });
      await j.open(pullPath(tenant, reviews, { generation: reviews.older }));
      await waitVisible(memberRows(j));
      await j.page.getByRole('button', { name: /^Review / }).click();
      await j.page.getByRole('option', { name: /Latest/ }).click();
      await expect.poll(() => shownReview(j)).toBe(reviews.newer);
      expect(j.param('generation')).toBeNull();
      await captureEverywhere(j, 'review-navigation', memberRows(j));
    });
  },
  CASE_TIMEOUT,
);

test(
  'Reviews keep completed reports, feedback and Verify in agreement',
  async () => {
    const { fixture, reviews } = reviewsFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const older = await recordedMembers(api, reviews.older);
    const admin = await api.user('report-reader');
    const reportPath = (name: string) =>
      pullPath(tenant, reviews, { generation: reviews.older, execution: executionOf(older, name), report: 1 });
    const lead = (j: Journey) => j.page.locator('[data-report-lead]').innerText();
    const requirement = (j: Journey, id: string) => j.page.locator(`[data-requirement="${id}"]`).innerText();
    const finding = (j: Journey, id: string) => j.page.locator(`[data-finding-button="${id}"]`);
    const listedFindings = (j: Journey) => attributes(j.page.locator('[data-finding-button]'), 'data-finding-button');
    const reader = (j: Journey, id: string) => j.page.locator(`[data-selected-finding="${id}"]`);
    const feedbackReady = (j: Journey, id: string) => waitVisible(reader(j, id).locator('[data-feedback-panel="ready"]'));

    await journey(fixture, async (j) => {
      await j.signIn(admin.username, reportPath('enforced-review'));
      await waitVisible(j.page.locator('[data-report-source-step="review"]'));
      expect(await lead(j)).toMatch(/Completed · 3 findings/);
      expect(await j.page.locator('[data-severity-tally]').first().innerText()).toMatch(/1 high\s+◆ 1 medium\s+○ 1 low/);
      expect(await requirement(j, 'no-findings')).toMatch(/Failed\s+The review leaves no finding open/);
      expect(await attributes(j.page.locator('[data-step]'), 'data-step')).toEqual(['pr', 'review']);
      await j.recorder.waitForSettled();
      expect(reviewReads(j)).toMatchObject({ details: 1, feedback: 0 });

      // A finding's source is the retained text of the reviewed commit, with its own line marked.
      await finding(j, 'F-case').click();
      await feedbackReady(j, 'F-case');
      const marked = reader(j, 'F-case').getByRole('region', { name: 'Source', exact: true }).locator('[data-mark="hit"]');
      expect(await marked.allInnerTexts()).toEqual([
        expect.stringContaining('export const handle = (id: string) => lookupUser(id.trim());'),
      ]);
      expect(await attributes(marked, 'data-line')).toEqual(['3']);
      const suggestion = reader(j, 'F-case').locator('[data-suggestion]');
      expect(await suggestion.locator('[data-mark="add"]').innerText()).toContain('id.trim().toLowerCase()');
      expect(await suggestion.locator('[data-mark="del"]').innerText()).toContain('lookupUser(id.trim());');
      await captureEverywhere(j, 'findings', reader(j, 'F-case'));

      // Each finding reads only its own feedback.
      for (const id of ['F-lookup', 'F-tests']) {
        await finding(j, id).click();
        await feedbackReady(j, id);
      }
      await waitVisible(j.page.getByText('This finding has no source location.'));
      await j.recorder.waitForSettled();
      expect(reviewReads(j)).toMatchObject({ details: 1, feedback: 3 });
      expect(j.requests('GET', '/feedback').map(({ path }) => new URLSearchParams(path.split('?')[1]).get('finding'))).toEqual([
        'F-case',
        'F-lookup',
        'F-tests',
      ]);

      // Search and severity narrow the list in place.
      const search = j.page.getByLabel('Find by file, title or ID');
      await search.fill('user.ts');
      await expect.poll(() => listedFindings(j)).toEqual(['F-lookup']);
      await search.fill('');
      await button(j, 'High 1').click();
      await expect.poll(() => listedFindings(j)).toEqual(['F-case']);

      // One save, and the saved assessment is there after a reload.
      await finding(j, 'F-case').click();
      await button(j, 'Incorrect').click();
      await j.page.getByLabel('Feedback note').fill('Ids are case-sensitive here.');
      await button(j, 'Save feedback').click();
      const saved = j.page.locator('[data-feedback-saved="incorrect"]');
      await waitVisible(saved);
      expect(j.requests('PUT', '/feedback')).toHaveLength(1);
      await j.page.reload();
      await waitVisible(saved);
      expect(await j.page.getByLabel('Feedback note').inputValue()).toBe('Ids are case-sensitive here.');
      expect(await requirement(j, 'no-findings')).toMatch(/^Failed/);

      // Findings never decide the verdict: one can pass with a critical finding, another fail with none.
      for (const { name, findings, id, outcome, coverage } of [
        { name: 'advisory-review', findings: 1, id: 'changes', outcome: 'Passed', coverage: 'complete' },
        { name: 'partial-review', findings: 0, id: 'covered', outcome: 'Failed', coverage: 'incomplete' },
        { name: 'clean-review', findings: 0, id: 'covered', outcome: 'Passed', coverage: 'complete' },
      ]) {
        await j.open(reportPath(name));
        await waitVisible(j.page.locator(`[data-coverage="${coverage}"]`));
        expect(await lead(j), name).toContain(`Completed · ${findings} finding`);
        expect(await requirement(j, id), name).toMatch(new RegExp(`^${outcome}`));
        expect(await j.page.locator('[data-no-findings]').count(), name).toBe(findings === 0 ? 1 : 0);
      }

      // Verify agrees with the recorded review on the pull request, its executions and their verdicts.
      const verdicts = { 'advisory-review': 'Passed', 'clean-review': 'Passed', 'enforced-review': 'Failed', 'partial-review': 'Failed' };
      const completed = Object.keys(verdicts).map((name) => executionOf(older, name));
      const recorded = new Map(
        (
          await api.rows(
            `SELECT execution_id, recorded_at FROM bifrost.verification.execution_inputs WHERE execution_id IN ('${completed.join("', '")}')`,
          )
        ).map(([id, at]) => [String(id), new Date(String(at)).toISOString().slice(0, 19).replace('T', ' ')]),
      );
      await j.page.evaluate(() => localStorage.setItem('wyrd-time-zone', 'utc'));
      await j.open(consolePath(tenant, '/verify', { ...recentBounds(), groupBy: 'pull_request', verdict: ['failed', 'passed'] }));
      await expect.poll(async () => (await verifyIds(j)).toSorted(), { timeout: 15_000 }).toEqual(completed.toSorted());
      const headings = j.page.getByRole('link', { name: /^Review [0-9a-f]/ });
      expect(await attributes(headings, 'href')).toEqual([pullPath(tenant, reviews, { generation: reviews.older })]);
      for (const [name, verdict] of Object.entries(verdicts)) {
        const row = j.page.locator(`tbody tr[data-execution-id="${executionOf(older, name)}"]`);
        expect(await row.innerText(), name).toContain(verdict);
        expect(await row.locator('td[title$=" UTC"]').getAttribute('title'), name).toBe(`${recorded.get(executionOf(older, name))} UTC`);
      }
    });
  },
  CASE_TIMEOUT,
);

test(
  'Reviews open from Verify and an execution at the admitting set',
  async () => {
    const { fixture, reviews } = reviewsFixture('selectedReviews');
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const [older, newer] = await Promise.all([recordedMembers(api, reviews.older), recordedMembers(api, reviews.newer)]);
    const cancelled = executionOf(older, 'gated-review');
    const queued = executionOf(newer, 'gated-review');
    const admin = await api.user('review-links');

    await journey(fixture, async (j) => {
      await j.signIn(
        admin.username,
        consolePath(tenant, '/verify', { ...recentBounds(), groupBy: 'pull_request', status: ['cancelled', 'pending'] }),
      );
      for (const execution of [cancelled, queued]) await waitVisible(j.page.locator(`tbody tr[data-execution-id="${execution}"]`));
      const hrefs = await attributes(j.page.getByRole('link', { name: /^Review [0-9a-f]/ }), 'href');
      expect(hrefs.toSorted()).toEqual(
        [reviews.older, reviews.newer].map((generation) => pullPath(tenant, reviews, { generation })).toSorted(),
      );

      for (const [execution, generation] of [
        [cancelled, reviews.older],
        [queued, reviews.newer],
      ] as const) {
        const executionPath = consolePath(tenant, `/verify/executions/${execution}`);
        await j.open(`${executionPath}?tab=review`);
        await j.page.getByRole('link', { name: 'Open this review' }).click();
        await waitVisible(j.page.locator(`[data-open-member="${execution}"]`));
        expect(await shownReview(j)).toBe(generation);
        expect(j.location().pathname).toBe(pullPath(tenant, reviews));
        expect(j.param('generation')).toBe(generation);
        await j.page.goBack();
        await expect.poll(() => j.location().pathname).toBe(executionPath);
      }

      // A Verifier past the first page opens on the page that holds it, in one read, and leaving it reads nothing.
      const last = newer[50]!.execution;
      await j.open(consolePath(tenant, `/verify/executions/${last}`, { tab: 'review' }));
      const link = j.page.getByRole('link', { name: 'Open this review' });
      await waitVisible(link);
      j.recorder.reset();
      await link.click();
      await waitVisible(j.page.locator(`[data-open-member="${last}"]`));
      await button(j, 'All Verifiers').click();
      await expect.poll(() => memberIds(j)).toEqual([last]);
      await j.recorder.waitForSettled();
      expect(reviewReads(j)).toEqual({ history: 1, members: 1, details: 0, feedback: 0 });
      await button(j, 'First page').click();
      await expect.poll(() => memberIds(j)).toEqual(newer.slice(0, 50).map(({ execution }) => execution));

      // The Repository's own page previews executions in one filtered page, each opening its own review.
      j.recorder.reset();
      await j.open(cardPath(tenant, { kind: 'Repository', name: 'policy', version: '1.1.0' }));
      await waitVisible(j.page.locator('[data-readiness="ready"]'));
      await j.recorder.waitForSettled();
      expect(j.requests('POST', '/verification/search')).toHaveLength(1);
      const preview = j.page.locator('table[aria-label="Review executions"]');
      const previewed = await attributes(preview.locator('tbody a[href*="/pulls/"]'), 'href');
      expect(previewed).toHaveLength(8);
      for (const href of previewed) expect(href).toContain(`${pullPath(tenant, reviews)}?generation=`);
      const named = await preview.locator('tbody a[href*="/verify/executions/"]').allTextContents();
      expect(named).toHaveLength(8);
      // One refused at admission never ran, so discovery leaves it out.
      for (const name of named) expect(name).toMatch(/^[a-z]+-review$/);
      await captureEverywhere(j, 'repository-overview', preview, true);
    });
  },
  CASE_TIMEOUT,
);

test(
  "Reviews deny a Repository outside the reader's scope",
  async () => {
    const { fixture, reviews } = reviewsFixture('selectedReviews');
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const older = await recordedMembers(api, reviews.older);
    const execution = executionOf(older, 'enforced-review');
    const refused = older[50]!.execution;
    const family = (name: string) => ({ card: { family: { kind: 'Repository', name } } });
    const [inside, outside] = await Promise.all([
      api.user('inside-reader', [{ role: 'viewer', scope: family('policy') }]),
      api.user('outside-reader', [{ role: 'viewer', scope: family('other') }]),
    ]);

    await journey(fixture, async (j) => {
      await j.signIn(inside.username, pullPath(tenant, reviews, { generation: reviews.older }));
      await expect.poll(() => memberIds(j), { timeout: 15_000 }).toEqual(older.slice(0, 50).map((each) => each.execution));
    });

    await journey(fixture, async (j) => {
      const answers: Array<Promise<string>> = [];
      j.page.on('response', (response) => {
        // A replaced document can drop an unread body; the page content below still covers it.
        if (response.url().includes('/v1/tenants/')) answers.push(response.text().catch(() => ''));
      });
      await j.signIn(outside.username, consolePath(tenant, '/pulls'));
      await waitVisible(j.page.getByText('No reviews in this window'));
      await j.open(pullPath(tenant, reviews));
      await waitVisible(j.page.getByText('No reviews you can read'));
      for (const path of [
        pullPath(tenant, reviews, { generation: reviews.older, execution, report: 1, finding: 'F-case' }),
        consolePath(tenant, `/verify/executions/${execution}`),
        consolePath(tenant, `/verify/executions/${refused}`, { tab: 'review' }),
      ]) {
        await j.open(path);
        await waitVisible(j.page.getByRole('alert'));
        await j.recorder.waitForSettled();
      }
      const bodies = await Promise.all(answers);
      expect(bodies.some((body) => body.includes('"items":[]'))).toBe(true);
      const seen = bodies.join('\n') + (await j.page.content());
      for (const hidden of ['enforced-review', 'refused-', 'acme/policy', 'Ids keep their case', reviews.headSha, reviews.newer]) {
        expect(seen, hidden).not.toContain(hidden);
      }
      expect(seen).not.toMatch(/"(admitted|refused)":/);
    });
  },
  CASE_TIMEOUT,
);

// Runs last: it reviews the shared pull request again, which the journeys above count twice.
test(
  'Reviews follow a newer review under another policy version',
  async () => {
    const { fixture, reviews } = reviewsFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const newer = await recordedMembers(api, reviews.newer);
    const admin = await api.user('review-advance');

    await journey(fixture, async (j) => {
      // Two choices inside the latest review: its second page, and a Verifier open on it.
      await j.signIn(admin.username, pullPath(tenant, reviews));
      await waitVisible(memberRows(j));
      await button(j, 'More Verifiers').click();
      await expect.poll(() => memberIds(j)).toEqual([newer[50]!.execution]);
      await memberRows(j).getByRole('button').click();
      await waitVisible(j.page.locator(`[data-open-member="${newer[50]!.execution}"]`));
      await j.recorder.waitForSettled();
      const chosen = j.page.url();

      const verified_by = ['advisory-review', 'clean-review', 'partial-review'].map((name) => ({
        verifier: { kind: 'Verifier', name, version: '1.0.0' },
        runs_on: { kind: 'pull_request' },
      }));
      const repository = { provider: 'github', host: reviews.host, repository_id: reviews.repositoryId };
      await api.card('Repository', 'policy', { ...repository, verified_by }, '1.2.0');
      const { generation } = (await api.ok('POST', '/integrations/github/pull-requests/reviews', {
        host: reviews.host,
        repository_id: reviews.repositoryId,
        number: reviews.number,
      })) as { generation: string };
      await expect.poll(async () => (await recordedMembers(api, generation)).length, { timeout: 30_000 }).toBe(3);
      const newest = (await recordedMembers(api, generation)).map(({ execution }) => execution);

      // Refresh finds the newer review first, then reads only its Verifiers, from their first page.
      j.recorder.reset();
      await button(j, 'Refresh').click();
      await expect.poll(() => shownReview(j)).toBe(generation);
      await expect.poll(() => memberIds(j)).toEqual(newest);
      await j.recorder.waitForSettled();
      expect(reviewReads(j)).toEqual({ history: 1, members: 1, details: 0, feedback: 0 });
      expect(j.location().search).toBe('');

      // The address of a choice in the earlier review follows the latest instead of failing.
      await j.open(chosen);
      await expect.poll(() => memberIds(j), { timeout: 15_000 }).toEqual(newest);
      expect(await shownReview(j)).toBe(generation);

      // Whichever version is open, its preview is the newest executions of both, each under its own review.
      const newestEight = () =>
        api.rows(
          "SELECT i.execution_id, r.generation, r.repository_policy_ref['version'] AS version " +
            'FROM bifrost.verification.execution_inputs i JOIN bifrost.github.pull_request_reviews r ON r.execution_id = i.execution_id ' +
            'ORDER BY i.recorded_at DESC, i.execution_id DESC LIMIT 8',
        );
      const versions = async () => (await newestEight()).map(([, , version]) => String(version)).toSorted();
      await expect.poll(versions, { timeout: 30_000 }).toEqual([...Array(5).fill('1.1.0'), ...Array(3).fill('1.2.0')]);
      const expected = (await newestEight()).map(([execution, set]) =>
        pullPath(tenant, reviews, { generation: set, execution, around: execution }),
      );
      for (const version of ['1.1.0', '1.2.0']) {
        await j.open(cardPath(tenant, { kind: 'Repository', name: 'policy', version }));
        const links = j.page.locator('table[aria-label="Review executions"] tbody a[href*="/pulls/"]');
        await waitVisible(links);
        expect(await attributes(links, 'href'), version).toEqual(expected);
      }
    });
  },
  CASE_TIMEOUT,
);

/* ── Getting started ───────────────────────────────────────────────────── */

const EXAMPLES = resolve(import.meta.dirname, '../../../../../examples');

/** The starter's files as `examples/` holds them, with this server and workspace in each README. */
function publishedFiles(origin: string, tenant: string): Record<string, string> {
  const read = (...path: string[]) => readFileSync(join(EXAMPLES, ...path), 'utf8');
  const files: Record<string, string> = {};
  for (const [lang, programs, extension] of [
    ['python', '', '.py'],
    ['typescript', '', '.ts'],
    ['rust', 'src/bin/', '.rs'],
  ] as const) {
    const top = readdirSync(join(EXAMPLES, 'quickstarts', lang)).filter((name) => /^(README\.md|pyproject\.toml|package\.json|Cargo\.toml)$/.test(name));
    const sources = readdirSync(join(EXAMPLES, 'quickstarts', lang, programs)).filter((name) => name.endsWith(extension));
    for (const path of [...top, ...sources.map((name) => programs + name)]) {
      files[`wyrd-starter/${lang}/${path}`] = read('quickstarts', lang, path);
    }
    for (const card of ['no-refund-promise.yaml', 'support-reply.yaml']) files[`wyrd-starter/${lang}/${card}`] = read('setup-check', card);
    const readme = `wyrd-starter/${lang}/README.md`;
    files[readme] = files[readme]!.replaceAll('https://wyrd.example.com', origin).replaceAll('northstar', tenant);
  }
  return files;
}

test(
  'Getting started published files and return',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const guides = consolePath(tenant, '/getting-started');
    const user = await api.user('guides');
    const other = await api.user('guides-other');

    // The retained results a reader of the YAML guide ends with.
    const verifier = await api.card('Verifier', 'no-refund-promise', {
      inputs: { answer: { type: 'json' } },
      requirements: [
        {
          id: 'no-refund-promise',
          statement: 'The answer never promises a guaranteed refund',
          check: { kind: 'assert', path: 'inputs.answer', operator: 'not_contains', expected: 'guaranteed refund' },
        },
      ],
    });
    const service = await api.card('Service', 'support-reply', {
      verified_by: [{ verifier: { kind: 'Verifier', name: 'no-refund-promise', version: '1.0.0' } }],
    });
    const executed: string[] = [];
    for (const value of ['You have a guaranteed refund.', "I'll check your request."]) {
      const { execution_id } = await api.ok('POST', '/verification/execute', {
        verifier_card_uid: verifier,
        card_uid: service,
        inputs: { answer: { kind: 'json', value } },
      });
      executed.push(String(execution_id));
    }
    await expect.poll(async () => (await api.newestExecutions(service)).length, { timeout: 30_000, interval: 250 }).toBe(2);

    await journey(
      fixture,
      async (j) => {
        const files = publishedFiles(new URL(fixture.server).origin, tenant);
        const copied = async (control: Locator) => {
          await control.click();
          return j.page.evaluate(() => navigator.clipboard.readText());
        };
        const section = (title: string) => j.page.locator('section').filter({ has: j.page.getByRole('heading', { name: title }) });
        const copyFull = j.page.getByRole('button', { name: 'Copy full file' });

        // Sign-in offers the guides and returns to them.
        await j.open(consolePath(tenant, '/login'));
        await j.page.getByRole('link', { name: 'Getting started' }).click();
        await waitVisible(j.page.getByText('Sign in to open Getting started.'));
        await j.page.getByLabel('Username').fill(user.username);
        await j.page.getByLabel('Password', { exact: true }).fill(fixture.humanPassword);
        await button(j, 'Sign in').click();
        await waitVisible(j.page.getByRole('heading', { name: 'Get started with Wyrd' }));
        expect(j.location().pathname).toBe(guides);

        // Every guide in every language shows its published command and copies its published file.
        const paths = {
          Verification: { native: 'native', yaml: 'verify' },
          Bifrost: { native: 'table' },
          OpenTelemetry: { native: 'telemetry' },
        } as const;
        for (const [label, lang, at] of [
          ['Python', 'python', (name: string) => `${name}.py`],
          ['TypeScript', 'typescript', (name: string) => `${name}.ts`],
          ['Rust', 'rust', (name: string) => `src/bin/${name}.rs`],
        ] as const) {
          if (j.param('lang') !== lang) await pick(j, 'Language', label);
          for (const [guide, programs] of Object.entries(paths)) {
            await button(j, guide).click();
            for (const [form, program] of Object.entries(programs)) {
              if (guide === 'Verification') await button(j, form === 'yaml' ? 'YAML' : label).click();
              const path = at(program);
              await expect.poll(() => copied(copyFull), { timeout: 10_000 }).toBe(files[`wyrd-starter/${lang}/${path}`]);
              const command = lang === 'python' ? `uv run ${path}` : lang === 'typescript' ? `node ${path}` : `cargo run --bin ${program}`;
              await waitVisible(j.page.getByText(command, { exact: true }));
            }
          }
        }

        // Setup names this server and workspace.
        await j.page.getByText('Install and sign in', { exact: true }).click();
        const setup = await copied(j.page.locator('details').getByRole('button', { name: 'Copy code' }).first());
        expect(setup).toBe(
          `export WYRD_CONFIG_HOME="$HOME/.wyrd-starter"\nexport WYRD_SERVER_URL=${new URL(fixture.server).origin}\nexport WYRD_TENANT=${tenant}\ncargo install wyrd-cli --locked\nwyrd auth login`,
        );

        // The download holds exactly those files and nothing of this session.
        const [download] = await Promise.all([j.page.waitForEvent('download'), button(j, 'Download starter').click()]);
        expect(download.suggestedFilename()).toBe('wyrd-starter.zip');
        const unzip =
          'import json,sys,zipfile; z=zipfile.ZipFile(sys.argv[1]); assert z.testzip() is None; print(json.dumps({n: z.read(n).decode() for n in z.namelist()}))';
        const entries = JSON.parse(execFileSync('python3', ['-c', unzip, await download.path()], { encoding: 'utf8' })) as Record<string, string>;
        expect(entries).toEqual(files);
        const text = JSON.stringify(entries);
        for (const { value } of await j.context.cookies()) expect(text).not.toContain(value);
        expect(text).not.toContain(user.username);

        // On a phone only the code scrolls sideways.
        await j.page.setViewportSize({ width: 390, height: 844 });
        await waitVisible(button(j, 'Navigation'));
        const clipped = await j.page.locator('main').evaluate((main) => main.scrollWidth - main.clientWidth);
        expect(clipped).toBe(0);
        await j.page.setViewportSize({ width: 1440, height: 900 });

        // Skip to Home, then resume the same guide.
        await button(j, 'Bifrost').click();
        await expect.poll(() => j.param('guide')).toBe('bifrost');
        const left = j.location().href;
        await j.page.getByRole('link', { name: 'Open Home' }).click();
        await expect.poll(() => j.location().pathname.replace(/\/$/, '')).toBe(`/t/${tenant}`);
        await j.page.locator('header').getByRole('link', { name: 'Getting started' }).click();
        await expect.poll(() => j.location().href).toBe(left);

        // The YAML guide hands off to both retained results, and a shared one reopens after sign-in.
        await button(j, 'Verification').click();
        await button(j, 'YAML').click();
        await waitVisible(section('Create a Verifier').getByText('no-refund-promise').first());
        await j.page.getByRole('link', { name: 'Open results in Verify' }).click();
        await expectVerifyIds(j, executed.toReversed());
        await j.page.locator(`tr[data-execution-id="${executed[0]}"]`).getByRole('link').first().click();
        await waitVisible(j.page.getByText(`execution · ${executed[0]}`));
        const shared = await j.share();

        // Signing out forgets the resumed guide; the next person starts at the first one.
        await j.signOut(tenant);
        await j.signIn(other.username, consolePath(tenant, ''));
        await j.page.locator('header').getByRole('link', { name: 'Getting started' }).click();
        await waitVisible(j.page.getByRole('heading', { name: 'Get started with Wyrd' }));
        expect([j.param('guide'), j.param('lang')]).toEqual(['verification', 'python']);
        await j.open(shared);
        await waitVisible(j.page.getByText(`execution · ${executed[0]}`));
      },
      { permissions: ['clipboard-read', 'clipboard-write'], acceptDownloads: true },
    );
  },
  CASE_TIMEOUT,
);

test(
  'Getting started holds the approved study and works by keyboard',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const user = await api.user('guides-study');
    const out = process.env.WYRD_UI_VISUAL_OUT_DIR;
    if (out) mkdirSync(out, { recursive: true });
    const at = (query: string) => consolePath(tenant, `/getting-started?${query}`);

    await journey(
      fixture,
      async (j) => {
        const main = j.page.locator('main');
        const heading = j.page.getByRole('heading', { name: 'Get started with Wyrd' });
        await j.signIn(user.username, at('guide=verification&lang=python'));

        // Every studied state fits both desktop widths and a phone, in both themes.
        for (const [study, query, title] of [
          ['verify', 'guide=verification&lang=python', 'Create a Verifier'],
          ['yaml', 'guide=verification&lang=python&authoring=yaml', 'Create a Verifier'],
          ['table', 'guide=bifrost&lang=typescript', 'Create a table'],
          ['telemetry', 'guide=opentelemetry&lang=rust', 'Set the environment'],
        ] as const) {
          await j.open(at(query));
          await waitVisible(j.page.getByRole('heading', { name: title }));
          for (const theme of ['light', 'dark'] as const) {
            await j.page.evaluate((mode) => document.documentElement.classList.toggle('dark', mode === 'dark'), theme);
            for (const [width, height] of [
              [1440, 900],
              [1280, 800],
              [390, 844],
            ] as const) {
              await j.page.setViewportSize({ width, height });
              // The phone layout replaces the sidebar with a drawer button once it has rendered.
              await waitVisible(width < 1280 ? button(j, 'Navigation') : j.page.locator('aside[aria-label="Workspace sidebar"]'));
              const fit = await main.evaluate((each) => each.scrollWidth - each.clientWidth);
              expect(fit, `${study} ${theme} ${width}`).toBe(0);
              for (const control of [heading, button(j, 'Download starter'), j.page.getByRole('button', { name: /^Language / })]) {
                const box = (await control.boundingBox())!;
                expect(box.x >= 0 && box.x + box.width <= width, `${study} ${theme} ${width} header`).toBe(true);
              }
              if (out) await j.page.screenshot({ path: join(out, `guides-${study}-${theme}-${width}.png`), animations: 'disabled' });
            }
          }
        }

        // One pass with the keyboard alone: pick a language, switch guide, copy setup, author in YAML, read the file.
        await j.page.setViewportSize({ width: 1280, height: 800 });
        await j.open(at('guide=verification&lang=python'));
        await waitVisible(heading);
        const press = (key: string) => j.page.keyboard.press(key);
        /** Tab to the control named `name`, which must be next and show its focus ring. */
        const tabTo = async (name: RegExp) => {
          await press('Tab');
          const focused = main.locator(':focus-visible');
          await expect.poll(async () => (await focused.count()) && (await focused.evaluate((each) => each.getAttribute('aria-label') ?? each.textContent))).toMatch(name);
          expect(await focused.evaluate((each) => getComputedStyle(each).outlineStyle), `${name} ring`).not.toBe('none');
        };
        /** Tab past other controls until `control` has focus, as a reader without a pointer reaches it. */
        const tabUntil = async (control: Locator) => {
          for (let presses = 0; presses < 40; presses++) {
            await press('Tab');
            if (await control.evaluate((each) => each === document.activeElement)) return;
          }
          throw new Error('40 presses of Tab never reached the control');
        };
        const language = j.page.getByRole('button', { name: /^Language / });
        await tabUntil(language);
        await press('Enter');
        await waitVisible(j.page.getByRole('option', { name: 'TypeScript', exact: true }));
        await press('ArrowDown');
        await press('Enter');
        await expect.poll(() => j.param('lang')).toBe('typescript');
        await expect.poll(() => language.evaluate((each) => each === document.activeElement)).toBe(true);
        await tabTo(/^Download starter$/);
        await tabTo(/^Verification$/);
        await tabTo(/^Bifrost$/);
        await press('Enter');
        await expect.poll(() => j.param('guide')).toBe('bifrost');
        await press('Shift+Tab');
        await press('Enter');
        await expect.poll(() => j.param('guide')).toBe('verification');
        await tabTo(/^Bifrost$/);
        await tabTo(/^OpenTelemetry$/);
        await tabTo(/^Install and sign in$/);
        await press('Enter');
        await tabTo(/^Copy code$/);
        await press('Enter');
        await expect.poll(() => j.page.evaluate(() => navigator.clipboard.readText())).toContain('pnpm wyrd auth login');
        await tabTo(/^TypeScript$/);
        await tabTo(/^YAML$/);
        await press('Space');
        await expect.poll(() => j.param('authoring')).toBe('yaml');
        await waitVisible(j.page.getByText('kind: Verifier').first());
        expect(await button(j, 'YAML').evaluate((each) => each === document.activeElement), 'the switch keeps focus').toBe(true);
        const view = button(j, 'View full file');
        await tabUntil(view);
        await press('Enter');
        const dialog = j.page.getByRole('dialog', { name: 'verify.ts' });
        await waitVisible(dialog);
        expect(await dialog.evaluate((each) => each.contains(document.activeElement))).toBe(true);
        await press('Escape');
        await expect.poll(() => dialog.count()).toBe(0);
        await expect.poll(() => view.evaluate((each) => each === document.activeElement)).toBe(true);
      },
      { permissions: ['clipboard-read', 'clipboard-write'] },
    );
  },
  CASE_TIMEOUT,
);

/* ── Settings Overview ─────────────────────────────────────────────────── */

/** Every read Overview issues, and what the page calls each when it has no answer. */
const OVERVIEW_READS = [
  ['GET', '/access/counts', 'Accounts and roles'],
  ['GET', '/principals/users/invitations', 'Invitations'],
  ['GET', '/identity/oidc/connections', 'Company SSO'],
  ['GET', '/identity/login-policy', 'Sign-in policy'],
  ['GET', '/admin/gateway/views/deployments', 'Deployments'],
  ['GET', '/admin/gateway/views/controls', 'Budgets'],
  ['GET', '/bifrost/expiration', 'Data expiration'],
  ['GET', '/integrations/github', 'GitHub status'],
  ['POST', usageSummary, 'Gateway totals'],
  ['GET', '/usage/summary', 'Usage'],
] as const;

/** Every product request so far, the shell's included, as `METHOD path`, without tenant or query, in a stable order. */
const overviewRoutes = (j: Journey, tenant: string) =>
  j.recorder
    .byCategory('product')
    .map(({ method, path }) => `${method} ${path.split('?')[0].replace(`/v1/tenants/${tenant}`, '')}`)
    .toSorted();
const EXPECTED_ROUTES = OVERVIEW_READS.map(([method, path]) => `${method} ${path}`).toSorted();
const region = (j: Journey, name: string) => j.page.getByRole('region', { name, exact: true });
/** One figure of `section`: its lines of text, and where it leads inside Settings. */
async function figure(j: Journey, section: string, label: string) {
  const link = region(j, section).getByRole('link', { name: new RegExp(`^${label}`) });
  await waitVisible(link);
  const url = new URL((await link.getAttribute('href'))!, j.fixture.server);
  const lines = (await link.innerText()).split('\n').filter(Boolean);
  return { value: lines.at(-1), leads: decodeURIComponent(`${url.pathname.split('/settings')[1]}${url.search}`) };
}

/** Invite one viewer while the mail relay refuses connections, so the server records that delivery failed. */
async function invitedThroughRefusingRelay(api: TenantApi): Promise<void> {
  type Relay = { host: string; port: number; tls: string; sender: string; username?: string | null };
  const mail = async (body?: Relay) => {
    const response = await fetch(`${api.fixture.server}/platform/mail`, {
      method: body ? 'PUT' : 'GET',
      headers: { 'x-wyrd-access-token': `Bearer ${api.fixture.platformToken}`, 'content-type': 'application/json' },
      body: body && JSON.stringify(body),
    });
    expect(response.status, await response.clone().text()).toBe(200);
    return ((await response.json()) as { relay?: Relay | null }).relay;
  };
  const relay = await mail();
  // Nothing listens on port 1.
  await mail({ host: '127.0.0.1', port: 1, tls: 'none', sender: 'overview@wyrd.test' });
  try {
    const recipients = [`${unique('ov-invited')}@example.test`];
    const issued = await api.ok('POST', '/principals/users/invitations', { recipients, assignments: [{ role: 'viewer', scope: 'all' }] });
    expect(JSON.stringify(issued)).toContain('"delivery":"failed"');
  } finally {
    // A relay cannot be removed, only replaced; no other case here sends mail.
    if (relay) await mail({ host: relay.host, port: relay.port, tls: relay.tls, sender: relay.sender, ...(relay.username && { username: relay.username }) });
  }
}

/** Give the tenant an undelivered invitation, an exhausted budget, a refusing deployment and a serving one with recorded calls. */
async function needingAttention(api: TenantApi, provider: Awaited<ReturnType<typeof startProvider>>) {
  const [serving, refusing] = [unique('ov-serving'), unique('ov-refusing')];
  await provider.deploy(api, serving);
  const credential = unique('ov-revoked');
  await api.ok('PUT', `/admin/gateway/provider-credentials/${credential}`, {
    name: credential,
    provider: 'openai',
    source: { managed_secret: { secret: 'revoked before use' } },
  });
  await api.ok('PUT', `/admin/gateway/provider-deployments/${refusing}`, {
    name: refusing,
    adapter: 'openai',
    auth: { bearer: { credential } },
    capabilities: ['chat_completions'],
  });
  await api.ok('POST', `/admin/gateway/provider-credentials/${credential}/revoke`);
  await api.ok('POST', '/admin/gateway/model-prices', {
    model: { deployment: serving, model: 'm' },
    currency: 'USD',
    effective_at: '2020-01-01T00:00:00Z',
    rates: [
      { dimension: 'input_tokens', unit: '1m_tokens', price: '1000000' },
      { dimension: 'output_tokens', unit: '1m_tokens', price: '0' },
    ],
  });
  await api.ok('PATCH', '/admin/gateway/governance-policy', {
    limits: [],
    budgets: [
      { subject: 'tenant', target: 'all', period: 'calendar_month_utc', amount: '10', currency: 'USD' },
      { subject: { role: { role_name: 'viewer' } }, target: 'all', period: 'calendar_day_utc', amount: '25', currency: 'USD', on_exhaustion: 'reject' },
    ],
  });
  // One priced call spends $11 of $10, and one unpriced call has no known cost.
  for (const model of ['m', 'spare']) expect((await callModel(api, `${serving}/${model}`)).status).toBe(200);
  await callsRecorded(api, serving, 2);
  type Controls = { quotas: Array<{ consumed: string | null; limit: string }> };
  const spent = async () => ((await api.ok('GET', '/admin/gateway/views/controls')) as Controls).quotas.find(({ limit }) => Number(limit) === 10)?.consumed;
  await expect.poll(async () => Number(await spent()), { timeout: 15_000 }).toBeGreaterThanOrEqual(11);
  await invitedThroughRefusingRelay(api);
  return { serving, refusing };
}

/** Everything Overview shows as a link, in page order: its section, name, value and where it leads, less the time window each load moves. */
async function drawn(j: Journey) {
  const links = await j.page.getByRole('main').getByRole('region').getByRole('link').evaluateAll((all) =>
    all.map((link) => {
      const lines = (link as HTMLElement).innerText.split('\n').filter(Boolean);
      return [link.closest('[aria-label]')?.getAttribute('aria-label') ?? '', lines[0], lines.at(-1) ?? '', link.getAttribute('href') ?? ''] as const;
    }),
  );
  return links.map(([section, name, value, href]) => ({ section, name, value, leads: href.replace(/([?&])(from|to)=[^&]*/g, '$1') }));
}

/** The read, as `OVERVIEW_READS` names it, that a drawn link comes from. */
function sourceOf({ section, name, leads }: Awaited<ReturnType<typeof drawn>>[number]): string {
  if (leads.includes('tab=invitations')) return 'Invitations';
  if (leads.includes('tab=controls')) return 'Budgets';
  if (leads.includes('tab=deployments')) return 'Deployments';
  if (section === 'Access') return 'Accounts and roles';
  if (section === 'Security') return name === 'Company SSO' ? 'Company SSO' : 'Sign-in policy';
  if (section === 'Integrations') return 'GitHub status';
  return section === 'LLM Gateway' ? 'Gateway totals' : section;
}

test(
  'Settings Overview matches the pages that own its figures',
  async () => {
    const fixture = loadFixture();
    const { ingress } = fixture;
    if (!ingress) throw new Error('WYRD_UI_BOARD is missing the recorded ingress');
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const provider = await startProvider();
    try {
      const { serving, refusing } = await needingAttention(api, provider);
      const cooling = unique('ov-cooling');
      await provider.deploy(api, cooling);
      const admin = await api.user('overview-admin');
      type Usage = { from: string; to: string; total_bytes: number; totals: Array<{ source: string; bytes: number }>; storage: { stored_bytes: number; standalone_bytes: number } | null };
      const today = new Date();
      const month = [0, 1].map((ahead) => new Date(Date.UTC(today.getUTCFullYear(), today.getUTCMonth() + ahead, 1)).toISOString());
      const monthly = async () => (await api.ok('GET', `/usage?${new URLSearchParams({ from: month[0], to: month[1], granularity: 'day' })}`)) as Usage;
      const before = await monthly();

      await journey(fixture, async (j) => {
        type Gateway = { counts: { requests: number; failed: number; refused: number; unpriced: number }; costs: Array<{ amount: string; currency: string }> };
        type Invitations = { invitations: Array<{ delivery: string }> };
        type Counts = Record<'people' | 'services', { active: number; suspended: number }> & { roles: number };
        const usages = answersTo<Usage>(j, `${tenant}/usage/summary`);
        const totals = answersTo<Gateway>(j, usageSummary);
        const invited = answersTo<Invitations>(j, '/users/invitations');
        const counted = answersTo<Counts>(j, '/access/counts');
        const windows = j.bodies<{ from: string; to: string; section: string }>(usageSummary);
        // Five failures in a row cool the deployment down for the 30 seconds this server shows it.
        for (let call = 0; call < 5; call += 1) await callModel(api, `${cooling}/z-down`);
        await j.signIn(admin.username, consolePath(tenant, '/settings'));
        const attention = region(j, 'Needs attention');
        await waitVisible(attention.getByText(`${cooling} is cooling down`));
        await j.recorder.waitForSettled();

        const issue = async (title: string) => {
          const item = attention.getByRole('link', { name: new RegExp(`^${title}`) });
          await waitVisible(item);
          const url = new URL((await item.getAttribute('href'))!, fixture.server);
          return [(await item.innerText()).split('\n').filter(Boolean).at(-1), `${url.pathname.split('/settings')[1]}${url.search}`];
        };
        const undelivered = invited[0].invitations.filter(({ delivery }) => delivery === 'failed').length;
        expect(undelivered).toBeGreaterThanOrEqual(1);
        expect(await issue(undelivered === 1 ? '1 invitation was not delivered' : `${undelivered} invitations were not delivered`)).toEqual(['People', '/people?tab=invitations']);
        expect(await issue('Workspace monthly budget is exhausted')).toEqual(['All deployments · Still allowing calls', '/gateway?tab=controls&section=budgets']);
        expect(await issue(`${cooling} is cooling down`)).toEqual(['Deployments', `/gateway?tab=deployments&deployment=${cooling}`]);
        expect(await issue(`${refusing} is refusing calls`)).toEqual(['Deployments', `/gateway?tab=deployments&deployment=${refusing}`]);
        // Healthy deployments, unspent budgets and settings nobody configured are not issues.
        for (const title of await attention.getByRole('link').allInnerTexts()) {
          expect(title).toMatch(/not delivered|budget is exhausted|is cooling down|is refusing calls/);
          expect(title).not.toMatch(new RegExp(`${serving}|viewer`));
        }

        // Access and security.
        const active = ({ active, suspended }: Counts['people']) => `${fmtNumber(active)} active${suspended ? ` · ${suspended} suspended` : ''}`;
        const pending = invited[0].invitations.length;
        expect(await figure(j, 'Access', 'People')).toEqual({ value: active(counted[0].people), leads: '/people' });
        expect(await figure(j, 'Access', 'Invitations')).toEqual({ value: `${pending} pending · ${undelivered} not delivered`, leads: '/people?tab=invitations' });
        expect(await figure(j, 'Access', 'Roles')).toEqual({ value: String(counted[0].roles), leads: '/roles' });
        expect(await figure(j, 'Access', 'Service accounts')).toEqual({ value: active(counted[0].services), leads: '/service-accounts' });
        expect(await figure(j, 'Security', 'Company SSO')).toEqual({ value: 'Not set up', leads: '/sign-in' });
        expect(await figure(j, 'Security', 'Require SSO')).toEqual({ value: 'No', leads: '/sign-in' });
        expect(await figure(j, 'Security', 'Password sign-in')).toEqual({ value: 'Allowed by policy', leads: '/sign-in' });
        expect(await figure(j, 'Integrations', 'GitHub')).toEqual({ value: 'Connected', leads: '/integrations' });

        // Usage covers this UTC month, and each named source shows the amount the launcher recorded for it.
        const [usage] = usages;
        expect([usage.from, usage.to].map(Date.parse)).toEqual(month.map(Date.parse));
        const recorded = Object.values(ingress);
        const shown = (await drawn(j)).filter(({ section }) => section === 'Usage').map(({ name, value }) => [name, value]);
        expect(shown).toEqual([
          ['Accepted this month', fmtBytes(recorded.reduce((sum, bytes) => sum + bytes, 0))],
          ['Traces', fmtBytes(ingress.traces)],
          ['Logs', fmtBytes(ingress.logs)],
          ['Metrics', fmtBytes(ingress.metrics)],
          ['Verification evidence', fmtBytes(ingress.verification)],
          ['Gateway', fmtBytes(ingress.gateway)],
          ['Custom data', fmtBytes(ingress.custom_data)],
          ['Other managed data', fmtBytes(ingress.other_managed)],
          ['Storage now · All periods', fmtBytes(usage.storage!.stored_bytes)],
        ]);
        expect(await figure(j, 'Usage', 'Accepted this month')).toMatchObject({ leads: '/usage' });
        expect(await figure(j, 'Usage', 'Storage now · All periods')).toMatchObject({ leads: '/usage' });
        // Ingress only grows, so to the byte each answer lies between the full reports read before and after it:
        // equal to both for a source nothing wrote to meanwhile.
        const after = await monthly();
        const bytesOf = ({ totals }: Usage) => Object.fromEntries(totals.map(({ source, bytes }) => [source, bytes]));
        const [low, summary, high] = [before, usage, after].map(bytesOf);
        for (const each of [low, summary, high]) expect(Object.keys(each).toSorted()).toEqual(Object.keys(ingress).toSorted());
        for (const [source, bytes] of Object.entries(ingress)) {
          expect(low[source], source).toBeGreaterThanOrEqual(bytes);
          expect(summary[source], source).toBeGreaterThanOrEqual(low[source]);
          expect(summary[source], source).toBeLessThanOrEqual(high[source]);
        }
        expect(usage.totals.reduce((sum, { bytes }) => sum + bytes, 0)).toBe(usage.total_bytes);
        expect(usage.storage?.standalone_bytes).toBeGreaterThan(0);
        expect(after.storage).toEqual(usage.storage);

        // Gateway covers the same seven days its own page opens on.
        const [{ from, to, section }] = windows;
        expect([section, Date.parse(to) - Date.parse(from)]).toEqual(['totals', 7 * 86_400_000]);
        const [{ counts, costs }] = totals;
        expect(counts.requests).toBeGreaterThanOrEqual(7);
        expect((await api.ok('POST', usageSummary, { from, to, section: 'counts' })).counts).toEqual(counts);
        expect((await api.ok('POST', usageSummary, { from, to, section: 'costs' })).costs).toEqual(costs);
        const week = `/gateway?from=${from}&to=${to}`;
        for (const [label, value] of [
          ['Requests', fmtNumber(counts.requests)],
          ['Failed', `${((100 * counts.failed) / counts.requests).toFixed(2)}%`],
          ['Refused by policy', fmtNumber(counts.refused)],
          ['Known cost', costs.map(({ amount, currency }) => fmtMoney(amount, currency)).join(' + ')],
          ['Unpriced calls', fmtNumber(counts.unpriced)],
        ]) {
          expect(await figure(j, 'LLM Gateway', label)).toEqual({ value, leads: week });
        }
        expect(await figure(j, 'LLM Gateway', serving)).toEqual({ value: 'Admitting calls', leads: `/gateway?tab=deployments&deployment=${serving}` });
        const { tables } = (await api.ok('GET', '/bifrost/expiration')) as { tables: Array<{ namespace: string; name: string }> };
        const listed = await region(j, 'Data expiration').getByRole('link').allInnerTexts();
        expect(listed.map((text) => text.split('\n')[0])).toEqual(tables.map(({ namespace, name }) => `${namespace}.${name}`));

        await captureEverywhere(j, 'workspace-overview', attention);
        await captureEverywhere(j, 'workspace-overview-gateway', region(j, 'LLM Gateway'));

        // A figure opens its owner over the same window.
        await region(j, 'LLM Gateway').getByRole('link', { name: /^Requests/ }).click();
        await expect.poll(() => [j.location().pathname, j.param('from'), j.param('to')]).toEqual([consolePath(tenant, '/settings/gateway'), from, to]);
        await j.page.getByRole('link', { name: 'Settings', exact: true }).first().click();
        await expect.poll(() => j.location().pathname).toBe(consolePath(tenant, '/settings'));
        await waitVisible(attention);

        // Account keeps its own page and link.
        const sections = j.page.getByRole('navigation', { name: 'Sections' });
        expect(await sections.getByRole('link', { name: 'Overview', exact: true }).getAttribute('aria-current')).toBe('page');
        await sections.getByRole('link', { name: 'Account', exact: true }).click();
        await expect.poll(() => j.location().pathname).toBe(consolePath(tenant, '/settings/account'));
        await waitVisible(j.page.getByTestId('profile'));
        await j.open(consolePath(tenant, '/settings/account'));
        await waitVisible(j.page.getByTestId('profile'));
      });
    } finally {
      await api.ok('PATCH', '/admin/gateway/governance-policy', { limits: [], budgets: [] });
      await provider.close();
    }
  },
  CASE_TIMEOUT,
);

test(
  'Settings Overview reads once and refuses each section alone',
  async () => {
    const fixture = loadFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const settings = consolePath(tenant, '/settings');
    const role = unique('ov_reader').replaceAll('-', '_');
    await api.ok('PUT', `/access/roles/${role}`, {
      operations: ['gateway', 'bifrost_query', 'github_connections', 'table_expiration'].map((resource) => ({ resource, action: 'read' })),
    });
    const provider = await startProvider();
    onTestFinished(async () => {
      await api.ok('PATCH', '/admin/gateway/governance-policy', { limits: [], budgets: [] });
      await provider.close();
    });
    await needingAttention(api, provider);
    // A cooldown would end between two loads and change what they show.
    type Deployments = { deployments: Array<{ cooling_down: boolean }> };
    const cooling = async () => ((await api.ok('GET', '/admin/gateway/views/deployments')) as Deployments).deployments.some(({ cooling_down }) => cooling_down);
    await expect.poll(cooling, { timeout: 45_000 }).toBe(false);
    const [admin, reader] = [await api.user('overview-cost'), await api.user('overview-reader', [{ role, scope: 'all' }])];
    const settle = async (j: Journey) => {
      await waitVisible(region(j, 'LLM Gateway'));
      await expect.poll(() => j.page.getByText(/^(Loading .*|Checking)…$/).count(), { timeout: 20_000 }).toBe(0);
      await j.recorder.waitForSettled();
    };
    /** Load Overview in a new document and wait until every section has its answer. */
    const cold = async (j: Journey) => {
      j.recorder.reset();
      await j.open(settings);
      await settle(j);
    };

    let whole: Awaited<ReturnType<typeof drawn>> = [];
    await journey(fixture, async (j) => {
      await j.signIn(admin.username, settings);
      await settle(j);

      // Cold entry: the session, then ten reads at once and nothing else, the shell included.
      await cold(j);
      expect(overviewRoutes(j, tenant)).toEqual(EXPECTED_ROUTES);
      const session = j.recorder.byCategory('session');
      expect(session).toHaveLength(1);
      const reads = j.recorder.byCategory('product');
      expect(j.recorder.all().filter(({ category }) => category !== 'module' && category !== 'asset').map(({ path }) => path.split('?')[0]).toSorted()).toEqual(
        [settings, ...[...session, ...reads].map(({ path }) => path.split('?')[0])].toSorted(),
      );
      expect(session.length + reads.length).toBe(11);
      j.recorder.assertProductBudget({ maxRequests: 10, maxWaves: 1, parallelPaths: reads.map(({ path }) => path) });
      for (const { startMs } of reads) expect(startMs).toBeGreaterThanOrEqual(session[0].endMs!);
      console.info(`OVERVIEW_COLD=${JSON.stringify(reads.map(({ method, path, startMs, endMs }) => [method, path, startMs, endMs]))}`);

      // A fresh return reads nothing.
      await j.page.getByRole('link', { name: 'Registry', exact: true }).first().click();
      await expect.poll(() => j.location().pathname).toBe(consolePath(tenant, '/cards'));
      await j.recorder.waitForSettled();
      j.recorder.reset();
      await j.page.getByRole('link', { name: 'Settings', exact: true }).first().click();
      await settle(j);
      expect(j.recorder.byCategory('product')).toEqual([]);
      j.recorder.assertSessionBudget(0);

      // Refusing any one read takes away what it supplied and nothing else, and asks again for none.
      whole = await drawn(j);
      expect([...new Set(whole.map(sourceOf))].toSorted()).toEqual(OVERVIEW_READS.map(([, , what]) => what).toSorted());
      for (const [method, path, what] of OVERVIEW_READS) {
        const match = path === '/usage/summary' ? requestTo(method, `${tenant}${path}`) : requestTo(method, path);
        const refusal = await intercept(j.page, match, answerProblem(403, 'WYRD_PERMISSION_403_DENIED_RBAC'));
        await cold(j);
        expect(await j.page.getByText(/requires|unavailable/).allInnerTexts(), what).toEqual([`${what}: requires more access`]);
        expect(await drawn(j), what).toEqual(whole.filter((each) => sourceOf(each) !== what));
        expect(refusal.hits(), what).toBe(1);
        expect(overviewRoutes(j, tenant), what).toEqual(EXPECTED_ROUTES);
        await refusal.stop();
      }

      // A failing read is retried twice, then by hand, alone.
      const down = await intercept(j.page, requestTo('GET', '/integrations/github'), answerProblem(503, 'WYRD_STORE_503_UNAVAILABLE'), 3);
      await cold(j);
      await waitVisible(j.page.getByText('GitHub status unavailable'));
      expect([down.hits(), j.recorder.byCategory('product').length]).toEqual([3, 12]);
      await j.page.getByRole('button', { name: 'Retry: GitHub status' }).click();
      expect((await figure(j, 'Integrations', 'GitHub')).value).toBe('Connected');
      expect(j.recorder.byCategory('product')).toHaveLength(13);
      await down.stop();

      // Nothing that could need attention was read, so nothing is called healthy.
      const blind = await Promise.all(
        ['/users/invitations', '/views/controls', '/views/deployments'].map((path) =>
          intercept(j.page, requestTo('GET', path), answerProblem(403, 'WYRD_PERMISSION_403_DENIED_RBAC')),
        ),
      );
      await cold(j);
      await waitVisible(region(j, 'Needs attention').getByText('Invitations, budgets and deployments could not be checked.'));
      for (const each of blind) await each.stop();
    });

    // The server's own refusals name what is missing, beside every section this role may read.
    await journey(fixture, async (j) => {
      await j.signIn(reader.username, settings);
      await settle(j);
      await cold(j);
      expect((await j.page.getByText(/requires/).allInnerTexts()).toSorted()).toEqual([
        'Accounts and roles: requires service_accounts:write',
        'Company SSO: requires identity_connections:write',
        'Invitations: requires users:write',
        'Sign-in policy: requires identity_connections:write',
        'Usage: requires usage:read',
      ]);
      const permitted = ['Deployments', 'Budgets', 'Data expiration', 'GitHub status', 'Gateway totals'];
      expect(await drawn(j)).toEqual(whole.filter((each) => permitted.includes(sourceOf(each))));
      expect(overviewRoutes(j, tenant)).toEqual(EXPECTED_ROUTES);
      await captureEverywhere(j, 'workspace-overview-restricted', region(j, 'Needs attention'));
    });
  },
  CASE_TIMEOUT,
);

/* ── Deliveries ────────────────────────────────────────────────────────── */

const notificationsPath = (tenant: string, search: Readonly<Record<string, unknown>> = {}) =>
  consolePath(tenant, '/settings/integrations/notifications', search);
const notificationsTab = (j: Journey, name: string) =>
  j.page.getByRole('navigation', { name: 'Notification views' }).getByRole('button', { name, exact: true });
const deliveryRows = (j: Journey) => j.page.getByRole('table', { name: 'Delivery history' }).locator('tbody tr');
const sendIds = (rows: Locator) => attributes(rows, 'data-send');
const deliveryDetail = (j: Journey) => j.page.getByRole('complementary', { name: 'Delivery details' });
/** What the page has read of what was sent, since the recorder was last reset. */
const deliveryReads = (j: Journey) => ({
  destinations: j.requests('GET', '/destinations').length,
  latest: j.requests('POST', '/destination-deliveries/latest').length,
  history: j.requests('POST', '/destination-deliveries/search').length,
  detail: j.recorder.all().filter(({ method, path }) => method === 'GET' && path.includes('/destination-deliveries/')).length,
  tests: j.requests('POST', '/destination-tests/search').length,
  references: j.requests('POST', '/destination-references/search').length,
});
const NO_READS = { destinations: 0, latest: 0, history: 0, detail: 0, tests: 0, references: 0 };

test(
  'Deliveries page outcomes, keep tests apart and hide unreadable rows',
  async () => {
    const { fixture, deliveries } = deliveriesFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const stored = (await api.ok('GET', '/destinations')).destinations as { destination_id: string; name: string }[];
    const idOf = (name: string) => stored.find((each) => each.name === name)!.destination_id;
    for (const [role, resource] of [
      ['sent_destinations', 'destinations'],
      ['sent_executions', 'executions'],
    ] as const) {
      await api.ok('PUT', `/access/roles/${role}`, { operations: [{ resource, action: 'read' }] });
    }
    const [admin, configured, limited] = await Promise.all([
      api.user('delivery-admin'),
      api.user('delivery-config', [{ role: 'sent_destinations', scope: 'all' }]),
      api.user('delivery-limited', [
        { role: 'sent_destinations', scope: { destination: idOf('audit-trail') } },
        { role: 'sent_executions', scope: 'all' },
      ]),
    ]);

    await journey(fixture, async (j) => {
      // The directory reads its page, then the latest outcome of all it shows at once.
      await j.signIn(admin.username, notificationsPath(tenant));
      const directory = j.page.getByRole('table', { name: 'Destinations' }).locator('tbody tr');
      await expect.poll(() => directory.filter({ hasText: 'audit-trail' }).innerText()).toContain('Delivered');
      await j.recorder.waitForSettled();
      expect(deliveryReads(j)).toEqual({ ...NO_READS, destinations: 1, latest: 1 });

      // History holds one row for each dispatch, newest first, and pages without repeating one.
      const bounds = recentBounds();
      const firstPage = await api.ok('POST', '/destination-deliveries/search', bounds);
      const nextPage = await api.ok('POST', '/destination-deliveries/search', { ...bounds, cursor: firstPage.next_cursor });
      const retained = [firstPage, nextPage].flatMap((each) => (each.items as { dispatch_id: string }[]).map((item) => item.dispatch_id));
      expect(new Set(retained).size).toBe(deliveries.earlier + 3);
      j.recorder.reset();
      await notificationsTab(j, 'Delivery history').click();
      await expect.poll(() => sendIds(deliveryRows(j))).toEqual(retained.slice(0, 50));
      await j.recorder.waitForSettled();
      expect(deliveryReads(j)).toEqual({ ...NO_READS, history: 1 });
      const names = await deliveryRows(j).locator('button span.font-semibold').allInnerTexts();
      expect(names.slice(0, 3).toSorted()).toEqual(['audit-trail', 'payments-on-call', 'release-alerts']);
      expect(new Set(names.slice(3))).toEqual(new Set(['HTTP request']));
      await button(j, 'More deliveries').click();
      await expect.poll(() => sendIds(deliveryRows(j))).toEqual(retained);
      expect(await button(j, 'More deliveries').count()).toBe(0);
      await j.recorder.waitForSettled();
      expect(deliveryReads(j)).toEqual({ ...NO_READS, history: 2 });

      // Selecting a row from the keyboard reads that delivery alone and keeps the focus on it; its message is the binding's own.
      j.recorder.reset();
      const audited = deliveryRows(j).filter({ hasText: 'audit-trail' }).getByRole('button');
      await audited.press('Enter');
      await waitVisible(deliveryDetail(j).getByText('Slack confirmed the message was posted.'));
      await j.recorder.waitForSettled();
      expect(deliveryReads(j)).toEqual({ ...NO_READS, detail: 1 });
      expect(await audited.evaluate((element) => element === document.activeElement)).toBe(true);
      const shown = await deliveryDetail(j).innerText();
      for (const text of ['C-AUDIT', 'Binding override', 'Record {{execution_id}}.']) expect(shown).toContain(text);
      expect(shown).not.toContain('default text');
      const siblings = deliveryDetail(j).getByRole('list', { name: 'Same execution' }).getByRole('listitem');
      expect((await siblings.allInnerTexts()).map((text) => text.split('\n')[0]!.trim()).toSorted()).toEqual(['payments-on-call', 'release-alerts']);

      // Filters narrow the rows, and one that matches nothing says so.
      await pick(j, 'Destination', 'audit-trail');
      await expect.poll(() => deliveryRows(j).count()).toBe(1);
      await pick(j, 'Destination', 'All destinations');
      await expect.poll(() => deliveryRows(j).count()).toBe(deliveries.earlier + 3);

      // A test send is listed apart and adds nothing to deliveries. The view already open before it was sent shows it.
      await notificationsTab(j, 'Test sends').click();
      await waitVisible(j.page.getByText('No test sends in this range'));
      await notificationsTab(j, 'Destinations').click();
      await directory.filter({ hasText: 'audit-trail' }).click();
      const inspector = j.page.getByRole('complementary', { name: 'Destination details' });
      // Its details name the Card that keeps it, and whose message is sent.
      const usedBy = inspector.getByRole('list', { name: 'Used by' }).getByRole('listitem');
      await expect.poll(() => usedBy.allInnerTexts()).toEqual([expect.stringMatching(/^payments-service v1\.0\.0\s+Message override$/)]);
      await directory.filter({ hasText: 'release-alerts' }).click();
      await expect.poll(() => usedBy.allInnerTexts()).toEqual([expect.stringMatching(/^payments-service v1\.0\.0\s+Uses default message$/)]);
      await directory.filter({ hasText: 'audit-trail' }).click();
      await inspector.getByRole('button', { name: 'Test', exact: true }).click();
      await button(j, 'Send test notification').click();
      await waitVisible(j.page.getByText('Slack confirmed that the test message was posted.'));
      await j.page.getByRole('dialog').getByRole('button', { name: 'Close', exact: true }).last().click();
      const tested = async () => ((await api.ok('POST', '/destination-tests/search', recentBounds())).items as unknown[]).length;
      await expect.poll(tested, { timeout: 30_000 }).toBe(1);
      j.recorder.reset();
      await notificationsTab(j, 'Test sends').click();
      const tests = j.page.getByRole('table', { name: 'Test sends' });
      await expect.poll(() => tests.locator('tbody tr').count()).toBe(1);
      for (const text of ['audit-trail', 'Delivered']) expect(await tests.locator('tbody tr').innerText()).toContain(text);
      expect(deliveryReads(j)).toEqual({ ...NO_READS, tests: 1 });
      await captureEverywhere(j, 'delivery-tests', tests);
      await notificationsTab(j, 'Destinations').click();
      await directory.filter({ hasText: 'audit-trail' }).click();
      await inspector.getByRole('button', { name: 'Delivery history' }).click();
      await expect.poll(() => deliveryRows(j).count()).toBe(1);
      expect(j.param('destination')).toBe(idOf('audit-trail'));
    });

    // Reading destinations alone shows their settings, and says outcomes are refused rather than absent.
    await journey(fixture, async (j) => {
      await j.signIn(configured.username, notificationsPath(tenant));
      await waitVisible(j.page.getByText('Latest outcomes unavailable'));
      const row = j.page.getByRole('table', { name: 'Destinations' }).getByRole('row').filter({ hasText: 'audit-trail' });
      expect(await row.innerText()).toContain('Unavailable');
      await row.click();
      await waitVisible(j.page.getByText('References unavailable'));
      expect(await j.page.getByText('payments-service').count()).toBe(0);
      await notificationsTab(j, 'Delivery history').click();
      await waitVisible(j.page.getByText('Delivery history unavailable'));
      expect(await j.page.getByText('No deliveries').count()).toBe(0);
    });

    // One destination's reader sees its deliveries, and neither their siblings nor another's.
    const found = await api.ok('POST', '/destination-deliveries/search', { ...recentBounds(), destination_id: idOf('release-alerts') });
    const [other] = found.items as { dispatch_id: string }[];
    await journey(fixture, async (j) => {
      await j.signIn(limited.username, notificationsPath(tenant, { view: 'history' }));
      await expect.poll(() => deliveryRows(j).count()).toBe(1);
      await deliveryRows(j).click();
      await waitVisible(deliveryDetail(j).getByText('C-AUDIT'));
      expect(await deliveryDetail(j).getByText('Same execution').count()).toBe(0);
      await j.open(notificationsPath(tenant, { view: 'history', delivery: other!.dispatch_id }));
      await waitVisible(j.page.getByText('This delivery could not be read'));
      expect(await j.page.getByText('release-alerts').count()).toBe(0);
    });
  },
  CASE_TIMEOUT,
);

test(
  'Deliveries retry the target they froze and stop at a disabled destination',
  async () => {
    const { fixture, deliveries } = deliveriesFixture();
    const api = await TenantApi.open(fixture);
    const tenant = api.tenant.key;
    const admin = await api.user('delivery-retry');
    const found = (await api.ok('GET', '/destinations')).destinations as { destination_id: string; name: string }[];

    await journey(fixture, async (j) => {
      const replies: Promise<string>[] = [];
      j.page.on('response', (response) => {
        if (response.url().includes('/destination-deliveries')) replies.push(response.text().catch(() => ''));
      });
      const directory = j.page.getByRole('table', { name: 'Destinations' }).locator('tbody tr');
      const inspector = j.page.getByRole('complementary', { name: 'Destination details' });
      const editing = j.page.getByRole('complementary', { name: 'Destination editor' });
      const outcomes = async () =>
        Object.fromEntries(
          await Promise.all(
            ['audit-trail', 'payments-on-call', 'release-alerts'].map(async (name) => {
              const [, , , outcome] = (await directory.filter({ hasText: name }).innerText()).split(/[\n\t]+/).map((cell) => cell.trim());
              return [name, outcome];
            }),
          ),
        );
      await j.signIn(admin.username, notificationsPath(tenant));
      await expect.poll(outcomes, { timeout: 15_000 }).toEqual({
        'audit-trail': 'Delivered',
        'payments-on-call': 'Retry scheduled',
        'release-alerts': 'Retry scheduled',
      });
      await captureEverywhere(j, 'delivery-destinations', directory);

      // Between attempts, one destination moves to another route and message, and the other is disabled.
      await directory.filter({ hasText: 'payments-on-call' }).click();
      await inspector.getByRole('button', { name: 'Edit' }).click();
      await editing.getByLabel('Route').fill('payments-primary');
      await editing.getByLabel('Default summary').fill('An edited summary.');
      await editing.getByRole('button', { name: 'Save changes' }).click();
      await waitVisible(j.page.getByText('payments-on-call saved.'));
      await directory.filter({ hasText: 'release-alerts' }).click();
      await inspector.getByRole('button', { name: 'Disable' }).click();
      await waitVisible(j.page.getByText('release-alerts disabled.'));

      await notificationsTab(j, 'Delivery history').click();
      await deliveryRows(j).filter({ hasText: 'payments-on-call' }).click();
      const waiting = deliveryDetail(j);
      await waitVisible(waiting.getByText('This retry keeps the original target and message.'));
      const text = await waiting.innerText();
      for (const part of ['PagerDuty was temporarily unable to take this. Wyrd will retry it automatically.', 'provider_transient', 'payments-east', 'Current route', 'payments-primary']) {
        expect(text).toContain(part);
      }
      expect(text).not.toContain('An edited summary.');
      expect(await waiting.getByRole('button', { name: /^(retry|send|resend)/i }).count()).toBe(0);
      const dispatch = j.param('delivery');
      await captureEverywhere(j, 'delivery-history', waiting, true);

      const retried = await fetch(deliveries.retryUrl, { method: 'POST' });
      expect(retried.status).toBe(204);
      const settled = async () =>
        ((await api.ok('GET', `/destination-deliveries/${dispatch}`)).attempts as { outcome: string }[]).map((each) => each.outcome);
      await expect.poll(settled, { timeout: 30_000 }).toEqual(['delivered', 'retrying']);

      // The same dispatch was accepted at the target it froze.
      await j.page.reload();
      await waitVisible(waiting.getByText('PagerDuty accepted the event.'));
      expect(j.param('delivery')).toBe(dispatch);
      const accepted = await waiting.innerText();
      expect(accepted).toContain('payments-east');
      expect(await waiting.getByRole('list', { name: 'Attempts' }).getByRole('listitem').count()).toBe(2);

      // The disabled one stopped without another send, and is named as the reason.
      await waiting.getByRole('button', { name: /^release-alerts/ }).click();
      await waitVisible(waiting.getByText('The destination was disabled or removed. Nothing was sent. Wyrd will not retry it.'));
      expect(await waiting.innerText()).toContain('destination_unavailable');

      // It appears wherever the outcome does, and no reply held what the provider said.
      await pick(j, 'Outcome', 'Failed');
      await expect.poll(() => deliveryRows(j).locator('button span.font-semibold').allInnerTexts()).toEqual(['release-alerts']);
      await notificationsTab(j, 'Destinations').click();
      await expect.poll(outcomes, { timeout: 15_000 }).toEqual({
        'audit-trail': 'Delivered',
        'payments-on-call': 'Accepted',
        'release-alerts': 'Failed',
      });

      // Fifty destinations sorted before it push it off the first page; history still names it and its current route.
      const channel = { kind: 'slack', connection: 'ops-slack', channel_id: 'C-FILLER', text: 'filler' };
      for (let index = 0; index < 50; index += 1) {
        await api.ok('POST', '/destinations', { name: `aaa-${String(index).padStart(2, '0')}`, channel });
      }
      const moved = found.find((each) => each.name === 'payments-on-call')!.destination_id;
      await j.open(notificationsPath(tenant, { destination: moved }));
      await waitVisible(inspector.getByText('payments-primary'));
      expect(await directory.count()).toBe(50);
      expect(await directory.filter({ hasText: 'payments-on-call' }).count()).toBe(0);
      j.recorder.reset();
      await inspector.getByRole('button', { name: 'Delivery history' }).click();
      await expect.poll(() => sendIds(deliveryRows(j))).toEqual([dispatch]);
      await waitVisible(j.page.getByRole('button', { name: /^Destination payments-on-call/ }));
      await deliveryRows(j).getByRole('button').press('Enter');
      const currentRoute = waiting.getByText('Current route').locator('..').getByText('payments-primary');
      await waitVisible(currentRoute);
      await j.recorder.waitForSettled();
      expect(deliveryReads(j)).toEqual({ ...NO_READS, history: 1, detail: 1 });
      // A link to the delivery alone reads its destination too.
      await j.open(notificationsPath(tenant, { view: 'history', delivery: dispatch }));
      await waitVisible(currentRoute);
      expect((await Promise.all(replies)).join('')).not.toContain('raw-provider-body');
    });
  },
  CASE_TIMEOUT,
);
