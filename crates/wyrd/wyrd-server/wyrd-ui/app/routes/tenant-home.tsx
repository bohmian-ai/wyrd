import { Suspense, type ReactNode } from 'react';
import { Await, Link, data as answer, useFetcher, useLoaderData, useNavigate, useRevalidator } from 'react-router';
import type { ActionFunctionArgs, LoaderFunctionArgs } from 'react-router';
import {
  bucketFor,
  bucketWidth,
  failed,
  loadPanel,
  resolveRange,
  verifierLabels,
  type Loaded,
  type RecordTableProps,
} from 'wyrd-ai-ui/loaders';
import { CARD_KINDS } from 'wyrd-ai-ui/schemas';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { Sparkline } from 'wyrd-ai-ui';
import { fmtAgo, fmtDuration, fmtNumber, fmtShortId, parseInstant } from 'wyrd-ai-ui/format';
import type { AnalyticsAsset, AnalyticsHome, CardTypes, DashboardExecution } from 'wyrd-ai';
import { HOME_FAILURES, HOME_RANGE, HOME_SERVICES, HOME_STARTERS, keyed, queryHref, readServices, readTrends } from '$lib/overview';
import { writeDetail, writeInventory } from '$lib/cards-host';
import { RANGES, dashboardOf, type Dashboard } from '$lib/dashboards-host';
import { without } from '$lib/service-charts';
import { call, id, settle } from '$lib/server/admin';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { reject } from '$lib/server/auth/session';
import { safeProblem, upstreamProblem } from '$lib/server/problem';
import { ProblemNotice, type ShownProblem } from '~/components/observe/Console';
import { DashboardGrid } from '~/components/observe/DashboardGrid';
import { Badge, Button, cn } from '~/components/ui/primitives';
import { requireTenantSession, tenantAction } from '~/server/session';

const FAILURE_COLUMNS = [
  'recorded_at',
  'execution_id',
  'verifier_card_uid',
  'subject_kind',
  'subject_name',
  'subject_version',
  'service_name',
  'status',
  'verdict',
];

const KIND_TOKENS: Record<string, string> = {
  Verifier: 'var(--declare)',
  Service: 'var(--observe)',
  Agent: 'var(--series-3)',
  Prompt: 'var(--series-4)',
  Model: 'var(--series-5)',
  Data: 'var(--selected-border)',
};

/** The revision conflict a stale Home edit is refused with. */
const CONFLICT = 'WYRD_ANALYTICS_409_REVISION_CONFLICT';

/** One `/v1` JSON answer as this session, or its refusal as the safe problem. */
const api = <T,>(session: BrowserSession, method: string, path: string, body: unknown, signal: AbortSignal) =>
  settle(
    session.api(method, path, body, signal).then(async (response) => {
      if (!response.ok) reject(await upstreamProblem(response));
      return (await response.json()) as T;
    }),
  );

/** The viewer's Home selection and the one execution of the charts it shows; none for a refusal or an empty layout. */
type Charts = { selected: AnalyticsHome | { problem: ShownProblem }; execution?: DashboardExecution | { problem: ShownProblem } };

/**
 * Home for this tenant's viewer over one range, `last` from the URL or the
 * last six hours. Four reads start at once, after the session, and each
 * starts its own dependent read as soon as it answers, never waiting for the
 * others: the viewer's Home selection, then its dashboard's execution (the
 * starter charts when nothing is selected, none for a saved empty layout or
 * a refused selection); the ten newest failed executions, then one lookup
 * naming their Verifiers; the twelve observed Services, then one trend read
 * of exactly those names, none when there are none; and the Card inventory.
 * Each section streams as its own promise, so one slow or refused read only
 * holds or marks its own section.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const signal = request.signal;
  const context = { executor: nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)), signal };

  const now = Date.now();
  const picked = url.searchParams.get('last');
  const last = picked && (RANGES as readonly string[]).includes(picked) ? picked : HOME_RANGE;
  const range = resolveRange({ last }, now);
  const selections = { range };

  // Each section settles on its own problem: a read that rejects, such as one aborted by a disconnect, never escapes as an unhandled rejection.
  const charts = api<AnalyticsHome>(session, 'GET', '/analytics/home', undefined, signal).then(async (home): Promise<Charts> => {
    if ('problem' in home) return { selected: home };
    if (!home.dashboard) return { selected: home, execution: await api<DashboardExecution>(session, 'POST', '/analytics/dashboards/execute', { definition: HOME_STARTERS, selections }, signal) };
    // A saved empty layout stays empty: there is nothing to run, and the starters never stand in for it.
    if (!dashboardOf(home.dashboard)?.panels.length) return { selected: home };
    return { selected: home, execution: await api<DashboardExecution>(session, 'POST', `/analytics/dashboards/${id(home.dashboard.summary.id)}/execute`, { selections }, signal) };
  }).catch((cause): Charts => ({ selected: { problem: safeProblem(cause) } }));
  const failuresInput: RecordTableProps['input'] = { signal: 'executions', where: [{ column: 'verdict', value: 'failed' }], columns: FAILURE_COLUMNS, limit: HOME_FAILURES };
  const failures = (loadPanel('RecordTable', failuresInput, { ...context, range }) as Promise<RecordTableProps>).then(async (table) => {
    if (table.result.state !== 'populated') return { table, labels: {} as Record<string, string> };
    const { columns, rows } = table.result.data.rows;
    const at = columns.findIndex((c) => c.name === 'verifier_card_uid');
    return { table, labels: await verifierLabels(rows.slice(0, HOME_FAILURES).map((r) => r[at]), context) };
  }).catch((cause) => ({ table: { input: failuresInput, result: failed(safeProblem(cause)) } as RecordTableProps, labels: {} as Record<string, string> }));
  const services = readServices(context, range).then(async (summary) => ({
    summary,
    trends:
      summary.state === 'populated'
        ? await readTrends(context, range, { interval: bucketFor(range), width: bucketWidth(range) }, summary.data.map((each) => each.service_name))
        : null,
  })).catch((cause) => ({ summary: failed(safeProblem(cause)), trends: null }));
  const inventory = context.executor
    .run([{ op: 'cards.inventory' }], signal)
    .then(([read]): Loaded<CardTypes.CardInventoryResponse> => (read.ok ? { state: 'populated', data: read.value } : failed(read.problem)))
    .catch((cause): Loaded<CardTypes.CardInventoryResponse> => failed(safeProblem(cause)));

  return { tenantKey, viewer: session.principalId, range, last, checked: new Date(now).toISOString(), charts, failures, services, inventory };
}

/** What a Home chart form answers. */
type Acted = {
  readonly done?: string;
  readonly problem?: ShownProblem;
  /** A dashboard created from the starters that Home could not select; selecting it again creates nothing. */
  readonly unselected?: string;
  /** A stale revision's refusal: the revision the draft was edited on, and the draft, kept. */
  readonly conflict?: { readonly base: number; readonly draft: Dashboard };
};

/** A refused Home change: its safe problem under its status, and what the page keeps. */
const refused = (problem: ShownProblem, kept: Omit<Acted, 'problem'> = {}) => answer<Acted>({ problem, ...kept }, { status: problem.status ?? 400 });

/** Select `dashboard` as Home; a refusal or a lost answer keeps its ID so the page retries this selection alone. */
async function selectHome(session: BrowserSession, dashboard: string) {
  try {
    const response = await session.api('PUT', '/analytics/home', { dashboard_id: dashboard });
    if (response.ok) return { done: 'Saved your Home charts.' };
    return refused(await upstreamProblem(response), { unselected: dashboard });
  } catch (cause) {
    return refused(safeProblem(cause) as ShownProblem, { unselected: dashboard });
  }
}

/**
 * Home's chart forms, chosen by `intent`, each as this session from this
 * origin. `layout` saves the charts the page computed: with nothing selected
 * it creates one private dashboard from them and then selects it; with a
 * dashboard selected it revises it on the revision the page showed, and a
 * revision saved meanwhile refuses it, keeping the draft. `select` shows one
 * saved dashboard by ID, such as one created before its selection failed.
 * `reset` clears the selection only; the dashboard itself is kept.
 */
export function action({ params, request }: ActionFunctionArgs) {
  return tenantAction(params.tenantKey, request, async (form, session) => {
    switch (String(form.get('intent') ?? '')) {
      case 'layout': {
        let spec: Dashboard;
        try {
          spec = JSON.parse(String(form.get('definition') ?? '')) as Dashboard;
        } catch {
          return refused(safeProblem({ code: 'WYRD_ANALYTICS_400_INVALID_DEFINITION' }) as ShownProblem);
        }
        const definition = { kind: 'dashboard', spec };
        const dashboard = String(form.get('dashboard') ?? '');
        if (!dashboard) {
          const created = (await (await call(session, 'POST', '/analytics/assets', { title: 'Home', definition })).json()) as AnalyticsAsset;
          return selectHome(session, created.summary.id);
        }
        const base = Number(form.get('base_revision'));
        const response = await session.api('PUT', `/analytics/assets/${id(dashboard)}`, { base_revision: base, title: String(form.get('title') ?? ''), definition });
        if (response.ok) return { done: 'Saved your Home charts as a new revision.' };
        const problem = await upstreamProblem(response);
        return refused(problem, problem.code === CONFLICT ? { conflict: { base, draft: spec } } : {});
      }
      case 'select':
        return selectHome(session, String(form.get('dashboard_id') ?? ''));
      case 'reset':
        await call(session, 'DELETE', '/analytics/home');
        return { done: 'Home shows its starter charts again. Your dashboard is kept.' };
      default:
        return reject('validation');
    }
  });
}

type HomeData = ReturnType<typeof useLoaderData<typeof loader>>;

const SECTION = 'overflow-hidden rounded-[2px] border border-[var(--border)] bg-[var(--surface)]';
const HEAD = 'flex items-center justify-between gap-2 border-b border-[var(--border-soft)] px-4 py-3';
const H2 = 'm-0 text-[14px] font-semibold text-[var(--text)]';
const SAID = 'px-4 py-6 text-center text-[13px] text-[var(--muted)]';
const TOOL = 'text-[12.5px] font-medium text-[var(--declare)] no-underline hover:underline';

/** A section's place while its read is pending, or the problem that read answered. */
const Said = ({ children }: { children: ReactNode }) => <p className={SAID}>{children}</p>;
const Refused = ({ problem }: { problem: ShownProblem }) => (
  <div className="p-4">
    <ProblemNotice problem={problem} />
  </div>
);
/** A loaded section that was refused or failed: its own problem, never an empty answer. */
const Unloaded = ({ read }: { read: Extract<Loaded<unknown>, { problem: unknown }> }) => <Refused problem={read.problem as ShownProblem} />;
const Lost = ({ what }: { what: string }) => <Said>{what} could not be read.</Said>;
/** A summary whose read did not answer: a refusal (`denied`) says so, and anything else is a failure, so neither reads as the other. */
const unread = (what: string, state?: string) => (state === 'denied' ? `No access to ${what}` : `${what[0].toUpperCase()}${what.slice(1)} could not be read`);

export default function TenantHome() {
  const data = useLoaderData<typeof loader>();
  const navigate = useNavigate();
  const base = `/t/${encodeURIComponent(data.tenantKey)}`;
  const range = { from: data.range.from, to: data.range.to };
  const verifyHref = (where: readonly { column: string; value: string }[]) => `${base}/verify?${new URLSearchParams({ ...range, where: JSON.stringify(where) })}`;
  const failedHref = verifyHref([{ column: 'verdict', value: 'failed' }]);

  return (
    <div>
      <header className="flex min-h-[58px] items-center justify-between border-b border-[var(--border)] px-6">
        <p className="m-0 text-[13px] text-[var(--muted)]">
          <span>{data.tenantKey}</span> / <strong className="font-semibold text-[var(--text)]">Overview</strong>
        </p>
        <div className="flex items-center gap-3">
          <span className="font-mono text-[11.5px] text-[var(--muted)]" suppressHydrationWarning>Checked {fmtAgo(parseInstant(data.checked))}</span>
          <select
            aria-label="Range"
            value={data.last}
            onChange={(e) => navigate(`?${new URLSearchParams({ last: e.target.value })}`)}
            className="h-8 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-2.5 text-[12.5px] text-[var(--text)] cursor-pointer"
          >
            {RANGES.map((r) => (
              <option key={r} value={r}>
                Last {r}
              </option>
            ))}
          </select>
        </div>
      </header>

      <section className="flex flex-wrap items-baseline justify-between gap-4 border-b border-[var(--border)] px-6 py-5">
        <div>
          <h1 className="m-0 text-[24px] font-semibold tracking-[-0.02em] text-[var(--text)]">
            <Suspense fallback={<>Reading failed verifications…</>}>
              <Await resolve={data.failures} errorElement={<>{unread('failed verifications')}</>}>
                {(failures) => {
                  const result = failures.table.result;
                  if (result.state === 'denied' || result.state === 'error' || result.state === 'loading') return <>{unread('failed verifications', result.state)}</>;
                  const shown = result.state === 'populated' ? Math.min(result.data.rows.rows.length, HOME_FAILURES) : 0;
                  // A full sample is the newest failures, not their total, and says so.
                  return shown > 0 ? (
                    <>
                      {shown === HOME_FAILURES ? 'Latest ' : ''}
                      <span className="text-[var(--danger-text)]">{shown}</span> failed verification{shown === 1 ? '' : 's'} in the last {data.last}
                    </>
                  ) : (
                    <>No failed verifications in the last {data.last}</>
                  );
                }}
              </Await>
            </Suspense>
          </h1>
          <p className="mt-1 m-0 text-[13.5px] text-[var(--muted)]">
            <Suspense fallback={<>Reading Services…</>}>
              <Await resolve={data.services} errorElement={<>{unread('Services')}</>}>
                {({ summary }) => {
                  if (summary.state !== 'populated' && summary.state !== 'empty') return <>{unread('Services', summary.state)}</>;
                  const erroring = summary.data.filter((s) => s.errors > 0).length;
                  return (
                    <>
                      {summary.data.length === HOME_SERVICES ? 'Top ' : ''}
                      {summary.data.length} observed service{summary.data.length === 1 ? '' : 's'}
                      {erroring > 0 ? ` (${erroring} reporting errors)` : ''}
                    </>
                  );
                }}
              </Await>
            </Suspense>
            {' · '}
            <Suspense fallback={<>Reading Cards…</>}>
              <Await resolve={data.inventory} errorElement={<>{unread('Cards')}</>}>
                {(inventory) => (inventory.state === 'populated' ? <>{inventory.data.counts.reduce((sum, each) => sum + each.count, 0)} registered cards</> : <>{unread('Cards', inventory.state)}</>)}
              </Await>
            </Suspense>
          </p>
        </div>
        <div className="flex items-center gap-2">
          <Link
            to={`${base}/observe`}
            className="inline-flex h-8 items-center rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-3 text-[12.5px] font-medium text-[var(--text)] no-underline hover:bg-[var(--surface-hover)]"
          >
            Open Observe
          </Link>
          <Link to={failedHref} className="inline-flex h-8 items-center rounded-[2px] bg-[var(--declare-fill)] px-3 text-[12.5px] font-semibold text-[var(--declare-ink)] no-underline hover:opacity-90">
            Investigate failures
          </Link>
        </div>
      </section>

      <div className="grid grid-cols-1 gap-5 px-6 py-5 pb-8 lg:grid-cols-[minmax(0,1fr)_320px]">
        <div className="flex min-w-0 flex-col gap-5">
          <section className={cn(SECTION, 'border-t-2 border-t-[var(--danger)]')}>
            <header className={HEAD}>
              <h2 className={H2}>Failing verifications</h2>
              <Link to={failedHref} className={TOOL}>
                View all in Verify →
              </Link>
            </header>
            <Suspense fallback={<Said>Reading failed verifications…</Said>}>
              <Await resolve={data.failures} errorElement={<Lost what="Failed verifications" />}>
                {(failures) => <Failures base={base} failures={failures} />}
              </Await>
            </Suspense>
          </section>

          <section className={SECTION}>
            <Suspense
              fallback={
                <>
                  <header className={HEAD}>
                    <h2 className={H2}>Observed services</h2>
                  </header>
                  <Said>Reading observed Services…</Said>
                </>
              }
            >
              <Await
                resolve={data.services}
                errorElement={
                  <>
                    <header className={HEAD}>
                      <h2 className={H2}>Observed services</h2>
                    </header>
                    <Lost what="Observed Services" />
                  </>
                }
              >
                {(services) => <Services base={base} services={services} observeRange={range} verifyHref={verifyHref} />}
              </Await>
            </Suspense>
          </section>

          <Suspense
            fallback={
              <section className={SECTION}>
                <header className={HEAD}>
                  <h2 className={H2}>Charts</h2>
                </header>
                <Said>Reading charts…</Said>
              </section>
            }
          >
            <Await
              resolve={data.charts}
              errorElement={
                <section className={SECTION}>
                  <header className={HEAD}>
                    <h2 className={H2}>Charts</h2>
                  </header>
                  <Lost what="Charts" />
                </section>
              }
            >
              {(charts) => <HomeCharts base={base} charts={charts} />}
            </Await>
          </Suspense>
        </div>

        <aside className="flex min-w-0 flex-col gap-4">
          <section className={SECTION}>
            <header className={HEAD}>
              <h2 className={H2}>Cards</h2>
              <Link to={`${base}/cards`} className={TOOL}>
                Open Cards →
              </Link>
            </header>
            <Suspense fallback={<Said>Reading Cards…</Said>}>
              <Await resolve={data.inventory} errorElement={<Lost what="Cards" />}>
                {(inventory) => <Inventory base={base} inventory={inventory} />}
              </Await>
            </Suspense>
          </section>
        </aside>
      </div>
    </div>
  );
}

/** The newest failed executions, grouped by Service, Verifier and subject; each opens its own execution. */
function Failures({ base, failures }: { base: string; failures: Awaited<HomeData['failures']> }) {
  const result = failures.table.result;
  if (result.state === 'denied' || result.state === 'error') return <Unloaded read={result} />;
  const rows = result.state === 'populated' ? keyed(result.data.rows).slice(0, HOME_FAILURES) : [];
  if (!rows.length) return <Said>No failed verifications recorded in this window.</Said>;
  // Each group keeps every execution it holds, newest first, so each still opens on its own.
  const groups = new Map<string, { row: Record<string, unknown>; verifier: string; executions: string[] }>();
  for (const row of rows) {
    const verifier = failures.labels[String(row.verifier_card_uid)] ?? String(row.verifier_card_uid);
    const key = [row.service_name, verifier, row.subject_kind, row.subject_name, row.subject_version].map((part) => String(part ?? '')).join('\u0000');
    const hit = groups.get(key);
    if (hit) hit.executions.push(String(row.execution_id));
    else groups.set(key, { row, verifier, executions: [String(row.execution_id)] });
  }
  const open = (execution: string) => `${base}/verify/executions/${encodeURIComponent(execution)}`;
  return (
    <ul className="m-0 list-none divide-y divide-[var(--border-soft)] p-0" aria-label="Failed executions">
      {[...groups.values()].map(({ row, verifier, executions: [newest, ...older] }) => (
        <li key={newest}>
          <Link
            to={open(newest)}
            className="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-4 px-4 py-3 text-[var(--text)] no-underline transition-colors hover:bg-[var(--surface-hover)]"
          >
            <div className="min-w-0 space-y-0.5">
              <div className="flex flex-wrap items-center gap-2">
                <Badge tone="danger">✕ failed</Badge>
                <span className="text-[13.5px] font-medium text-[var(--text)]">{verifier}</span>
                {older.length > 0 && <Badge tone="neutral">{older.length + 1}×</Badge>}
              </div>
              <div className="flex flex-wrap items-center gap-2 font-mono text-[11.5px] text-[var(--muted)]">
                <span>{String(row.service_name ?? 'unattributed')}</span>
                <span>·</span>
                <span>
                  {String(row.subject_kind ?? 'Subject')}/{String(row.subject_name ?? '—')}
                  {row.subject_version ? `@${String(row.subject_version)}` : ''}
                </span>
              </div>
            </div>
            <span className="font-mono text-[11.5px] tabular-nums text-[var(--muted)]" suppressHydrationWarning>{fmtAgo(parseInstant(String(row.recorded_at)))}</span>
          </Link>
          {older.length > 0 && (
            <p className="m-0 flex flex-wrap gap-2 px-4 pb-3 font-mono text-[11.5px] text-[var(--muted)]">
              Also
              {older.map((execution) => (
                <Link key={execution} to={open(execution)} title={execution} className={TOOL}>
                  {fmtShortId(execution)}
                </Link>
              ))}
            </p>
          )}
        </li>
      ))}
    </ul>
  );
}

/** The observed Services table, its executed query in Query, and each Service's trend from the one trend read. */
function Services({
  base,
  services: { summary, trends },
  observeRange,
  verifyHref,
}: {
  base: string;
  services: Awaited<HomeData['services']>;
  observeRange: { from: string; to: string };
  verifyHref: (where: readonly { column: string; value: string }[]) => string;
}) {
  const head = (
    <header className={HEAD}>
      <h2 className={H2}>Observed services</h2>
      {'query' in summary && (
        <Link to={queryHref(base, summary.query, base)} className={TOOL}>
          Open in Query →
        </Link>
      )}
    </header>
  );
  if (summary.state === 'denied' || summary.state === 'error')
    return (
      <>
        {head}
        <Unloaded read={summary} />
      </>
    );
  if (summary.state !== 'populated')
    return (
      <>
        {head}
        <Said>No services reported telemetry in this window.</Said>
      </>
    );
  const trend = trends?.state === 'populated' ? trends.data : undefined;
  return (
    <>
      {head}
      <div className="overflow-x-auto">
        <table className="w-full min-w-[520px] text-left" aria-label="Observed services">
          <thead>
            <tr className="border-b border-[var(--border-soft)] bg-[var(--surface-2)]/50 text-[11.5px] font-medium text-[var(--muted)]">
              <th className="px-4 py-2 font-medium">Service</th>
              <th className="px-3 py-2 font-medium">Operations over range</th>
              <th className="px-3 py-2 font-medium text-right">Operations</th>
              <th className="px-3 py-2 font-medium text-right">Errors</th>
              <th className="px-3 py-2 font-medium text-right">p95 latency</th>
              <th className="px-4 py-2 font-medium text-right" />
            </tr>
          </thead>
          <tbody className="divide-y divide-[var(--border-soft)] text-[13px]">
            {summary.data.map((svc) => {
              const points = trend?.get(svc.service_name);
              return (
                <tr key={svc.service_name} className="hover:bg-[var(--surface-hover)]">
                  <td className="px-4 py-2.5">
                    <Link
                      to={`${base}/observe?${new URLSearchParams({ signal: 'spans', ...observeRange, where: JSON.stringify([{ column: 'service_name', value: svc.service_name }]) })}`}
                      className="font-mono text-[12.5px] font-medium text-[var(--declare)] no-underline hover:underline"
                    >
                      {svc.service_name}
                    </Link>
                  </td>
                  <td className="px-3 py-2.5">
                    {points ? (
                      <Sparkline points={points} label={`${svc.service_name} operations over range`} />
                    ) : (
                      <span className="font-mono text-[11.5px] text-[var(--muted)]">{trends && trends.state !== 'populated' ? 'unavailable' : '—'}</span>
                    )}
                  </td>
                  <td className="px-3 py-2.5 text-right font-mono text-[12px] tabular-nums text-[var(--text)]">{fmtNumber(svc.operations)}</td>
                  <td className="px-3 py-2.5 text-right font-mono text-[12px] tabular-nums">
                    <span className={cn(svc.errors > 0 ? 'font-medium text-[var(--danger-text)]' : 'text-[var(--muted)]')}>
                      {fmtNumber(svc.errors)} ({svc.error_percent.toFixed(1)}%)
                    </span>
                  </td>
                  <td className="px-3 py-2.5 text-right font-mono text-[12px] tabular-nums text-[var(--text)]">{svc.p95_ms === null ? '—' : fmtDuration(Math.round(svc.p95_ms))}</td>
                  <td className="px-4 py-2.5 text-right">
                    <Link to={verifyHref([{ column: 'service_name', value: svc.service_name }])} className="text-[12px] font-medium text-[var(--declare)] no-underline hover:underline">
                      Verify →
                    </Link>
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
    </>
  );
}

/** Whether the Cards inventory lists `kind`; a server-owned kind is counted but has no list. */
const listable = (kind: string) => (CARD_KINDS as readonly string[]).includes(kind);

/** Registered Cards per kind, each opening its inventory with prereleases, and the newest registrations at their exact version. */
function Inventory({ base, inventory }: { base: string; inventory: Loaded<CardTypes.CardInventoryResponse> }) {
  if (inventory.state === 'denied' || inventory.state === 'error') return <Unloaded read={inventory} />;
  if (inventory.state !== 'populated' || !inventory.data.counts.length) return <p className="m-0 p-4 text-[12.5px] text-[var(--muted)]">No cards registered.</p>;
  const { counts, recent } = inventory.data;
  return (
    <div className="p-4">
      <p className="m-0 mb-3 font-mono text-[12px] tabular-nums text-[var(--muted)]">{counts.reduce((sum, each) => sum + each.count, 0)} registered</p>
      <div className="mb-3 flex h-2 gap-0.5" aria-hidden="true">
        {counts.map((k) => (
          <span key={k.kind} style={{ flex: k.count, background: KIND_TOKENS[k.kind] ?? 'var(--border)' }} />
        ))}
      </div>
      <ul className="m-0 list-none space-y-1.5 p-0 text-[12.5px]" aria-label="Cards by kind">
        {counts.map((k) => (
          <li key={k.kind} className="flex items-center justify-between">
            <span className="inline-flex items-center gap-2 text-[var(--text)]">
              <span className="h-2 w-2 rounded-[1px]" style={{ background: KIND_TOKENS[k.kind] ?? 'var(--border)' }} />
              {listable(k.kind) ? (
                <Link to={`${base}/cards${writeInventory({ kind: k.kind as (typeof CARD_KINDS)[number], include_prerelease: true })}`} className="text-[var(--text)] no-underline hover:underline">
                  {k.kind}
                </Link>
              ) : (
                k.kind
              )}
            </span>
            <span className="font-mono text-[12px] tabular-nums text-[var(--muted)]">{k.count}</span>
          </li>
        ))}
      </ul>
      {recent.length > 0 && (
        <>
          <h3 className="m-0 mt-4 mb-2 text-[12.5px] font-semibold text-[var(--text)]">Recently registered</h3>
          <ul className="m-0 list-none space-y-1 p-0 text-[12.5px]" aria-label="Recently registered">
            {recent.map((card) => (
              <li key={card.card_uid} className="flex items-center justify-between gap-2">
                <Link to={`${base}/cards/detail${writeDetail({ kind: card.kind, name: card.name, version: card.version, uid: card.card_uid })}`} className="min-w-0 truncate text-[var(--declare)] no-underline hover:underline">
                  {card.name}
                </Link>
                <span className="font-mono text-[11.5px] text-[var(--muted)]">
                  {card.kind} · {card.version}
                </span>
              </li>
            ))}
          </ul>
        </>
      )}
    </div>
  );
}

/**
 * The viewer's Home charts: the selected dashboard, else the starters. Removing
 * a chart saves the layout without it; Reset clears the selection. One form
 * runs at a time, and a stale revision keeps the draft until Reload reads the
 * dashboard again.
 */
function HomeCharts({ base, charts }: { base: string; charts: Charts }) {
  const fetcher = useFetcher<Acted>();
  const revalidator = useRevalidator();
  const busy = fetcher.state !== 'idle' || revalidator.state !== 'idle';
  const acted = fetcher.state === 'idle' ? fetcher.data : undefined;
  const selected = 'problem' in charts.selected ? null : charts.selected;
  const asset = selected?.dashboard ?? null;
  const layout: Dashboard = asset ? (dashboardOf(asset) ?? { default_range: HOME_STARTERS.default_range, panels: [] }) : HOME_STARTERS;
  /** A dashboard created but not selected: until it is selected or Home is reset, no form creates another. */
  const recovering = Boolean(acted?.unselected);
  /** The conflict still standing: a reload that read a newer revision clears it. */
  const conflict = acted?.conflict && asset && acted.conflict.base === asset.revision ? acted.conflict : undefined;
  const chartQuery = (sql: string, params: readonly unknown[]) => `${base}/query?${new URLSearchParams({ sql, params: JSON.stringify(params), back: base })}`;
  const reset = (
    <fetcher.Form method="post">
      <input type="hidden" name="intent" value="reset" />
      <Button type="submit" size="xs" variant="ghost" disabled={busy}>
        Reset to starters
      </Button>
    </fetcher.Form>
  );

  let body: ReactNode;
  if ('problem' in charts.selected) body = <Refused problem={charts.selected.problem} />;
  else if (charts.execution && 'problem' in charts.execution) body = <Refused problem={charts.execution.problem} />;
  else if (!layout.panels.length) body = <Said>Your Home layout is empty. Reset to show the starter charts again.</Said>;
  else if (charts.execution)
    body = (
      <div className="p-3">
        <DashboardGrid panels={layout.panels} runs={charts.execution.panels} pending={false} queryHref={chartQuery} />
        <div className="flex flex-wrap gap-2 pt-3" aria-label="Remove a chart" role="group">
          {layout.panels.map((panel) => (
            <fetcher.Form key={panel.id} method="post">
              <input type="hidden" name="intent" value="layout" />
              <input type="hidden" name="definition" value={JSON.stringify(without(layout, panel.id))} />
              {asset && (
                <>
                  <input type="hidden" name="dashboard" value={asset.summary.id} />
                  <input type="hidden" name="base_revision" value={asset.revision} />
                  <input type="hidden" name="title" value={asset.title} />
                </>
              )}
              <Button type="submit" size="xs" disabled={busy || !!conflict || recovering} aria-label={`Remove ${panel.title ?? panel.id}`}>
                Remove {panel.title ?? panel.id}
              </Button>
            </fetcher.Form>
          ))}
        </div>
      </div>
    );

  return (
    <section className={SECTION} aria-label="Home charts">
      <header className={HEAD}>
        <h2 className={H2}>{asset ? `Your charts · ${asset.title}` : 'Charts'}</h2>
        <div className="flex items-center gap-3">
          <span className="font-mono text-[11.5px] text-[var(--muted)]">{asset ? `revision ${asset.revision}` : 'starters · removing one saves your own Home'}</span>
          {asset && (
            <Link to={`${base}/observe/dashboards/${encodeURIComponent(asset.summary.id)}`} className={TOOL}>
              Edit or copy →
            </Link>
          )}
          {('problem' in charts.selected || asset) && reset}
        </div>
      </header>
      {acted?.problem && (
        <div className="border-b border-[var(--border-soft)] p-4">
          <ProblemNotice problem={acted.problem}>
            {conflict ? `Revision ${conflict.base} is no longer current. Your layout of ${conflict.draft.panels.length} chart${conflict.draft.panels.length === 1 ? '' : 's'} is kept here; reload to edit the latest revision.` : undefined}
          </ProblemNotice>
          {conflict && (
            <Button type="button" size="xs" className="mt-2" disabled={busy} onClick={() => void revalidator.revalidate()}>
              Reload charts
            </Button>
          )}
          {acted.unselected && (
            <fetcher.Form method="post" className="mt-2 flex flex-wrap items-center gap-2">
              <p className="m-0 text-[12.5px] text-[var(--muted)]">
                Your charts were saved as dashboard <span className="font-mono">{acted.unselected}</span>, but Home could not select it.
              </p>
              <input type="hidden" name="intent" value="select" />
              <input type="hidden" name="dashboard_id" value={acted.unselected} />
              <Button type="submit" size="xs" disabled={busy}>
                Select it again
              </Button>
            </fetcher.Form>
          )}
        </div>
      )}
      {acted?.done && (
        <p className="m-0 border-b border-[var(--border-soft)] px-4 py-2 text-[12.5px] text-[var(--muted)]" role="status">
          {acted.done}
        </p>
      )}
      {body}
    </section>
  );
}
