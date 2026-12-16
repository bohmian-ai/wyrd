import { useEffect, useMemo, useRef, useState, type FormEvent } from 'react';
import { Link, data as answer, redirect, useFetcher, useLoaderData, useLocation, useNavigate, useSearchParams, type ActionFunctionArgs, type LoaderFunctionArgs, type ShouldRevalidateFunctionArgs } from 'react-router';
import type { AnalyticsAsset, AnalyticsAssetList, AnalyticsAssetSummary, AssetAccessList, DashboardExecution } from 'wyrd-ai';
import { resolveRange, type ChartProps, type Problem } from 'wyrd-ai-ui/loaders';
import { fmtInstant } from 'wyrd-ai-ui/format';
import { call, id, read, settle } from '$lib/server/admin';
import { reject } from '$lib/server/auth/session';
import { safeProblem, upstreamProblem } from '$lib/server/problem';
import { RANGES, addPanel, dashboardOf, executeBody, panelInput, panelProps, ranWith, readSelections, repin, updates, urlRange, type ChartDefinition, type Dashboard, type Panel } from '$lib/dashboards-host';
import { ObserveTop, ProblemNotice, UrlDrawer, guidance, type ShownProblem } from '~/components/observe/Console';
import { DashboardGrid, PANEL, PanelChart } from '~/components/observe/DashboardGrid';
import { BODY, CONTROL, DataTable, MONO, NOTE, SUB, TD } from '~/components/repositories/parts';
import { Badge, Button, Checkbox, EmptyState, Field, Input, Notice, PageHeader, Section, Select, Textarea, cn } from '~/components/ui/primitives';
import { TimePicker, type PickedRange } from '~/components/TimePicker';
import { requireTenantSession, tenantAction } from '~/server/session';

/** What one form action answers with. */
interface Acted {
  readonly problem?: ShownProblem;
  readonly done?: string;
  readonly saved?: boolean;
  readonly access?: AssetAccessList;
  readonly chart?: { id: string; revision: number; title: string };
}

/**
 * The page replaces its range and selections without reloading and runs them
 * through `run`; Edit, Duplicate, Share and New chart only open on the page.
 * So only a form action that changed the dashboard reads again here.
 */
export function shouldRevalidate({ currentUrl, nextUrl, formData, defaultShouldRevalidate }: ShouldRevalidateFunctionArgs) {
  if (formData) return defaultShouldRevalidate && !['grant', 'revoke', 'chart'].includes(String(formData.get('intent')));
  return currentUrl.pathname === nextUrl.pathname ? false : defaultShouldRevalidate;
}

/**
 * One dashboard as this session in one request: the execution of every panel
 * answers the revision it ran with its definition. The server resolves pinned
 * revisions and the range once, types the URL's `var.*` text by the
 * dashboard's declarations, runs at most four panel reads at a time and merges
 * identical ones, each as this viewer. Only a refused execution reads the
 * definition on its own, so the page can still show what it could not run.
 * `ran` names the range and selections this execution answers.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session, url } = await requireTenantSession(params.tenantKey ?? '', request);
  const context = session.context().tenant;
  const tenant = { key: context.key, name: context.name };
  const viewer = session.principalId;
  const search = url.searchParams;
  const asset = id(params.id ?? '');
  const variableText = Object.fromEntries([...search].filter(([name]) => name.startsWith('var.')).map(([name, value]) => [name.slice(4), value]));
  const body = executeBody(urlRange(search), readSelections(search, { default_range: { last: '1h' }, panels: [] }));
  const execution = await settle(
    session.api('POST', `/analytics/dashboards/${asset}/execute`, { ...body, variable_text: variableText }, request.signal).then(async (response) => {
      if (!response.ok) reject(await upstreamProblem(response));
      return (await response.json()) as DashboardExecution;
    }),
  );
  const loaded = 'problem' in execution ? await settle(read<AnalyticsAsset>(session, `/analytics/assets/${asset}`)) : execution.asset;
  const missing = { tenant, viewer, problem: safeProblem({ code: 'WYRD_ANALYTICS_404_ASSET_NOT_FOUND' }) as ShownProblem };
  if (!loaded) return missing;
  if ('problem' in loaded) return { tenant, viewer, problem: loaded.problem as ShownProblem };
  const dashboard = dashboardOf(loaded);
  if (!dashboard) return missing;
  return { tenant, viewer, asset: loaded, dashboard, execution, ran: ranWith(search) };
}

/** One required form field, trimmed. */
const text = (form: FormData, name: string) => String(form.get(name) ?? '').trim();
/** A stored definition that did not parse: nothing was sent to the server. */
const unreadable = () => answer({ problem: safeProblem({ code: 'WYRD_ANALYTICS_400_INVALID_DEFINITION' }) as ShownProblem }, { status: 400 });

/** The dashboard's form actions, chosen by `intent`; each runs as this session and changes only what it names. */
export function action({ params, request }: ActionFunctionArgs) {
  return tenantAction(params.tenantKey, request, async (form, session, url): Promise<Acted | ReturnType<typeof unreadable>> => {
    const asset = `/analytics/assets/${id(params.id ?? '')}`;
    switch (text(form, 'intent')) {
      // Save the draft as a new revision on the revision it was edited from; a stale base saves nothing.
      case 'save': {
        let definition: unknown;
        try {
          definition = JSON.parse(text(form, 'definition'));
        } catch {
          return unreadable();
        }
        await call(session, 'PUT', asset, {
          base_revision: Number(text(form, 'base_revision')),
          title: text(form, 'title'),
          ...(text(form, 'description') ? { description: text(form, 'description') } : {}),
          definition: { kind: 'dashboard', spec: definition },
        });
        return { done: 'Saved as a new revision.', saved: true };
      }
      // Copy the current revision into a new private dashboard and open it.
      case 'duplicate': {
        const copy = (await (await call(session, 'POST', `${asset}/copy`, { title: text(form, 'title') })).json()) as AnalyticsAsset;
        throw redirect(`${url.pathname.replace(/[^/]+$/, '')}${encodeURIComponent(copy.summary.id)}`, 303);
      }
      // Show this dashboard on the viewer's own Home; it stays the author's to edit.
      case 'home':
        await call(session, 'PUT', '/analytics/home', { dashboard_id: params.id });
        return { done: 'Home now shows this dashboard.' };
      case 'archive':
        await call(session, 'POST', `${asset}/archive`);
        return { done: 'Archived. It can no longer be placed anywhere new.' };
      // Share with one account or group; a private chart it pins refuses the share unless included.
      case 'grant': {
        const kind = text(form, 'kind');
        const subject = kind === 'group' ? { group: { id: text(form, 'subject') } } : { principal: { id: text(form, 'subject'), kind } };
        const response = await call(session, 'POST', `${asset}/access`, { subject, level: text(form, 'level'), include_dependencies: form.get('include_dependencies') === 'on' });
        return { done: 'Shared. It applies to their next request.', access: (await response.json()) as AssetAccessList };
      }
      case 'revoke': {
        const response = await call(session, 'DELETE', `${asset}/access/${id(text(form, 'binding_id'))}`);
        return { done: 'Access revoked. It applies to their next request.', access: (await response.json()) as AssetAccessList };
      }
      // Save a new library chart; the editor then places it in the draft at revision 1.
      case 'chart': {
        let spec: unknown;
        try {
          spec = JSON.parse(text(form, 'chart'));
        } catch {
          return unreadable();
        }
        const created = (await (await call(session, 'POST', '/analytics/assets', { title: text(form, 'title'), definition: { kind: 'chart', spec } })).json()) as AnalyticsAsset;
        return { chart: { id: created.summary.id, revision: created.revision, title: created.title } };
      }
      default:
        return answer({ problem: safeProblem({ code: 'WYRD_ANALYTICS_400_INVALID_DEFINITION' }) as ShownProblem }, { status: 400 });
    }
  });
}

const JSON_HEADERS = { 'content-type': 'application/json', accept: 'application/json' };
const START_CHART = { title: '', type: 'timeseries', sql: '', x: '', y: '', series: '', unit: '', ranged: true };

/** The chart definition the New chart form describes. */
function definitionOf(chart: typeof START_CHART): ChartDefinition {
  const ys = chart.y.split(',').map((each) => each.trim()).filter(Boolean);
  const visualization =
    chart.type === 'timeseries'
      ? { type: 'timeseries' as const, x: chart.x.trim(), y: ys, ...(chart.series.trim() ? { series: chart.series.trim() } : {}) }
      : chart.type === 'bar'
        ? { type: 'bar' as const, x: chart.x.trim(), y: ys }
        : chart.type === 'stat'
          ? { type: 'stat' as const, ...(ys[0] ? { y: ys[0] } : {}) }
          : { type: 'table' as const };
  const parameters = chart.ranged ? [{ binding: 'range_start' as const }, { binding: 'range_end' as const }, { binding: 'bucket' as const }] : [];
  return { visualization, ...(chart.unit.trim() ? { unit: chart.unit.trim() } : {}), query: { inline: { sql: chart.sql, ...(parameters.length ? { parameters } : {}) } } } as ChartDefinition;
}

export default function TenantObserveDashboardDetail() {
  const data = useLoaderData<typeof loader>();
  const tenant = `/t/${encodeURIComponent(data.tenant.key)}`;
  return (
    <>
      <title>{`${'asset' in data ? data.asset.title : 'Dashboard'} · Observe · ${data.tenant.name} · Wyrd`}</title>
      <ObserveTop
        base={tenant}
        tenant={data.tenant.key}
        current="dashboards"
        trail={
          <>
            <Link to={`${tenant}/observe/dashboards`}>Dashboards</Link> / <strong>{'asset' in data ? data.asset.title : 'Dashboard'}</strong>
          </>
        }
      />
      {'asset' in data ? (
        <Board key={data.asset.summary.id} tenant={tenant} asset={data.asset} dashboard={data.dashboard} execution={data.execution} loadedRan={data.ran} />
      ) : (
        <div className={BODY}>
          <ProblemNotice problem={data.problem} />
        </div>
      )}
    </>
  );
}

/** One editor row: a control group under a hairline. */
const ROW_CLASS = 'flex flex-wrap items-end gap-x-3 gap-y-2 px-4 py-3';
/** A labelled inline selection in the dashboard toolbar. */
const SELECTION = 'inline-flex items-center gap-1.5 font-mono text-[12px] text-[var(--muted)]';
const SELECTION_INPUT = 'w-[140px] font-mono text-[12px]';

/**
 * One dashboard: its pinned charts on the grid, run as this viewer for one
 * range and set of selections through one execution; changing either aborts
 * the running one and reads once more. Editing arranges, adds, re-pins and
 * removes panels in a local draft that Save stores as a new revision; a stale
 * save keeps the draft and names the revision it must merge onto.
 */
function Board({ tenant, asset, dashboard, execution: loadedExecution, loadedRan }: { tenant: string; asset: AnalyticsAsset; dashboard: Dashboard; execution: DashboardExecution | { problem: ShownProblem }; loadedRan: string }) {
  const { pathname } = useLocation();
  const navigate = useNavigate();
  const [here, setSearch] = useSearchParams();
  const fetcher = useFetcher<Acted>();
  const acted = fetcher.data;
  const summary = asset.summary;
  const drawer = here.get('drawer');
  const editing = here.get('edit') === '1' && !!summary.access.edit && !summary.archived_at;

  /** This page with `set` applied to its query string; an undefined value removes that parameter. */
  const next = (set: Record<string, string | undefined>) => {
    const search = new URLSearchParams(here);
    for (const [name, value] of Object.entries(set)) value === undefined ? search.delete(name) : search.set(name, value);
    return search;
  };
  const href = (set: Record<string, string | undefined>) => {
    const search = next(set);
    return `${pathname}${search.size ? `?${search}` : ''}`;
  };
  /** Keep the viewer's choice in the URL without reloading, so reload and a shared link reopen it. */
  const remember = (set: Record<string, string | undefined>) => setSearch(next(set), { replace: true, preventScrollReset: true });

  /** The edited panels and title, until saved or discarded. */
  const [draft, setDraft] = useState<Panel[]>();
  const [title, setTitle] = useState<string>();
  const panels = draft ?? dashboard.panels;
  useEffect(() => {
    if (editing) return;
    setDraft(undefined);
    setTitle(undefined);
  }, [editing]);

  /** The viewer's range and selections; the load's execution answers the ones it ran with, `run` every other. */
  const urlRan = ranWith(here);
  /** A range dragged across a chart: transient, never in the URL, dropped when the URL's range or selections change. */
  const [brush, setBrush] = useState<{ from: string; to: string; over: string }>();
  if (brush && brush.over !== urlRan) setBrush(undefined);
  const brushed = brush?.over === urlRan ? brush : undefined;
  const ran = brushed ? `${urlRan}#${brushed.from}/${brushed.to}` : urlRan;
  const loaded = ran === loadedRan;
  const selections = useMemo(() => readSelections(new URLSearchParams(urlRan), dashboard), [urlRan, dashboard]);
  const picked = useMemo(() => urlRange(new URLSearchParams(urlRan)), [urlRan]);
  const [reran, setReran] = useState<{ ran: string; execution: DashboardExecution | Problem }>();
  /** A rerun that never answered, by network or an unreadable body, and the Retry that runs it again. */
  const [rerunFailed, setRerunFailed] = useState<{ ran: string; message: string }>();
  const [attempt, setAttempt] = useState(0);
  // Every panel reruns through one execution; a newer range or selection aborts the running one.
  useEffect(() => {
    if (loaded) return;
    const controller = new AbortController();
    setRerunFailed(undefined);
    const body = executeBody(brushed ? { from: brushed.from, to: brushed.to } : picked, selections);
    fetch(`${pathname}/run`, { method: 'POST', headers: JSON_HEADERS, body: JSON.stringify(body), signal: controller.signal })
      .then(async (response) => setReran({ ran, execution: (await response.json()) as DashboardExecution | Problem }))
      .catch((cause: unknown) => {
        if (!controller.signal.aborted) setRerunFailed({ ran, message: cause instanceof Error ? cause.message : 'The run did not answer.' });
      });
    return () => controller.abort();
  }, [ran, loaded, pathname, attempt]);
  const onBrush = ({ from, to }: { from: string; to: string }) => setBrush({ from, to, over: urlRan });
  const current = loaded ? loadedExecution : reran?.ran === ran ? reran.execution : undefined;
  const unanswered = !loaded && rerunFailed?.ran === ran ? rerunFailed.message : undefined;
  const refused: ShownProblem | undefined = current && ('problem' in current ? current.problem : 'code' in current ? current : undefined);
  const execution = current && !('problem' in current) && !('code' in current) ? current : undefined;
  // A refused or pending run keeps drawing the load's panels as pending, so the grid holds its shape.
  const runs = execution?.panels ?? ('panels' in loadedExecution ? loadedExecution.panels : []);
  const range = useMemo(() => execution?.range ?? resolveRange(picked ?? dashboard.default_range ?? { last: '1h' }), [execution, picked, dashboard]);

  const applyRange = (chosen: PickedRange) => remember('last' in chosen ? { last: chosen.last, from: undefined, to: undefined } : { last: undefined, from: chosen.from, to: chosen.to });
  const applySelections = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const values = new FormData(event.currentTarget);
    const field = (name: string) => String(values.get(name) ?? '').trim() || undefined;
    remember({ env: field('env'), service: field('service'), ...Object.fromEntries((dashboard.variables ?? []).map((variable) => [`var.${variable.name}`, field(`var.${variable.name}`)])) });
  };

  /** The saved charts the picker offers: the first page read each time editing starts; More charts appends the next. */
  const [charts, setCharts] = useState<AnalyticsAssetSummary[]>([]);
  const [chartsCursor, setChartsCursor] = useState<string>();
  const readCharts = (after: string | undefined, signal?: AbortSignal) =>
    fetch(`${pathname.replace(/[^/]+$/, '')}charts${after ? `?${new URLSearchParams({ after })}` : ''}`, { headers: { accept: 'application/json' }, signal })
      .then(async (response) => {
        if (!response.ok) return;
        const listed = (await response.json()) as AnalyticsAssetList;
        setCharts((known) => [...known, ...listed.assets.filter((chart) => !chart.archived_at && !known.some((each) => each.id === chart.id))]);
        setChartsCursor(listed.next_cursor ?? undefined);
      })
      .catch(() => {});
  useEffect(() => {
    setCharts([]);
    setChartsCursor(undefined);
    if (!editing) return;
    const controller = new AbortController();
    void readCharts(undefined, controller.signal);
    return () => controller.abort();
  }, [editing]);
  const newer = updates(panels, charts);
  const [adding, setAdding] = useState('');

  /** Who may open this dashboard: read once each time a manager opens Share, then kept current by each grant and revoke. */
  const [access, setAccess] = useState<AssetAccessList | Problem>();
  const sharing = drawer === 'share' && summary.access.manage;
  useEffect(() => {
    setAccess(undefined);
    if (!sharing) return;
    const controller = new AbortController();
    fetch(`${pathname}/access`, { headers: { accept: 'application/json' }, signal: controller.signal })
      .then(async (response) => setAccess((await response.json()) as AssetAccessList | Problem))
      .catch(() => {});
    return () => controller.abort();
  }, [sharing, pathname]);
  const moreGrants = async (after: string) => {
    const response = await fetch(`${pathname}/access?${new URLSearchParams({ after })}`, { headers: { accept: 'application/json' } });
    const more = (await response.json()) as AssetAccessList | Problem;
    setAccess((shown) => (!shown || 'code' in shown || 'code' in more ? more : { ...more, grants: [...shown.grants, ...more.grants] }));
  };

  // Each action's answer is applied once: a save leaves edit mode, a new chart joins the draft, a grant or revoke refreshes the list.
  const grantForm = useRef<HTMLFormElement>(null);
  useEffect(() => {
    if (!acted) return;
    if (acted.saved) void navigate(href({ edit: undefined }), { replace: true, preventScrollReset: true });
    if (acted.chart) {
      setDraft(addPanel(panels, acted.chart));
      void navigate(href({ drawer: undefined }), { preventScrollReset: true });
    }
    if (acted.access) {
      setAccess(acted.access);
      grantForm.current?.reset();
    }
  }, [acted]);
  const conflict = acted?.problem?.code === 'WYRD_ANALYTICS_409_REVISION_CONFLICT' ? (acted.problem.details as { current_revision?: number } | null)?.current_revision : undefined;

  /** The chart editor's draft and its one preview. */
  const [chart, setChart] = useState(START_CHART);
  const [preview, setPreview] = useState<ChartProps | Problem>();
  const previewing = useRef<AbortController>(undefined);
  const definition = definitionOf(chart);
  const runPreview = async () => {
    previewing.current?.abort();
    const controller = (previewing.current = new AbortController());
    setPreview(undefined);
    const response = await fetch(`${pathname.replace(/\/[^/]+$/, '')}/preview`, { method: 'POST', headers: JSON_HEADERS, body: JSON.stringify({ chart: definition, range }), signal: controller.signal }).catch(() => undefined);
    if (!response || controller.signal.aborted) return;
    const said = (await response.json()) as { executed?: { sql: string; params: unknown[] } | null; outcome: Parameters<typeof panelProps>[0]['outcome']; chart?: ChartDefinition | null } | Problem;
    setPreview('code' in said ? said : panelProps({ id: 'preview', title: chart.title || 'Preview', chart: said.chart ?? definition, executed: said.executed as never, outcome: said.outcome }));
  };
  const field = (name: keyof typeof START_CHART) => ({ value: String(chart[name]), onChange: (event: { currentTarget: { value: string } }) => setChart({ ...chart, [name]: event.currentTarget.value }) });

  const queryHref = (sql: string, params: readonly unknown[]) => `${tenant}/query?${new URLSearchParams({ sql, params: JSON.stringify(params), back: href({}) })}`;
  const close = href({ drawer: undefined });
  const busy = fetcher.state !== 'idle';

  return (
    <>
      <PageHeader
        title={title ?? asset.title}
        description={
          <>
            <span className="font-mono">r{asset.revision}</span> · {summary.association ? <span className="font-mono">{summary.association.service_family.name}</span> : 'Library'} · saved {fmtInstant(Date.parse(asset.revision_created_at))}
            {summary.archived_at && (
              <>
                {' '}
                · <Badge>Archived</Badge>
              </>
            )}
          </>
        }
        actions={
          editing ? (
            <>
              <Link className={CONTROL} to={href({ edit: undefined })}>
                Discard
              </Link>
              <fetcher.Form method="post">
                <input type="hidden" name="intent" value="save" />
                <input type="hidden" name="base_revision" value={conflict ?? asset.revision} />
                <input type="hidden" name="title" value={title ?? asset.title} />
                <input type="hidden" name="definition" value={JSON.stringify({ ...dashboard, panels })} />
                <Button variant="primary" type="submit" disabled={busy}>
                  {conflict ? `Save over r${conflict}` : 'Save'}
                </Button>
              </fetcher.Form>
            </>
          ) : (
            <>
              {summary.access.edit && !summary.archived_at && (
                <Link className={CONTROL} to={href({ edit: '1' })}>
                  Edit
                </Link>
              )}
              <Link className={CONTROL} to={href({ drawer: 'duplicate' })} preventScrollReset>
                Duplicate
              </Link>
              {!summary.archived_at && !summary.association && (
                <fetcher.Form method="post">
                  <input type="hidden" name="intent" value="home" />
                  <Button type="submit" disabled={busy}>
                    Show on Home
                  </Button>
                </fetcher.Form>
              )}
              {summary.access.manage && (
                <Link className={CONTROL} to={href({ drawer: 'share' })} preventScrollReset>
                  Share
                </Link>
              )}
              {summary.access.edit && !summary.archived_at && (
                <details className="relative">
                  <summary className={cn(CONTROL, 'list-none [&::-webkit-details-marker]:hidden')} aria-label={`More actions for ${asset.title}`}>
                    ⋯
                  </summary>
                  <div className="absolute top-full right-0 z-20 mt-1 w-[280px] rounded-[2px] border border-[var(--border)] bg-[var(--surface)] p-1 shadow-[var(--card-shadow)]">
                    <fetcher.Form method="post">
                      <input type="hidden" name="intent" value="archive" />
                      <button type="submit" className="grid w-full cursor-pointer gap-0.5 rounded-[2px] border-0 bg-transparent px-2.5 py-2 text-left text-[13px] font-medium text-[var(--text)] hover:bg-[var(--surface-hover)]">
                        Archive<span className="text-[12px] font-normal text-[var(--muted)]">Charts it places keep working; it cannot be placed anywhere new</span>
                      </button>
                    </fetcher.Form>
                  </div>
                </details>
              )}
            </>
          )
        }
      />

      <div className={BODY}>
        {acted?.problem ? (
          <ProblemNotice problem={acted.problem}>
            {conflict
              ? `Revision ${conflict} was saved while you edited. Your draft is kept: open r${conflict} in another tab to compare, then save over it, or duplicate this dashboard to keep both.`
              : `${guidance(acted.problem)}${acted.problem.details && typeof acted.problem.details === 'object' && 'field' in acted.problem.details ? ` Field: ${String(acted.problem.details.field)}.` : ''} Nothing was changed.`}
          </ProblemNotice>
        ) : (
          acted?.done && <Notice tone="ok" title={acted.done} />
        )}

        <div className="flex flex-wrap items-center gap-x-3 gap-y-2">
          <TimePicker range={brushed ?? picked ?? range} zone="utc" presets={RANGES} onApply={applyRange} />
          {brushed && (
            <Button onClick={() => setBrush(undefined)}>Reset zoom</Button>
          )}
          <form className="flex flex-wrap items-center gap-x-3 gap-y-2" key={urlRan} onSubmit={applySelections}>
            <label className={SELECTION}>
              Service <Input className={SELECTION_INPUT} name="service" defaultValue={selections.service ?? ''} placeholder="any" autoComplete="off" />
            </label>
            <label className={SELECTION}>
              Environment <Input className={SELECTION_INPUT} name="env" defaultValue={selections.environment ?? ''} placeholder="any" autoComplete="off" />
            </label>
            {(dashboard.variables ?? []).map((variable) => {
              const name = `var.${variable.name}`;
              const value = String(selections.variables?.[variable.name] ?? '');
              return (
                <label key={variable.name} className={SELECTION}>
                  {variable.name}
                  {variable.value_type === 'boolean' ? (
                    <Select className="w-[140px]" name={name} defaultValue={value}>
                      <option value="">default</option>
                      <option value="true">true</option>
                      <option value="false">false</option>
                    </Select>
                  ) : (
                    <Input className={SELECTION_INPUT} name={name} inputMode={variable.value_type === 'string' ? 'text' : 'decimal'} defaultValue={value} placeholder={variable.default === undefined || variable.default === null ? variable.value_type : String(variable.default)} autoComplete="off" />
                  )}
                </label>
              );
            })}
            <Button type="submit">Apply</Button>
          </form>
        </div>

        {/* The editor sits beside the grid only while the grid keeps the 720px it needs to stay editable; narrower, it wraps below. */}
        <div className="flex flex-wrap items-start gap-4">
          <section className="min-w-0 flex-[999_1_720px]" aria-label="Panels">
            {refused ? (
              <ProblemNotice problem={refused} />
            ) : unanswered ? (
              <Notice tone="danger" title="The dashboard could not be run" detail={unanswered}>
                <Button onClick={() => setAttempt(attempt + 1)}>Retry</Button>
              </Notice>
            ) : panels.length ? (
              <DashboardGrid panels={panels} runs={runs} pending={!execution} queryHref={queryHref} onBrush={onBrush} onLayout={editing ? (panel, layout) => setDraft(panels.map((each) => (each.id === panel ? { ...each, layout } : each))) : undefined} />
            ) : (
              <Section>
                <EmptyState title="No panels yet" description={summary.access.edit ? 'Edit the dashboard and add a saved chart, or make a new one.' : 'Nobody has placed a chart on this dashboard yet.'} />
              </Section>
            )}
          </section>

          {editing && (
            <Section aria-label="Edit panels" className="flex-[1_0_340px]" padded={false} title="Panels" actions={<span className="text-[12px] text-[var(--muted)]">{panels.length} of 24</span>}>
              <div className="divide-y divide-[var(--border-soft)]">
                <div className={ROW_CLASS}>
                  <Field id="dashboard-title" label="Name" className="min-w-0 flex-1">
                    <Input maxLength={200} value={title ?? asset.title} onChange={(event) => setTitle(event.currentTarget.value)} />
                  </Field>
                </div>
                {panels.map((placed) => {
                  const run = runs.find((each) => each.id === placed.id);
                  const latest = newer.get(placed.id);
                  return (
                    <div className={cn(ROW_CLASS, 'items-center justify-between')} key={placed.id}>
                      <div className="min-w-0">
                        <b className="block truncate text-[13px] font-semibold text-[var(--text)]">{placed.title ?? (run ? panelInput(run).title : placed.id)}</b>
                        <span className={cn(SUB, 'font-mono')}>
                          {'saved' in placed.chart ? `chart r${placed.chart.saved.revision}` : 'inline chart'} · {placed.layout.w}×{placed.layout.h} at {placed.layout.x},{placed.layout.y}
                        </span>
                      </div>
                      <div className="flex gap-2">
                        {latest !== undefined && (
                          <Button size="xs" onClick={() => setDraft(repin(panels, placed.id, latest))}>
                            Update to r{latest}
                          </Button>
                        )}
                        <Button size="xs" aria-label={`Remove ${placed.id}`} onClick={() => setDraft(panels.filter((each) => each.id !== placed.id))}>
                          Remove
                        </Button>
                      </div>
                    </div>
                  );
                })}
                <div className={ROW_CLASS}>
                  <Field id="add-chart" label="Add a saved chart" className="min-w-0 flex-1" hint="Placed at its current revision; later revisions never change this dashboard until you update the panel.">
                    <div className="flex gap-2">
                      <Select value={adding} onChange={(event) => setAdding(event.currentTarget.value)} disabled={panels.length >= 24}>
                        <option value="">Choose a chart…</option>
                        {charts.map((each) => (
                          <option key={each.id} value={each.id}>
                            {each.title} · r{each.revision}
                          </option>
                        ))}
                      </Select>
                      <Button
                        disabled={!adding || panels.length >= 24}
                        onClick={() => {
                          const found = charts.find((each) => each.id === adding);
                          if (found) setDraft(addPanel(panels, found));
                          setAdding('');
                        }}
                      >
                        Add
                      </Button>
                    </div>
                  </Field>
                </div>
                {chartsCursor && (
                  <div className={cn(ROW_CLASS, 'items-center')}>
                    <Button onClick={() => void readCharts(chartsCursor)}>More charts</Button>
                    <span className="text-[12px] text-[var(--muted)]">{charts.length} charts listed, newest first; more are older.</span>
                  </div>
                )}
                <div className={cn(ROW_CLASS, 'items-center')}>
                  <Link className={CONTROL} to={href({ drawer: 'chart' })} preventScrollReset>
                    + New chart
                  </Link>
                  <span className="min-w-0 flex-1 basis-[200px] text-[12px] text-[var(--muted)]">Drag a panel's handle to move it and its corner to resize; arrow keys move, Shift+arrows resize.</span>
                </div>
              </div>
            </Section>
          )}
        </div>
      </div>

      {drawer === 'duplicate' && (
        <UrlDrawer
          title={`Duplicate ${asset.title}`}
          close={close}
          footer={
            <>
              <Link className={CONTROL} to={close} preventScrollReset>
                Cancel
              </Link>
              <Button variant="primary" type="submit" form="duplicate" disabled={busy}>
                Duplicate
              </Button>
            </>
          }
        >
          <fetcher.Form id="duplicate" method="post">
            <input type="hidden" name="intent" value="duplicate" />
            <Field id="duplicate-title" label="Name" hint={`A private copy of r${asset.revision} that you maintain. Its panels keep the same pinned charts.`}>
              <Input name="title" required maxLength={200} defaultValue={`${asset.title} copy`} />
            </Field>
          </fetcher.Form>
        </UrlDrawer>
      )}

      {sharing && (
        <UrlDrawer
          wide
          title={`Share ${asset.title}`}
          close={close}
          footer={
            <>
              <Link className={CONTROL} to={close} preventScrollReset>
                Close
              </Link>
              {access && !('code' in access) && (
                <Button variant="primary" type="submit" form="grant" disabled={busy}>
                  Share
                </Button>
              )}
            </>
          }
        >
          {access && 'code' in access ? (
            <ProblemNotice problem={access} />
          ) : (
            access && (
              <div className="grid gap-4">
                <p className={NOTE}>Sharing grants the dashboard's definition only. Each viewer still reads every panel with their own data access.</p>
                <Section padded={false}>
                  <DataTable label="Grants" columns={['Account or group', 'Access', 'Actions']} right={['Actions']}>
                    <tr>
                      <td className={cn(TD, MONO)}>{access.maintainer}</td>
                      <td className={TD}>Maintainer</td>
                      <td className={TD} />
                    </tr>
                    {access.grants.map((grant) => (
                      <tr key={grant.binding_id}>
                        <td className={cn(TD, MONO)}>{'principal' in grant.subject ? `${grant.subject.principal.kind} ${grant.subject.principal.id}` : `group ${grant.subject.group.id}`}</td>
                        <td className={TD}>{grant.level}</td>
                        <td className={cn(TD, 'text-right')}>
                          <fetcher.Form method="post">
                            <input type="hidden" name="intent" value="revoke" />
                            <input type="hidden" name="binding_id" value={grant.binding_id} />
                            <Button size="xs" variant="danger" type="submit" disabled={busy}>
                              Revoke
                            </Button>
                          </fetcher.Form>
                        </td>
                      </tr>
                    ))}
                  </DataTable>
                </Section>
                {access.next_cursor && (
                  <div>
                    <Button onClick={() => void moreGrants(access.next_cursor ?? '')}>More grants</Button>
                  </div>
                )}
                <fetcher.Form id="grant" method="post" ref={grantForm} className="grid gap-3.5">
                  <input type="hidden" name="intent" value="grant" />
                  <Field id="grant-kind" label="Share with">
                    <Select name="kind">
                      <option value="user">User</option>
                      <option value="service">Service account</option>
                      <option value="group">Group</option>
                    </Select>
                  </Field>
                  <Field id="grant-subject" label="Account or group id" hint="From Settings → People, Service accounts or Roles.">
                    <Input className="font-mono text-[12px]" name="subject" required autoComplete="off" />
                  </Field>
                  <Field id="grant-level" label="Access">
                    <Select name="level">
                      <option value="read">Read</option>
                      <option value="edit">Edit</option>
                      <option value="manage">Manage</option>
                    </Select>
                  </Field>
                  <Checkbox name="include_dependencies" label="Also share the private charts it places with read access" />
                </fetcher.Form>
              </div>
            )
          )}
        </UrlDrawer>
      )}

      {drawer === 'chart' && editing && (
        <UrlDrawer
          wide
          title="New chart"
          close={close}
          footer={
            <>
              <Link className={CONTROL} to={close} preventScrollReset>
                Cancel
              </Link>
              <Button variant="primary" type="submit" form="chart" disabled={busy}>
                Save chart and place it
              </Button>
            </>
          }
        >
          <fetcher.Form id="chart" method="post" className="grid gap-3.5">
            <input type="hidden" name="intent" value="chart" />
            <Field id="chart-title" label="Name">
              <Input name="title" required maxLength={200} {...field('title')} />
            </Field>
            <Field id="chart-type" label="Type">
              <Select {...field('type')}>
                <option value="timeseries">Time series</option>
                <option value="bar">Bar</option>
                <option value="stat">Stat</option>
                <option value="table">Table</option>
              </Select>
            </Field>
            <Field id="chart-sql" label="SQL">
              <Textarea className="min-h-[120px] resize-y font-mono text-[12px]" rows={6} required placeholder="SELECT date_bin(CAST($3 AS INTERVAL), time) AS t, COUNT(*) AS n FROM …" {...field('sql')} />
            </Field>
            <Checkbox checked={chart.ranged} onChange={(event) => setChart({ ...chart, ranged: event.currentTarget.checked })} label="Bind $1 range start, $2 range end and $3 bucket" />
            {(chart.type === 'timeseries' || chart.type === 'bar') && (
              <Field id="chart-x" label="x column">
                <Input className="font-mono text-[12px]" required {...field('x')} />
              </Field>
            )}
            {chart.type !== 'table' && (
              <Field id="chart-y" label={`y ${chart.type === 'stat' ? 'column' : 'columns, comma-separated'}`}>
                <Input className="font-mono text-[12px]" required={chart.type !== 'stat'} {...field('y')} />
              </Field>
            )}
            {chart.type === 'timeseries' && (
              <Field id="chart-series" label="Series column">
                <Input className="font-mono text-[12px]" {...field('series')} />
              </Field>
            )}
            <Field id="chart-unit" label="Unit">
              <Input placeholder="ms, requests" {...field('unit')} />
            </Field>
            <input type="hidden" name="chart" value={JSON.stringify(definition)} />
          </fetcher.Form>
          <div className="mt-4 grid justify-items-start gap-3">
            <Button disabled={!chart.sql.trim()} onClick={() => void runPreview()}>
              Preview
            </Button>
            {preview && 'code' in preview ? (
              <ProblemNotice problem={preview} />
            ) : (
              preview && (
                <article className={cn(PANEL, 'w-full')}>
                  <PanelChart chart={preview} height={220} />
                </article>
              )
            )}
          </div>
        </UrlDrawer>
      )}
    </>
  );
}
