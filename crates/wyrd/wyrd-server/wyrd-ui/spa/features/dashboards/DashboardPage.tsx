/**
 * Saved dashboard view and panel editor (`/t/$tenantKey/dashboards/$dashboardId`).
 *
 * Results are keyed by what decides them: the saved panels' charts, variables,
 * and selections. Saving a layout therefore shows the new revision over the same
 * run, whether that run is loaded, pending or failed. Layout and titles always
 * come from the panels on screen, matched to results by panel id. An unsaved
 * chart shows only its own preview, never the answer to the chart it replaced.
 * Only a click on Preview runs one: a new range or a refresh runs the saved
 * dashboard once and drops the previews.
 */
import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useNavigate, useParams, useSearch } from '@tanstack/react-router';
import { useMutation, useQueries, useQuery, useQueryClient } from '@tanstack/react-query';
import { Ellipsis, Plus, RefreshCw, SlidersHorizontal } from 'lucide-react';
import { InvestigationBar, InvestigationLinks, ResetZoomButton, VariableControl } from '@spa/components/InvestigationBar';
import {
  Button,
  CopyButton,
  Dropdown,
  EmptyState,
  MENU_ROW,
  Notice,
  PageHeader,
  ProblemNotice,
  cn,
} from '@spa/components/ui/core';
import type {
  AnalyticsAsset,
  DashboardDefinition,
  DashboardPanel,
  DashboardShortLinkState,
  ExecutionSelections,
  QueryParam,
  RangeSpec,
} from '@spa/generated/contracts';
import { postCreateAnalyticsAsset, putUpdateAnalyticsAsset } from '@spa/lib/http';
import { NARROW, place } from '@spa/lib/layout';
import { useLayoutEdit } from '@spa/lib/layout-edit';
import { SpaHttpError, isWithdrawn, localFailureDisplay, shownProblem } from '@spa/lib/problems';
import {
  analyticsAssetQueryOptions,
  dashboardDefinitionExecutionQueryOptions,
  dashboardExecQueryOptions,
  evictAnalyticsAsset,
  publishSavedAsset,
  queryKeys,
  type DashboardRunIdentity,
} from '@spa/lib/queries';
import {
  presetRange,
  readTimeZoneMode,
  validateUtcRange,
  writeTimeZoneMode,
  type UtcRange,
} from '@spa/lib/time';
import {
  TopBarActions,
  TopBarTitle,
  useForgetRecent,
  useRecordRecent,
  useTenantSession,
} from '@spa/routes/tenant/TenantLayout';
import { AddPanel } from './AddPanel';
import { ChartEditor, PanelInspector, editableQuery } from './PanelEditor';
import { PanelGrid, type PanelRun } from './PanelGrid';
import {
  MAX_PANELS,
  addPanel,
  previewRequest,
  readKey,
  removePanel,
  settled,
  updatePanel,
  type Panels,
} from './panels';

const FALLBACK_RANGE_MS = 6 * 60 * 60_000;
const UNIT_MS: Readonly<Record<string, number>> = { m: 60_000, h: 60 * 60_000, d: 24 * 60 * 60_000 };

/** A dashboard's own range as absolute bounds at `nowMs`. */
function resolveRange(spec: RangeSpec, nowMs: number): UtcRange {
  if ('from' in spec) return { from: spec.from, to: spec.to };
  const match = /^(\d+)([mhd])$/.exec(spec.last);
  return presetRange(match ? Number(match[1]) * UNIT_MS[match[2]] : FALLBACK_RANGE_MS, nowMs);
}

interface DashboardRouteSearch {
  readonly from?: string;
  readonly to?: string;
  readonly revision?: string | number;
}

export default function DashboardPage({
  shortLinkOverride,
}: {
  readonly shortLinkOverride?: DashboardShortLinkState;
} = {}) {
  const session = useTenantSession();
  const navigate = useNavigate();
  const params = useParams({ strict: false }) as { dashboardId?: string };
  const search = useSearch({ strict: false }) as DashboardRouteSearch;
  // A shared view keeps its opaque URL, so a revision saved or reloaded from it is remembered here.
  // `undefined` means untouched (use the shared pin); `null` means explicit latest.
  const [savedFromShare, setSavedFromShare] = useState<number | null | undefined>(undefined);

  const dashboardId = shortLinkOverride?.dashboard_id ?? params.dashboardId ?? '';
  const routeRevision = search.revision === undefined ? null : Number(search.revision);
  const revision = shortLinkOverride
    ? savedFromShare !== undefined
      ? savedFromShare
      : shortLinkOverride.revision
    : routeRevision;

  return (
    <DashboardView
      key={JSON.stringify([session.tenant, session.principal_id, dashboardId])}
      dashboardId={dashboardId}
      revision={revision}
      from={(shortLinkOverride ? shortLinkOverride.from : search.from) ?? undefined}
      to={(shortLinkOverride ? shortLinkOverride.to : search.to) ?? undefined}
      onMoveTo={(next) => {
        if (shortLinkOverride) {
          setSavedFromShare(next);
          return;
        }
        void navigate({
          to: `/t/${encodeURIComponent(session.tenant)}/dashboards/${encodeURIComponent(dashboardId)}` as never,
          search: {
            ...(search.from === undefined ? {} : { from: search.from }),
            ...(search.to === undefined ? {} : { to: search.to }),
            ...(next === null ? {} : { revision: next }),
          } as never,
        });
      }}
      onRangeNavigate={
        shortLinkOverride
          ? undefined
          : (nextRange) => {
              void navigate({
                to: `/t/${encodeURIComponent(session.tenant)}/dashboards/${encodeURIComponent(dashboardId)}` as never,
                search: {
                  ...(nextRange ? { from: nextRange.from, to: nextRange.to } : {}),
                  ...(revision === null ? {} : { revision }),
                } as never,
                replace: true,
              });
            }
      }
    />
  );
}

/** Unsaved panels, with the revision they were changed from and the route that showed it. */
interface PanelEdits {
  readonly asset: AnalyticsAsset;
  readonly routeRevision: number | null;
  readonly panels: Panels;
}

/** Why the server withdrew this dashboard, and the route revision it was refused at. */
interface Refusal {
  readonly revision: number | null;
  readonly error: Error;
}

const NO_PANELS: Panels = [];
/** Padding on both sides of the grid at the widths where it can be edited. */
const CANVAS_PADDING = 32;

/** The range chosen over the linked one: a picked base, then each brush into it. */
interface RangeChoice {
  readonly linked: string;
  readonly base: UtcRange | null;
  readonly brushes: readonly UtcRange[];
}

function DashboardView({
  dashboardId,
  revision,
  from,
  to,
  onMoveTo,
  onRangeNavigate,
}: {
  readonly dashboardId: string;
  /** The pinned revision, or null for the latest. */
  readonly revision: number | null;
  readonly from: string | undefined;
  readonly to: string | undefined;
  /** Show another revision of this dashboard, or its latest. */
  readonly onMoveTo: (revision: number | null) => void;
  /** Sync an interactive range change into route search params (omitted on opaque short links). */
  readonly onRangeNavigate?: (range: UtcRange | null) => void;
}) {
  const session = useTenantSession();
  const recordRecent = useRecordRecent();
  const forgetRecent = useForgetRecent();
  const navigate = useNavigate();
  const client = useQueryClient();
  const [tenant, viewer] = [session.tenant, session.principal_id];

  const [openedAt] = useState(() => Date.now());
  const [timeZone, setTimeZone] = useState(() => readTimeZoneMode());
  const [variables, setVariables] = useState<Readonly<Record<string, QueryParam>>>({});
  const [editing, setEditing] = useState(false);
  const [edits, setEdits] = useState<PanelEdits | null>(null);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  /** Whether the selected panel's chart editor covers the grid. */
  const [charting, setCharting] = useState(false);
  const [adding, setAdding] = useState(false);
  /** The request each panel was last previewed with, by panel id. */
  const [previewed, setPreviewed] = useState<Readonly<Record<string, string>>>({});
  const [savedRevision, setSavedRevision] = useState<number | null>(null);
  const [refusal, setRefusal] = useState<Refusal | null>(null);
  const refused = refusal?.revision === revision ? refusal : null;
  const [canvas, setCanvas] = useState({ gridWidth: 1024, narrow: false });
  const canvasRef = useRef<HTMLDivElement | null>(null);
  const activeScopeRef = useRef({ dashboardId, revision });
  activeScopeRef.current = { dashboardId, revision };

  const linked = JSON.stringify([from ?? null, to ?? null]);
  const ownLinkedRef = useRef<string | null>(null);
  const [choice, setChoice] = useState<RangeChoice>({ linked, base: null, brushes: [] });
  const chosen =
    choice.linked === linked || ownLinkedRef.current === linked
      ? choice
      : { linked, base: null, brushes: [] };

  function commitRangeChoice(nextChoice: RangeChoice, syncedRange: UtcRange | null) {
    const nextLinked = syncedRange ? JSON.stringify([syncedRange.from, syncedRange.to]) : nextChoice.linked;
    if (onRangeNavigate) {
      ownLinkedRef.current = nextLinked;
      setChoice({ ...nextChoice, linked: nextLinked });
      onRangeNavigate(syncedRange);
    } else {
      setChoice(nextChoice);
    }
  }

  function leaveEditing() {
    setEdits(null);
    setEditing(false);
    setSelectedId(null);
    setCharting(false);
    setAdding(false);
    setPreviewed({});
  }

  const assetQuery = useQuery({
    ...analyticsAssetQueryOptions(tenant, viewer, dashboardId, revision),
    enabled: dashboardId !== '' && !refused,
  });
  const activeEdits = !refused && edits?.routeRevision === revision ? edits : null;
  const asset = refused ? undefined : (activeEdits?.asset ?? assetQuery.data);
  const definition: DashboardDefinition | null =
    asset?.definition.kind === 'dashboard' ? asset.definition.spec : null;

  const recentId = asset?.summary.id;
  const recentTitle = asset?.title;
  useEffect(() => {
    if (recentId === undefined || recentTitle === undefined) return;
    recordRecent({
      key: `dashboard:${tenant}:${recentId}`,
      href: `/t/${encodeURIComponent(tenant)}/dashboards/${encodeURIComponent(recentId)}`,
      label: recentTitle,
    });
  }, [recentId, recentTitle, recordRecent, tenant]);

  const linkedRange = validateUtcRange(from, to);
  const ownRange = definition ? resolveRange(definition.default_range, openedAt) : presetRange(FALLBACK_RANGE_MS, openedAt);
  const initialRange = from === undefined && to === undefined ? ownRange : linkedRange.ok ? linkedRange.range : null;
  const range = chosen.brushes.at(-1) ?? chosen.base ?? initialRange;

  // The server runs only what is saved, so unsaved panels never decide this request.
  const savedPanels = definition?.panels ?? NO_PANELS;
  const selections: ExecutionSelections = {
    ...(range ? { range: { from: range.from, to: range.to } } : {}),
    ...(Object.keys(variables).length > 0 ? { variables } : {}),
  };
  const run: DashboardRunIdentity = {
    dashboardId,
    panels: savedPanels,
    variables: definition?.variables,
    selections,
    variableText: {},
  };
  const execQuery = useQuery({
    ...dashboardExecQueryOptions(tenant, viewer, run, asset?.revision ?? 0),
    enabled: range !== null && savedPanels.length > 0,
  });

  const panels = activeEdits?.panels ?? savedPanels;
  const requestOf = (panel: DashboardPanel) =>
    previewRequest(definition ?? { default_range: { last: '6h' }, panels: [] }, panel, selections);
  const previewOptions = (panel: DashboardPanel) => ({
    ...dashboardDefinitionExecutionQueryOptions(tenant, viewer, requestOf(panel)),
    gcTime: 0,
  });
  // A preview stands only while its panel would still send the same request.
  const previews = panels.filter(
    (panel) => previewed[panel.id] !== undefined && previewed[panel.id] === JSON.stringify(requestOf(panel)),
  );
  // Disabled, so these only show what `previewPanel` fetched and never send a request themselves.
  const previewQueries = useQueries({
    queries: previews.map((panel) => ({ ...previewOptions(panel), enabled: false })),
  });

  /** A panel's own preview, else the dashboard's answer when the saved panel read the same thing. */
  function runOf(panel: DashboardPanel): PanelRun {
    const preview = previewQueries[previews.findIndex(({ id }) => id === panel.id)];
    if (preview?.error) return { state: 'refused', error: preview.error };
    const saved = savedPanels.find(({ id }) => id === panel.id);
    const query = preview ?? (saved && readKey(saved.chart) === readKey(panel.chart) ? execQuery : null);
    if (!query) return { state: 'unread' };
    if (!query.data) return { state: query.isFetching ? 'loading' : preview ? 'unread' : 'none' };
    const result = query.data.panels.find(({ id }) => id === panel.id);
    if (!result) return { state: 'malformed' };
    return {
      state: 'answered',
      outcome: result.outcome,
      chart: 'inline' in panel.chart ? panel.chart.inline : result.chart,
      range: query.data.range,
    };
  }

  function previewPanel(panel: DashboardPanel) {
    if (!definition || !range) return;
    setPreviewed((held) => ({ ...held, [panel.id]: JSON.stringify(requestOf(panel)) }));
    // `runOf` shows a failure from the query itself.
    client.fetchQuery({ ...previewOptions(panel), staleTime: 0 }).catch(() => undefined);
  }

  /** Change the unsaved panels, starting from the revision on screen. */
  function changePanels(edit: (panels: Panels) => Panels) {
    if (!asset || !definition) return;
    setEdits((previous) => {
      const held = previous?.routeRevision === revision ? previous : null;
      return { asset: held?.asset ?? asset, routeRevision: revision, panels: edit(held?.panels ?? definition.panels) };
    });
  }

  const placed = useMemo(() => place(panels.map((panel) => panel.layout)), [panels]);
  const { gridWidth, narrow } = canvas;

  // The canvas mounts only once the dashboard is loaded, so it is measured from its own ref. Whether it is
  // narrow ignores its scrollbar, which could otherwise turn editing off by appearing.
  const measureCanvas = useCallback((element: HTMLDivElement | null) => {
    canvasRef.current = element;
    if (!element || typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver((entries) => {
      const width = entries[0]?.contentRect.width;
      if (width) setCanvas({ gridWidth: width, narrow: element.offsetWidth - CANVAS_PADDING < NARROW });
    });
    observer.observe(element);
    return () => observer.disconnect();
  }, []);

  const layoutEdit = useLayoutEdit(
    (id) => {
      const spot = placed[panels.findIndex((panel) => panel.id === id)];
      return spot ? { x: spot.x, y: spot.y, w: spot.w, h: spot.h } : { x: 0, y: 0, w: 6, h: 4 };
    },
    gridWidth,
    (id, layout) => changePanels((held) => updatePanel(held, id, { layout })),
  );

  const save = useMutation({
    mutationFn: async (input: { asset: AnalyticsAsset; spec: DashboardDefinition }): Promise<AnalyticsAsset> => {
      const updated = await putUpdateAnalyticsAsset(tenant, dashboardId, {
        title: input.asset.title,
        description: input.asset.description ?? null,
        base_revision: input.asset.revision,
        definition: { kind: 'dashboard', spec: input.spec },
      });
      publishSavedAsset(client, tenant, viewer, updated);
      return updated;
    },
    retry: false,
  });
  const conflict = save.error instanceof SpaHttpError && save.error.status === 409;

  // Held until Retry: evicting what was refused also clears the error that says so.
  const withdrawal = [assetQuery.error, execQuery.error, save.error].find(isWithdrawn);
  if (withdrawal && !refused) setRefusal({ revision, error: withdrawal });
  const resetSave = save.reset;
  useEffect(() => {
    if (!refused) return;
    forgetRecent(`dashboard:${tenant}:${dashboardId}`);
    evictAnalyticsAsset(client, tenant, viewer, dashboardId);
    // Unsaved edits hold the whole dashboard, which a retry would otherwise show again.
    leaveEditing();
    resetSave();
  }, [client, dashboardId, forgetRecent, refused, resetSave, tenant, viewer]);

  const copy = useMutation({
    mutationFn: async (input: { asset: AnalyticsAsset; spec: DashboardDefinition }): Promise<AnalyticsAsset> => {
      const created = await postCreateAnalyticsAsset(tenant, {
        title: `${input.asset.title.slice(0, 190)} (copy)`,
        description: input.asset.description ?? null,
        definition: { kind: 'dashboard', spec: input.spec },
      });
      publishSavedAsset(client, tenant, viewer, created);
      return created;
    },
    retry: false,
  });
  const saving = save.isPending || copy.isPending;

  /** Run `onSaved` only if this exact dashboard revision is still shown when the save finishes. */
  function whileShown(onSaved: (saved: AnalyticsAsset) => void) {
    const initiated = { dashboardId, revision };
    return (saved: AnalyticsAsset) => {
      const shown = activeScopeRef.current;
      if (shown.dashboardId === initiated.dashboardId && shown.revision === initiated.revision) onSaved(saved);
    };
  }

  function saveDashboard() {
    if (!asset || !definition || saving) return;
    copy.reset();
    save.mutate(
      { asset, spec: { ...definition, panels: settled(panels) } },
      {
        onSuccess: whileShown((updated) => {
          leaveEditing();
          setSavedRevision(updated.revision);
          if (revision !== null) onMoveTo(updated.revision);
        }),
      },
    );
  }

  function saveCopy() {
    if (!asset || !definition || saving) return;
    copy.mutate(
      { asset, spec: { ...definition, panels: settled(panels) } },
      {
        onSuccess: whileShown(({ summary }) => {
          discardEdits();
          void navigate({ to: `/t/${encodeURIComponent(tenant)}/dashboards/${encodeURIComponent(summary.id)}` as never });
        }),
      },
    );
  }

  function discardEdits() {
    save.reset();
    copy.reset();
    leaveEditing();
  }

  function reloadLatest() {
    discardEdits();
    void client.resetQueries({
      queryKey: queryKeys.analyticsAsset(tenant, viewer, dashboardId, null),
      exact: true,
    });
    if (revision !== null) onMoveTo(null);
  }

  function setVariable(name: string, value: QueryParam | undefined) {
    setVariables((previous) => {
      const next: Record<string, QueryParam> = { ...previous };
      if (value === undefined) delete next[name];
      else next[name] = value;
      return next;
    });
  }

  if (refused || (assetQuery.isError && !asset) || (asset && !definition)) {
    const failure = refused?.error ?? assetQuery.error;
    return (
      <>
        <PageHeader title="Dashboard unavailable" eyebrow={`dashboard · ${dashboardId}`} />
        <div className="grid justify-items-start gap-3 p-6">
          <ProblemNotice problem={failure ? shownProblem(failure) : localFailureDisplay('malformed')} />
          <Button type="button" size="xs" onClick={() => (refused ? setRefusal(null) : void assetQuery.refetch())}>
            Retry
          </Button>
        </div>
      </>
    );
  }

  if (!asset || !definition) {
    return (
      <main className="grid min-h-[240px] place-items-center p-6">
        <p role="status" aria-busy="true" className="m-0 text-[13px] text-[var(--muted)]">
          Loading dashboard…
        </p>
      </main>
    );
  }

  let shareReason: string | null = null;
  if (!range) shareReason = 'Choose a valid range before sharing.';
  else if (Object.keys(variables).length > 0) shareReason = 'A link cannot carry selected variables.';

  // Panels hold still while a save is in flight, so no change can miss it.
  const editable = editing && !narrow && !saving;
  const selectedIndex = editable ? panels.findIndex(({ id }) => id === selectedId) : -1;
  const selected = selectedIndex < 0 ? undefined : panels[selectedIndex];
  const selectedQuery = selected ? editableQuery(selected) : null;

  function brush(brushedFrom: string, brushedTo: string) {
    const nextRange: UtcRange = { from: brushedFrom, to: brushedTo };
    commitRangeChoice(
      { linked, base: chosen.base ?? initialRange, brushes: [...chosen.brushes, nextRange] },
      nextRange,
    );
  }

  function resetZoom() {
    const nextBrushes = chosen.brushes.slice(0, -1);
    commitRangeChoice({ ...chosen, brushes: nextBrushes }, nextBrushes.at(-1) ?? chosen.base ?? initialRange);
  }

  function refresh() {
    setPreviewed({});
    void execQuery.refetch();
  }

  function startAdding() {
    setEditing(true);
    setAdding(true);
  }

  const editorProps = selected && {
    panel: selected,
    bounds: placed[selectedIndex],
    run: runOf(selected),
    timeZone,
    onChange: (change: Partial<Omit<DashboardPanel, 'id'>>) =>
      changePanels((held) => updatePanel(held, selected.id, change)),
    onPreview: () => previewPanel(selected),
    onRemove: () => {
      setCharting(false);
      setSelectedId(null);
      changePanels((held) => removePanel(held, selected.id));
    },
  };

  return (
    <div className="flex h-full min-h-0 flex-col">
      <TopBarTitle title={asset.title} version={`r${asset.revision}`} />
      <TopBarActions>
        {editing || activeEdits ? (
          <>
            <span role="status" className="text-[13px] font-normal whitespace-nowrap text-[var(--muted)] max-[900px]:sr-only">
              {activeEdits ? 'Unsaved changes' : 'Editing'}
            </span>
            {editable && (
              <Button
                type="button"
                disabled={panels.length >= MAX_PANELS}
                title={panels.length >= MAX_PANELS ? `A dashboard holds at most ${MAX_PANELS} panels` : undefined}
                onClick={startAdding}
              >
                <Plus size={15} aria-hidden="true" />
                Add panel
              </Button>
            )}
            <Button type="button" disabled={saving} onClick={discardEdits}>
              Discard
            </Button>
            <Button type="button" variant="primary" disabled={!activeEdits || saving} onClick={saveDashboard}>
              {save.isPending ? 'Saving…' : 'Save'}
            </Button>
          </>
        ) : (
          <>
            <InvestigationLinks
              tenantKey={tenant}
              range={range ?? ownRange}
              timeZone={timeZone}
              shareTarget={() =>
                shareReason || !range
                  ? null
                  : {
                      route_kind: 'dashboard',
                      dashboard_id: dashboardId,
                      revision: asset.revision,
                      from: range.from,
                      to: range.to,
                    }
              }
              shareDisabledReason={shareReason}
              shareTrigger={(share) => (
                <Dropdown
                  align="end"
                  panelLabel="Dashboard actions"
                  triggerLabel="More actions"
                  triggerClassName="w-8 px-0"
                  trigger={<Ellipsis size={16} aria-hidden="true" />}
                >
                  {(close) => (
                    <>
                      <button
                        type="button"
                        disabled={shareReason !== null}
                        aria-describedby={shareReason ? 'share-reason' : undefined}
                        onClick={() => {
                          close();
                          share();
                        }}
                        className={MENU_ROW}
                      >
                        Share link…
                      </button>
                      {shareReason && (
                        <p id="share-reason" className="m-0 max-w-[240px] px-2.5 pb-1 text-[12px] text-[var(--muted)]">
                          {shareReason}
                        </p>
                      )}
                      <CopyButton text={() => window.location.href} label="Copy link" className={MENU_ROW} />
                      <button
                        type="button"
                        onClick={() => {
                          close();
                          reloadLatest();
                        }}
                        className={MENU_ROW}
                      >
                        Reload latest
                      </button>
                    </>
                  )}
                </Dropdown>
              )}
            />
            {!narrow && asset.summary.access.edit && (
              <Button
                type="button"
                variant="primary"
                onClick={() => {
                  setSavedRevision(null);
                  setEditing(true);
                }}
              >
                <SlidersHorizontal size={14} aria-hidden="true" />
                Edit
              </Button>
            )}
          </>
        )}
      </TopBarActions>

      <div className="flex shrink-0 flex-wrap items-center gap-x-3 gap-y-2 border-b border-[var(--border)] px-4 py-2.5 max-[740px]:px-2.5">
        {(definition.variables?.length ?? 0) > 0 && (
          <div role="group" aria-label="Dashboard variables" className="flex min-w-0 flex-wrap gap-3">
            {definition.variables?.map((variable) => (
              <VariableControl
                key={variable.name}
                name={variable.name}
                valueType={variable.value_type}
                defaultValue={variable.default}
                value={Object.hasOwn(variables, variable.name) ? variables[variable.name] : undefined}
                onCommit={(value) => setVariable(variable.name, value)}
              />
            ))}
          </div>
        )}
        {asset.description && (
          <p title={asset.description} className="m-0 min-w-0 max-w-[520px] truncate text-[13px] text-[var(--muted)]">
            {asset.description}
          </p>
        )}
        <div className="ml-auto flex flex-wrap items-center justify-end gap-2">
          <ResetZoomButton investigation={{ canResetZoom: chosen.brushes.length > 0, resetZoom }} />
          <InvestigationBar
            variant="toolbar"
            tenantKey={tenant}
            range={range ?? ownRange}
            onRangeChange={(next) => commitRangeChoice({ linked, base: next, brushes: [] }, next)}
            timeZone={timeZone}
            onTimeZoneChange={(next) => {
              setTimeZone(next);
              writeTimeZoneMode(next);
            }}
          />
          <Button
            type="button"
            aria-label="Refresh"
            title="Run every saved panel again over this range"
            disabled={!range || savedPanels.length === 0 || execQuery.isFetching}
            onClick={refresh}
            className="w-8 px-0"
          >
            <RefreshCw size={14} aria-hidden="true" className={cn(execQuery.isFetching && 'motion-safe:animate-spin')} />
          </Button>
        </div>
      </div>

      <div className="grid max-h-[50%] shrink-0 grid-cols-[minmax(0,1fr)] gap-2 overflow-y-auto border-b border-[var(--border)] px-4 py-2.5 empty:hidden max-[740px]:px-2.5">
        {!range && !linkedRange.ok && <ProblemNotice problem={linkedRange.problem} />}
        {savedRevision === asset.revision && <Notice tone="ok" title={`Saved revision ${savedRevision}`} className="py-2" />}
        {save.isError && (
          <div className="grid justify-items-start gap-2">
            <ProblemNotice problem={shownProblem(save.error)} />
            {conflict && (
              <div className="flex flex-wrap items-center gap-2">
                <Button type="button" size="xs" disabled={saving} onClick={reloadLatest}>
                  Reload latest and discard changes
                </Button>
                <Button type="button" size="xs" disabled={saving} onClick={saveCopy}>
                  {copy.isPending ? 'Saving copy…' : 'Save as copy'}
                </Button>
                <span className="text-[13px] text-[var(--muted)]">Your changes are still here.</span>
              </div>
            )}
            {copy.isError && <ProblemNotice problem={shownProblem(copy.error)} />}
          </div>
        )}
        {execQuery.isError && (
          <div className="grid justify-items-start gap-2">
            <ProblemNotice problem={shownProblem(execQuery.error)} />
            <Button type="button" size="xs" disabled={execQuery.isFetching} onClick={() => void execQuery.refetch()}>
              Retry
            </Button>
          </div>
        )}
      </div>

      <div className="@container flex min-h-0 flex-1 flex-col">
        {charting && editorProps && selectedQuery ? (
          <ChartEditor key={editorProps.panel.id} {...editorProps} query={selectedQuery} onDone={() => setCharting(false)} />
        ) : (
          <div className="flex min-h-0 flex-1 flex-col @min-[1086px]:flex-row">
            <div
              ref={measureCanvas}
              className="min-h-0 min-w-0 flex-1 overflow-y-auto bg-[var(--nav-surface)] p-4 max-[740px]:p-2.5"
            >
              {panels.length === 0 ? (
                <EmptyState
                  title="Empty dashboard"
                  description="This dashboard has no panels yet."
                  action={
                    !narrow &&
                    !saving &&
                    asset.summary.access.edit && (
                      <Button type="button" onClick={startAdding}>
                        <Plus size={14} aria-hidden="true" />
                        Add a panel
                      </Button>
                    )
                  }
                />
              ) : (
                <PanelGrid
                  panels={panels}
                  placed={placed}
                  narrow={narrow}
                  editable={editable}
                  selectedId={selectedId}
                  layoutEdit={layoutEdit}
                  runOf={runOf}
                  timeZone={timeZone}
                  onBrush={brush}
                  onSelect={setSelectedId}
                  onPreview={previewPanel}
                />
              )}
            </div>
            {editorProps && (
              <PanelInspector
                key={editorProps.panel.id}
                {...editorProps}
                onExpand={() => setCharting(true)}
                onDone={() => {
                  setSelectedId(null);
                  canvasRef.current?.querySelector<HTMLElement>(`[data-panel-id="${editorProps.panel.id}"]`)?.focus();
                }}
              />
            )}
          </div>
        )}
      </div>

      {adding && editable && (
        <AddPanel
          onClose={() => setAdding(false)}
          onAdd={(title, chart) => {
            const added = addPanel(panels, title, chart);
            changePanels(() => added);
            setSelectedId(added.at(-1)?.id ?? null);
            setCharting(false);
            setAdding(false);
          }}
        />
      )}
    </div>
  );
}
