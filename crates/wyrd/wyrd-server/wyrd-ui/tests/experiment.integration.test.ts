/**
 * An Experiment's recorded Runs in a real Chromium against a bound Rust
 * `WyrdTestServer`.
 *
 * `pg_experiment_ui_e2e.rs` (`experiment_ui_journey`) records every Run, file
 * and table through the SDK in two workspaces, then runs this file with the
 * `WYRD_UI_EXPERIMENT` fixture. A held or refused reply is the only thing
 * replaced here, and only where a case says so.
 */
import { readFile } from 'node:fs/promises';
import { join } from 'node:path';
import { chromium, type Browser, type BrowserContext, type Locator, type Page } from 'playwright';
import { afterAll, beforeAll, expect, test } from 'vitest';
import { consolePath, waitVisible } from './support/board';
import { browserContext, createHumanUser, exchangeApiKey, submitPasswordLogin } from './support/browser';
import { readSamples } from './support/charts';
import { answerProblem, holdRequest, holdResponse, intercept, requestTo } from './support/holds';
import { SpaRequestRecorder } from './support/recorder';

type CardFixture = { kind: string; name: string; version: string; uid: string };
type RunFixture = { runId: string; runName: string };
type Fixture = {
  origin: string;
  tenantA: {
    key: string;
    adminKey: string;
    experiment: CardFixture;
    modelV1: CardFixture;
    trialAlpha: RunFixture & {
      populatedTable: string;
      emptyTable: string;
      files: {
        plotPng: string;
        plotSecondPng: string;
        pdf: string;
        csv: string;
        json: string;
        text: string;
        html: string;
        binary: string;
        replacedTable: string;
        textContent: string;
        binaryHex: string;
        batchCount: number;
      };
    };
    trialBeta: RunFixture;
    trialLive: RunFixture;
    tiedRuns: RunFixture[];
    needleRun: RunFixture;
    totalRuns: number;
  };
  tenantB: { key: string; adminKey: string; experiment: CardFixture; runId: string; runName: string; filePath: string };
};

const fixture = JSON.parse(process.env.WYRD_UI_EXPERIMENT ?? 'null') as Fixture | null;
if (!fixture?.origin || !fixture.tenantA || !fixture.tenantB) throw new Error('WYRD_UI_EXPERIMENT fixture is missing required fields');
const { origin, tenantA: A, tenantB: B } = fixture;
const { trialAlpha: alpha, trialBeta: beta, trialLive: live } = A;
const PASSWORD = 'experiment-journey-passphrase-1';
const CASE_TIMEOUT = 180_000;
const POLL = { timeout: 20_000 };

let chrome: Browser;

beforeAll(async () => {
  chrome = await chromium.launch();
  await Promise.all([
    createHumanUser(origin, A.key, A.adminKey, 'runs-reader', PASSWORD, [{ role: 'admin', scope: 'all' }]),
    createHumanUser(origin, A.key, A.adminKey, 'runs-denied', PASSWORD, []),
    createHumanUser(origin, B.key, B.adminKey, 'runs-foreign', PASSWORD, [{ role: 'admin', scope: 'all' }]),
  ]);
}, CASE_TIMEOUT);

afterAll(async () => {
  await chrome?.close();
});

type Search = Readonly<Record<string, unknown>>;

/** The page of tenant A's Experiment as `workspace` would open it. */
const runsPath = (search: Search = {}, workspace = A.key) => {
  const { kind, name, version } = A.experiment;
  return consolePath(workspace, '/cards/detail', { kind, name, version, ...search });
};

class Visit {
  readonly recorder: SpaRequestRecorder;
  constructor(
    readonly context: BrowserContext,
    readonly page: Page,
  ) {
    this.recorder = new SpaRequestRecorder(page, origin);
  }

  async open(path: string) {
    await this.page.goto(`${origin}${path}`);
  }

  /** The value the link holds for `key`. */
  link(key: string): string | null {
    return new URL(this.page.url()).searchParams.get(key);
  }

  region(name: string | RegExp): Locator {
    return this.page.getByRole('region', { name, exact: true });
  }

  button(name: string | RegExp): Locator {
    return this.page.getByRole('button', { name, exact: true });
  }

  async view(name: string) {
    await this.page.getByRole('navigation', { name: 'Run views' }).getByRole('button', { name, exact: true }).click();
  }

  /** Opens another Run with the switcher. */
  async switchTo(run: RunFixture) {
    await this.button(/^Run /).click();
    await this.page.getByRole('button', { name: new RegExp(`^${run.runName}`) }).click();
  }

  /** Every product request sent since the last call, once the page has settled, with the most waves they may take. */
  async reads(maxWaves: number): Promise<string[]> {
    await this.recorder.waitForSettled();
    this.recorder.assertProductBudget({ maxWaves });
    const sent = this.recorder
      .byCategory('product')
      .map(({ method, path }) => `${method} ${path.split('?')[0].replace(`/v1/tenants/${A.key}/`, '')}`)
      .map((read) => read.replace(alpha.runId, 'ALPHA').replace(beta.runId, 'BETA').replace(live.runId, 'LIVE').replace('experiments/runs/', ''));
    this.recorder.reset();
    return sent.sort();
  }

  rowIds(table: string): Promise<string[]> {
    return this.page
      .getByRole('table', { name: table, exact: true })
      .locator('tbody tr')
      .evaluateAll((rows) => rows.map((row) => row.getAttribute('data-run-id') ?? ''));
  }

  /** The cells of the row headed `head`. */
  cells(table: string, head: string): Promise<string[]> {
    return this.page
      .getByRole('table', { name: table, exact: true })
      .locator('tr', { has: this.page.getByRole('rowheader', { name: head, exact: true }) })
      .locator('td')
      .allInnerTexts();
  }

  /** The page fits its viewport at each width; with `WYRD_UI_CAPTURE_DIR` set it is also pictured in both themes. */
  async fits(name: string) {
    const directory = process.env.WYRD_UI_CAPTURE_DIR;
    for (const width of [1440, 1280, 390]) {
      await this.page.setViewportSize({ width, height: 900 });
      await expect
        .poll(() => this.page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth), { message: `${name} at ${width}px` })
        .toBeLessThanOrEqual(0);
      if (!directory) continue;
      for (const mode of ['light', 'dark']) {
        await this.page.evaluate((dark) => document.documentElement.classList.toggle('dark', dark), mode === 'dark');
        // The theme transition and the charts' resize have settled.
        await this.page.waitForTimeout(400);
        await this.page.screenshot({ path: join(directory, `runs-${name}-${mode}-${width}.png`) });
      }
    }
    await this.page.evaluate(() => document.documentElement.classList.remove('dark'));
    await this.page.setViewportSize(browserContext.viewport);
  }
}

/** Runs `journey` as `username`, signed in and arrived at `path`, and requires a page free of uncaught errors. */
async function visit(username: string, path: string, journey: (v: Visit) => Promise<void>, workspace = A.key) {
  const context = await chrome.newContext(browserContext);
  try {
    const page = await context.newPage();
    page.setDefaultTimeout(20_000);
    const errors: string[] = [];
    page.on('pageerror', ({ message }) => errors.push(message));
    await page.goto(`${origin}/t/${workspace}/login`);
    await submitPasswordLogin(page, username, PASSWORD);
    await page.waitForURL((url) => !url.pathname.endsWith('/login'));
    await page.waitForLoadState('networkidle');
    const v = new Visit(context, page);
    await v.open(path);
    await journey(v);
    expect(errors).toEqual([]);
  } finally {
    await context.close();
  }
}

/** What loading the document reads for the Card page itself: its exact Card and who is signed in. */
const CARD_PAGE = ['GET cards/by-ref', 'GET principals/me'];

/** Sends `body` to, or without one reads, an operation on tenant A's Runs as its administrator. */
async function asAdmin(path: string, body?: unknown) {
  const response = await fetch(`${origin}/v1/tenants/${A.key}/experiments/runs/${path}`, {
    method: body === undefined ? 'GET' : 'POST',
    headers: { 'content-type': 'application/json', 'x-wyrd-access-token': `Bearer ${await exchangeApiKey(origin, A.adminKey)}` },
    ...(body !== undefined && { body: JSON.stringify(body) }),
  });
  const text = await response.text();
  expect(response.status, text).toBeLessThan(300);
  return JSON.parse(text);
}

/** One curve as a keyboard user reads it. */
const curve = async (scope: Locator, label: string, run: string) =>
  (await readSamples(scope.getByLabel(label, { exact: true }))).flatMap(({ values }) => values[run] ?? []);

/** Press Download and return the bytes Chromium saved, after checking the headers they were served with. */
async function download(v: Visit): Promise<string> {
  const saved = v.page.waitForEvent('download');
  const served = v.context.waitForEvent('response', (response) => response.request().resourceType() === 'document' || /attachment/.test(response.headers()['content-disposition'] ?? ''));
  await v.button('Download').click();
  const [file, response] = await Promise.all([saved, served]);
  expect(await response.headerValue('x-content-type-options')).toBe('nosniff');
  expect(await response.headerValue('content-disposition')).toMatch(/^attachment/);
  return (await readFile(await file.path())).toString('hex');
}

test(
  'browse Runs, open one Run, compare selected Runs, every Run tab, and refresh live updates',
  async () => {
    await visit('runs-reader', runsPath(), async (v) => {
      const row = (run: RunFixture) => v.page.locator(`tr[data-run-id="${run.runId}"]`);
      await waitVisible(row(alpha));
      expect(await v.reads(2)).toEqual([...CARD_PAGE, 'POST search']);
      expect((await v.rowIds('Recorded Runs')).length).toBe(50);
      // A Run still recording is provisional, zero is a value, and nothing recorded is neither.
      expect(await row(live).innerText()).toContain('Provisional');
      expect(await row(alpha).innerText()).not.toContain('Provisional');
      const falseAlarms = async (run: RunFixture) => (await row(run).locator('td').nth(6).innerText()).trim();
      expect(await v.page.getByRole('columnheader', { name: 'false_alarms' }).count()).toBe(1);
      expect([await falseAlarms(alpha), await falseAlarms(beta)]).toEqual(['0', '—']);
      await v.fits('list');

      // Selecting reads nothing; comparing costs two requests, one after the other.
      await v.page.getByLabel('Select trial-beta', { exact: true }).check();
      expect(await v.button('Compare').isDisabled()).toBe(true);
      await v.page.getByLabel('Select trial-alpha', { exact: true }).check();
      expect(await v.reads(0)).toEqual([]);
      await v.button('Compare').click();
      const compared = () =>
        v.page.getByRole('list', { name: 'Compared Runs' }).getByRole('listitem').evaluateAll((items) => items.map((item) => item.getAttribute('data-run-id')));
      await expect.poll(compared, POLL).toEqual([beta.runId, alpha.runId]);
      expect(await v.reads(2)).toEqual(['POST compare', 'POST metric-histories']);

      const showsBoth = async () => {
        await v.recorder.waitForSettled();
        expect(JSON.parse(v.link('runs') ?? '[]')).toEqual([beta.runId, alpha.runId]);
        expect(await compared()).toEqual([beta.runId, alpha.runId]);
        const history = v.page.getByRole('figure', { name: 'val_auc', exact: true });
        expect(await curve(history, 'val_auc by step', alpha.runId)).toEqual([0.72, 0.79, 0.85, 0.89, 0.92]);
        expect(await curve(history, 'val_auc by step', beta.runId)).toEqual([0.68, 0.74, 0.79, 0.83]);
        const [reference, other] = await v.cells('Latest metric values', 'val_auc');
        expect(reference).toMatch(/^0\.83\s+step 4$/);
        expect(other).toMatch(/^0\.92\s+Δ \+0\.09\s+step 5$/);
        expect(await v.cells('Latest metric values', 'false_alarms')).toEqual(['Not recorded', expect.stringMatching(/^0\s+step 5$/)]);
        const [slow, fast] = await v.cells('Parameters', 'learning_rate');
        expect([slow, fast]).toEqual([expect.stringContaining('0.05'), expect.stringContaining('0.025')]);
      };
      await showsBoth();
      await v.fits('compare');
      await v.page.reload();
      await expect.poll(compared, POLL).toEqual([beta.runId, alpha.runId]);
      await v.recorder.waitForSettled();
      await showsBoth();

      // Curves that cannot be read take neither the comparison nor the selection with them.
      const refusal = await intercept(v.page, requestTo('POST', '/metric-histories'), answerProblem(403, 'WYRD_PERMISSION_403_DENIED_RBAC'));
      await v.button('Refresh').click();
      await waitVisible(v.page.getByText('val_auc of trial-alpha unavailable'));
      expect(await compared()).toEqual([beta.runId, alpha.runId]);
      expect(await v.cells('Latest metric values', 'val_loss')).toEqual([expect.stringContaining('0.44'), expect.stringContaining('0.27')]);
      await refusal.stop();
      await v.button('Refresh').click();
      await expect.poll(() => v.page.getByText('val_auc of trial-alpha unavailable').count(), POLL).toBe(0);
      await showsBoth();

      // One Run, view by view.
      await v.page.getByRole('list', { name: 'Compared Runs' }).getByRole('link', { name: 'trial-alpha' }).click();
      await waitVisible(v.page.getByText('Primary trial with full artifacts, tables, and hardware'));
      expect(await curve(v.page.locator('main'), 'val_loss by step', alpha.runId)).toEqual([0.61, 0.48, 0.39, 0.31, 0.27]);
      await v.fits('overview');

      await v.view('Metrics');
      await v.page.getByRole('list', { name: 'Metrics' }).getByRole('button', { name: /val_auc/ }).click();
      await waitVisible(v.region('Metric val_auc'));
      await v.fits('metrics');
      await v.button('Table').click();
      const points = v.page.getByRole('table', { name: 'Points of val_auc' }).locator('tbody tr');
      await expect.poll(async () => (await points.locator('td:nth-child(-n+2)').allInnerTexts()).join(' '), POLL).toBe('1 0.72 2 0.79 3 0.85 4 0.89 5 0.92');

      await v.view('Parameters');
      const parameters = v.page.getByRole('table', { name: 'Parameters', exact: true });
      await waitVisible(parameters);
      expect(await v.cells('Parameters', 'max_depth')).toEqual(['int', '8']);
      expect(await v.cells('Parameters', 'early_stopping')).toEqual(['bool', 'true']);
      expect((await v.cells('Parameters', 'schedule')).join(' ')).toContain('"decay":"cosine"');
      expect(await parameters.locator('input, textarea, select, [contenteditable]').count(), 'parameters are read-only').toBe(0);
      await v.fits('parameters');

      await v.view('Hardware');
      const memory = v.region('Memory size');
      await waitVisible(memory);
      expect(await memory.locator('[data-series]').first().innerText()).toMatch(/\d GiB/);
      await v.fits('hardware');

      await v.view('Lineage');
      const judgments = v.page.getByRole('table', { name: 'Model judgments' }).locator('tbody tr');
      await waitVisible(judgments);
      expect(await judgments.count()).toBe(1);
      expect(await judgments.innerText()).toMatch(/Pass[\s\S]*churn-model@1\.0\.0[\s\S]*accuracy-gate/i);
      const cards = v.page.getByRole('list', { name: 'Linked Cards' });
      expect((await cards.getByRole('link').allInnerTexts()).sort()).toEqual([
        expect.stringMatching(/^churn-dataset/),
        expect.stringMatching(/^churn-model.*1\.0\.0/),
      ]);
      await v.fits('lineage');

      // A Run recorded without hardware says so and asks for no sample; the selection stays.
      await v.view('Hardware');
      await waitVisible(memory);
      await v.recorder.waitForSettled();
      v.recorder.reset();
      await v.switchTo(beta);
      await waitVisible(v.page.getByText('Hardware recording was off'));
      expect(await v.reads(1)).toEqual([]);
      expect(JSON.parse(v.link('runs') ?? '[]')).toEqual([beta.runId, alpha.runId]);
      await v.page.goBack();
      await waitVisible(memory);
      expect(v.link('run')).toBe(alpha.runId);

      // A running Run shows what it records next once refreshed.
      await v.open(runsPath({ run: live.runId }));
      const auc = v.page.getByRole('figure', { name: 'val_auc', exact: true });
      await waitVisible(auc.getByText('0.8', { exact: true }));
      await waitVisible(v.page.getByText('Provisional'));
      await asAdmin(`${live.runId}/records`, {
        idempotency_key: crypto.randomUUID(),
        metrics: [{ name: 'val_auc', value: 0.945, step: 3, timestamp: new Date().toISOString() }],
      });
      await expect
        .poll(async () => {
          await v.button('Refresh').click();
          await v.recorder.waitForSettled();
          return auc.locator('figcaption').innerText();
        }, POLL)
        .toMatch(/0\.945\s+at step 3/);
      expect(await curve(auc, 'val_auc by step', live.runId)).toEqual([0.75, 0.8, 0.945]);
    });
  },
  CASE_TIMEOUT,
);

test(
  'inspect plots, stored files and native tables of one Run',
  async () => {
    const { files } = alpha;
    await visit('runs-reader', runsPath({ run: alpha.runId, view: 'plots' }), async (v) => {
      const plots = v.page.getByRole('list', { name: 'Plots' });
      const drawn = () => plots.locator('img').evaluateAll((all) => all.filter((each) => (each as HTMLImageElement).naturalWidth > 0).length);
      await expect.poll(drawn, POLL).toBe(2);
      expect(await plots.locator('[data-plot]').evaluateAll((all) => all.map((each) => each.getAttribute('data-plot')))).toEqual([files.plotSecondPng, files.plotPng]);
      await v.fits('plots');
      await plots.getByRole('link', { name: 'Open roc-curve.png in Artifacts' }).click();
      const file = (path: string) => v.region(`File ${path}`);
      await waitVisible(file(files.plotPng).locator('img'));

      /** Opens the file at `path` from the listing. */
      const open = async (path: string) => {
        await v.region('Files').getByTitle(path, { exact: true }).click();
        await waitVisible(file(path));
        await expect.poll(() => file(path).getByText(/^Loading/).count(), POLL).toBe(0);
        return file(path);
      };
      expect(await (await open(files.pdf)).getByText('Preview refused').count()).toBe(0);
      expect(await (await open(files.csv)).innerText()).toContain('0.715');
      expect(await (await open(files.json)).innerText()).toMatch(/churn-model\s+1\.0\.0\s+64\s+32\s+1/);
      expect((await (await open(files.text)).locator('pre').innerText()).trimEnd()).toBe(files.textContent.trimEnd());
      expect(await download(v)).toBe(Buffer.from(files.textContent).toString('hex'));
      await v.fits('artifacts');

      // Stored HTML opens as source, and as a page it can neither run a script nor reach this one.
      const html = await open(files.html);
      expect(await html.locator('pre').innerText()).toContain('window.__wyrdXssExecuted = true');
      await html.getByRole('group', { name: 'Show HTML as' }).getByRole('button', { name: 'Page' }).click();
      const frame = html.locator('iframe');
      await waitVisible(html.frameLocator('iframe').getByRole('heading', { name: 'Sandbox Probe' }));
      expect(await frame.getAttribute('sandbox')).toBe('');
      const inside = await (await frame.elementHandle())?.contentFrame();
      expect(await inside?.title()).toBe('Sandbox');
      expect(await v.page.title()).not.toBe('PWNED');
      expect(await v.page.evaluate(() => '__wyrdXssExecuted' in window)).toBe(false);

      const binary = await open(files.binary);
      await waitVisible(binary.getByText('No preview'));
      expect(await binary.locator('pre, table, img').count()).toBe(0);
      expect(await download(v)).toBe(files.binaryHex);

      // A path that came to hold a file is no longer a table.
      const tables = v.page.getByRole('list', { name: 'Run tables' });
      expect((await tables.getByRole('button').allInnerTexts()).sort()).toEqual(['empty_audit', 'predictions']);
      await open(files.replacedTable);
      expect(await download(v)).toBe(Buffer.from('now a file\n').toString('hex'));

      // A table reply that arrives after the reader moved on changes nothing.
      const late = await holdResponse(v.page, requestTo('POST', '/table-preview'));
      await tables.getByRole('button', { name: 'predictions' }).click();
      expect((await late.fetched).status).toBe(200);
      const readme = await open(files.text);
      late.release();
      await late.outcome;
      await v.recorder.waitForSettled();
      expect((await readme.locator('pre').innerText()).trimEnd()).toBe(files.textContent.trimEnd());
      expect(await v.region('Table predictions').count()).toBe(0);

      await tables.getByRole('button', { name: 'predictions' }).click();
      const rows = v.page.getByRole('table', { name: 'Rows of predictions' }).locator('tbody tr');
      await waitVisible(rows);
      const shown = await rows.evaluateAll((all) => all.map((each) => [...each.querySelectorAll('td')].slice(1).map((cell) => cell.textContent ?? '')));
      expect(shown.map(([label, score]) => [label, Number(score).toFixed(2)]).sort()).toEqual(
        Array.from({ length: 6 }, (_, index) => [`alpha-000${index}`, (0.5 + 0.05 * index).toFixed(2)]),
      );
      await v.fits('table');
      await tables.getByRole('button', { name: 'empty_audit' }).click();
      await waitVisible(v.page.getByText('This Run wrote no rows.'));
      expect(await v.page.getByRole('table', { name: 'Rows of empty_audit' }).getByRole('columnheader').allInnerTexts()).toEqual([
        '#',
        expect.stringMatching(/^label /),
        expect.stringMatching(/^score /),
      ]);

      // A file stored long ago takes a table's path between the page's two reads: the later reference is what opens.
      const output = async (run: string, path: string) => (await asAdmin(`${run}/artifacts?path=${encodeURIComponent(path)}`)).items.at(0);
      const [{ table_uid, table_name }, { storage_path }] = [await output(alpha.runId, 'predictions'), await output(alpha.runId, files.text)];
      const bind = async (artifact: { kind: string; [field: string]: string }) => {
        await asAdmin(`${live.runId}/records`, { idempotency_key: crypto.randomUUID(), artifacts: [{ path: 'handover', ...artifact }] });
        await expect.poll(async () => (await output(live.runId, 'handover'))?.kind, POLL).toBe(artifact.kind);
      };
      await bind({ kind: 'table', table_uid, table_name });
      const [table] = (await asAdmin(`${live.runId}/tables`, {})).items;
      const listing = await holdRequest(v.page, requestTo('GET', `/${live.runId}/files`));
      await v.open(runsPath({ run: live.runId, view: 'artifacts', path: 'handover' }));
      await listing.arrived;
      await waitVisible(v.region('Table handover'));
      await bind({ kind: 'file', storage_path });
      listing.release();
      expect((await file('handover').locator('pre').innerText()).trimEnd()).toBe(files.textContent.trimEnd());
      expect(await v.region('Table handover').count()).toBe(0);
      const [stored] = (await asAdmin(`${live.runId}/files`)).items;
      expect(Date.parse(stored.recorded_at), 'storage time cannot order the two').toBeLessThan(Date.parse(table.recorded_at));
    });
  },
  CASE_TIMEOUT,
);

test(
  'bounded pages, search, reuse, direct links and late replies',
  async () => {
    const { files } = alpha;
    await visit('runs-reader', runsPath(), async (v) => {
      const table = v.page.getByRole('table', { name: 'Recorded Runs' });
      const ids = () => v.rowIds('Recorded Runs');
      /** Every page of the listing as it now stands, each read with one request. */
      const walk = async () => {
        const pages = [await ids()];
        while (await v.button('Next page').count()) {
          await v.recorder.waitForSettled();
          v.recorder.reset();
          const before = v.page.url();
          await v.button('Next page').click();
          await v.page.waitForURL((url) => url.href !== before);
          await waitVisible(table);
          expect(await v.reads(1)).toEqual(['POST search']);
          pages.push(await ids());
        }
        return pages;
      };
      await waitVisible(table);
      const newest = await walk();
      expect(newest.map((page) => page.length)).toEqual([50, A.totalRuns - 50]);
      expect(new Set(newest.flat()).size).toBe(A.totalRuns);
      expect(newest[1]).toContain(A.needleRun.runId);
      await v.page.reload();
      await waitVisible(table);
      expect(await ids(), 'a page link opens the same page').toEqual(newest[1]);

      // Runs with the same metric value are split between pages without loss or repeat.
      await v.page.getByRole('columnheader', { name: 'val_auc' }).getByRole('button').click();
      await v.page.waitForURL((url) => url.searchParams.get('sort') === 'desc:metric:val_auc' && !url.searchParams.has('after'));
      await waitVisible(table);
      await v.recorder.waitForSettled();
      const ranked = await walk();
      expect(new Set(ranked.flat()).size).toBe(A.totalRuns);
      expect(ranked.flat().length).toBe(A.totalRuns);
      expect(ranked[0]).toEqual(expect.arrayContaining(A.tiedRuns.map(({ runId }) => runId)));

      // A search looks at this page without a request; a status is asked of the server.
      await v.open(runsPath());
      await waitVisible(table);
      await v.recorder.waitForSettled();
      v.recorder.reset();
      await v.page.getByLabel('Search this page').fill('trial-');
      await expect.poll(ids).toHaveLength(3);
      await v.page.getByLabel('Search this page').fill('needle');
      await waitVisible(v.page.getByText('No matching Runs on this page'));
      await v.page.getByLabel('Search this page').fill('');
      expect(await v.reads(0)).toEqual([]);
      await v.button(/^Status /).click();
      await v.page.getByRole('option', { name: 'Running', exact: true }).click();
      await expect.poll(ids, POLL).toEqual([live.runId]);
      expect(await v.reads(1)).toEqual(['POST search']);
      await v.page.goBack();
      await expect.poll(ids, POLL).toHaveLength(50);
      await v.page.goForward();
      await expect.poll(ids, POLL).toEqual([live.runId]);

      // A Run opened by its link reads itself and the switcher together, then its curves; the next views reuse them.
      await v.recorder.waitForSettled();
      v.recorder.reset();
      await v.open(runsPath({ run: alpha.runId }));
      await waitVisible(v.page.getByText('Primary trial with full artifacts, tables, and hardware'));
      expect(await v.reads(4)).toEqual(['GET ALPHA', ...CARD_PAGE, 'POST metric-histories', 'POST search']);
      await v.view('Metrics');
      await waitVisible(v.page.getByRole('list', { name: 'Metrics' }));
      await v.view('Parameters');
      expect(await v.reads(0)).toEqual([]);
      await v.view('Artifacts');
      await waitVisible(v.page.getByRole('list', { name: 'Run tables' }));
      expect(await v.reads(1), 'a listing opens nothing by itself').toEqual(['GET ALPHA/files', 'POST ALPHA/tables']);

      // Files page by path, search looks at every path, and a link finds a file no loaded page lists.
      const listedFiles = () => v.region('Files').getByRole('listitem').getByRole('button').evaluateAll((all) => all.map((each) => each.getAttribute('title')));
      const firstFiles = await listedFiles();
      await v.region('Files').getByRole('button', { name: 'Next page' }).click();
      await waitVisible(v.region('Files').getByRole('button', { name: 'First page' }));
      await v.recorder.waitForSettled();
      const nextFiles = await listedFiles();
      expect(firstFiles).toHaveLength(50);
      expect(new Set([...firstFiles, ...nextFiles]).size).toBe(files.batchCount + 9);
      await v.page.getByLabel('Search file paths').fill('item-060');
      await v.button('Search').click();
      await expect.poll(listedFiles, POLL).toEqual(['z-batch/item-060.txt']);
      await v.recorder.waitForSettled();
      v.recorder.reset();
      await v.open(runsPath({ run: alpha.runId, view: 'artifacts', path: 'z-batch/item-060.txt' }));
      await waitVisible(v.region('File z-batch/item-060.txt').locator('pre').getByText('batch item 060'));
      expect(await v.reads(5), 'the listed pages, then the exact path in both, then its preview').toEqual([
        'GET ALPHA/files',
        'GET ALPHA/files',
        ...CARD_PAGE,
        'POST ALPHA/tables',
        'POST ALPHA/tables',
        'POST cards/preview',
        'POST search',
      ]);
      await v.page.getByLabel('Search file paths').fill('no such path');
      await v.button('Search').click();
      await waitVisible(v.page.getByText('No file path contains this text.'));

      // Of the curves drawn together, only the one with more points is read on.
      await v.open(runsPath({ view: 'compare', runs: [alpha.runId, live.runId] }));
      await waitVisible(v.button('Load more points'));
      await v.recorder.waitForSettled();
      v.recorder.reset();
      await v.button('Load more points').click();
      await expect.poll(() => v.button('Load more points').count(), POLL).toBe(0);
      expect(await v.reads(1)).toEqual(['GET LIVE/metrics/sweep']);
      await v.open(runsPath({ run: live.runId, view: 'metrics', metric: 'sweep' }));
      await waitVisible(v.page.getByText(/200 points loaded/));
      // Points still on their way when the reader leaves are no longer asked for.
      const left = await holdResponse(v.page, requestTo('GET', '/metrics/sweep'));
      await v.button('Load more points').click();
      expect((await left.fetched).status).toBe(200);
      await v.view('Parameters');
      expect(await left.outcome).toBe('aborted');
      left.release();
      await v.page.goBack();
      await waitVisible(v.page.getByText(/200 points loaded/));
      await v.button('Load more points').click();
      await waitVisible(v.page.getByText(/250 points loaded/));

      // Judgments are read for at most twenty Models at once.
      const asked: string[][] = [];
      v.page.on('request', (request) => {
        if (requestTo('POST', '/verification/search')(request)) asked.push((request.postDataJSON() as { filters: { subject_card_uids: string[] } }).filters.subject_card_uids);
      });
      await v.view('Lineage');
      await waitVisible(v.page.getByText('No judgment was recorded in this range.'));
      await v.button(/^Models /).click();
      await v.page.getByRole('option', { name: 'Models 21–21' }).click();
      await expect.poll(() => asked.map((uids) => uids.length), POLL).toEqual([20, 1]);
      expect(new Set(asked.flat()).size).toBe(21);

      // A Run's reply that arrives after the reader opened another does not replace it.
      await v.open(runsPath({ run: live.runId }));
      await waitVisible(v.page.getByText('Active running trial for live refresh verification'));
      const late = await holdResponse(v.page, requestTo('GET', `/experiments/runs/${alpha.runId}`));
      await v.switchTo(alpha);
      expect((await late.fetched).status).toBe(200);
      await v.switchTo(beta);
      await waitVisible(v.page.getByText('Comparison trial without hardware sampling'));
      late.release();
      await late.outcome;
      await v.recorder.waitForSettled();
      expect(v.link('run')).toBe(beta.runId);
      await waitVisible(v.button('Run trial-beta'));
      expect(await v.page.getByText('Primary trial with full artifacts, tables, and hardware').count()).toBe(0);
    });
  },
  CASE_TIMEOUT,
);

test(
  'a person without access and another workspace learn nothing about a Run',
  async () => {
    const secrets = [alpha.runName, 'verified real storage bytes', 'alpha-0000', 'val_auc', B.runName, 'TENANT_B_CONFIDENTIAL_BYTES', 'beta-secret'];
    /** The status of every read of `run` in `workspace`, none of which may disclose what it recorded. */
    const ask = async (v: Visit, workspace: string, run: string) => {
      const statuses: number[] = [];
      const base = `${origin}/v1/tenants/${workspace}/experiments/runs`;
      const send = async (suffix: string, data?: unknown) => {
        const options = { headers: { origin }, ...(data !== undefined && { data }) };
        const response = await (data === undefined ? v.context.request.get(base + suffix, options) : v.context.request.post(base + suffix, options));
        const text = await response.text();
        for (const secret of secrets) expect(text, `${suffix} answers ${response.status()}`).not.toContain(secret);
        statuses.push(response.status());
      };
      await send(`/${run}`);
      await send(`/${run}/files`);
      await send(`/${run}/tables`, {});
      await send(`/${run}/hardware`, {});
      await send(`/${run}/table-preview`, { path: 'predictions', table_uid: crypto.randomUUID() });
      return statuses;
    };
    const unseen = async (v: Visit) => {
      const text = await v.page.locator('body').innerText();
      for (const secret of secrets) expect(text).not.toContain(secret);
    };

    await visit('runs-denied', runsPath({ run: alpha.runId, view: 'artifacts', path: alpha.files.text }), async (v) => {
      await waitVisible(v.page.getByRole('alert'));
      await unseen(v);
      expect(await ask(v, A.key, alpha.runId)).toEqual([403, 403, 403, 403, 403]);
    });
    await visit('runs-reader', runsPath({ run: B.runId }), async (v) => {
      await waitVisible(v.page.getByText('Run unavailable'));
      expect(await v.page.locator('body').innerText()).not.toContain(B.runName);
      expect(await ask(v, A.key, B.runId)).toEqual([404, 404, 404, 404, 404]);
      expect(await ask(v, B.key, B.runId)).toEqual([401, 401, 401, 401, 401]);
    });
    await visit(
      'runs-foreign',
      runsPath({ run: alpha.runId }, B.key),
      async (v) => {
        await waitVisible(v.page.getByText('Experiment unavailable'));
        await unseen(v);
        expect(await ask(v, B.key, alpha.runId)).toEqual([404, 404, 404, 404, 404]);
        expect(await ask(v, A.key, alpha.runId)).toEqual([401, 401, 401, 401, 401]);
      },
      B.key,
    );
  },
  CASE_TIMEOUT,
);
