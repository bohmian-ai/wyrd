/**
 * Saved dashboard view and layout editor (`/t/$tenantKey/dashboards/$dashboardId`).
 *
 * Results are keyed by what decides them: panel charts, variables, and
 * selections. Saving a layout therefore shows the new revision over the same
 * run, whether that run is loaded, pending or failed. Layout and titles always
 * come from the displayed revision, matched to results by panel id.
 */
import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useNavigate, useParams, useSearch } from '@tanstack/react-router';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Save } from 'lucide-react';
import { OutcomeView } from '@spa/components/Charts';
import { InvestigationBar, VariableControl } from '@spa/components/InvestigationBar';
import {
  Button,
  EmptyState,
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
  QueryParam,
  RangeSpec,
} from '@spa/generated/contracts';
import { putUpdateAnalyticsAsset } from '@spa/lib/http';
import { COLUMNS, GAP, NARROW, place, readingOrder, rowsHeight, type Layout } from '@spa/lib/layout';
import { useLayoutEdit } from '@spa/lib/layout-edit';
import { SpaHttpError, isWithdrawn, localFailureDisplay, shownProblem } from '@spa/lib/problems';
import {
  analyticsAssetQueryOptions,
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
import { useForgetRecent, useRecordRecent, useTenantSession } from '@spa/routes/tenant/TenantLayout';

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

/** Unsaved panel bounds, with the revision they were made to and the route that showed it. */
interface LayoutEdits {
  readonly asset: AnalyticsAsset;
  readonly routeRevision: number | null;
  readonly layouts: Readonly<Record<string, Layout>>;
}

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
  const client = useQueryClient();
  const [tenant, viewer] = [session.tenant, session.principal_id];

  const [openedAt] = useState(() => Date.now());
  const [timeZone, setTimeZone] = useState(() => readTimeZoneMode());
  const [variables, setVariables] = useState<Readonly<Record<string, QueryParam>>>({});
  const [editing, setEditing] = useState(false);
  const [edits, setEdits] = useState<LayoutEdits | null>(null);
  const [savedRevision, setSavedRevision] = useState<number | null>(null);
  const [gridWidth, setGridWidth] = useState(1024);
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

  const assetQuery = useQuery({
    ...analyticsAssetQueryOptions(tenant, viewer, dashboardId, revision),
    enabled: dashboardId !== '',
  });
  const activeEdits = edits?.routeRevision === revision ? edits : null;
  const asset = activeEdits?.asset ?? assetQuery.data;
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

  const withdrawn = isWithdrawn(assetQuery.error);
  useEffect(() => {
    if (!withdrawn) return;
    forgetRecent(`dashboard:${tenant}:${dashboardId}`);
    evictAnalyticsAsset(client, tenant, viewer, dashboardId);
    // Unsaved edits hold the whole dashboard, which a retry would otherwise show again.
    setEdits(null);
    setEditing(false);
  }, [client, dashboardId, forgetRecent, tenant, viewer, withdrawn]);

  const linkedRange = validateUtcRange(from, to);
  const ownRange = definition ? resolveRange(definition.default_range, openedAt) : presetRange(FALLBACK_RANGE_MS, openedAt);
  const initialRange = from === undefined && to === undefined ? ownRange : linkedRange.ok ? linkedRange.range : null;
  const range = chosen.brushes.at(-1) ?? chosen.base ?? initialRange;

  const panels: readonly DashboardPanel[] = definition?.panels ?? [];
  const run: DashboardRunIdentity = {
    dashboardId,
    panels,
    variables: definition?.variables,
    selections: {
      ...(range ? { range: { from: range.from, to: range.to } } : {}),
      ...(Object.keys(variables).length > 0 ? { variables } : {}),
    },
    variableText: {},
  };
  const execQuery = useQuery({
    ...dashboardExecQueryOptions(tenant, viewer, run, asset?.revision ?? 0),
    enabled: range !== null && panels.length > 0,
  });

  const placed = useMemo(
    () => place((definition?.panels ?? []).map((panel) => activeEdits?.layouts[panel.id] ?? panel.layout)),
    [activeEdits, definition],
  );
  const narrow = gridWidth < NARROW;

  // The grid mounts only once the dashboard is loaded, so it is measured from its own ref.
  const measureGrid = useCallback((grid: HTMLDivElement | null) => {
    if (!grid || typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver((entries) => {
      const width = entries[0]?.contentRect.width;
      if (width) setGridWidth(width);
    });
    observer.observe(grid);
    return () => observer.disconnect();
  }, []);

  const layoutEdit = useLayoutEdit(
    (id) => {
      const spot = placed[panels.findIndex((panel) => panel.id === id)];
      return spot ? { x: spot.x, y: spot.y, w: spot.w, h: spot.h } : { x: 0, y: 0, w: 6, h: 4 };
    },
    gridWidth,
    (id, layout) => {
      if (!asset) return;
      setEdits({ asset, routeRevision: revision, layouts: { ...activeEdits?.layouts, [id]: layout } });
    },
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

  function saveLayout() {
    if (!asset || !definition || save.isPending) return;
    const initiated = { dashboardId, revision };
    const spec: DashboardDefinition = {
      ...definition,
      panels: panels.map((panel, index) => {
        const { x, y, w, h } = placed[index];
        return { ...panel, layout: { x, y, w, h } };
      }),
    };
    // Only update presentation and navigation if this exact dashboard revision is still shown.
    save.mutate(
      { asset, spec },
      {
        onSuccess: (updated) => {
          if (
            activeScopeRef.current.dashboardId !== initiated.dashboardId ||
            activeScopeRef.current.revision !== initiated.revision
          ) {
            return;
          }
          setEdits(null);
          setEditing(false);
          setSavedRevision(updated.revision);
          if (revision !== null) onMoveTo(updated.revision);
        },
      },
    );
  }

  function discardEdits() {
    save.reset();
    setEdits(null);
    setEditing(false);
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

  if ((assetQuery.isError && (!asset || withdrawn)) || (asset && !definition)) {
    return (
      <>
        <PageHeader title="Dashboard unavailable" eyebrow={`dashboard · ${dashboardId}`} />
        <div className="grid justify-items-start gap-3 p-6">
          <ProblemNotice
            problem={assetQuery.isError ? shownProblem(assetQuery.error) : localFailureDisplay('malformed')}
          />
          <Button type="button" size="xs" onClick={() => void assetQuery.refetch()}>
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
  else if (activeEdits) shareReason = 'Save the layout before sharing.';
  else if (Object.keys(variables).length > 0) shareReason = 'A link cannot carry selected variables.';

  const editable = editing && !narrow;
  const order = narrow ? readingOrder(placed) : panels.map((_, index) => index);

  return (
    <div className="flex min-h-full flex-col">
      <PageHeader
        title={asset.title}
        eyebrow={`dashboard · rev ${asset.revision}`}
        description={asset.description ?? undefined}
        actions={
          <div className="flex flex-wrap items-center gap-2">
            <InvestigationBar
              tenantKey={tenant}
              range={range ?? ownRange}
              onRangeChange={(next) =>
                commitRangeChoice({ linked, base: next, brushes: [] }, next)
              }
              canResetRange={chosen.brushes.length > 0}
              onResetRange={() => {
                const nextBrushes = chosen.brushes.slice(0, -1);
                const restored = nextBrushes.at(-1) ?? chosen.base ?? initialRange;
                commitRangeChoice({ ...chosen, brushes: nextBrushes }, restored);
              }}
              timeZone={timeZone}
              onTimeZoneChange={(next) => {
                setTimeZone(next);
                writeTimeZoneMode(next);
              }}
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
            />
            {!narrow && asset.summary.access.edit && (
              <Button
                type="button"
                size="xs"
                variant={editing ? 'primary' : 'default'}
                onClick={() => setEditing((on) => !on)}
              >
                {editing ? 'Done editing' : 'Edit layout'}
              </Button>
            )}
            {activeEdits && (
              <Button type="button" size="xs" disabled={save.isPending} onClick={discardEdits}>
                Discard changes
              </Button>
            )}
            {(editing || activeEdits) && (
              <Button type="button" size="xs" variant="primary" disabled={save.isPending} onClick={saveLayout}>
                <Save size={12} aria-hidden="true" />
                {save.isPending ? 'Saving…' : 'Save layout'}
              </Button>
            )}
          </div>
        }
      />

      <div className="grid gap-4 p-6">
        {!range && !linkedRange.ok && <ProblemNotice problem={linkedRange.problem} />}
        {savedRevision === asset.revision && <Notice tone="ok" title={`Saved revision ${savedRevision}`} />}
        {save.isError && (
          <div className="grid justify-items-start gap-2">
            <ProblemNotice problem={shownProblem(save.error)} />
            {conflict && (
              <Button type="button" size="xs" onClick={reloadLatest}>
                Reload latest and discard changes
              </Button>
            )}
          </div>
        )}
        {(definition.variables?.length ?? 0) > 0 && (
          <div role="group" aria-label="Dashboard variables" className="flex flex-wrap gap-3">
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
        {execQuery.isError && (
          <div className="grid justify-items-start gap-2">
            <ProblemNotice problem={shownProblem(execQuery.error)} />
            <Button type="button" size="xs" disabled={execQuery.isFetching} onClick={() => void execQuery.refetch()}>
              Retry
            </Button>
          </div>
        )}

        {panels.length === 0 ? (
          <EmptyState title="Empty dashboard" description="This dashboard has no panels yet." />
        ) : (
          <div
            ref={measureGrid}
            style={
              narrow
                ? undefined
                : {
                    display: 'grid',
                    gridTemplateColumns: `repeat(${COLUMNS}, minmax(0, 1fr))`,
                    gap: `${GAP}px`,
                  }
            }
            className={cn(narrow && 'grid gap-3')}
          >
            {order.map((index) => {
              const panel = panels[index];
              const title = panel.title ?? panel.id;
              const moving = layoutEdit.draft?.id === panel.id ? layoutEdit.draft.layout : null;
              const bounds = moving ?? placed[index];
              const result = execQuery.data?.panels.find((each) => each.id === panel.id);
              return (
                <article
                  key={panel.id}
                  data-panel-id={panel.id}
                  data-layout={`${bounds.x},${bounds.y},${bounds.w},${bounds.h}`}
                  tabIndex={editable ? 0 : undefined}
                  onKeyDown={editable ? (event) => layoutEdit.key(panel.id, event) : undefined}
                  style={
                    narrow
                      ? undefined
                      : {
                          gridColumn: `${bounds.x + 1} / span ${bounds.w}`,
                          gridRow: `${bounds.y + 1} / span ${bounds.h}`,
                          minHeight: rowsHeight(bounds.h),
                        }
                  }
                  className={cn(
                    'relative flex flex-col rounded-[2px] border border-[var(--border)] bg-[var(--surface)] p-3',
                    editable && 'focus-visible:outline-2 focus-visible:outline-[var(--declare)]',
                    moving && 'border-[var(--declare)]',
                  )}
                >
                  <header
                    onPointerDown={editable ? (event) => layoutEdit.drag(panel.id, false, event) : undefined}
                    className={cn('mb-2 flex items-center justify-between gap-2', editable && 'cursor-grab')}
                  >
                    <h2 className="m-0 text-[13.5px] font-semibold text-[var(--text)]">{title}</h2>
                    {editable && (
                      <span className="font-mono text-[11px] text-[var(--muted)]">
                        {bounds.x},{bounds.y} · {bounds.w}×{bounds.h}
                      </span>
                    )}
                  </header>
                  <div className="min-h-0 flex-1 overflow-auto">
                    {result && execQuery.data ? (
                      <OutcomeView
                        title={title}
                        outcome={result.outcome}
                        chart={result.chart}
                        range={execQuery.data.range}
                        timeZone={timeZone}
                        onBrush={(brushedFrom, brushedTo) => {
                          const baseRange = chosen.base ?? initialRange;
                          const nextRange: UtcRange = { from: brushedFrom, to: brushedTo };
                          commitRangeChoice(
                            { linked, base: baseRange, brushes: [...chosen.brushes, nextRange] },
                            nextRange,
                          );
                        }}
                      />
                    ) : execQuery.data ? (
                      <ProblemNotice problem={localFailureDisplay('malformed')} />
                    ) : (
                      <p className="m-0 text-[12px] text-[var(--muted)]">
                        {execQuery.isFetching ? 'Loading…' : 'No result'}
                      </p>
                    )}
                  </div>
                  {editable && (
                    <div
                      aria-label={`Resize ${title}`}
                      onPointerDown={(event) => layoutEdit.drag(panel.id, true, event)}
                      className="absolute right-1 bottom-1 h-3 w-3 cursor-nwse-resize rounded-[1px] bg-[var(--declare)]/50"
                    />
                  )}
                </article>
              );
            })}
          </div>
        )}
      </div>
    </div>
  );
}
