/**
 * Bifrost (`/t/$tenantKey/query`): the SQL Workbench, its tables, and what was saved from it.
 *
 * In the Workbench one resolved target decides everything shown: a draft, or
 * one saved query or chart. Nothing runs until the user asks, a refused target
 * shows only its refusal, and a save conflict keeps the edited definition.
 */
import { useEffect, useMemo, useRef, useState, type CSSProperties, type FormEvent, type ReactNode } from 'react';
import { useNavigate, useSearch } from '@tanstack/react-router';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { CopyPlus, FilePlus2, Maximize2, Minimize2, Play, Save, Undo2 } from 'lucide-react';
import { extractPlotTable } from '@spa/components/Charts';
import { DockSplitter } from '@spa/components/DockSplitter';
import { InvestigationBar, InvestigationLinks, VariableControl } from '@spa/components/InvestigationBar';
import { SqlEditor } from '@spa/components/SqlEditor';
import {
  Badge,
  Button,
  CONTROL,
  CopyButton,
  Input,
  Modal,
  ProblemNotice,
  SelectMenu,
  cn,
} from '@spa/components/ui/core';
import type {
  AnalyticsAsset,
  ChartDefinition,
  ExecuteAnalyticsRequest,
  ParameterBinding,
  QueryDefinition,
  QueryParam,
  QueryShortLinkState,
  ShortLinkTarget,
} from '@spa/generated/contracts';
import { IconButton } from '@spa/features/observe/shared';
import { fmtNumber } from '@spa/lib/format';
import { postCreateAnalyticsAsset, putUpdateAnalyticsAsset } from '@spa/lib/http';
import { parseQueryParams } from '@spa/lib/investigation';
import { SpaHttpError, isWithdrawn, localFailureDisplay, shownProblem, type ShownProblem } from '@spa/lib/problems';
import {
  analyticsAssetQueryOptions,
  analyticsRunQueryOptions,
  evictAnalyticsAsset,
  publishSavedAsset,
  queryKeys,
} from '@spa/lib/queries';
import { presetRange, readTimeZoneMode, validateUtcRange, writeTimeZoneMode, type UtcRange } from '@spa/lib/time';
import { SidebarExtra, TopBarActions, useForgetRecent, useRecordRecent, useTenantSession } from '@spa/routes/tenant/TenantLayout';
import {
  DEFAULT_SQL,
  draftDefinition,
  insertColumn,
  ownQuery,
  savedReference,
  suggestVisualization,
  tablesIn,
  targetKey,
  targetSearch,
  withQuery,
  type ChartSketch,
  type QueryRouteSearch,
  type WorkbenchDefinition,
  type WorkbenchTarget,
} from './definition';
import { ResultsPane } from './ResultsPane';
import { SavedLibraryView } from './SavedLibraryView';
import { useQuerySession, type Draft, type OpenedDefinition, type WorkbenchRun } from './session';
import { KindIcon, queryLocation } from './shared';
import { TablesView } from './TablesView';
import { WorkbenchSidebar } from './WorkbenchSidebar';

const DEFAULT_RANGE_MS = 60 * 60_000;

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

export default function QueryPage({
  shortLinkOverride,
}: {
  readonly shortLinkOverride?: QueryShortLinkState;
} = {}) {
  const session = useTenantSession();
  const navigate = useNavigate();
  const search = useSearch({ strict: false }) as QueryRouteSearch;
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
    const params = parseQueryParams(search.params);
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
    await navigate(
      queryLocation(session.tenant, { asset: id, ...(revision === null ? {} : { revision }), ...bounds }),
    );
    setKept({
      scope: JSON.stringify([id, bounds?.from ?? null, bounds?.to ?? null]),
      ...(id === assetId && current.range ? { range: current.range } : {}),
      ...(notice ? { notice } : {}),
    });
  }

  if (!shortLinkOverride && search.tab === 'tables') return <TablesView />;
  if (!shortLinkOverride && search.tab === 'saved') return <SavedLibraryView />;
  return (
    <Workbench
      key={JSON.stringify([session.tenant, session.principal_id, target])}
      target={target}
      bounds={{ ...(from == null ? {} : { from }), ...(to == null ? {} : { to }) }}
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
          ...queryLocation(session.tenant, { ...search, from: next.from, to: next.to }),
          replace: true,
        });
      }}
      notice={current.notice ?? null}
      onNotice={(notice) => setKept({ ...current, notice })}
      onOpen={openAsset}
      onNewDraft={() => void navigate(queryLocation(session.tenant, {}))}
    />
  );
}

interface WorkbenchProps {
  readonly target: WorkbenchTarget | null;
  /** The range as the address carries it. */
  readonly bounds: Pick<QueryRouteSearch, 'from' | 'to'>;
  readonly range: UtcRange | null;
  readonly rangeProblem: ShownProblem | null;
  readonly fallbackRange: UtcRange;
  readonly onRangeChange: (next: UtcRange) => void;
  readonly notice: string | null;
  readonly onNotice: (notice: string) => void;
  /** Open a saved asset at `revision`, or its latest, optionally announcing what was just saved. */
  readonly onOpen: (id: string, revision: number | null, notice?: string) => Promise<void>;
  readonly onNewDraft: () => void;
}

const PAGE = 'flex h-full min-h-[440px] flex-col';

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

  const client = useQueryClient();
  const [querySession] = useQuerySession();
  const forgetRecent = useForgetRecent();
  const assetLost = saved !== null && isWithdrawn(assetQuery.error);
  const referenceLost = reference !== null && isWithdrawn(referenceQuery.error);
  const savedId = saved?.id;
  const referenceId = reference?.id;
  useEffect(() => {
    const forget = (id: string) => {
      querySession.forget(id);
      forgetRecent(`query:${tenant}:${id}`);
    };
    // What is held about a chart includes the SQL and rows of the query it draws.
    if (savedId !== undefined && (assetLost || referenceLost)) forget(savedId);
    if (referenceId !== undefined && referenceLost) forget(referenceId);
    // Only what was refused: evicting a still readable chart would reload it and its refused query without end.
    if (savedId !== undefined && assetLost) evictAnalyticsAsset(client, tenant, viewer, savedId);
    if (referenceId !== undefined && referenceLost) evictAnalyticsAsset(client, tenant, viewer, referenceId);
  }, [assetLost, client, forgetRecent, querySession, referenceId, referenceLost, savedId, tenant, viewer]);

  function resolve(): WorkbenchState {
    if (target?.source === 'draft') {
      return { state: 'draft', definition: draftDefinition(target.sql, target.params) };
    }
    if (!saved) return { state: 'refused', problem: localFailureDisplay('malformed') };
    for (const query of reference ? [assetQuery, referenceQuery] : [assetQuery]) {
      if (query.isError && (!query.data || isWithdrawn(query.error))) {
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
  if (target && (state.state === 'draft' || state.state === 'ready')) {
    return <Editor target={target} state={state} pinned={saved !== null && saved.revision !== null} {...props} />;
  }
  return (
    <div className={cn(PAGE, 'items-start gap-3 p-5')}>
      <h1 className="sr-only">SQL Workbench</h1>
      <TopBarActions>
        <Button type="button" size="xs" variant="ghost" disabled>
          Share
        </Button>
        <Button type="button" size="xs" variant="ghost" disabled>
          Save
        </Button>
        <RunButton disabled />
      </TopBarActions>
      <SidebarExtra>
        <WorkbenchSidebar
          suggested={null}
          tablesSearch={{ ...(target && targetSearch(target)), ...props.bounds, tab: 'tables' }}
          onInsert={null}
        />
      </SidebarExtra>
      {state.state === 'refused' ? (
        <>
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
        </>
      ) : (
        <p role="status" aria-busy="true" className="m-0 text-[13px] text-[var(--muted)]">
          Loading saved definition…
        </p>
      )}
    </div>
  );
}

function RunButton({
  running = false,
  disabled,
  onClick,
}: {
  readonly running?: boolean;
  readonly disabled: boolean;
  readonly onClick?: () => void;
}) {
  return (
    <Button type="button" variant="primary" aria-label="Run query" disabled={disabled} onClick={onClick} className="text-[13px]">
      <Play size={14} aria-hidden="true" />
      {running ? 'Running…' : 'Run'}
      <kbd aria-hidden="true" className="font-sans text-[12px] font-medium opacity-60 max-[740px]:hidden">
        ⌘↵
      </kbd>
    </Button>
  );
}

const ROW_LIMITS = [100, 500, 1000, 5000].map((rows) => ({ value: String(rows), label: `${fmtNumber(rows)} rows` }));

let lastRunId = 0;

function Editor({
  target,
  state,
  pinned,
  bounds,
  range,
  rangeProblem,
  fallbackRange,
  onRangeChange,
  notice,
  onNotice,
  onOpen,
  onNewDraft,
}: Omit<WorkbenchProps, 'target'> & {
  readonly target: WorkbenchTarget;
  readonly state: Extract<WorkbenchState, { state: 'draft' | 'ready' }>;
  readonly pinned: boolean;
}) {
  const { tenant, principal_id: viewer } = useTenantSession();
  const recordRecent = useRecordRecent();
  const client = useQueryClient();
  const [session, { shownRows, finished }] = useQuerySession();
  const key = targetKey(target);
  const draft = session.draft(key);
  const { edit, variables, service, environment, sketch } = draft;
  const updateDraft = (patch: Partial<Draft>) => session.updateDraft(key, patch);

  const [timeZone, setTimeZone] = useState(() => readTimeZoneMode());
  const [run, setRun] = useState<WorkbenchRun | null>(finished?.key === key ? finished.value.run : null);
  const [saving, setSaving] = useState<{
    readonly mode: 'update' | 'copy';
    readonly definition: WorkbenchDefinition;
  } | null>(null);
  const [expanded, setExpanded] = useState<'editor' | 'results' | null>(null);

  // An edit keeps the revision it started from, so a newer revision is a save conflict, never a silent merge.
  const opened: OpenedDefinition =
    edit ??
    (state.state === 'ready'
      ? { asset: state.asset, referenced: state.referenced, definition: state.definition }
      : { asset: null, referenced: null, definition: state.definition });
  const { asset, referenced, definition } = opened;
  const revision = asset?.revision ?? null;
  const query = ownQuery(definition) ?? referenced;
  const sql = query?.sql ?? '';
  const reference = savedReference(definition);
  const parameters = query?.parameters ?? [];
  const { kind } = definition;
  const title = asset?.title ?? 'Untitled query';

  const recentId = asset?.summary.id;
  const recentTitle = asset?.title;
  useEffect(() => {
    if (recentId === undefined || recentTitle === undefined) return;
    session.open({ id: recentId, title: recentTitle, kind });
    recordRecent({
      key: `query:${tenant}:${recentId}`,
      href: `/t/${encodeURIComponent(tenant)}/query?asset=${encodeURIComponent(recentId)}`,
      label: recentTitle,
    });
  }, [kind, recentId, recentTitle, recordRecent, session, tenant]);

  const edited = edit !== null;
  const pinnedReference = reference !== null;
  const { from, to } = bounds;
  useEffect(() => {
    session.show({ target, title, kind, bounds: { ...(from && { from }), ...(to && { to }) }, pinnedReference });
    // `key` stands for `target`, which is a new object on every render.
  }, [edited, from, key, kind, pinnedReference, session, title, to]);

  function change(next: WorkbenchDefinition) {
    updateDraft({ edit: { asset, referenced, definition: next } });
  }

  function insert(columns: readonly string[]) {
    if (reference || columns.length === 0) return;
    let next = { sql, cursor: session.cursors.get(key) ?? sql.length };
    columns.forEach((column, index) => {
      if (index > 0) {
        next = { sql: `${next.sql.slice(0, next.cursor)}, ${next.sql.slice(next.cursor)}`, cursor: next.cursor + 2 };
      }
      next = insertColumn(next.sql, next.cursor, column);
    });
    session.cursors.set(key, next.cursor);
    change(withQuery(definition, { ...query, sql: next.sql }));
  }

  useEffect(() => {
    // Read now, not from render: a repeated effect must not insert the same columns twice.
    const { inserts } = session.draft(key);
    if (inserts.length === 0) return;
    updateDraft({ inserts: [] });
    if (reference) onNotice('This chart draws a pinned query. Detach it to insert columns.');
    else insert(inserts);
  }, [draft.inserts]);

  function setVariable(name: string, value: QueryParam | undefined) {
    const next: Record<string, QueryParam> = { ...variables };
    if (value === undefined) delete next[name];
    else next[name] = value;
    updateDraft({ variables: next });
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

  /** How a chart is drawn does not change its rows, so only the statement and selections count. */
  const basisOf = (next: WorkbenchDefinition, over: UtcRange) =>
    JSON.stringify([ownQuery(next) ?? referenced, requestFor(next, over).selections]);

  function start(next: WorkbenchDefinition, over: UtcRange | null) {
    if (!over || !(ownQuery(next) ?? referenced)?.sql.trim()) return;
    lastRunId += 1;
    setRun({
      id: lastRunId,
      revision,
      request: requestFor(next, over),
      basis: basisOf(next, over),
      startedAt: Date.now(),
    });
  }

  const shownRun = run && run.revision === revision ? run : null;
  // A run that finished before the reader left is shown again, never repeated.
  const kept = shownRun && finished?.value.run.id === shownRun.id ? finished.value : null;
  const runQuery = useQuery({
    ...analyticsRunQueryOptions(tenant, viewer, shownRun?.id ?? 0, shownRun?.request ?? { target: { definition } }),
    enabled: shownRun !== null && kept === null,
  });
  const execution = shownRun ? (kept?.execution ?? runQuery.data) : undefined;
  const running = shownRun !== null && kept === null && runQuery.isFetching;
  const { data: answer, dataUpdatedAt } = runQuery;
  useEffect(() => {
    if (!shownRun || kept || !answer) return;
    const value = { run: shownRun, execution: answer, elapsedMs: dataUpdatedAt - shownRun.startedAt };
    session.update({ finished: { key, value } });
  }, [answer, dataUpdatedAt, kept, key, session, shownRun]);
  const table = useMemo(
    () => (execution?.outcome.state === 'populated' ? extractPlotTable(execution.outcome.result) : null),
    [execution],
  );

  let shareReason: string | null = null;
  if (!range) shareReason = 'Choose a valid range before sharing.';
  else if (asset && edit) shareReason = 'Save your changes before sharing.';
  else if (!asset && parameters.length > 0) {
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
    updateDraft({ edit: null });
    void client.resetQueries({ queryKey: queryKeys.analyticsAsset(tenant, viewer, id, null), exact: true });
    if (pinned) void onOpen(id, null);
  }

  const drawn: ChartSketch =
    definition.kind === 'chart'
      ? { visualization: definition.spec.visualization, unit: definition.spec.unit ?? null }
      : (sketch ?? { visualization: suggestVisualization(table?.columns ?? []), unit: null });
  /** The open query as the chart it is drawn as: pinned to the saved revision, or carrying its edited SQL. */
  const chart: ChartDefinition =
    definition.kind === 'chart'
      ? definition.spec
      : {
          query:
            asset && !edit
              ? { saved: { id: asset.summary.id, revision: asset.revision } }
              : { inline: definition.spec },
          ...drawn,
        };

  const readOnly = asset !== null && !asset.summary.access.edit;
  const rangeControls = (
    <>
      <InvestigationBar
        variant="toolbar"
        tenantKey={tenant}
        range={range ?? fallbackRange}
        onRangeChange={onRangeChange}
        timeZone={timeZone}
        onTimeZoneChange={(next) => {
          setTimeZone(next);
          writeTimeZoneMode(next);
        }}
      />
      <SelectMenu
        ariaLabel="Rows shown"
        value={String(shownRows)}
        options={ROW_LIMITS}
        onChange={(rows) => session.update({ shownRows: Number(rows) })}
        triggerClassName="px-2.5 text-[13px]"
      />
    </>
  );
  const tools = (
    <>
      {asset && (
        <IconButton label="New draft" onClick={onNewDraft}>
          <FilePlus2 size={15} aria-hidden="true" />
        </IconButton>
      )}
      {edit && (
        <IconButton label="Revert" title="Discard unsaved edits" onClick={() => updateDraft({ edit: null })}>
          <Undo2 size={15} aria-hidden="true" />
        </IconButton>
      )}
      {asset && (
        <IconButton label="Save as copy" onClick={() => setSaving({ mode: 'copy', definition })}>
          <CopyPlus size={15} aria-hidden="true" />
        </IconButton>
      )}
      <IconButton
        label={asset ? 'Save revision' : 'Save'}
        title={readOnly ? 'You cannot edit this asset. Save a copy.' : undefined}
        disabled={readOnly}
        onClick={() => setSaving({ mode: asset ? 'update' : 'copy', definition })}
      >
        <Save size={15} aria-hidden="true" />
      </IconButton>
      <InvestigationLinks
        tenantKey={tenant}
        range={range ?? fallbackRange}
        timeZone={timeZone}
        shareTarget={shareTarget}
        shareDisabledReason={shareReason}
        placement="topbar"
      />
    </>
  );

  return (
    <div className={PAGE}>
      <h1 className="sr-only">SQL Workbench</h1>
      <TopBarActions>
        <div className="flex items-center gap-2 max-[1100px]:hidden">
          <div className="flex items-center gap-0.5">{tools}</div>
          {rangeControls}
        </div>
        <RunButton
          running={running}
          disabled={running || !range || !sql.trim()}
          onClick={() => start(definition, range)}
        />
      </TopBarActions>
      <SidebarExtra>
        <WorkbenchSidebar
          suggested={tablesIn(sql)[0] ?? null}
          tablesSearch={{ ...targetSearch(target), ...bounds, tab: 'tables' }}
          onInsert={reference ? null : (column) => insert([column])}
        />
      </SidebarExtra>

      {/* The top bar has no room for these beside the breadcrumb on a narrow window. */}
      <div className="hidden shrink-0 flex-wrap items-center gap-2 border-b border-[var(--border)] px-3 py-2 max-[1100px]:flex">
        {rangeControls}
        <div className="ml-auto flex items-center gap-0.5">{tools}</div>
      </div>

      <div className="flex min-h-10 shrink-0 flex-wrap items-center gap-x-2 gap-y-1 border-b border-[var(--border)] bg-[var(--surface-2)] py-1 pr-3 pl-4 text-[13px] max-[740px]:pr-1.5 max-[740px]:pl-3">
        <span className="inline-flex text-[var(--muted)]">
          <KindIcon kind={kind} size={15} />
        </span>
        <h2 title={title} className="m-0 min-w-0 truncate text-[13px] font-semibold text-[var(--text)]">
          {title}
        </h2>
        {asset && (
          <span title={`Revision ${asset.revision}`} className="font-mono text-[12px] text-[var(--muted)]">
            r{asset.revision}
          </span>
        )}
        {edit && <Badge tone="declare">Edited</Badge>}
        {reference && (
          <>
            <span className="text-[12px] text-[var(--muted)]">Pinned query ref · rev {reference.revision}</span>
            <Button
              type="button"
              size="xs"
              variant="ghost"
              onClick={() => {
                if (referenced) change(withQuery(definition, referenced));
              }}
              className="text-[12px] text-[var(--declare)]"
            >
              Detach to inline
            </Button>
          </>
        )}
        {notice && (
          <span role="status" className="min-w-0 text-[12px] text-[var(--muted)]">
            {notice}
          </span>
        )}
        <span className="ml-auto flex items-center gap-1">
          <CopyButton text={sql} label="Copy SQL" className={cn(CONTROL, 'h-7 border-transparent bg-transparent px-2 text-[12px]')} />
          <IconButton
            label={expanded === 'editor' ? 'Show the results' : 'Expand editor'}
            onClick={() => setExpanded(expanded === 'editor' ? null : 'editor')}
          >
            {expanded === 'editor' ? <Minimize2 size={14} aria-hidden="true" /> : <Maximize2 size={14} aria-hidden="true" />}
          </IconButton>
        </span>
      </div>
      {rangeProblem && (
        <div className="shrink-0 px-4 py-2">
          <ProblemNotice problem={rangeProblem} />
        </div>
      )}
      {parameters.length > 0 && (
        <ParameterList
          parameters={parameters}
          variables={variables}
          onVariable={setVariable}
          service={service}
          onService={(value) => updateDraft({ service: value })}
          environment={environment}
          onEnvironment={(value) => updateDraft({ environment: value })}
        />
      )}

      <Split
        expanded={expanded}
        editor={(onContentHeight) => (
          <SqlEditor
            mode="sql"
            ariaLabel="SQL editor"
            className="absolute inset-0 rounded-none border-0"
            value={sql}
            readOnly={pinnedReference}
            cursor={session.cursors.get(key)}
            onCursorChange={(offset) => session.cursors.set(key, offset)}
            onContentHeight={onContentHeight}
            onChange={(next) => {
              // The editor also reports values it was given, which are not edits.
              if (reference || next === sql) return;
              change(withQuery(definition, { ...query, sql: next }));
            }}
            onSubmit={(next) =>
              start(reference || next === sql ? definition : withQuery(definition, { ...query, sql: next }), range)
            }
          />
        )}
        results={
          <ResultsPane
            run={
              shownRun && {
                id: shownRun.id,
                running,
                error: runQuery.error,
                execution,
                elapsedMs: kept?.elapsedMs,
                stale: range !== null && shownRun.basis !== basisOf(definition, range),
              }
            }
            table={table}
            title={title}
            source={
              asset
                ? `${title} · r${asset.revision}${shownRun && 'definition' in shownRun.request.target ? ' with unsaved edits' : ''}`
                : 'Unsaved draft'
            }
            shownRows={shownRows}
            timeZone={timeZone}
            chart={chart}
            isChart={kind === 'chart'}
            onChart={(next) => {
              if (definition.kind === 'chart') change({ kind: 'chart', spec: { ...definition.spec, ...next } });
              else updateDraft({ sketch: next });
            }}
            onSaveChart={
              definition.kind === 'chart'
                ? undefined
                : () => setSaving({ mode: 'copy', definition: { kind: 'chart', spec: chart } })
            }
            onBrush={(brushedFrom, brushedTo) => {
              const brushed = { from: brushedFrom, to: brushedTo };
              onRangeChange(brushed);
              start(definition, brushed);
            }}
            expanded={expanded === 'results'}
            onExpand={() => setExpanded(expanded === 'results' ? null : 'results')}
          />
        }
      />

      {saving && (
        <SaveDialog
          mode={saving.mode}
          asset={asset}
          definition={saving.definition}
          onClose={() => setSaving(null)}
          onStored={() => {
            // Runs even after the reader left, so what was saved is no longer shown as unsaved on return.
            if (session.draft(key).edit?.definition === saving.definition) updateDraft({ edit: null });
          }}
          onSaved={(saved) => void finishSave(saved, saving.mode)}
          onReload={reloadLatest}
        />
      )}
    </div>
  );
}

/** The editor over the results. The editor fits its text until the reader moves the divider. */
function Split({
  expanded,
  editor,
  results,
}: {
  readonly expanded: 'editor' | 'results' | null;
  readonly editor: (onContentHeight: (height: number) => void) => ReactNode;
  readonly results: ReactNode;
}) {
  const work = useRef<HTMLDivElement>(null);
  const pane = useRef<HTMLDivElement>(null);
  const [contentHeight, setContentHeight] = useState(0);
  /** Percent the results take; null while the editor fits its text. */
  const [share, setShare] = useState<number | null>(null);
  const [fitted, setFitted] = useState(50);

  return (
    <div ref={work} className="flex min-h-0 min-w-0 flex-1 flex-col">
      <div
        ref={pane}
        style={{ '--editor': share === null ? `${contentHeight}px` : `${100 - share}%` } as CSSProperties}
        className={cn(
          'relative min-h-[105px] min-w-0',
          expanded === 'results' && 'hidden',
          expanded === 'editor' ? 'flex-1' : 'h-[var(--editor)] shrink-0',
          expanded === null && share === null && 'max-h-[65%]',
        )}
      >
        {editor(setContentHeight)}
      </div>
      <div
        className={cn('relative shrink-0', expanded !== null && 'hidden')}
        title="Drag to resize, double-click to fit the query"
        onDoubleClick={() => setShare(null)}
        // The arrow keys move the divider from where the fitted editor left it.
        onFocus={() => {
          if (pane.current && work.current) {
            setFitted(100 - (100 * pane.current.offsetHeight) / work.current.offsetHeight);
          }
        }}
      >
        <DockSplitter
          dock="bottom"
          label="Resize the editor and results"
          work={work}
          share={share ?? fitted}
          min={20}
          max={85}
          onResize={setShare}
        />
        <span
          aria-hidden="true"
          className="pointer-events-none absolute top-1/2 left-1/2 z-[3] h-1 w-10 -translate-x-1/2 -translate-y-1/2 rounded-full bg-[var(--muted)]/40"
        />
      </div>
      <div className={cn('flex min-h-0 min-w-0 flex-1 flex-col', expanded === 'editor' && 'hidden')}>{results}</div>
    </div>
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
  readonly variables: Draft['variables'];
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
    <ol
      aria-label="Query parameters"
      className="m-0 flex max-h-[132px] shrink-0 list-none flex-wrap items-center gap-x-4 gap-y-2 overflow-y-auto border-b border-[var(--border)] px-4 py-2 text-[12px] max-[740px]:px-3"
    >
      {parameters.map((parameter, index) => (
        <li key={index} className="inline-flex items-center gap-1.5 text-[var(--muted)]">
          <span className="font-mono">${index + 1}</span>
          {control(parameter, index)}
        </li>
      ))}
    </ol>
  );
}

function SaveDialog({
  mode,
  asset,
  definition,
  onClose,
  onStored,
  onSaved,
  onReload,
}: {
  readonly mode: 'update' | 'copy';
  readonly asset: AnalyticsAsset | null;
  readonly definition: WorkbenchDefinition;
  readonly onClose: () => void;
  /** The server has it, whether or not this dialog is still open. */
  readonly onStored: () => void;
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
      onStored();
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
