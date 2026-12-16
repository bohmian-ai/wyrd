import { useEffect, useState, type ReactNode } from 'react';
import { Link, redirect, useLoaderData, useNavigate, useSearchParams, type LoaderFunctionArgs, type ShouldRevalidateFunctionArgs } from 'react-router';
import type { CardTypes } from 'wyrd-ai';
import { bucketWidth, wyrdProblem } from 'wyrd-ai-ui/loaders';
import { fmtDuration, fmtInstant, fmtNumber, fmtShortId, parseInstant } from 'wyrd-ai-ui/format';
import { explore } from '$lib/server/rum-explorer';
import { RUM_RANGES, RUM_TABS, readRum, readRumDrawer, readRumGroup, readRumView, rumExplorerHref, rumHref, rumResolved, rumWindow, type RumDrawer, type RumExplored, type RumGroup, type RumPerformanceShown, type RumRangeKey, type RumSection, type RumState, type RumTab, type RumView } from '$lib/rum-host';
import { ObserveTop, ProblemNotice, Seg, UrlDrawer, type ShownProblem } from '~/components/observe/Console';
import { BODY, DataTable, LINK, NUM, TD } from '~/components/repositories/parts';
import { VitalTrend } from '~/components/rum/VitalTrend';
import { Badge, Button, EmptyState, MetricCard, Notice, PageHeader, Section, Select, Tabs, cn } from '~/components/ui/primitives';
import { observedTraceHref } from '$lib/observe-host';
import { requireTenantSession } from '~/server/session';

/**
 * After the first paint the page reads only what a navigation changes, from
 * `rum/explorer`. The load runs again only for a URL without a window, which
 * it resolves and redirects.
 */
export function shouldRevalidate({ currentUrl, nextUrl, defaultShouldRevalidate }: ShouldRevalidateFunctionArgs) {
  if (currentUrl.pathname !== nextUrl.pathname) return defaultShouldRevalidate;
  return !(nextUrl.searchParams.get('from') && nextUrl.searchParams.get('to'));
}

/**
 * The Browser explorer's first paint as this session. A URL without an
 * absolute window first resolves its range at this instant and redirects,
 * so reload, Back and every later page, tab and drill-down share that
 * window. Then one server read returns the application selector's first
 * page, the URL's application (or the tenant's first), its view, its error
 * group's occurrences and the open session or error.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session, url } = await requireTenantSession(params.tenantKey ?? '', request);
  const resolved = rumResolved(url, Date.now());
  if (resolved) throw redirect(resolved, 307);
  const { range: _range, ...ask } = readRum(url.searchParams);
  const tenant = session.context().tenant;
  return { tenant: { key: tenant.key, name: tenant.name }, viewer: session.principalId, search: url.searchParams.toString(), explored: await explore(session, { ...ask, applications: true }) };
}

/** What the page shows: the state its sections were read for, and those sections. */
interface Shown {
  readonly view: RumView;
  readonly group: RumGroup | null;
  readonly drawer: RumDrawer;
  readonly read: Omit<RumExplored, 'applications'>;
  /** Why the view's own request failed. Nothing was read for the view, so `read` is empty and the page shows this instead. */
  readonly failed?: ShownProblem;
}
const NOTHING: Shown['read'] = { application: null, sessions: null, errors: null, performance: null, occurrences: null, timeline: null, error: null };
const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);
const stateOf = (params: URLSearchParams) => ({ view: readRumView(params), group: readRumGroup(params), drawer: readRumDrawer(params) });

/**
 * The explorer's sections for the URL. The first paint is the load's read; a
 * later navigation issues one `rum/explorer` request for exactly the levels
 * it changed: the view (which rereads its open group and drawer), the error
 * group's occurrence page, or the open session or error. Closing a group or
 * a drawer reads nothing. A newer navigation cancels the read it supersedes,
 * and the page keeps showing what it last read until the newer one settles.
 * A request that fails, by refusal, network or an unreadable body, is said:
 * the view's as `failed`, a group's or drawer's as that section's refusal.
 */
function useExplorer(base: string, boot: RumExplored, bootSearch: string, search: string): Shown {
  const [shown, setShown] = useState<Shown>(() => ({ ...stateOf(new URLSearchParams(bootSearch)), read: boot }));
  useEffect(() => {
    const { view, group, drawer } = stateOf(new URLSearchParams(search));
    const app = shown.read.application?.name;
    // After a failed view request nothing shown belongs to a view, so the next navigation reads its view whole.
    const viewChanged = !!shown.failed || !same({ ...view, app: view.app ?? app }, { ...shown.view, app: shown.view.app ?? app });
    const groupChanged = viewChanged || !same(group, shown.group);
    const drawerChanged = viewChanged || !same(drawer, shown.drawer);
    if (!groupChanged && !drawerChanged) return;
    const settle = (answer: Partial<RumExplored>) =>
      setShown((prior) => ({
        view,
        group,
        drawer,
        read: {
          application: viewChanged ? (answer.application ?? null) : prior.read.application,
          sessions: viewChanged ? (answer.sessions ?? null) : prior.read.sessions,
          errors: viewChanged ? (answer.errors ?? null) : prior.read.errors,
          performance: viewChanged ? (answer.performance ?? null) : prior.read.performance,
          occurrences: groupChanged ? (answer.occurrences ?? null) : prior.read.occurrences,
          timeline: drawerChanged ? (answer.timeline ?? null) : prior.read.timeline,
          error: drawerChanged ? (answer.error ?? null) : prior.read.error,
        },
      }));
    const wantsGroup = groupChanged && !!group;
    const wantsDrawer = drawerChanged && !!(drawer.session || drawer.error);
    if (!viewChanged && (!app || (!wantsGroup && !wantsDrawer))) return settle({});
    const { range: _range, ...viewAsk } = view;
    const ask: Partial<RumState> = viewChanged ? { ...viewAsk, ...group, ...drawer } : { app, from: view.from, to: view.to, ...(wantsGroup ? group : {}), ...(wantsDrawer ? drawer : {}) };
    const fail = (problem: ShownProblem) => {
      if (viewChanged) return setShown({ view, group, drawer, read: NOTHING, failed: problem });
      const refused = { problem } as RumSection<never>;
      settle({ ...(wantsGroup ? { occurrences: refused } : {}), ...(wantsDrawer && drawer.error ? { error: refused } : {}), ...(wantsDrawer && drawer.session ? { timeline: refused } : {}) });
    };
    const controller = new AbortController();
    fetch(rumExplorerHref(base, ask), { headers: { accept: 'application/json' }, signal: controller.signal })
      .then(async (response) => {
        const body = (await response.json()) as RumExplored | ShownProblem;
        if (response.ok) settle(body as RumExplored);
        else fail(body as ShownProblem);
      })
      .catch((cause: unknown) => {
        if (!controller.signal.aborted) fail(wyrdProblem('upstream', cause instanceof Error ? cause.message : 'The explorer could not be read.'));
      });
    return () => controller.abort();
  }, [base, search]);
  return shown;
}

const TAB_LABELS: Record<RumTab, string> = { sessions: 'Sessions', errors: 'Errors', performance: 'Performance' };
const MAPPING: Record<CardTypes.RumMappingStatus, { word: string; tone: 'ok' | 'declare' | 'warn' | 'neutral'; why: string }> = {
  resolved: { word: 'Resolved', tone: 'ok', why: 'An uploaded source map matched this release and file.' },
  pending: { word: 'Pending', tone: 'declare', why: 'Resolution is waiting to run.' },
  unmatched: { word: 'Unmatched', tone: 'warn', why: 'No uploaded source map matches this release and file yet; a late upload resolves it.' },
  unavailable: { word: 'Unavailable', tone: 'warn', why: 'The matching source map was deleted or expired.' },
  not_applicable: { word: 'No stack', tone: 'neutral', why: 'This error carried no stack to map.' },
};
/** A muted explanatory line. */
const HINT = 'm-0 text-[12px] text-[var(--muted)]';
const MONO_CELL = cn(TD, 'font-mono text-[12.5px] whitespace-nowrap');
const VITALS: readonly CardTypes.RumVitalName[] = ['LCP', 'INP', 'CLS'];
const TRENDS = { LCP: 'lcp_trend', INP: 'inp_trend', CLS: 'cls_trend' } as const;

/** Browser-measured milliseconds, whole. */
const duration = (ms: number) => fmtDuration(Math.round(ms));
/** A sampling rate as a percentage. */
const rate = (value: number) => `${fmtNumber(value * 100)}%`;
/** A vital's value in its unit; no measurement is Unknown, never zero. */
const vital = (value: number | null | undefined, unit: CardTypes.RumVitalUnit) => (value == null ? 'Unknown' : unit === 'ms' ? duration(value) : fmtNumber(value));
const instant = (at: string) => fmtInstant(parseInstant(at));
const unitOf = (name: CardTypes.RumVitalName): CardTypes.RumVitalUnit => (name === 'CLS' ? 'unitless' : 'ms');

/**
 * One slot per trend bucket of the window, anchored at its start as the
 * server bins them, so a bucket nothing was measured in is a gap at its own
 * time rather than a zero or a wider neighbour.
 */
function slots(points: readonly CardTypes.RumVitalPoint[], window: { from: string; to: string }) {
  const width = bucketWidth(window);
  const start = Date.parse(window.from);
  const count = Math.max(1, Math.ceil((Date.parse(window.to) - start) / width));
  const x = Array.from({ length: count }, (_, index) => start + index * width);
  const values: (number | null)[] = x.map(() => null);
  for (const point of points) {
    const index = Math.round((parseInstant(point.at) - start) / width);
    if (index >= 0 && index < count) values[index] = point.p75 ?? null;
  }
  return { x, values };
}

function Pager({ label, current, following, href }: { label: string; current: string | undefined; following: string | null | undefined; href: (cursor: string | undefined) => string }) {
  if (!current && !following) return null;
  return (
    <nav className="flex gap-4" aria-label={`${label} pages`}>
      {current && (
        <Link className={LINK} to={href(undefined)}>
          First page
        </Link>
      )}
      {following && (
        <Link className={LINK} to={href(following)}>
          Next 50
        </Link>
      )}
    </nav>
  );
}

function Panel({ title, sub, problem, children }: { title: string; sub: string; problem?: ShownProblem; children: ReactNode }) {
  return (
    <Section aria-label={title} title={title} description={sub} padded={false}>
      {problem ? (
        <div className="p-4">
          <ProblemNotice problem={problem} />
        </div>
      ) : (
        children
      )}
    </Section>
  );
}

export default function TenantRum() {
  const data = useLoaderData<typeof loader>();
  // Keyed by tenant as well as search: the same query under another tenant starts from that tenant's read.
  return <Explorer key={`${data.tenant.key}:${data.search}`} data={data} />;
}

/**
 * Browser: what people's browsers recorded for one RUM application over one
 * resolved ingestion-time window. Sessions page fifty at a time and open
 * their timeline; error groups of an exact type and message open their
 * occurrences, and an occurrence opens its error with its stack mapping;
 * Performance shows each view's latest vitals, slow pages and requests. The
 * application, window, view, list pages, group and open drawer live in the
 * URL; every number is the server's.
 */
function Explorer({ data }: { data: ReturnType<typeof useLoaderData<typeof loader>> }) {
  const navigate = useNavigate();
  const [search] = useSearchParams();
  const base = `/t/${encodeURIComponent(data.tenant.key)}`;
  const { view, group, drawer, read, failed } = useExplorer(base, data.explored, data.search, search.toString());
  const applications = data.explored.applications;
  const application = read.application;
  const app = view.app ?? application?.name;
  const window = { from: view.from ?? '', to: view.to ?? '' };

  /** The URL of `next` within this application and window, on this tab unless `next` names another. */
  const at = (next: Partial<RumState>) => rumHref(base, { app, range: view.range, from: view.from, to: view.to, tab: view.tab, ...next });
  /** The list position and group a drawer opens over, and returns to when it closes. */
  const under: Partial<RumState> = { page: view.page, cursor: view.cursor, ...group };
  const closed = at(under);
  /** Go to `next` over a window resolved now: a new application, range or refresh starts the list over and closes everything open. */
  const fresh = (next: Partial<RumState>) => {
    const range = next.range ?? view.range;
    void navigate(rumHref(base, { app, tab: view.tab, page: view.page, ...next, range, ...rumWindow(range, Date.now()) }));
  };
  /** The tenant trace page of the trace a correlated resource request continued, over this window, returning to Observe's list of it. */
  const traceLink = (trace: string) => observedTraceHref(base, trace, window);

  // Selector pages the reader asked for after the first; the first page stays the server's.
  const [extra, setExtra] = useState<CardTypes.RumApplication[]>([]);
  const [after, setAfter] = useState<string | null>();
  const [loadingMore, setLoadingMore] = useState(false);
  const listed = applications?.value ? [...applications.value.applications, ...extra] : [];
  const next = after === undefined ? applications?.value?.next_after : after;
  const more = async () => {
    if (!next) return;
    setLoadingMore(true);
    try {
      const response = await fetch(`${base}/rum/applications?${new URLSearchParams({ after: next })}`, { headers: { accept: 'application/json' } });
      if (!response.ok) return;
      const page = (await response.json()) as CardTypes.RumApplicationList;
      setExtra((known) => [...known, ...page.applications]);
      setAfter(page.next_after ?? null);
    } finally {
      setLoadingMore(false);
    }
  };

  const sessions = (list: CardTypes.RumSessionList) => (
    <>
      {view.page && (
        <p className="m-0 text-[13px] text-[var(--text)]" data-testid="rum-page-filter">
          Sessions that viewed <b>{view.page}</b>, with every event they recorded ·{' '}
          <Link className={LINK} to={at({})}>
            Clear filter
          </Link>
        </p>
      )}
      {!list.sessions.length ? (
        <Section>
          <EmptyState title="No sessions in this window" description="Sessions appear once the application's relay delivers browser batches." />
        </Section>
      ) : (
        <>
          <p className={HINT}>Activity received in this window, latest first. First and last seen are the session's observed events here, not its whole lifetime.</p>
          <Section padded={false}>
            <DataTable label="Sessions" columns={['Session', 'First seen', 'Last seen', 'Observed', 'Views', 'Events', 'Errors', 'Release', 'Environment', 'Sampled at']} right={['Observed', 'Views', 'Events', 'Errors', 'Sampled at']}>
              {list.sessions.map((row) => (
                <tr key={row.session_id} className="hover:bg-[var(--surface-hover)]">
                  <td className={MONO_CELL}>
                    <Link className={cn(LINK, 'text-[12.5px]')} to={at({ page: view.page, cursor: view.cursor, session: row.session_id })} title={row.session_id} preventScrollReset>
                      {fmtShortId(row.session_id)}
                    </Link>
                  </td>
                  <td className={MONO_CELL}>{instant(row.first_seen)}</td>
                  <td className={MONO_CELL}>{instant(row.last_seen)}</td>
                  <td className={NUM}>{duration(parseInstant(row.last_seen) - parseInstant(row.first_seen))}</td>
                  <td className={NUM}>{fmtNumber(row.views)}</td>
                  <td className={NUM}>{fmtNumber(row.events)}</td>
                  <td className={cn(NUM, row.errors > 0 && 'text-[var(--danger-text)]')}>{fmtNumber(row.errors)}</td>
                  <td className={TD}>{row.release}</td>
                  <td className={TD}>{row.environment}</td>
                  <td className={NUM}>{rate(row.sample_rate)}</td>
                </tr>
              ))}
            </DataTable>
          </Section>
        </>
      )}
      <Pager label="Sessions" current={view.cursor} following={list.next_cursor} href={(cursor) => at({ page: view.page, cursor })} />
    </>
  );

  const errors = (list: CardTypes.RumErrorGroupList) => (
    <>
      {!list.groups.length ? (
        <Section>
          <EmptyState title="No errors in this window" />
        </Section>
      ) : (
        <>
          <p className={HINT}>Errors of the exact same type and message, most occurrences first. Affected sessions are an estimate.</p>
          <Section padded={false}>
            <DataTable label="Errors" columns={['Error', 'Occurrences', 'Sessions (est.)', 'Last received']} right={['Occurrences', 'Sessions (est.)']}>
              {list.groups.map((each) => {
                const open = group?.error_type === each.type && group.message === each.message;
                return (
                  <tr key={`${each.type}\u0000${each.message}`} aria-current={open ? 'true' : undefined} className={open ? 'bg-[var(--declare-soft)]' : 'hover:bg-[var(--surface-hover)]'}>
                    <td className={TD}>
                      <Link className={cn(LINK, 'font-mono text-[12.5px] font-semibold')} to={at({ cursor: view.cursor, error_type: each.type, message: each.message })} preventScrollReset>
                        {each.type}
                      </Link>{' '}
                      <span className="[overflow-wrap:anywhere]">{each.message}</span>
                    </td>
                    <td className={NUM}>{fmtNumber(each.occurrences)}</td>
                    <td className={NUM} title="Estimated distinct sessions">
                      ~{fmtNumber(each.sessions_estimate)}
                    </td>
                    <td className={MONO_CELL}>{instant(each.last_seen)}</td>
                  </tr>
                );
              })}
            </DataTable>
          </Section>
        </>
      )}
      <Pager label="Errors" current={view.cursor} following={list.next_cursor} href={(cursor) => at({ cursor })} />
      {group && (
        <Section
          aria-label="Occurrences"
          padded={false}
          title="Occurrences"
          description={
            <span className="[overflow-wrap:anywhere]">
              <b className="font-mono text-[var(--text)]">{group.error_type}</b> {group.message}
            </span>
          }
          actions={
            <Link className={LINK} to={at({ cursor: view.cursor })} preventScrollReset>
              Close
            </Link>
          }
        >
          {read.occurrences?.problem ? (
            <div className="p-4">
              <ProblemNotice problem={read.occurrences.problem} />
            </div>
          ) : (
            read.occurrences?.value && (
              <>
                {!read.occurrences.value.occurrences.length ? (
                  <EmptyState title="No occurrences in this window" />
                ) : (
                  <DataTable label="Occurrence list" columns={['Received', 'Browser time', 'Session', 'Release', 'Environment']}>
                    {read.occurrences.value.occurrences.map((each) => (
                      <tr key={each.event_id} className="hover:bg-[var(--surface-hover)]">
                        <td className={MONO_CELL}>
                          <Link className={cn(LINK, 'text-[12.5px]')} to={at({ ...under, error: each.event_id })} preventScrollReset>
                            {instant(each.ingested_at)}
                          </Link>
                        </td>
                        <td className={MONO_CELL}>{instant(each.client_time)}</td>
                        <td className={MONO_CELL}>
                          <Link className={cn(LINK, 'text-[12.5px]')} to={at({ ...under, session: each.session_id })} title={each.session_id} preventScrollReset>
                            {fmtShortId(each.session_id)}
                          </Link>
                        </td>
                        <td className={TD}>{each.release}</td>
                        <td className={TD}>{each.environment}</td>
                      </tr>
                    ))}
                  </DataTable>
                )}
                <div className="empty:hidden border-t border-[var(--border-soft)] px-4 py-2.5">
                  <Pager label="Occurrences" current={group.occurrence_cursor} following={read.occurrences.value.next_cursor} href={(occurrence_cursor) => at({ cursor: view.cursor, ...group, occurrence_cursor })} />
                </div>
              </>
            )
          )}
        </Section>
      )}
    </>
  );

  const performance = (summary: RumPerformanceShown) => {
    const failed = (section: CardTypes.RumPerformanceSection) => summary.problems.find((each) => each.section === section)?.problem;
    const sampling = summary.sampling;
    const vitalsProblem = failed('vitals');
    return (
      <>
        {sampling?.min_sample_rate != null && sampling.max_sample_rate != null ? (
          <p className={HINT} data-testid="rum-sampled">
            Sampled at {sampling.min_sample_rate === sampling.max_sample_rate ? rate(sampling.min_sample_rate) : `${rate(sampling.min_sample_rate)}–${rate(sampling.max_sample_rate)}`} of sessions; counts are recorded samples, not total traffic.
          </p>
        ) : (
          failed('sampling') && (
            <p className={HINT} data-testid="rum-sampled">
              Sampling unknown: {failed('sampling')?.code}
            </p>
          )
        )}
        {vitalsProblem ? (
          <ProblemNotice problem={vitalsProblem} title="Web Vitals could not be read" />
        ) : (
          <section aria-label="Web Vitals" className="grid gap-2">
            <p className={HINT}>Web Vitals · p75 of each view's latest sample in this window</p>
            <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
              {VITALS.map((name) => {
                const tile = summary.vitals?.find((each) => each.name === name);
                return (
                  <div key={name} data-testid={`rum-vital-${name}`}>
                    <MetricCard label={`${name} p75`} value={vital(tile?.p75, unitOf(name))} detail={`${fmtNumber(tile?.measured_views ?? 0)} measured views`} />
                  </div>
                );
              })}
            </div>
          </section>
        )}
        <div className="grid grid-cols-1 gap-4 lg:grid-cols-3">
          {VITALS.map((name) => {
            const trend = summary[TRENDS[name]];
            const plotted = trend?.length ? slots(trend, window) : undefined;
            return (
              <Panel key={name} title={`${name} trend`} sub="p75 per bucket received" problem={failed(TRENDS[name])}>
                {plotted ? (
                  <div className="px-4 py-3">
                    <VitalTrend label={`${name} p75`} x={plotted.x} values={plotted.values} format={(value) => vital(value, unitOf(name))} />
                  </div>
                ) : (
                  <EmptyState title={`No ${name} measured in this window`} />
                )}
              </Panel>
            );
          })}
        </div>
        <Panel title="Slowest pages" sub="top ten by LCP p75 · views that started in this window, with measured views" problem={failed('pages')}>
          {!summary.pages?.length ? (
            <EmptyState title="No views in this window" />
          ) : (
            <DataTable label="Slow page list" columns={['Page', 'Views', 'LCP p75', 'INP p75', 'CLS p75']} right={['Views', 'LCP p75', 'INP p75', 'CLS p75']}>
              {summary.pages.map((row) => (
                <tr key={row.page} className="hover:bg-[var(--surface-hover)]">
                  <td className={TD}>
                    <Link className={cn(LINK, 'font-mono text-[12.5px]')} to={at({ tab: 'sessions', page: row.page })}>
                      {row.page}
                    </Link>
                  </td>
                  <td className={NUM}>{fmtNumber(row.views)}</td>
                  <td className={NUM}>
                    {vital(row.lcp_p75_ms, 'ms')} <span className="text-[var(--muted)]">· {fmtNumber(row.lcp_views)}</span>
                  </td>
                  <td className={NUM}>
                    {vital(row.inp_p75_ms, 'ms')} <span className="text-[var(--muted)]">· {fmtNumber(row.inp_views)}</span>
                  </td>
                  <td className={NUM}>
                    {vital(row.cls_p75, 'unitless')} <span className="text-[var(--muted)]">· {fmtNumber(row.cls_views)}</span>
                  </td>
                </tr>
              ))}
            </DataTable>
          )}
        </Panel>
        <Panel title="Slowest requests" sub="top ten by p75 duration · failed means no response or status 500 or more" problem={failed('resources')}>
          {!summary.resources?.length ? (
            <EmptyState title="No requests in this window" />
          ) : (
            <DataTable label="Slow request list" columns={['Request', 'Count', 'Failures', 'Failure rate', 'p75']} right={['Count', 'Failures', 'Failure rate', 'p75']}>
              {summary.resources.map((row) => (
                <tr key={`${row.method} ${row.url}`} className="hover:bg-[var(--surface-hover)]">
                  <td className={cn(TD, 'font-mono text-[12.5px] [overflow-wrap:anywhere]')}>
                    <span className="text-[var(--muted)]">{row.method}</span> {row.url}
                  </td>
                  <td className={NUM}>{fmtNumber(row.requests)}</td>
                  <td className={cn(NUM, row.failures > 0 && 'text-[var(--danger-text)]')}>{fmtNumber(row.failures)}</td>
                  <td className={NUM}>{fmtNumber(row.failure_percent)}%</td>
                  <td className={NUM}>{row.p75_ms == null ? 'Unknown' : duration(row.p75_ms)}</td>
                </tr>
              ))}
            </DataTable>
          )}
        </Panel>
      </>
    );
  };

  const tabRead = read.sessions ?? read.errors ?? read.performance;
  const timeline = read.timeline;
  const opened = read.error;
  const detail = opened?.value;
  const reported = detail?.event.event.kind === 'error' ? detail.event.event : undefined;

  return (
    <>
      <title>{`Browser · Observe · ${data.tenant.name} · Wyrd`}</title>
      <ObserveTop base={base} tenant={data.tenant.key} current="browser" trail={<strong>Browser</strong>} />
      <PageHeader title="Browser" description="What people's browsers recorded in your applications: sessions, errors and performance, relayed through each application's own backend." />
      <div className={cn(BODY, 'min-w-0')}>
        {failed ? (
          <>
            <ProblemNotice problem={failed} title="Browser data could not be read" testid="rum-request-error" />
            <div>
              <Button onClick={() => fresh({})}>Try again</Button>
            </div>
          </>
        ) : !applications || applications.problem ? (
          applications?.problem && <ProblemNotice problem={applications.problem} />
        ) : !applications.value.applications.length ? (
          <Section>
            <EmptyState
              title="No browser applications yet"
              description="Register a browser application for a Service and install wyrd-ai/browser behind a same-origin relay to inspect sessions, errors, and web vitals here."
            />
          </Section>
        ) : !application && tabRead?.problem ? (
          // A refused or unavailable read names no application either; say that, not that the application is missing.
          <ProblemNotice problem={tabRead.problem} />
        ) : !application ? (
          <Section>
            <EmptyState
              title={`No application named ${view.app ?? ''}`}
              description="It was deleted or never registered. Pick one of this tenant's applications below."
              action={
                <ul className="m-0 flex list-none flex-wrap justify-center gap-x-4 gap-y-1 p-0">
                  {applications.value.applications.map((each) => (
                    <li key={each.name}>
                      <Link className={LINK} to={at({ app: each.name, tab: 'sessions' })}>
                        {each.name}
                      </Link>
                    </li>
                  ))}
                </ul>
              }
            />
          </Section>
        ) : (
          <>
            <Tabs aria-label="Browser views" tabs={RUM_TABS.map((tab) => ({ id: tab, label: TAB_LABELS[tab] }))} value={view.tab} onChange={(tab) => void navigate(at({ tab }))} />
            <div className="flex flex-wrap items-center gap-2">
              <Select aria-label="Application" className="w-auto" value={application.name} onChange={(event) => fresh({ app: event.currentTarget.value, page: undefined })}>
                {listed.map((each) => (
                  <option key={each.name}>{each.name}</option>
                ))}
                {!listed.some((each) => each.name === application.name) && <option>{application.name}</option>}
              </Select>
              {next && (
                <Button onClick={() => void more()} disabled={loadingMore}>
                  More applications
                </Button>
              )}
              <Seg label="Range" items={(Object.keys(RUM_RANGES) as RumRangeKey[]).map((key) => ({ key, label: key, current: view.range === key, onClick: () => fresh({ range: key }) }))} />
              <Button onClick={() => fresh({})}>Refresh</Button>
              <span className={cn(HINT, 'font-mono')} data-testid="rum-window">
                Received {view.from ? instant(view.from) : ''} – {view.to ? instant(view.to) : ''}
              </span>
              <span className={HINT} data-testid="rum-setup">
                Service <b className="font-mono font-normal text-[var(--text)]">{application.service}</b> · {application.environments.join(', ')}
              </span>
            </div>

            {tabRead?.problem ? <ProblemNotice problem={tabRead.problem} /> : read.sessions?.value ? sessions(read.sessions.value) : read.errors?.value ? errors(read.errors.value) : read.performance?.value ? performance(read.performance.value) : null}
          </>
        )}
      </div>

      {timeline && (
        <UrlDrawer wide title={`Session ${fmtShortId(drawer.session ?? '')}`} close={closed}>
          {timeline.problem ? (
            <ProblemNotice problem={timeline.problem} />
          ) : (
            <div className="grid gap-2">
              <p className={cn(HINT, 'font-mono [overflow-wrap:anywhere]')}>{timeline.value.session_id}</p>
              <p className={HINT}>Events received in this window, in the order the browser recorded them.</p>
              <ol className="m-0 list-none divide-y divide-[var(--border-soft)] p-0 font-mono text-[12px] text-[var(--text)]" aria-label="Session timeline">
                {timeline.value.events.map(({ event }) => (
                  <li key={event.event_id} data-kind={event.kind} className="grid grid-cols-[72px_80px_minmax(0,1fr)] gap-2 py-2">
                    <span className="text-[var(--muted)]">{instant(event.client_time).slice(11, 16)}</span>
                    <span className={event.kind === 'error' ? 'text-[var(--danger-text)]' : 'text-[var(--muted)]'}>{event.kind.replace('_', ' ')}</span>
                    <span className="[overflow-wrap:anywhere]">
                      {event.kind === 'view' ? (
                        <>
                          <b>{event.view.name}</b> {event.view.loading_type === 'initial' ? 'page load' : 'route change'}
                        </>
                      ) : event.kind === 'resource' ? (
                        <>
                          <span className="text-[var(--muted)]">{event.resource.method}</span> {event.resource.url} · {event.resource.status_code ?? event.resource.outcome} · {duration(event.resource.duration_ms)}
                          {event.resource.trace_id && (
                            <>
                              {' '}
                              ·{' '}
                              <Link className={cn(LINK, 'text-[12px]')} to={traceLink(event.resource.trace_id)}>
                                Trace {fmtShortId(event.resource.trace_id)}
                              </Link>
                            </>
                          )}
                        </>
                      ) : event.kind === 'error' ? (
                        <>
                          <Link className={cn(LINK, 'text-[12px] font-semibold')} to={at({ ...under, error: event.event_id })} preventScrollReset>
                            {event.error.type}
                          </Link>{' '}
                          {event.error.message}
                        </>
                      ) : event.kind === 'action' ? (
                        <>
                          <b>{event.action.name}</b>
                          {event.action.duration_ms != null && ` · ${duration(event.action.duration_ms)}`}
                        </>
                      ) : event.kind === 'long_task' ? (
                        duration(event.long_task.duration_ms)
                      ) : event.kind === 'vital' ? (
                        <>
                          <b>{event.vital.name}</b> {vital(event.vital.value, event.vital.unit)}
                        </>
                      ) : null}
                    </span>
                  </li>
                ))}
              </ol>
              <Pager label="Timeline" current={drawer.event_cursor} following={timeline.value.next_cursor} href={(event_cursor) => at({ ...under, session: timeline.value.session_id, event_cursor })} />
            </div>
          )}
        </UrlDrawer>
      )}

      {opened && (
        <UrlDrawer wide title="Error" close={closed}>
          {opened.problem ? (
            <ProblemNotice problem={opened.problem} />
          ) : (
            detail &&
            reported && (
              <div className="grid gap-3 text-[13px] text-[var(--text)]">
                <p className="m-0 [overflow-wrap:anywhere]">
                  <b className="font-mono">{reported.error.type}</b> <span>{reported.error.message}</span>
                </p>
                <p className={HINT}>
                  {instant(reported.client_time)} · release {detail.event.release} · {detail.event.environment} ·{' '}
                  <Link className={cn(LINK, 'text-[12px]')} to={at({ ...under, session: reported.session_id })} preventScrollReset>
                    session {fmtShortId(reported.session_id)}
                  </Link>
                </p>
                <p className="m-0 flex flex-wrap items-center gap-2 text-[12.5px]">
                  <span data-testid="rum-mapping">
                    <Badge tone={MAPPING[detail.mapping.status].tone}>{MAPPING[detail.mapping.status].word}</Badge>
                  </span>
                  {MAPPING[detail.mapping.status].why}
                </p>
                {detail.mapping.frames?.length ? (
                  <Section padded={false}>
                    <DataTable label="Original frames" columns={['Original', 'Minified']}>
                      {detail.mapping.frames.map((frame, index) => (
                        <tr key={index}>
                          <td className={cn(TD, 'font-mono text-[12.5px] [overflow-wrap:anywhere]')}>
                            {frame.original ? (
                              <>
                                {frame.original.function ?? '(anonymous)'}{' '}
                                <span className="text-[var(--muted)]">
                                  {frame.original.file}:{frame.original.line}:{frame.original.column}
                                </span>
                              </>
                            ) : (
                              <span className="text-[var(--muted)]">Not mapped</span>
                            )}
                          </td>
                          <td className={cn(TD, 'font-mono text-[12.5px] text-[var(--muted)] [overflow-wrap:anywhere]')}>
                            {frame.minified.file}:{frame.minified.line}:{frame.minified.column}
                          </td>
                        </tr>
                      ))}
                    </DataTable>
                  </Section>
                ) : (
                  detail.mapping.status === 'resolved' &&
                  !detail.mapping.source_access && (
                    <div data-testid="rum-source-hidden">
                      <Notice
                        title="Original frames need source access"
                        detail={
                          <>
                            Ask a tenant administrator for a role with <code className="font-mono">rum_source:read</code>.
                          </>
                        }
                      />
                    </div>
                  )
                )}
                {reported.error.stack && (
                  <>
                    <h3 className="m-0 mt-1 text-[13px] font-semibold">Stack as reported</h3>
                    <pre className="m-0 overflow-x-auto rounded-[2px] border border-[var(--border)] bg-[var(--code-bg)] px-3.5 py-3 font-mono text-[12px] leading-[1.7] whitespace-pre text-[var(--code-text)]">{reported.error.stack}</pre>
                  </>
                )}
              </div>
            )
          )}
        </UrlDrawer>
      )}
    </>
  );
}
