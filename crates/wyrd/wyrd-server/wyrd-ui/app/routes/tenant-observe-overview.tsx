import { useEffect, useState, type ReactNode } from 'react';
import { Form, Link, data as answer, redirect, useActionData, useLoaderData, useLocation, useNavigate, type ActionFunctionArgs, type LoaderFunctionArgs } from 'react-router';
import type { AnalyticsAsset } from 'wyrd-ai';
import { OVERVIEW_SECTIONS, OVERVIEW_SERVICES, RangeSchema, failed, inputProblem, overviewBucket, resolveRange, wyrdProblem, type ChartProps, type Loaded, type OverviewSection, type Problem, type QueryResult } from 'wyrd-ai-ui/loaders';
import { fmtInstant, fmtNumber, parseInstant } from 'wyrd-ai-ui/format';
import { writeInventory } from '$lib/cards-host';
import { call } from '$lib/server/admin';
import { fmtCompact, fmtSeconds } from '$lib/gateway';
import { OVERVIEW_PRESETS, fromOverview, overviewDashboard, readOverview, writeOverview, writeState, type HostFilter, type ObserveState, type OverviewState } from '$lib/observe-host';
import { WyrdChart } from '~/components/CompactChart';
import { ObserveTop, ProblemNotice, Seg, type ShownProblem } from '~/components/observe/Console';
import { BODY, CONTROL, DataTable, LINK, NUM, SUB, TD } from '~/components/repositories/parts';
import { Button, EmptyState, MetricCard, PageHeader, Section as Card, Select, cn } from '~/components/ui/primitives';
import { useThemeMode } from '~/lib/chartTheme';
import { requireTenantSession, tenantAction } from '~/server/session';

/** The range the selection names, validated; a malformed one reads nothing. */
const applied = (state: OverviewState) => RangeSchema.safeParse(state.from !== undefined && state.to !== undefined ? { from: state.from, to: state.to } : { last: state.last });

/**
 * The Observe Overview's selection as this tenant's browser session, with
 * its range resolved once, so every section reads the same bounds. The load
 * reads no telemetry: the page reads each section from `overview/support` in
 * its own request, so a refused, failed or slow signal stops or holds only
 * its own sections. A malformed range issues no read.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session, url } = await requireTenantSession(params.tenantKey ?? '', request);
  const context = session.context().tenant;
  const tenant = { key: context.key, name: context.name };
  const selection = readOverview(url.searchParams);
  const range = applied(selection);
  if (!range.success) return { tenant, viewer: session.principalId, selection, problem: inputProblem('Overview', range.error.issues[0]) as ShownProblem, overview: undefined };
  const resolved = resolveRange(range.data);
  return { tenant, viewer: session.principalId, selection, problem: undefined, overview: { range: resolved, bucket: overviewBucket(resolved) } };
}

/**
 * Save as dashboard: create a private dashboard copy of this Overview's
 * selection through the shared analytics API, then open it for editing.
 * Reads no telemetry; the copy's panels run as their viewer.
 */
export function action({ params, request }: ActionFunctionArgs) {
  return tenantAction(params.tenantKey, request, async (_form, session, url) => {
    const state = readOverview(url.searchParams);
    const range = applied(state);
    if (!range.success) return answer({ problem: inputProblem('Overview', range.error.issues[0]) as ShownProblem }, { status: 400 });
    const created = (await (await call(session, 'POST', '/analytics/assets', overviewDashboard(state, resolveRange(range.data)))).json()) as AnalyticsAsset;
    throw redirect(`${url.pathname.replace(/\/overview$/, '')}/dashboards/${encodeURIComponent(created.summary.id)}?edit=1`, 303);
  });
}

type Section = ChartProps | Loaded<QueryResult>;
type Sections = Partial<Record<OverviewSection, Section>>;

/**
 * Every section of one selection, each from its own request and shown as it
 * settles. A newer selection or leaving the page cancels the requests in
 * flight; a section still being read is absent.
 */
function useSections(support: string | undefined): Sections {
  const [read, setRead] = useState<{ support?: string; sections: Sections }>({ sections: {} });
  useEffect(() => {
    if (!support) return;
    const controller = new AbortController();
    const settle = (name: OverviewSection, section: Section) => setRead((prior) => ({ support, sections: { ...(prior.support === support ? prior.sections : {}), [name]: section } }));
    for (const name of OVERVIEW_SECTIONS)
      fetch(`${support}&section=${name}`, { headers: { accept: 'application/json' }, signal: controller.signal })
        .then(async (response) => {
          const body = (await response.json()) as Section | Problem;
          settle(name, response.ok ? (body as Section) : failed(body as Problem));
        })
        .catch((cause: unknown) => {
          if (!controller.signal.aborted) settle(name, failed(wyrdProblem('upstream', cause instanceof Error ? cause.message : 'The section could not be read.')));
        });
    return () => controller.abort();
  }, [support]);
  return read.support === support ? read.sections : {};
}

const SIGNALS = { traces: 'Traces', logs: 'Logs' } as const;
const LABELS: Record<string, string> = { '1h': '1 hour', '6h': '6 hours', '24h': '24 hours', '7d': '7 days' };
type Row = { name: string; version: string | null; env: string | null; requests: number; errors: number; rate: number | null; p95?: number };

/** A read's rows as records keyed by column name; none unless it is populated. */
const records = (read: Loaded<QueryResult> | undefined) => (read?.state === 'populated' ? read.data.rows.map((row) => Object.fromEntries(read.data.columns.map((column, at) => [column.name, row[at]]))) : []);
const unread = (read: Loaded<QueryResult> | undefined) => (read && (read.state === 'denied' || read.state === 'error') ? read : undefined);
const why = (read: { state: string }) => (read.state === 'denied' ? 'Not readable' : 'Unavailable');
const pct = (value: unknown) => `${fmtNumber(Math.round(Number(value) * 10) / 10)}%`;
/** Milliseconds as `110 ms` or `1.2 s`. */
const ms = (value: unknown) => fmtSeconds(Number(value) / 1000);
const hhmm = (at: number) => new Date(at).toISOString().slice(11, 16);
const clock = (value: string) => fmtInstant(Date.parse(value));
/** How long ago an instant was, to the nearest minute, hour or day. */
const ago = (at: number) => {
  const minutes = Math.max(0, Math.round((Date.now() - at) / 60_000));
  return minutes < 60 ? `${minutes} min ago` : minutes < 1440 ? `${Math.round(minutes / 60)} h ago` : `${Math.round(minutes / 1440)} d ago`;
};
/** A selector's choices: what its read listed, and always the current selection. */
const listed = (read: Loaded<QueryResult> | undefined, column: string, chosen?: string) =>
  [...new Set([...records(read).map((each) => each[column]).filter((each): each is string => typeof each === 'string'), ...(chosen ? [chosen] : [])])].sort();
/** The Error rate chart with its series named as the reader reads it; its SQL keeps the `error_rate` column. */
const captioned = (chart: ChartProps): ChartProps => {
  const result =
    chart.result.state === 'populated' || chart.result.state === 'empty'
      ? { ...chart.result, data: { ...chart.result.data, columns: chart.result.data.columns.map((column) => (column.name === 'error_rate' ? { ...column, name: 'Error rate' } : column)) } }
      : chart.result;
  return { ...chart, input: { ...chart.input, y: ['Error rate'] } as ChartProps['input'], result };
};

/** One headline number: its value and caption, why it could not be read, or that it is still being read. */
function Stat({ id, label, read, caption, value }: { id: string; label: string; read: Loaded<QueryResult> | undefined; caption: (record?: Record<string, unknown>) => string; value: (record: Record<string, unknown>) => string }) {
  const refused = unread(read);
  const record = records(read)[0];
  return (
    <div data-testid={`stat-${id}`} aria-busy={read ? undefined : true}>
      <MetricCard
        className="h-full"
        label={label}
        value={!read ? '…' : refused ? why(refused) : record ? value(record) : '—'}
        detail={refused ? refused.problem.code : caption(read ? record : {})}
      />
    </div>
  );
}

const MUTED_LINE = 'm-0 px-4 py-3.5 text-[12.5px] text-[var(--muted)]';
const SMALL_LINK = 'text-[var(--declare)] no-underline hover:underline';

/**
 * The Observe Overview: what the tenant's traced Services did over one range.
 * Requests, errors and latency count observed root spans; each Service row
 * counts its own entry spans. Every control and link is a URL, so the
 * selection survives reload, Back and a shared link, and each signal opens
 * over the same range, Service and environment.
 */
export default function TenantObserveOverview() {
  const data = useLoaderData<typeof loader>();
  const failedSave = (useActionData<typeof action>() as { problem?: ShownProblem } | undefined)?.problem;
  const location = useLocation();
  const navigate = useNavigate();
  const themeMode = useThemeMode();
  const base = `/t/${encodeURIComponent(data.tenant.key)}`;
  const sel = data.selection;
  const ov = data.overview;
  const sections = useSections(ov && `${base}/observe/overview/support?${writeOverview({ ...sel, from: ov.range.from, to: ov.range.to })}`);
  const rows = (name: Exclude<OverviewSection, 'requests' | 'errorRate' | 'latency'>) => sections[name] as Loaded<QueryResult> | undefined;
  const services = rows('services');
  const failures = rows('failures');

  const here = (next: Partial<OverviewState>) => `?${writeOverview({ ...sel, ...next })}`;
  const pick = (field: 'service' | 'environment') => (event: { currentTarget: { value: string } }) => void navigate(here({ [field]: event.currentTarget.value || undefined }), { preventScrollReset: true });
  /** A signal page over the Overview's range and selection, narrowed to `row` and by `where`. */
  const signalHref = (signal: ObserveState['signal'], row?: Row, where: HostFilter[] = [], more: Partial<ObserveState> = {}) => {
    const chosen = row ? { ...sel, service: row.name, environment: row.env ?? undefined } : sel;
    return `${base}/observe?${writeState({ ...fromOverview(chosen, ov?.range ?? { from: '', to: '' }, signal, where), ...more })}`;
  };
  const queryHref = (executed: NonNullable<ChartProps['executed']>) => `${base}/query?${new URLSearchParams({ sql: executed.sql, params: JSON.stringify(executed.params), back: `${location.pathname}${location.search}` })}`;

  const loading = (title: string, unit: string): ChartProps => ({ input: { type: 'timeseries', title, sql: '', x: 'at', y: [], unit }, result: { state: 'loading' } });
  const trend = (name: 'requests' | 'errorRate' | 'latency', title: string, unit: string): ChartProps => {
    const read = sections[name];
    if (!read) return loading(title, unit);
    return 'input' in read ? read : { ...loading(title, unit), result: read };
  };
  const trends: { title: string; chart: ChartProps; note: string }[] = ov
    ? [
        { title: 'Requests', chart: trend('requests', 'Requests', 'spans'), note: `root spans per ${ov.bucket}${sel.environment ? '' : ', by environment'}` },
        { title: 'Error rate', chart: captioned(trend('errorRate', 'Error rate', '% of spans')), note: 'share of root spans with status Error, %' },
        { title: 'Latency', chart: trend('latency', 'Latency', 'seconds'), note: 'root-span duration, p50 and p95' },
      ]
    : [];

  let servicesBody: ReactNode;
  if (!services)
    servicesBody = (
      <p className={MUTED_LINE} aria-busy="true">
        Reading services…
      </p>
    );
  else if (services.state === 'empty' && !sel.service && !sel.environment)
    servicesBody = (
      <div data-testid="observe-empty">
        <EmptyState
          title="No traces in this range"
          description={
            <>
              Services appear here once they send OpenTelemetry traces to this workspace with a <span className="font-mono">service.name</span>. Logs and metrics are on their own tabs.
            </>
          }
          action={
            <Link className={CONTROL} to={`${base}/observe`}>
              Send telemetry to Wyrd
            </Link>
          }
        />
      </div>
    );
  else if (services.state === 'empty')
    servicesBody = (
      <div data-testid="observe-no-match">
        <EmptyState
          title="No service matches these filters"
          description={`Nothing was observed for ${sel.service ?? 'any service'} in ${sel.environment ?? 'any environment'} over this range. Choose another environment or service, or clear the filters.`}
          action={
            <Link className={CONTROL} to={here({ environment: undefined, service: undefined })}>
              Clear filters
            </Link>
          }
        />
      </div>
    );
  else {
    const refused = unread(services);
    const shown: Row[] = records(services).map((record) => ({
      name: String(record.service_name),
      version: (record.service_version as string | null) ?? null,
      env: (record.deployment_environment as string | null) ?? null,
      requests: Number(record.requests),
      errors: Number(record.errors ?? 0),
      rate: record.error_rate === null ? null : Number(record.error_rate),
      p95: record.p95_ms === null ? undefined : Number(record.p95_ms),
    }));
    servicesBody = (
      <DataTable label="Services table" columns={['Service', 'Environment', 'Requests', 'Errors', 'Error rate', 'p95', 'Open']} right={['Requests', 'Errors', 'Error rate', 'p95']}>
        {refused && (
          <tr>
            <td colSpan={7} className={TD}>
              <span className="text-[var(--muted)] italic">{why(refused)}</span> <span className="font-mono text-[12px] text-[var(--muted)]">{refused.problem.code}</span>
            </td>
          </tr>
        )}
        {shown.map((row) => (
          <tr key={JSON.stringify([row.name, row.version, row.env])} data-service={row.name} data-env={row.env ?? ''} className="hover:bg-[var(--surface-hover)]">
            {/* A recorded version opens that exact Service Card; without one, the inventory filtered to the name. */}
            <td className={TD}>
              <Link
                className={cn(LINK, 'block max-w-[min(32ch,40vw)] truncate font-semibold')}
                to={`${base}/cards${row.version ? `/detail?${new URLSearchParams({ kind: 'Service', name: row.name, version: row.version })}` : writeInventory({ kind: 'Service', query: row.name })}`}
                title={row.name}
                // Cards is not a route of this app yet, so the Service Card loads as a document.
                reloadDocument
              >
                {row.name}
              </Link>
              {row.version && <span className={cn(SUB, 'font-mono whitespace-nowrap')}>{row.version}</span>}
            </td>
            <td className={TD}>{row.env ?? '—'}</td>
            <td className={NUM}>{fmtNumber(row.requests)}</td>
            <td className={cn(NUM, row.errors > 0 && 'text-[var(--danger-text)]')}>{fmtNumber(row.errors)}</td>
            <td className={NUM}>{row.rate === null ? '—' : pct(row.rate)}</td>
            <td className={NUM}>{row.p95 === undefined ? '—' : ms(row.p95)}</td>
            <td className={cn(TD, 'whitespace-nowrap')}>
              <span className="flex gap-3">
                {(['traces', 'logs'] as const).map((signal) => (
                  <Link key={signal} className={LINK} to={signalHref(signal, row)} data-testid={`open-${signal}`}>
                    {SIGNALS[signal]}
                  </Link>
                ))}
              </span>
            </td>
          </tr>
        ))}
      </DataTable>
    );
  }

  const refusedFailures = unread(failures);
  return (
    <>
      <title>{`Observe · ${data.tenant.name} · Wyrd`}</title>
      <ObserveTop base={base} tenant={data.tenant.key} current="overview" trail={<strong>Overview</strong>} links={ov && { traces: signalHref('traces'), logs: signalHref('logs') }} />
      <PageHeader title="Observe" description="What your services did at runtime, from the traces, logs and metrics they send." />
      <div className={BODY}>
        {failedSave && (
          <ProblemNotice problem={failedSave} title="This Overview was not saved as a dashboard" testid="save-problem">
            {failedSave.title}
          </ProblemNotice>
        )}

        {data.problem ? (
          <ProblemNotice problem={data.problem} title="This range can't be read" testid="observe-error">
            {data.problem.title}
          </ProblemNotice>
        ) : (
          ov && (
            <>
              <div className="flex flex-wrap items-center gap-2" data-testid="observe-toolbar">
                <Seg
                  label="Range"
                  items={OVERVIEW_PRESETS.map((preset) => ({ key: preset, label: preset, to: here({ last: preset, from: undefined, to: undefined }), current: !sel.from && sel.last === preset, title: `Last ${LABELS[preset]}` }))}
                />
                <Select aria-label="Environment" className="w-auto" value={sel.environment ?? ''} onChange={pick('environment')}>
                  <option value="">All environments</option>
                  {listed(rows('environmentChoices'), 'deployment_environment', sel.environment).map((environment) => (
                    <option key={environment}>{environment}</option>
                  ))}
                </Select>
                <Select aria-label="Service" className="w-auto" value={sel.service ?? ''} onChange={pick('service')}>
                  <option value="">All services</option>
                  {listed(rows('serviceChoices'), 'service_name', sel.service).map((service) => (
                    <option key={service}>{service}</option>
                  ))}
                </Select>
                {(sel.environment || sel.service) && (
                  <Link className={CONTROL} to={here({ environment: undefined, service: undefined })}>
                    Clear filters
                  </Link>
                )}
                <Form method="post">
                  <Button type="submit" data-testid="save-dashboard">
                    Save as dashboard
                  </Button>
                </Form>
                <span className="ml-auto font-mono text-[12px] text-[var(--muted)]" data-testid="observe-freshness">
                  {sel.from ? `${clock(ov.range.from).replace(' UTC', '')} to ${clock(ov.range.to)}` : `Last ${LABELS[sel.last]} to ${hhmm(Date.parse(ov.range.to))} UTC`}
                </span>
              </div>

              <div className="grid grid-cols-2 gap-3 md:grid-cols-3 xl:grid-cols-5" data-testid="observe-stats">
                <Stat id="requests" label="Requests" read={rows('totals')} value={(record) => fmtCompact(Number(record.requests))} caption={() => 'Requests · root spans'} />
                <Stat id="errors" label="Error rate" read={rows('totals')} value={(record) => pct(record.error_rate)} caption={(record) => (!record ? 'No traces' : 'errors' in record ? `${fmtNumber(Number(record.errors))} root spans with status Error` : 'Root spans with status Error')} />
                <Stat id="p95" label="Latency" read={rows('totals')} value={(record) => ms(record.p95_ms)} caption={() => 'p95 root-span duration'} />
                <Stat id="logs" label="Error logs" read={rows('logTotals')} value={(record) => fmtCompact(Number(record.error_logs))} caption={(record) => (record ? 'Error logs · severity ERROR or above' : 'No logs')} />
                <Stat id="services" label="Services" read={rows('serviceCount')} value={(record) => fmtNumber(Number(record.services))} caption={() => 'Traced services'} />
              </div>

              <div className="grid grid-cols-1 gap-4 lg:grid-cols-3">
                {trends.map((tile) => (
                  <div key={tile.title} className="min-w-0">
                    {/* A brushed range narrows every section, keeping the preset a range change returns to. */}
                    <WyrdChart chart={tile.chart} title={tile.title} full height={140} themeMode={themeMode} onRangeSelect={(range) => void navigate(here(range), { preventScrollReset: true })} />
                    <p className="m-0 mt-1 flex flex-wrap gap-x-3 gap-y-1 font-mono text-[11px] text-[var(--muted)]">
                      <span>{tile.note}</span>
                      {tile.chart.executed && (
                        <Link className={SMALL_LINK} to={queryHref(tile.chart.executed)}>
                          Open in Query
                        </Link>
                      )}
                    </p>
                  </div>
                ))}
              </div>

              <Card
                aria-label="Services"
                padded={false}
                title="Services"
                description={`${sel.from ? 'This range' : LABELS[sel.last]}, highest error rate first`}
                actions={
                  <Link className={CONTROL} to={signalHref('traces', undefined, [{ column: 'status_code', value: 2 }])}>
                    Open failing traces
                  </Link>
                }
              >
                {servicesBody}
                <p className="m-0 border-t border-[var(--border-soft)] px-4 py-2.5 text-[12px] text-[var(--muted)]">
                  Each service counts its entry spans: its server and consumer spans, and the traces it starts. At most {OVERVIEW_SERVICES} service versions are listed; choose a service or environment to see others.
                </p>
              </Card>

              <Card aria-label="Recent failures" padded={false} title="Recent failures" description="root spans with status Error, newest first">
                <ul className="m-0 list-none divide-y divide-[var(--border-soft)] p-0" data-testid="observe-failures">
                  {!failures ? (
                    <li className={MUTED_LINE} aria-busy="true">
                      Reading failures…
                    </li>
                  ) : refusedFailures ? (
                    <li className={MUTED_LINE}>
                      {why(refusedFailures)} <span className="font-mono text-[12px]">{refusedFailures.problem.code}</span>
                    </li>
                  ) : records(failures).length === 0 ? (
                    <li className={MUTED_LINE}>No failed root spans in this range.</li>
                  ) : (
                    records(failures).map((failure) => {
                      const trace = String(failure.trace_id);
                      return (
                        <li key={`${trace} ${String(failure.span_id)}`} className="grid gap-1 px-4 py-3 text-[13px] text-[var(--text)]">
                          <div className="flex flex-wrap items-baseline gap-x-2.5 gap-y-0.5">
                            <b className="text-[14px] font-semibold">{String(failure.name)}</b>
                            <span className="text-[12px] text-[var(--muted)]">
                              {String(failure.service_name)} · {String(failure.deployment_environment ?? '—')} · {ago(parseInstant(failure.start_time_unix_nano))} · {ms(failure.duration_ms)}
                            </span>
                          </div>
                          {!!failure.status_message && (
                            <div className="flex gap-1.5 [overflow-wrap:anywhere]">
                              <span className="font-bold text-[var(--danger-text)]" aria-hidden="true">
                                ✕
                              </span>
                              {String(failure.status_message)}
                            </div>
                          )}
                          <div className="flex items-baseline gap-3">
                            <Link className={LINK} to={signalHref('traces', undefined, [], { trace })} data-testid="failure-trace">
                              Trace
                            </Link>
                            <Link className={LINK} to={signalHref('logs', undefined, [{ column: 'trace_id', value: trace }])}>
                              Logs
                            </Link>
                            <span className="font-mono text-[12px] text-[var(--muted)]">{trace.slice(0, 8)}…</span>
                          </div>
                        </li>
                      );
                    })
                  )}
                </ul>
              </Card>
            </>
          )
        )}
      </div>
    </>
  );
}
