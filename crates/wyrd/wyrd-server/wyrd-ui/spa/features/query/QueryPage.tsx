/**
 * SQL and saved chart workbench (`/t/$tenantKey/query`).
 *
 * One resolved target decides everything shown: a draft, or one saved query
 * or chart. Nothing runs until the user asks, a refused target shows only its
 * refusal, and a save conflict keeps the edited definition.
 */
import { useEffect, useMemo, useState, type FormEvent, type ReactNode } from 'react';
import { useNavigate, useSearch } from '@tanstack/react-router';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { BarChart3, CopyPlus, FilePlus2, Play, Save, Undo2 } from 'lucide-react';
import { OutcomeView, extractPlotTable } from '@spa/components/Charts';
import { InvestigationBar, VariableControl } from '@spa/components/InvestigationBar';
import { SqlEditor } from '@spa/components/SqlEditor';
import {
  Badge,
  Button,
  Input,
  Modal,
  Notice,
  PageHeader,
  ProblemNotice,
  Section,
  SelectMenu,
  Textarea,
  cn,
} from '@spa/components/ui/core';
import type {
  AnalyticsAsset,
  AnalyticsAssetSummary,
  AnalyticsDefinition,
  AssetRevisionRef,
  ExecuteAnalyticsRequest,
  ParameterBinding,
  QueryDefinition,
  QueryParam,
  QueryShortLinkState,
  ScalarType,
  ShortLinkTarget,
  Visualization,
} from '@spa/generated/contracts';
import { postCreateAnalyticsAsset, putUpdateAnalyticsAsset } from '@spa/lib/http';
import { SpaHttpError, localFailureDisplay, shownProblem, type ShownProblem } from '@spa/lib/problems';
import {
  analyticsAssetQueryOptions,
  analyticsAssetsQueryOptions,
  analyticsRunQueryOptions,
  bifrostTableDescriptionQueryOptions,
  bifrostTablesQueryOptions,
  publishSavedAsset,
  queryKeys,
} from '@spa/lib/queries';
import {
  presetRange,
  readTimeZoneMode,
  validateUtcRange,
  writeTimeZoneMode,
  type UtcRange,
} from '@spa/lib/time';
import { useRecordRecent, useTenantSession } from '@spa/routes/tenant/TenantLayout';

export interface QueryRouteSearch {
  readonly sql?: string;
  readonly params?: string | readonly unknown[];
  readonly asset?: string;
  readonly revision?: string | number;
  readonly from?: string;
  readonly to?: string;
}

const DEFAULT_SQL = 'SELECT 1 AS ok';
const DEFAULT_RANGE_MS = 60 * 60_000;
/** Refusals that withdraw an asset already on screen; any other failed refresh keeps it. */
const WITHDRAWN = [401, 403, 404];

type WorkbenchDefinition = Exclude<AnalyticsDefinition, { kind: 'dashboard' }>;
type VariableValues = Readonly<Record<string, QueryParam>>;

/** What the page was asked to open. */
type WorkbenchTarget =
  | { readonly source: 'draft'; readonly sql: string; readonly params: readonly QueryParam[] }
  | { readonly source: 'saved'; readonly id: string; readonly revision: number | null };

/** What the page may show. The states are exclusive: only `draft` and `ready` carry a definition. */
type WorkbenchState =
  | { readonly state: 'draft'; readonly definition: WorkbenchDefinition }
  | { readonly state: 'loading' }
  | { readonly state: 'refused'; readonly problem: ShownProblem; readonly retry?: () => void }
  | {
      readonly state: 'ready';
      readonly asset: AnalyticsAsset;
      readonly definition: WorkbenchDefinition;
      /** The pinned query a saved-reference chart draws; null when the SQL is its own. */
      readonly referenced: QueryDefinition | null;
    };

function isQueryParam(value: unknown): value is QueryParam {
  return value === null || ['string', 'number', 'boolean'].includes(typeof value);
}

/** Positional parameters carried by a link, or null when they are not a list of scalars. */
function parseParams(raw: QueryRouteSearch['params']): readonly QueryParam[] | null {
  if (raw === undefined || raw === '') return [];
  let parsed: unknown = raw;
  if (typeof raw === 'string') {
    try {
      parsed = JSON.parse(raw);
    } catch {
      return null;
    }
  }
  return Array.isArray(parsed) && parsed.every(isQueryParam) ? parsed : null;
}

function scalarType(param: QueryParam): ScalarType {
  if (typeof param === 'boolean') return 'boolean';
  if (typeof param === 'number') return Number.isInteger(param) ? 'integer' : 'float';
  return 'string';
}

/** A new query over `sql`, with one variable per positional value it arrived with. */
function draftDefinition(sql: string, params: readonly QueryParam[]): WorkbenchDefinition {
  const parameters = params.map(
    (param, index): ParameterBinding => ({
      binding: 'variable',
      name: `p${index + 1}`,
      value_type: scalarType(param),
      default: param,
    }),
  );
  return { kind: 'query', spec: { sql, ...(parameters.length > 0 ? { parameters } : {}) } };
}

function savedReference(definition: AnalyticsDefinition): AssetRevisionRef | null {
  return definition.kind === 'chart' && 'saved' in definition.spec.query ? definition.spec.query.saved : null;
}

/** The SQL and bindings a definition runs, or null when only its reference knows them. */
function ownQuery(definition: WorkbenchDefinition): QueryDefinition | null {
  if (definition.kind === 'query') return definition.spec;
  return 'inline' in definition.spec.query ? definition.spec.query.inline : null;
}

function withQuery(definition: WorkbenchDefinition, query: QueryDefinition): WorkbenchDefinition {
  return definition.kind === 'query'
    ? { kind: 'query', spec: query }
    : { kind: 'chart', spec: { ...definition.spec, query: { inline: query } } };
}

export default function QueryPage({
  shortLinkOverride,
}: {
  readonly shortLinkOverride?: QueryShortLinkState;
} = {}) {
  const session = useTenantSession();
  const navigate = useNavigate();
  const search = useSearch({ strict: false }) as QueryRouteSearch;
  const base = `/t/${encodeURIComponent(session.tenant)}`;
  const [selectedTable, setSelectedTable] = useState<string | null>(null);
  const [defaultRange] = useState(() => presetRange(DEFAULT_RANGE_MS));

  let target: WorkbenchTarget | null;
  if (shortLinkOverride) {
    target =
      shortLinkOverride.source === 'saved'
        ? { source: 'saved', id: shortLinkOverride.asset_id, revision: shortLinkOverride.revision }
        : { source: 'draft', sql: shortLinkOverride.sql, params: [] };
  } else if (search.asset) {
    const revision = search.revision === undefined ? null : Number(search.revision);
    target = { source: 'saved', id: search.asset, revision };
  } else {
    const params = parseParams(search.params);
    target = params && { source: 'draft', sql: search.sql ?? DEFAULT_SQL, params };
  }

  const from = shortLinkOverride ? shortLinkOverride.range?.from : search.from;
  const to = shortLinkOverride ? shortLinkOverride.range?.to : search.to;
  const assetId = target?.source === 'saved' ? target.id : null;

  // What outlives a revision change of the same asset and range, and nothing else.
  const scope = JSON.stringify([assetId, from ?? null, to ?? null]);
  const [kept, setKept] = useState<{
    readonly scope: string;
    readonly range?: UtcRange;
    readonly notice?: string;
  }>({ scope });
  const current = kept.scope === scope ? kept : { scope };
  const linked = validateUtcRange(from, to, DEFAULT_RANGE_MS);
  const linkedRange = from === undefined && to === undefined ? defaultRange : linked.ok ? linked.range : null;
  const range = current.range ?? linkedRange;

  async function openAsset(id: string, revision: number | null, notice?: string) {
    const bounds = id === assetId && from !== undefined && to !== undefined ? { from, to } : null;
    await navigate({
      to: `${base}/query` as never,
      search: { asset: id, ...(revision === null ? {} : { revision }), ...bounds } as never,
    });
    setKept({
      scope: JSON.stringify([id, bounds?.from ?? null, bounds?.to ?? null]),
      ...(id === assetId && current.range ? { range: current.range } : {}),
      ...(notice ? { notice } : {}),
    });
  }

  return (
    <Workbench
      key={JSON.stringify([session.tenant, session.principal_id, target])}
      target={target}
      range={range}
      rangeProblem={!range && !linked.ok ? linked.problem : null}
      fallbackRange={defaultRange}
      onRangeChange={(next) => {
        if (shortLinkOverride) {
          setKept({ ...current, range: next });
          return;
        }
        const nextScope = JSON.stringify([assetId, next.from, next.to]);
        setKept({ scope: nextScope, ...(current.notice ? { notice: current.notice } : {}) });
        void navigate({
          to: `${base}/query` as never,
          search: {
            ...search,
            from: next.from,
            to: next.to,
          } as never,
          replace: true,
        });
      }}
      notice={current.notice ?? null}
      onNotice={(notice) => setKept({ ...current, notice })}
      onOpen={openAsset}
      onNewDraft={() => void navigate({ to: `${base}/query` as never })}
      sidebar={
        <Sidebar
          selectedTable={selectedTable}
          onSelectTable={setSelectedTable}
          openId={assetId}
          onOpen={(id) => void openAsset(id, null)}
        />
      }
    />
  );
}

interface WorkbenchProps {
  readonly target: WorkbenchTarget | null;
  readonly range: UtcRange | null;
  readonly rangeProblem: ShownProblem | null;
  readonly fallbackRange: UtcRange;
  readonly onRangeChange: (next: UtcRange) => void;
  readonly notice: string | null;
  readonly onNotice: (notice: string) => void;
  /** Open a saved asset at `revision`, or its latest, optionally announcing what was just saved. */
  readonly onOpen: (id: string, revision: number | null, notice?: string) => Promise<void>;
  readonly onNewDraft: () => void;
  readonly sidebar: ReactNode;
}

/** Resolve one target to one state. Mounted per target, so no state crosses from one to the next. */
function Workbench({ target, ...props }: WorkbenchProps) {
  const session = useTenantSession();
  const [tenant, viewer] = [session.tenant, session.principal_id];
  const saved = target?.source === 'saved' ? target : null;

  const assetQuery = useQuery({
    ...analyticsAssetQueryOptions(tenant, viewer, saved?.id ?? '', saved?.revision ?? null),
    enabled: saved !== null,
    retry: false,
  });
  const reference = assetQuery.data ? savedReference(assetQuery.data.definition) : null;
  const referenceQuery = useQuery({
    ...analyticsAssetQueryOptions(tenant, viewer, reference?.id ?? '', reference?.revision ?? null),
    enabled: reference !== null,
    retry: false,
  });

  function resolve(): WorkbenchState {
    if (target?.source === 'draft') {
      return { state: 'draft', definition: draftDefinition(target.sql, target.params) };
    }
    if (!saved) return { state: 'refused', problem: localFailureDisplay('malformed') };
    for (const query of reference ? [assetQuery, referenceQuery] : [assetQuery]) {
      const withdrawn = query.error instanceof SpaHttpError && WITHDRAWN.includes(query.error.status);
      if (query.isError && (!query.data || withdrawn)) {
        return { state: 'refused', problem: shownProblem(query.error), retry: () => void query.refetch() };
      }
    }
    const asset = assetQuery.data;
    if (!asset) return { state: 'loading' };
    if (asset.definition.kind === 'dashboard') {
      return { state: 'refused', problem: localFailureDisplay('malformed') };
    }
    if (!reference) return { state: 'ready', asset, definition: asset.definition, referenced: null };
    const referenced = referenceQuery.data?.definition;
    if (!referenced) return { state: 'loading' };
    if (referenced.kind !== 'query') return { state: 'refused', problem: localFailureDisplay('malformed') };
    return { state: 'ready', asset, definition: asset.definition, referenced: referenced.spec };
  }

  const state = resolve();
  if (state.state === 'draft' || state.state === 'ready') {
    return <Editor state={state} pinned={saved !== null && saved.revision !== null} {...props} />;
  }
  return (
    <Frame
      title="Bifrost Query"
      sidebar={props.sidebar}
      actions={
        <>
          <Button type="button" size="sm" disabled>
            Share
          </Button>
          <Button type="button" size="sm" disabled>
            <Save size={13} aria-hidden="true" />
            Save
          </Button>
          <Button type="button" variant="primary" size="sm" disabled>
            <Play size={13} aria-hidden="true" />
            Run query
          </Button>
        </>
      }
    >
      {state.state === 'loading' ? (
        <p role="status" aria-busy="true" className="m-0 text-[13px] text-[var(--muted)]">
          Loading saved definition…
        </p>
      ) : (
        <div className="grid justify-items-start gap-3">
          <ProblemNotice problem={state.problem} />
          <div className="flex gap-2">
            {state.retry && (
              <Button type="button" size="xs" onClick={state.retry}>
                Retry
              </Button>
            )}
            <Button type="button" size="xs" onClick={props.onNewDraft}>
              New draft
            </Button>
          </div>
        </div>
      )}
    </Frame>
  );
}

function Frame({
  title,
  actions,
  sidebar,
  children,
}: {
  readonly title: ReactNode;
  readonly actions: ReactNode;
  readonly sidebar: ReactNode;
  readonly children: ReactNode;
}) {
  const session = useTenantSession();
  return (
    <div className="flex min-h-full flex-col">
      <PageHeader
        title={title}
        eyebrow={`sql workbench · ${session.tenant}`}
        actions={<div className="flex flex-wrap items-center gap-2">{actions}</div>}
      />
      <div className="grid min-h-0 flex-1 gap-4 p-6 lg:grid-cols-[260px_minmax(0,1fr)]">
        {sidebar}
        <div className="grid min-w-0 content-start gap-4">{children}</div>
      </div>
    </div>
  );
}

/** The definition on screen, with the exact revision it was opened from. */
interface OpenedDefinition {
  readonly asset: AnalyticsAsset | null;
  readonly referenced: QueryDefinition | null;
  readonly definition: WorkbenchDefinition;
}

interface WorkbenchRun {
  readonly id: number;
  /** The displayed revision when it ran; null for a draft. */
  readonly revision: number | null;
  readonly request: ExecuteAnalyticsRequest;
}

let lastRunId = 0;

function Editor({
  state,
  pinned,
  range,
  rangeProblem,
  fallbackRange,
  onRangeChange,
  notice,
  onNotice,
  onOpen,
  onNewDraft,
  sidebar,
}: Omit<WorkbenchProps, 'target'> & {
  readonly state: Extract<WorkbenchState, { state: 'draft' | 'ready' }>;
  readonly pinned: boolean;
}) {
  const session = useTenantSession();
  const recordRecent = useRecordRecent();
  const client = useQueryClient();
  const [tenant, viewer] = [session.tenant, session.principal_id];

  const [timeZone, setTimeZone] = useState(() => readTimeZoneMode());
  const [edit, setEdit] = useState<OpenedDefinition | null>(null);
  const [variables, setVariables] = useState<VariableValues>({});
  const [service, setService] = useState('');
  const [environment, setEnvironment] = useState('');
  const [run, setRun] = useState<WorkbenchRun | null>(null);
  const [saving, setSaving] = useState<'update' | 'copy' | null>(null);

  // An edit keeps the revision it started from, so a newer revision is a save conflict, never a silent merge.
  const opened: OpenedDefinition =
    edit ??
    (state.state === 'ready'
      ? { asset: state.asset, referenced: state.referenced, definition: state.definition }
      : { asset: null, referenced: null, definition: state.definition });
  const { asset, referenced, definition } = opened;
  const revision = asset?.revision ?? null;
  const query = ownQuery(definition) ?? referenced;
  const reference = savedReference(definition);
  const parameters = query?.parameters ?? [];
  const isChart = definition.kind === 'chart';

  const recentId = asset?.summary.id;
  const recentTitle = asset?.title;
  useEffect(() => {
    if (recentId === undefined || recentTitle === undefined) return;
    recordRecent({
      key: `query:${tenant}:${recentId}`,
      href: `/t/${encodeURIComponent(tenant)}/query?asset=${encodeURIComponent(recentId)}`,
      label: recentTitle,
    });
  }, [recentId, recentTitle, recordRecent, tenant]);

  function change(next: WorkbenchDefinition) {
    setEdit({ asset, referenced, definition: next });
  }

  function setVariable(name: string, value: QueryParam | undefined) {
    setVariables((previous) => {
      const next: Record<string, QueryParam> = { ...previous };
      if (value === undefined) delete next[name];
      else next[name] = value;
      return next;
    });
  }

  function requestFor(next: WorkbenchDefinition, over: UtcRange): ExecuteAnalyticsRequest {
    const bound = (binding: ParameterBinding['binding']) => parameters.some((each) => each.binding === binding);
    const selected = Object.entries(variables).filter(([name]) =>
      parameters.some((each) => each.binding === 'variable' && each.name === name),
    );
    const unedited = asset !== null && edit === null && next === definition;
    return {
      target: unedited
        ? { asset: { id: asset.summary.id, revision: asset.revision } }
        : { definition: next },
      selections: {
        range: { from: over.from, to: over.to },
        ...(bound('service') && service ? { service } : {}),
        ...(bound('environment') && environment ? { environment } : {}),
        ...(selected.length > 0 ? { variables: Object.fromEntries(selected) } : {}),
      },
    };
  }

  function start(next: WorkbenchDefinition, over: UtcRange | null) {
    if (!over || !(ownQuery(next) ?? referenced)?.sql.trim()) return;
    lastRunId += 1;
    setRun({ id: lastRunId, revision, request: requestFor(next, over) });
  }

  const shownRun = run && run.revision === revision ? run : null;
  const runQuery = useQuery({
    ...analyticsRunQueryOptions(tenant, viewer, shownRun?.id ?? 0, shownRun?.request ?? { target: { definition } }),
    enabled: shownRun !== null,
  });
  const execution = shownRun ? runQuery.data : undefined;
  const running = shownRun !== null && runQuery.isFetching;
  const outdated =
    shownRun !== null &&
    range !== null &&
    JSON.stringify(shownRun.request) !== JSON.stringify(requestFor(definition, range));
  const resultTable = useMemo(
    () => (execution?.outcome.state === 'populated' ? extractPlotTable(execution.outcome.result) : null),
    [execution],
  );

  let shareReason: string | null = null;
  if (!range) shareReason = 'Choose a valid range before sharing.';
  else if (asset && edit) shareReason = 'Save your changes before sharing.';
  else if (!asset && (isChart || parameters.length > 0)) {
    shareReason = 'Save this draft before sharing: a link carries only its SQL.';
  }

  function shareTarget(): ShortLinkTarget | null {
    if (shareReason || !range || !query) return null;
    const shared: QueryShortLinkState = asset
      ? { source: 'saved', asset_id: asset.summary.id, revision: asset.revision, range }
      : { source: 'draft', sql: query.sql, range };
    return { route_kind: 'query', ...shared };
  }

  async function finishSave(saved: AnalyticsAsset, mode: 'update' | 'copy') {
    setSaving(null);
    setEdit(null);
    if (mode === 'copy') {
      await onOpen(saved.summary.id, null, `Created ${saved.title} (rev ${saved.revision})`);
    } else if (pinned) {
      await onOpen(saved.summary.id, saved.revision, `Saved revision ${saved.revision}`);
    } else {
      onNotice(`Saved revision ${saved.revision}`);
    }
  }

  function reloadLatest() {
    if (!asset) return;
    const id = asset.summary.id;
    setSaving(null);
    setEdit(null);
    void client.resetQueries({ queryKey: queryKeys.analyticsAsset(tenant, viewer, id, null), exact: true });
    if (pinned) void onOpen(id, null);
  }

  return (
    <Frame
      sidebar={sidebar}
      title={
        <span className="inline-flex flex-wrap items-center gap-2">
          <span>{asset?.title ?? 'Bifrost Query'}</span>
          {asset && (
            <Badge tone="neutral">
              {definition.kind} · rev {asset.revision}
            </Badge>
          )}
          {asset && edit && <Badge tone="warn">Edited</Badge>}
        </span>
      }
      actions={
        <>
          <InvestigationBar
            tenantKey={tenant}
            range={range ?? fallbackRange}
            onRangeChange={onRangeChange}
            timeZone={timeZone}
            onTimeZoneChange={(next) => {
              setTimeZone(next);
              writeTimeZoneMode(next);
            }}
            shareTarget={shareTarget}
            shareDisabledReason={shareReason}
          />
          {asset && (
            <Button type="button" size="sm" onClick={onNewDraft}>
              <FilePlus2 size={13} aria-hidden="true" />
              New draft
            </Button>
          )}
          {asset && edit && (
            <Button type="button" size="sm" onClick={() => setEdit(null)}>
              <Undo2 size={13} aria-hidden="true" />
              Revert
            </Button>
          )}
          {asset && (
            <Button type="button" size="sm" onClick={() => setSaving('copy')}>
              <CopyPlus size={13} aria-hidden="true" />
              Save as copy
            </Button>
          )}
          <Button
            type="button"
            size="sm"
            disabled={asset !== null && !asset.summary.access.edit}
            title={asset && !asset.summary.access.edit ? 'You cannot edit this asset. Save a copy.' : undefined}
            onClick={() => setSaving(asset ? 'update' : 'copy')}
          >
            <Save size={13} aria-hidden="true" />
            {asset ? 'Save revision' : 'Save'}
          </Button>
          <Button
            type="button"
            variant="primary"
            size="sm"
            disabled={running || !range || !query?.sql.trim()}
            onClick={() => start(definition, range)}
          >
            {isChart ? <BarChart3 size={13} aria-hidden="true" /> : <Play size={13} aria-hidden="true" />}
            {running ? 'Running…' : isChart ? 'Preview chart' : 'Run query'}
          </Button>
        </>
      }
    >
      {rangeProblem && <ProblemNotice problem={rangeProblem} />}
      {notice && <Notice tone="ok" title={notice} />}

      <Section
        title="SQL"
        actions={
          reference ? (
            <div className="flex items-center gap-2">
              <Badge tone="neutral">Pinned query ref · rev {reference.revision}</Badge>
              <Button
                type="button"
                size="xs"
                variant="ghost"
                onClick={() => {
                  if (referenced) change(withQuery(definition, referenced));
                }}
              >
                Detach to inline
              </Button>
            </div>
          ) : undefined
        }
      >
        <SqlEditor
          mode="sql"
          ariaLabel="SQL editor"
          value={query?.sql ?? ''}
          readOnly={reference !== null}
          onChange={(sql) => {
            // The editor also reports values it was given, which are not edits.
            if (reference || sql === query?.sql) return;
            change(withQuery(definition, { ...query, sql }));
          }}
          onSubmit={(sql) =>
            start(reference || sql === query?.sql ? definition : withQuery(definition, { ...query, sql }), range)
          }
          height={200}
        />
        {parameters.length > 0 && (
          <ParameterList
            parameters={parameters}
            variables={variables}
            onVariable={setVariable}
            service={service}
            onService={setService}
            environment={environment}
            onEnvironment={setEnvironment}
          />
        )}
      </Section>

      {(isChart || !asset) && (
        <VisualizationEditor
          key={revision ?? 'draft'}
          definition={definition}
          mayOmit={!asset}
          onChange={change}
        />
      )}

      {shownRun && runQuery.isError && <ProblemNotice problem={shownProblem(runQuery.error)} />}
      {execution && (
        <Section
          title={execution.chart ? 'Chart preview' : 'Results'}
          padded={Boolean(execution.chart) || execution.outcome.state !== 'populated'}
          actions={
            <span className="font-mono text-[11.5px] text-[var(--muted)]">
              {resultTable && `${resultTable.rows.length} rows`}
              {outdated && ' · from before your latest changes'}
            </span>
          }
        >
          <OutcomeView
            title={asset?.title ?? 'Preview'}
            outcome={execution.outcome}
            chart={execution.chart}
            range={execution.range}
            timeZone={timeZone}
            onBrush={(brushedFrom, brushedTo) => {
              const brushed = { from: brushedFrom, to: brushedTo };
              onRangeChange(brushed);
              start(definition, brushed);
            }}
          />
        </Section>
      )}

      {saving && (
        <SaveDialog
          mode={saving}
          asset={asset}
          definition={definition}
          onClose={() => setSaving(null)}
          onSaved={(saved) => void finishSave(saved, saving)}
          onReload={reloadLatest}
        />
      )}
    </Frame>
  );
}

const ROLE_LABELS: Readonly<Record<Exclude<ParameterBinding['binding'], 'variable'>, string>> = {
  range_start: 'range start',
  range_end: 'range end',
  bucket: 'bucket',
  environment: 'environment',
  service: 'service',
};

/** Every binding in positional order, with a control where the reader supplies its value. */
function ParameterList({
  parameters,
  variables,
  onVariable,
  service,
  onService,
  environment,
  onEnvironment,
}: {
  readonly parameters: readonly ParameterBinding[];
  readonly variables: VariableValues;
  readonly onVariable: (name: string, value: QueryParam | undefined) => void;
  readonly service: string;
  readonly onService: (value: string) => void;
  readonly environment: string;
  readonly onEnvironment: (value: string) => void;
}) {
  function control(parameter: ParameterBinding, index: number): ReactNode {
    if (parameter.binding === 'variable') {
      const { name } = parameter;
      const first = parameters.findIndex((each) => each.binding === 'variable' && each.name === name);
      if (first < index) return `${name} (same value as $${first + 1})`;
      return (
        <VariableControl
          name={name}
          valueType={parameter.value_type}
          defaultValue={parameter.default}
          value={Object.hasOwn(variables, name) ? variables[name] : undefined}
          onCommit={(value) => onVariable(name, value)}
        />
      );
    }
    const label = ROLE_LABELS[parameter.binding];
    if (parameter.binding !== 'service' && parameter.binding !== 'environment') return label;
    const isService = parameter.binding === 'service';
    return (
      <label className="inline-flex items-center gap-1.5">
        {label}
        <Input
          value={isService ? service : environment}
          placeholder="Required"
          onChange={(event) => (isService ? onService : onEnvironment)(event.currentTarget.value)}
          className="w-[180px] font-mono text-[12px]"
        />
      </label>
    );
  }
  return (
    <ol aria-label="Query parameters" className="m-0 mt-3 flex list-none flex-wrap gap-x-4 gap-y-2 p-0 text-[12px]">
      {parameters.map((parameter, index) => (
        <li key={index} className="inline-flex items-center gap-1.5 text-[var(--muted)]">
          <span className="font-mono">${index + 1}</span>
          {control(parameter, index)}
        </li>
      ))}
    </ol>
  );
}

const VISUALIZATION_TYPES = [
  { value: 'timeseries', label: 'Time series' },
  { value: 'bar', label: 'Bar' },
  { value: 'stat', label: 'Stat' },
  { value: 'table', label: 'Table' },
] as const satisfies readonly { readonly value: Visualization['type']; readonly label: string }[];

/** The same columns drawn as another type. */
function visualizationOfType(type: Visualization['type'], previous: Visualization | null): Visualization {
  const plotted = previous?.type === 'timeseries' || previous?.type === 'bar' ? previous : null;
  const y = plotted?.y ?? (previous?.type === 'stat' && previous.y ? [previous.y] : []);
  switch (type) {
    case 'timeseries':
    case 'bar':
      return { type, x: plotted?.x ?? '', y };
    case 'stat':
      return y.length > 0 ? { type, y: y[0] } : { type };
    case 'table':
      return { type };
    default: {
      const unhandled: never = type;
      return unhandled;
    }
  }
}

function VisualizationEditor({
  definition,
  mayOmit,
  onChange,
}: {
  readonly definition: WorkbenchDefinition;
  /** Whether the definition may still be a plain query. */
  readonly mayOmit: boolean;
  readonly onChange: (next: WorkbenchDefinition) => void;
}) {
  const chart = definition.kind === 'chart' ? definition.spec : null;
  const visualization = chart?.visualization ?? null;
  const plotted = visualization?.type === 'timeseries' || visualization?.type === 'bar' ? visualization : null;

  function setType(type: Visualization['type'] | '') {
    const inline = ownQuery(definition);
    if (!type) {
      if (inline) onChange({ kind: 'query', spec: inline });
      return;
    }
    const next = visualizationOfType(type, visualization);
    if (chart) onChange({ kind: 'chart', spec: { ...chart, visualization: next } });
    else if (inline) onChange({ kind: 'chart', spec: { query: { inline }, visualization: next } });
  }

  function draw(next: Visualization) {
    if (chart) onChange({ kind: 'chart', spec: { ...chart, visualization: next } });
  }

  return (
    <Section title="Visualization">
      <div className="flex flex-wrap items-start gap-3 text-[12px]">
        <div className="grid gap-1">
          Type
          <SelectMenu<Visualization['type'] | ''>
            ariaLabel="Chart type"
            value={visualization?.type ?? ''}
            options={[...(mayOmit ? [{ value: '' as const, label: 'No chart' }] : []), ...VISUALIZATION_TYPES]}
            onChange={setType}
            triggerClassName="min-w-[130px] justify-between px-2.5"
          />
        </div>
        {plotted && (
          <>
            <label className="grid gap-1">
              X column
              <Input
                value={plotted.x}
                onChange={(event) => draw({ ...plotted, x: event.currentTarget.value })}
                className="font-mono text-[12px]"
              />
            </label>
            <label className="grid gap-1">
              Y columns, one per line
              <Textarea
                key={plotted.type}
                defaultValue={plotted.y.join('\n')}
                onBlur={(event) => {
                  const y = event.currentTarget.value.split('\n').filter((column) => column.trim() !== '');
                  if (y.join('\n') !== plotted.y.join('\n')) draw({ ...plotted, y });
                }}
                className="min-h-14 font-mono text-[12px]"
              />
            </label>
          </>
        )}
        {visualization?.type === 'timeseries' && (
          <>
            <label className="grid gap-1">
              Series column
              <Input
                value={visualization.series ?? ''}
                placeholder="None"
                onChange={(event) => draw({ ...visualization, series: event.currentTarget.value || null })}
                className="font-mono text-[12px]"
              />
            </label>
            <div className="grid gap-1">
              Mark
              <SelectMenu
                ariaLabel="Mark"
                value={visualization.mark ?? 'line'}
                options={[
                  { value: 'line', label: 'Line' },
                  { value: 'bar', label: 'Stacked bar' },
                ]}
                onChange={(mark) => draw({ ...visualization, mark })}
                triggerClassName="min-w-[130px] justify-between px-2.5"
              />
            </div>
          </>
        )}
        {visualization?.type === 'stat' && (
          <label className="grid gap-1">
            Value column
            <Input
              value={visualization.y ?? ''}
              placeholder="Only column"
              onChange={(event) => draw({ type: 'stat', y: event.currentTarget.value || null })}
              className="font-mono text-[12px]"
            />
          </label>
        )}
        {chart && chart.visualization.type !== 'table' && (
          <label className="grid gap-1">
            Unit
            <Input
              value={chart.unit ?? ''}
              placeholder="None"
              onChange={(event) =>
                onChange({ kind: 'chart', spec: { ...chart, unit: event.currentTarget.value || null } })
              }
              className="w-[110px] font-mono text-[12px]"
            />
          </label>
        )}
      </div>
    </Section>
  );
}

function SaveDialog({
  mode,
  asset,
  definition,
  onClose,
  onSaved,
  onReload,
}: {
  readonly mode: 'update' | 'copy';
  readonly asset: AnalyticsAsset | null;
  readonly definition: WorkbenchDefinition;
  readonly onClose: () => void;
  readonly onSaved: (saved: AnalyticsAsset) => void;
  readonly onReload: () => void;
}) {
  const session = useTenantSession();
  const client = useQueryClient();
  const [title, setTitle] = useState(asset?.title ?? '');
  const base = mode === 'update' ? asset : null;

  const save = useMutation({
    mutationFn: async (): Promise<AnalyticsAsset> => {
      const body = { title: title.trim(), description: asset?.description ?? null, definition };
      const saved = base
        ? await putUpdateAnalyticsAsset(session.tenant, base.summary.id, { ...body, base_revision: base.revision })
        : await postCreateAnalyticsAsset(session.tenant, body);
      publishSavedAsset(client, session.tenant, session.principal_id, saved);
      return saved;
    },
    retry: false,
  });
  const conflict = base !== null && save.error instanceof SpaHttpError && save.error.status === 409;

  function submit(event: FormEvent) {
    event.preventDefault();
    // Runs only while this dialog is mounted, so a late answer never moves another target.
    if (title.trim() && !save.isPending) save.mutate(undefined, { onSuccess: onSaved });
  }

  return (
    <Modal
      open
      onOpenChange={(open) => {
        if (!open && !save.isPending) onClose();
      }}
      title={base ? `New ${definition.kind} revision from rev ${base.revision}` : `New saved ${definition.kind}`}
      footer={
        <>
          {conflict && (
            <Button type="button" onClick={onReload}>
              Reload latest and discard edits
            </Button>
          )}
          <Button type="button" disabled={save.isPending} onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" form="save-asset" variant="primary" disabled={save.isPending || !title.trim()}>
            {save.isPending ? 'Saving…' : 'Save'}
          </Button>
        </>
      }
    >
      <form id="save-asset" onSubmit={submit} className="grid gap-3">
        {save.isError && <ProblemNotice problem={shownProblem(save.error)} />}
        <label className="grid gap-1 text-[12.5px] font-medium">
          Name
          <Input required value={title} onChange={(event) => setTitle(event.currentTarget.value)} />
        </label>
      </form>
    </Modal>
  );
}

const LIST = 'm-0 list-none divide-y divide-[var(--border-soft)] overflow-y-auto p-0';

/** The tables that can be queried and the assets that can be opened. */
function Sidebar({
  selectedTable,
  onSelectTable,
  openId,
  onOpen,
}: {
  readonly selectedTable: string | null;
  readonly onSelectTable: (name: string) => void;
  readonly openId: string | null;
  readonly onOpen: (id: string) => void;
}) {
  const session = useTenantSession();
  const [tenant, viewer] = [session.tenant, session.principal_id];
  const tables = useQuery(bifrostTablesQueryOptions(tenant, viewer));
  const description = useQuery({
    ...bifrostTableDescriptionQueryOptions(tenant, viewer, selectedTable ?? ''),
    enabled: selectedTable !== null,
  });
  const queries = useQuery(analyticsAssetsQueryOptions(tenant, viewer, 'query'));
  const charts = useQuery(analyticsAssetsQueryOptions(tenant, viewer, 'chart'));
  const fields = description.data
    ? [
        ...description.data.user_fields,
        ...description.data.correlation_fields,
        ...description.data.envelope_fields,
      ]
    : [];

  return (
    <div className="grid content-start gap-4">
      <Section title="Tables" padded={false}>
        {tables.isError ? (
          <div className="p-3">
            <ProblemNotice problem={shownProblem(tables.error)} />
          </div>
        ) : tables.isPending ? (
          <p className="m-0 p-3 text-[12px] text-[var(--muted)]">Loading tables…</p>
        ) : (
          <ul className={cn(LIST, 'max-h-[240px]')}>
            {tables.data.map((table) => (
              <li key={table.name}>
                <button
                  type="button"
                  onClick={() => onSelectTable(table.name)}
                  className={cn(
                    'block w-full cursor-pointer truncate border-0 bg-transparent px-3 py-1.5 text-left font-mono text-[11.5px] hover:bg-[var(--surface-hover)]',
                    selectedTable === table.name && 'bg-[var(--selected)] font-semibold',
                  )}
                >
                  {table.name}
                </button>
              </li>
            ))}
          </ul>
        )}
      </Section>

      {selectedTable && (
        <Section title={selectedTable} padded={false}>
          {description.isError ? (
            <div className="p-3">
              <ProblemNotice problem={shownProblem(description.error)} />
            </div>
          ) : description.isPending ? (
            <p className="m-0 p-3 text-[12px] text-[var(--muted)]">Loading schema…</p>
          ) : (
            <ul className={cn(LIST, 'max-h-[200px] text-[11.5px]')}>
              {fields.map((field) => (
                <li key={field.name} className="flex items-center justify-between gap-2 px-3 py-1 font-mono">
                  <span className="truncate">{field.name}</span>
                  <span className="truncate text-[var(--muted)]">{JSON.stringify(field.data_type)}</span>
                </li>
              ))}
            </ul>
          )}
        </Section>
      )}

      <SavedAssets title="Saved queries" assets={queries.data?.assets} error={queries.error} openId={openId} onOpen={onOpen} />
      <SavedAssets title="Saved charts" assets={charts.data?.assets} error={charts.error} openId={openId} onOpen={onOpen} />
    </div>
  );
}

function SavedAssets({
  title,
  assets,
  error,
  openId,
  onOpen,
}: {
  readonly title: string;
  readonly assets: readonly AnalyticsAssetSummary[] | undefined;
  readonly error: Error | null;
  readonly openId: string | null;
  readonly onOpen: (id: string) => void;
}) {
  if (!assets) {
    return error ? (
      <Section title={title}>
        <ProblemNotice problem={shownProblem(error)} />
      </Section>
    ) : null;
  }
  if (assets.length === 0) return null;
  return (
    <Section title={title} padded={false}>
      <ul className={cn(LIST, 'max-h-[180px] text-[12px]')}>
        {assets.map((item) => (
          <li key={item.id}>
            <button
              type="button"
              data-saved-asset-id={item.id}
              onClick={() => onOpen(item.id)}
              className={cn(
                'block w-full cursor-pointer truncate border-0 bg-transparent px-3 py-1.5 text-left text-[12px] hover:bg-[var(--surface-hover)]',
                openId === item.id && 'bg-[var(--selected)] font-semibold',
              )}
            >
              {item.title}
            </button>
          </li>
        ))}
      </ul>
    </Section>
  );
}
