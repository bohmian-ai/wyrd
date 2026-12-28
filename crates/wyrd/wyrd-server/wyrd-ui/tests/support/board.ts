/**
 * Setup shared by the investigation browser journeys: the launcher's fixture,
 * a tenant API client that seeds real Cards, executions and telemetry, and one
 * Chromium page per journey. Callers own navigation and assertions.
 */
import { createHash } from 'node:crypto';
import { chromium, type BrowserContext, type BrowserContextOptions, type Locator, type Page } from 'playwright';
import { expect } from 'vitest';
import { browserContext, createHumanUser, exchangeApiKey, submitPasswordLogin } from './browser';
import { SpaRequestRecorder, type RecordedRequest } from './recorder';

export type TenantFixture = {
  readonly key: string;
  readonly service: string;
  readonly username: string;
  readonly principalId: string;
  readonly adminKey: string;
};

/**
 * Evidence only a verification runner can record. No public API creates it on
 * this server, so the launcher seeds it and each journey refuses to run without
 * the part it proves.
 */
export type RunnerEvidence = {
  /** A group execution whose snapshot holds one recorded member and one absent at its cutoff. */
  readonly group: {
    readonly executionId: string;
    readonly slot: string;
    readonly recordedExecutionId: string;
    readonly recordedResultId: string;
    /** Absent from the snapshot, and completed after it was taken. */
    readonly absentExecutionId: string;
  };
  /** A review whose server-selected report differs from another report-shaped step output. */
  readonly report: {
    readonly executionId: string;
    readonly sourceStep: string;
    readonly sourceItem: number;
    readonly findingId: string;
    readonly findingTitle: string;
    readonly decoyFindingTitle: string;
  };
  /** One JSON and one directory publication, each at item, iteration and attempt coordinates. */
  readonly publications: {
    readonly executionId: string;
    readonly json: { readonly step: string; readonly name: string; readonly attempt: number; readonly value: unknown };
    readonly directory: {
      readonly step: string;
      readonly name: string;
      readonly attempt: number;
      readonly path: string;
      readonly text: string;
    };
  };
  /** An execution the server timed out without a verdict. */
  readonly expired: { readonly executionId: string };
};

/**
 * One pull request reviewed twice at one head commit, on its own server. The
 * older review ran to its verdicts; the newer one is still queued, and
 * cancelled what the older had left waiting.
 */
export type ReviewsFixture = {
  readonly server: string;
  readonly tenantKey: string;
  readonly adminKey: string;
  readonly host: string;
  readonly repositoryId: string;
  readonly number: number;
  readonly headSha: string;
  readonly older: string;
  readonly newer: string;
};

/**
 * Notifications sent on their own server: one page of HTTP requests, then one
 * execution that notified three destinations, of which two wait to retry.
 */
export type DeliveriesFixture = {
  readonly server: string;
  readonly tenantKey: string;
  readonly adminKey: string;
  /** Sends every waiting retry on another runtime, and answers once each is settled. */
  readonly retryUrl: string;
  /** HTTP requests the older execution sent. */
  readonly earlier: number;
};

/**
 * A server whose queue selects progress, for the Verify journeys. One Service
 * runs and has run executions a reader of it alone may query, beside those of a
 * sibling that reader may not. Every list is newest first.
 */
export type VerifyFixture = {
  readonly server: string;
  readonly tenantKey: string;
  readonly adminKey: string;
  /** The assignment granting the published execution summary; it names no parent. */
  readonly summary: { readonly role: string; readonly scope: unknown };
  /** Signs in with the fixture password, and holds that grant over the one Service. */
  readonly reader: string;
  /** Claimed by the runtime and still running, before any progress shows. */
  readonly running: readonly string[];
  readonly ended: ReadonlyArray<{
    readonly execution_id: string;
    readonly status: string;
    readonly verdict: string | null;
    readonly result_id: string | null;
  }>;
  readonly hidden: {
    readonly service: string;
    readonly cardUid: string;
    readonly running: string;
    readonly ended: string;
  };
};

export type BoardFixture = {
  readonly origin: string;
  readonly server: string;
  readonly humanPassword: string;
  readonly platformToken: string;
  readonly delayControlUrl: string;
  readonly tenants: readonly [TenantFixture, TenantFixture, ...TenantFixture[]];
  readonly boardExecution: {
    readonly executionId: string;
    readonly approvalId: string;
    readonly verifierUid: string;
    readonly subjectUid: string;
  };
  readonly runnerEvidence?: Partial<RunnerEvidence>;
  /** Bytes of accepted ingress recorded for the first tenant by source; seeded only when a Settings Overview journey is selected. */
  readonly ingress?: Readonly<Record<string, number>>;
  /** Seeded only when a review journey is selected. */
  readonly reviews?: ReviewsFixture;
  /** The same reviews on a server whose queue selects progress; seeded only when a journey reading them is selected. */
  readonly selectedReviews?: ReviewsFixture;
  /** Seeded only when a delivery journey is selected. */
  readonly deliveries?: DeliveriesFixture;
  /** Seeded only when a journey reading it is selected. */
  readonly verify?: VerifyFixture;
  /** Whether `server` publishes each execution's lifecycle. */
  readonly publishesLifecycles?: boolean;
};

export function loadFixture(): BoardFixture {
  const fixture = JSON.parse(process.env.WYRD_UI_BOARD ?? 'null') as BoardFixture | null;
  if (!fixture?.server || !fixture.delayControlUrl || !fixture.boardExecution || fixture.tenants.length < 2) {
    throw new Error('WYRD_UI_BOARD is missing the server, delay control, two tenants, or the seeded execution');
  }
  return fixture;
}

/** The named launcher evidence, or a failure naming what the launcher did not seed. */
export function runnerEvidence<K extends keyof RunnerEvidence>(fixture: BoardFixture, part: K): RunnerEvidence[K] {
  const evidence = fixture.runnerEvidence?.[part];
  if (!evidence) throw new Error(`WYRD_UI_BOARD.runnerEvidence.${part} was not seeded by the launcher`);
  return evidence as RunnerEvidence[K];
}

/** `board` pointed at the server and first tenant of one of its own deployments. */
function pointedAt(
  board: BoardFixture,
  { server, tenantKey: key, adminKey }: Pick<ReviewsFixture, 'server' | 'tenantKey' | 'adminKey'>,
): BoardFixture {
  const [first, ...rest] = board.tenants;
  return { ...board, origin: server, server, tenants: [{ ...first, key, adminKey }, ...rest] };
}

/** The reviewed pull request under `from`, and this fixture pointed at the server that holds it. */
export function reviewsFixture(from: 'reviews' | 'selectedReviews' = 'reviews'): {
  readonly fixture: BoardFixture;
  readonly reviews: ReviewsFixture;
} {
  const board = loadFixture();
  const reviews = board[from];
  if (!reviews) throw new Error(`WYRD_UI_BOARD.${from} was not seeded by the launcher`);
  return { reviews, fixture: pointedAt(board, reviews) };
}

/** The sent notifications, and this fixture pointed at the server that sent them. */
export function deliveriesFixture(): { readonly fixture: BoardFixture; readonly deliveries: DeliveriesFixture } {
  const board = loadFixture();
  const { deliveries } = board;
  if (!deliveries) throw new Error('WYRD_UI_BOARD.deliveries was not seeded by the launcher');
  return { deliveries, fixture: pointedAt(board, deliveries) };
}

/** The executions one reader may query, and this fixture pointed at the server that published them. */
export function verifyFixture(): { readonly fixture: BoardFixture; readonly verify: VerifyFixture } {
  const board = loadFixture();
  const { verify } = board;
  if (!verify) throw new Error('WYRD_UI_BOARD.verify was not seeded by the launcher');
  return { verify, fixture: { ...pointedAt(board, verify), publishesLifecycles: true } };
}

/** A name no other journey on the shared server uses. */
export function unique(label: string): string {
  return `${label}-${crypto.randomUUID().slice(0, 8)}`;
}

/** A trace id no other journey uses. */
export function newTraceId(): string {
  return crypto.randomUUID().replaceAll('-', '');
}

export const NS_PER_MS = 1_000_000n;

export function nanos(ms: number): string {
  return (BigInt(ms) * NS_PER_MS).toString();
}

export type Bounds = { readonly from: string; readonly to: string };

/** Two hours ago to five minutes from now. */
export function recentBounds(): Bounds {
  const now = Date.now();
  return { from: new Date(now - 2 * 3_600_000).toISOString(), to: new Date(now + 5 * 60_000).toISOString() };
}

type Json = Record<string, unknown>;

export type LogSeed = {
  readonly atMs: number;
  readonly body: string;
  readonly severity?: 'INFO' | 'WARN' | 'ERROR';
  readonly traceId?: string;
  readonly spanId?: string;
};

export type SpanSeed = {
  readonly traceId: string;
  readonly spanId: string;
  readonly parentSpanId?: string;
  readonly name: string;
  readonly startMs: number;
  readonly durationMs: number;
  readonly failed?: boolean;
  readonly message?: string;
  readonly attributes?: Readonly<Record<string, string>>;
};

export type PointSeed = {
  readonly atMs: number;
  readonly value: number;
  readonly attributes?: Readonly<Record<string, string>>;
};

const SEVERITY_NUMBER = { INFO: 9, WARN: 13, ERROR: 17 } as const;

function otlpAttributes(values: Readonly<Record<string, string>>) {
  return Object.entries(values).map(([key, value]) => ({ key, value: { stringValue: value } }));
}

/** The same check on every seeded Verifier: the `answer` input equals 1. */
export const ANSWER_CHECK = {
  id: 'check-answer',
  statement: 'Answer equals 1',
  check: { kind: 'assert', path: 'inputs.answer', operator: 'equals', expected: 1 },
};

/** One tenant's public API under its administrator key. */
export class TenantApi {
  private constructor(
    readonly fixture: BoardFixture,
    readonly tenant: TenantFixture,
    private readonly token: string,
  ) {}

  static async open(fixture: BoardFixture, index: 0 | 1 = 0): Promise<TenantApi> {
    const tenant = fixture.tenants[index];
    return new TenantApi(fixture, tenant, await exchangeApiKey(fixture.server, tenant.adminKey));
  }

  /** The same tenant's API under another access token. */
  withToken(token: string): TenantApi {
    return new TenantApi(this.fixture, this.tenant, token);
  }

  /** This API under a new credential of the Service itself, whose verifications are recorded as its own. */
  async asService(name: string, uid: string): Promise<TenantApi> {
    const { credential } = await this.ok('POST', '/principals', {
      name: unique('runtime'),
      assignments: [{ role: 'editor', scope: 'all' }],
      workload_restriction: { mode: 'family', kind: 'Service', name },
    });
    return new TenantApi(this.fixture, this.tenant, await exchangeApiKey(this.fixture.server, String(credential), uid));
  }

  /** The tenant's API path for `path`. */
  path(path: string): string {
    return `/v1/tenants/${encodeURIComponent(this.tenant.key)}${path}`;
  }

  async call(method: string, path: string, body?: unknown): Promise<{ status: number; json: Json }> {
    const response = await fetch(`${this.fixture.server}${this.path(path)}`, {
      method,
      headers: {
        'x-wyrd-access-token': `Bearer ${this.token}`,
        'idempotency-key': crypto.randomUUID(),
        ...(body === undefined ? {} : { 'content-type': 'application/json' }),
      },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const text = await response.text();
    return { status: response.status, json: text ? (JSON.parse(text) as Json) : {} };
  }

  /** Call and return the body, failing unless the server answers 2xx. */
  async ok(method: string, path: string, body?: unknown): Promise<Json> {
    const { status, json } = await this.call(method, path, body);
    if (status < 200 || status > 299) throw new Error(`${method} ${path} answered ${status}: ${JSON.stringify(json)}`);
    return json;
  }

  /** Register one Card version, storing `files` with it, and return its uid. */
  async card(
    kind: 'Service' | 'Prompt' | 'Verifier' | 'Agent' | 'Model' | 'Data' | 'Mcp' | 'Repository',
    name: string,
    spec: unknown,
    version = '1.0.0',
    files: Readonly<Record<string, Uint8Array>> = {},
  ): Promise<string> {
    const artifacts = Object.entries(files).map(([relative_path, bytes]) => ({
      relative_path,
      sha256: createHash('sha256').update(bytes).digest('base64'),
      size_bytes: bytes.length,
    }));
    const submission = { apiVersion: 'wyrd/v1', kind, metadata: { name, version }, spec, artifacts };
    const { root, upload_plans } = (await this.ok('POST', '/cards', { submissions: [submission] })) as {
      root: { uid: string };
      upload_plans: Array<{ entries: Array<{ relative_path: string; upload_id: string; plan: { data: { put_url: string } } }> }>;
    };
    const entries = upload_plans.flatMap((plan) => plan.entries);
    if (entries.length !== artifacts.length) throw new Error(`${name} was planned ${entries.length} uploads`);
    for (const { relative_path, upload_id, plan } of entries) {
      const stored = await fetch(new URL(plan.data.put_url, this.fixture.server), {
        method: 'PUT',
        headers: { 'x-wyrd-access-token': `Bearer ${this.token}` },
        body: files[relative_path] as Uint8Array<ArrayBuffer>,
      });
      if (!stored.ok) throw new Error(`PUT ${relative_path} answered ${stored.status}: ${await stored.text()}`);
      await this.ok('POST', `/cards/upload/${upload_id}/complete`, { protocol: 'single_put', data: {} });
    }
    if (entries.length > 0) await this.ok('POST', `/cards/${root.uid}/complete`);
    return root.uid;
  }

  prompt(name: string): Promise<string> {
    return this.card('Prompt', name, {
      provider: 'openai',
      model: 'gpt-4o',
      messages: [{ role: 'user', content: 'hello {{name}}' }],
    });
  }

  verifier(name: string): Promise<string> {
    return this.card('Verifier', name, { inputs: { answer: { type: 'json' } }, requirements: [ANSWER_CHECK] });
  }

  /** Run one direct verification: passed for a true `pass`, failed otherwise. */
  async execute(verifier: string, subject: string, pass: boolean): Promise<string> {
    const { execution_id } = await this.ok('POST', '/verification/execute', {
      verifier_card_uid: verifier,
      card_uid: subject,
      inputs: { answer: { kind: 'json', value: pass ? 1 : 0 } },
    });
    return String(execution_id);
  }

  /** Queue one verification. This server runs no worker, so it stays pending. */
  async enqueue(verifier: string, subject: string): Promise<string> {
    const { execution_id } = await this.ok('POST', '/verification/enqueue', {
      verifier_card_uid: verifier,
      card_uid: subject,
      inputs: { answer: { kind: 'json', value: 1 } },
    });
    return String(execution_id);
  }

  /** Save revision 1 of an analytics asset and return its id. */
  async asset(title: string, definition: unknown, association?: unknown): Promise<string> {
    const { summary } = await this.ok('POST', '/analytics/assets', { title, definition, association });
    return (summary as { id: string }).id;
  }

  async revise(id: string, baseRevision: number, title: string, definition: unknown): Promise<void> {
    await this.ok('PUT', `/analytics/assets/${id}`, { title, base_revision: baseRevision, definition });
  }

  /** Rows of one SQL read, independent of every endpoint a journey tests. */
  async rows(sql: string): Promise<unknown[][]> {
    const { json } = await this.call('POST', '/analytics/execute', {
      target: { definition: { kind: 'query', spec: { sql } } },
    });
    const outcome = json.outcome as { state?: string; result?: { rows?: unknown[][] } } | undefined;
    return outcome?.state === 'populated' ? (outcome.result?.rows ?? []) : [];
  }

  /** The newest 50 executions of `subject`, as Bifrost recorded them. */
  async newestExecutions(subjectUid: string): Promise<string[]> {
    const [table, admitted] = this.fixture.publishesLifecycles
      ? ['executions', 'admission_at']
      : ['execution_inputs', 'recorded_at'];
    const rows = await this.rows(
      `SELECT execution_id FROM bifrost.verification.${table} WHERE subject_card_uid = '${subjectUid}' ` +
        `ORDER BY ${admitted} DESC, execution_id DESC LIMIT 50`,
    );
    return rows.map(([id]) => String(id));
  }

  private async otlp(signal: 'logs' | 'traces' | 'metrics', body: unknown): Promise<void> {
    const response = await fetch(`${this.fixture.server}/v1/${signal}`, {
      method: 'POST',
      headers: { 'x-wyrd-access-token': `Bearer ${this.token}`, 'content-type': 'application/json' },
      body: JSON.stringify(body),
    });
    if (!response.ok) throw new Error(`OTLP ${signal} answered ${response.status}: ${await response.text()}`);
  }

  private resource(service: string, environment: string) {
    return { attributes: otlpAttributes({ 'service.name': service, 'deployment.environment': environment }) };
  }

  async logs(service: string, records: readonly LogSeed[], environment = 'prod'): Promise<void> {
    const logRecords = records.map((record) => ({
      timeUnixNano: nanos(record.atMs),
      severityText: record.severity ?? 'INFO',
      severityNumber: SEVERITY_NUMBER[record.severity ?? 'INFO'],
      body: { stringValue: record.body },
      ...(record.traceId ? { traceId: record.traceId, spanId: record.spanId } : {}),
    }));
    await this.otlp('logs', {
      resourceLogs: [
        { resource: this.resource(service, environment), scopeLogs: [{ scope: { name: 'board' }, logRecords }] },
      ],
    });
  }

  async spans(service: string, seeds: readonly SpanSeed[], environment = 'prod'): Promise<void> {
    // One OTLP request must stay under the ingest body limit.
    for (let start = 0; start < seeds.length; start += 1_000) {
      const spans = seeds.slice(start, start + 1_000).map((seed) => ({
        traceId: seed.traceId,
        spanId: seed.spanId,
        ...(seed.parentSpanId ? { parentSpanId: seed.parentSpanId } : {}),
        name: seed.name,
        kind: 2,
        startTimeUnixNano: nanos(seed.startMs),
        endTimeUnixNano: nanos(seed.startMs + seed.durationMs),
        status: { code: seed.failed ? 2 : 1, ...(seed.message ? { message: seed.message } : {}) },
        attributes: otlpAttributes(seed.attributes ?? {}),
      }));
      await this.otlp('traces', {
        resourceSpans: [
          { resource: this.resource(service, environment), scopeSpans: [{ scope: { name: 'board' }, spans }] },
        ],
      });
    }
  }

  async gauges(service: string, metrics: Readonly<Record<string, readonly PointSeed[]>>): Promise<void> {
    await this.metrics(
      service,
      Object.entries(metrics).map(([name, points]) => ({
        name,
        gauge: {
          dataPoints: points.map((point) => ({
            timeUnixNano: nanos(point.atMs),
            asDouble: point.value,
            attributes: otlpAttributes(point.attributes ?? {}),
          })),
        },
      })),
    );
  }

  /** One delta histogram in seconds; each point is one interval holding a single sample. */
  async histogram(service: string, name: string, points: readonly PointSeed[]): Promise<void> {
    const explicitBounds = [0.1, 0.5, 1];
    const dataPoints = points.map((point) => {
      const above = explicitBounds.findIndex((bound) => point.value <= bound);
      const bucket = above === -1 ? explicitBounds.length : above;
      return {
        startTimeUnixNano: nanos(point.atMs - 1_000),
        timeUnixNano: nanos(point.atMs),
        count: '1',
        sum: point.value,
        explicitBounds,
        bucketCounts: Array.from({ length: explicitBounds.length + 1 }, (_, index) => (index === bucket ? '1' : '0')),
        attributes: otlpAttributes(point.attributes ?? {}),
      };
    });
    await this.metrics(service, [{ name, unit: 's', histogram: { aggregationTemporality: 1, dataPoints } }]);
  }

  private async metrics(service: string, metrics: readonly unknown[]): Promise<void> {
    await this.otlp('metrics', {
      resourceMetrics: [{ resource: this.resource(service, 'prod'), scopeMetrics: [{ metrics }] }],
    });
  }

  /** Wait until a list read returns exactly `count` items, so ingest has settled. */
  async readable(path: string, body: Json, count: number, list = 'items'): Promise<void> {
    await expect
      .poll(async () => ((await this.call('POST', path, body)).json[list] as unknown[] | undefined)?.length ?? 0, {
        timeout: 30_000,
        interval: 250,
        message: `${path} to return ${count} ${list}`,
      })
      .toBe(count);
  }

  /** A new person in this tenant who signs in with the fixture password. */
  user(
    label: string,
    assignments: Array<{ role: string; scope: unknown }> = [{ role: 'admin', scope: 'all' }],
  ): Promise<{ readonly username: string; readonly principalId: string }> {
    const { server, humanPassword } = this.fixture;
    return createHumanUser(server, this.tenant.key, this.tenant.adminKey, unique(label), humanPassword, assignments);
  }
}

/** Build a console path. Strings are written raw and every other value as JSON, as the router writes them. */
export function consolePath(tenant: string, path: string, search: Readonly<Record<string, unknown>> = {}): string {
  const params = new URLSearchParams();
  for (const [name, value] of Object.entries(search)) {
    if (value !== undefined) params.set(name, typeof value === 'string' ? value : JSON.stringify(value));
  }
  const query = params.toString();
  return `/t/${encodeURIComponent(tenant)}${path}${query ? `?${query}` : ''}`;
}

export async function waitVisible(locator: Locator, timeout = 15_000): Promise<void> {
  await locator.first().waitFor({ state: 'visible', timeout });
}

/** Uncaught errors and unexpected console errors; a refused HTTP response is not one. */
function trackPageErrors(page: Page): string[] {
  const errors: string[] = [];
  page.on('pageerror', (error) => errors.push(`pageerror: ${error.message}`));
  page.on('console', (message) => {
    if (message.type() !== 'error') return;
    if (/Failed to load resource: the server responded with a status of (400|401|403|404|409|500|503)|ERR_FAILED/.test(message.text())) return;
    errors.push(`console.error: ${message.text()}`);
  });
  return errors;
}

/** One Chromium page, its complete traffic record, and the moves every journey makes. */
export class Journey {
  readonly recorder: SpaRequestRecorder;
  readonly errors: string[];

  constructor(
    readonly fixture: BoardFixture,
    readonly context: BrowserContext,
    readonly page: Page,
  ) {
    this.recorder = new SpaRequestRecorder(page, fixture.server);
    this.errors = trackPageErrors(page);
  }

  /** Load `path` in a new document. */
  async open(path: string): Promise<void> {
    await this.page.goto(new URL(path, this.fixture.server).href);
  }

  /** Follow `path` inside the current document, as a link does. */
  async follow(path: string): Promise<void> {
    await this.page.evaluate((href) => window.history.pushState({}, '', href), path);
  }

  /** Open protected `path` signed out, sign in with a password, and land on it. */
  async signIn(username: string, path: string): Promise<void> {
    await this.open(path);
    await submitPasswordLogin(this.page, username, this.fixture.humanPassword);
    await expect.poll(() => this.location().pathname, { timeout: 15_000 }).toBe(new URL(path, this.fixture.server).pathname);
  }

  async signOut(tenant: string): Promise<void> {
    await this.page.getByRole('button', { name: /Signed in as/ }).click();
    await this.page.getByRole('button', { name: 'Sign out' }).click();
    await expect.poll(() => this.location().pathname, { timeout: 15_000 }).toBe(`/t/${tenant}/login`);
  }

  location(): URL {
    return new URL(this.page.url());
  }

  /** One raw search parameter of the current URL. */
  param(name: string): string | null {
    return this.location().searchParams.get(name);
  }

  /** Requests so far whose path, without its query, ends with `pathEnd`. */
  requests(method: string, pathEnd: string): readonly RecordedRequest[] {
    return this.recorder.all().filter((each) => each.method === method && each.path.split('?')[0]?.endsWith(pathEnd));
  }

  /** Reads of analytical evidence so far: everything behind the investigation pages. */
  analytical(): readonly RecordedRequest[] {
    return this.recorder.all().filter((each) => /\/v1\/tenants\/[^/]+\/(verification|observe|rum|analytics)\//.test(each.path));
  }

  /** The JSON bodies of every later POST or PUT whose path ends with `pathEnd`. */
  bodies<T = Json>(pathEnd: string): T[] {
    const bodies: T[] = [];
    this.page.on('request', (request) => {
      if (request.method() === 'GET' || !new URL(request.url()).pathname.endsWith(pathEnd)) return;
      bodies.push(request.postDataJSON() as T);
    });
    return bodies;
  }

  /** Mark this document, so a later check proves it was never replaced. */
  async markDocument(): Promise<() => Promise<boolean>> {
    await this.page.evaluate(() => {
      (window as Window & { __sameDocument?: boolean }).__sameDocument = true;
    });
    return () => this.page.evaluate(() => (window as Window & { __sameDocument?: boolean }).__sameDocument === true);
  }

  /** Drag across a time plot between two fractions of its width. */
  async brush(plot: Locator, from: number, to: number): Promise<void> {
    await plot.scrollIntoViewIfNeeded();
    const box = await plot.boundingBox();
    if (!box) throw new Error('the plot to brush is not laid out');
    const y = box.y + box.height / 2;
    await this.page.mouse.move(box.x + box.width * from, y);
    await this.page.mouse.down();
    await this.page.mouse.move(box.x + box.width * to, y, { steps: 5 });
    await this.page.mouse.up();
  }

  /** Create a short link from the page's Share dialog, close it, and return the link. */
  async share(): Promise<string> {
    await this.page.getByRole('button', { name: 'Share', exact: true }).click();
    await this.page.getByRole('button', { name: 'Create short link' }).click();
    const field = this.page.getByLabel('Short link URL');
    await waitVisible(field);
    const url = await field.inputValue();
    await this.page.getByRole('dialog').getByRole('button', { name: 'Close', exact: true }).last().click();
    return url;
  }
}

/** Run one journey in its own browser, then require that the page raised no error. */
export async function journey(
  fixture: BoardFixture,
  run: (journey: Journey) => Promise<void>,
  options: BrowserContextOptions = {},
): Promise<void> {
  const browser = await chromium.launch({ headless: true });
  try {
    const context = await browser.newContext({ ...browserContext, ...options });
    const active = new Journey(fixture, context, await context.newPage());
    await run(active);
    expect(active.errors).toEqual([]);
  } finally {
    await browser.close();
  }
}

/** Attribute values of every matching element, in document order. */
export function attributes(locator: Locator, name: string): Promise<string[]> {
  return locator.evaluateAll((elements, attribute) => elements.map((each) => each.getAttribute(attribute) ?? ''), name);
}

/** State of the launcher's gate in front of the real server. */
export type ServerGate = {
  readonly inFlight: number;
  readonly arrivedCount: number;
  readonly cancelledCount: number;
  readonly completedCount: number;
};

export async function serverGate(
  fixture: BoardFixture,
  action: 'arm' | 'release' | 'reset' | 'status',
  body?: { readonly pathContains: string; readonly method?: string },
): Promise<ServerGate> {
  const response = await fetch(`${fixture.delayControlUrl}/${action}`, {
    method: action === 'status' ? 'GET' : 'POST',
    headers: { 'content-type': 'application/json' },
    body: body && JSON.stringify(body),
  });
  if (!response.ok) throw new Error(`delay control /${action} answered ${response.status}`);
  return (await response.json()) as ServerGate;
}
