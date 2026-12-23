# Observe Dashboards: saved-panel execution

## Retained execution model

Source inspection: `dashboards-host.ts::dashboardView` creates query-backed
Chart panels; `dashboardLoader` consumes the shared analytics execution. A
saved `type: 'stat'` Chart is the existing number-panel option. Live tenant
Dashboards do not render StatStrip. Its exported library/WyrdView component
and gallery/tests remain valid consumers; do not delete or rewrite it to
justify live-page work. The 2026-11-29 maintainer ruling excludes that rewrite
and supersedes older two-reads-per-stat proposals.

## Actual page queries and UI roles

| UI | Existing operation | Query purpose |
|---|---|---|
| Dashboard list | GET `/v1/analytics/assets?kind=dashboard` | One tenant-scoped cursor page of metadata; no Bifrost |
| Selected Dashboard | POST `/v1/analytics/dashboards/{id}/execute` | Return definition plus results of its saved panel SQL |
| Time/Service/environment/variable changes | Same execute operation with typed selections | Rebind declared parameters and rerun configured queries |
| Chart picker, only when editing/paging | Existing chart-list/asset-list route | One metadata page; no Bifrost |
| Explicit new-chart preview | Existing preview/analytics executor | Execute one authored chart SQL statement |
| Share editor, only when opened/paged | Existing access-list operation | One page of authority metadata; no Bifrost |

Each saved Chart supplies its own statement, inline or pinned to an exact saved
Query revision. There is no fixed set of ten live-page stat queries. A number
panel can run a single aggregate; a trend returns timestamp/value rows. Do not
force a two-query sparkline pipeline on every stat or substitute fixed queries
for saved SQL. Whole-range percentiles still cannot be calculated by averaging
bucket percentiles.

Convention: configurable query-backed panels, including number panels and
optional sparklines, follow [Grafana Stat](https://grafana.com/docs/grafana/latest/visualizations/panels-visualizations/visualizations/stat/)
and [OpenObserve panels](https://openobserve.ai/docs/user-guide/analytics/dashboards/panels/panel-management/).
Wyrd already uses that model. No new panel family or transport is needed.

## Existing execution owner and bounds

- `Analytics::execute_dashboard` reads the requested revision and resolves the
  range once. `run_groups` fetches all pinned Charts once, then their pinned
  Queries once. No per-panel metadata lookup. `QueryDefinition::bind` binds
  range, bucket, Service/environment and declared scalar variables by type and
  order, without text interpolation. Only declared bindings affect authored
  SQL; do not imply every custom query automatically honors every selection.
- `run_groups` executes each distinct SQL/binds/population/context once, at most
  four together, through `BoundedQuery` and ordinary Bifrost viewer authority,
  admission/cancellation/resource controls. Share results only within that
  execution. `dashboardLoader` reuses its settled result during layout redraw;
  changed selections/range rerun it. No persistent cache.
- Keep per-panel denied/failed/schema-mismatch outcomes; failure of one panel
  does not discard others. The current response settles after panel execution;
  this is not a claim of independently streamed panel responses. Preserve exact
  pins and existing expanded SQL/binds for Open in Query.
- Apply the already-approved
  [SQL-owned time contract](../cards/service.md#agreed-sql-owned-time-enforcement):
  remove blanket per-scan range injection, retain typed range bindings, and put
  actual time/identity predicates in built-in/shared SQL. Custom chart authors
  use their declared range bindings. Update saved-analytics authority wording
  and owner tests during implementation; no new planner proof machinery.

## Read accounting and verification owed

- List: one browser load/asset-list API call, zero Bifrost; retain existing
  metadata cursor and 100-entry cap.
- Successful selected page: one browser load and one execute API request,
  returning the definition and all panel results. A refused execution has the
  existing one-definition-read fallback; no normal per-panel HTTP calls.
- Unscoped saved Dashboard metadata: at most three owner SELECTs (asset/revision,
  Chart-pin batch, Query-pin batch); empty pin batches issue no SELECT. Tenant
  transaction/auth/audit mechanisms remain separately owned and accounted.
- At most 24 distinct analytical statements for 24 panels, independent of
  result rows; four concurrent reads means up to six scheduled groups, following
  at most three metadata stages. Keep current per-query 30-second deadline,
  5000-row and 4 MiB complete-result caps. Overflow fails explicitly. A single
  statement can scan multiple sources; counts are not scan-cost proof.
- Each opened/paged chart/access picker adds one metadata API call; each explicit
  preview adds one authored chart execution. Closed editors issue no read.

Source-inspected, not runtime-verified here: Dashboard routes,
`src/lib/dashboards-host.ts::dashboardView/dashboardLoader`,
`components/analytics/service.rs::load_at/pins/prepare/run_groups/run`,
`wyrd-sql/src/queries/analytics.rs::analytics_asset_at/analytics_pins`, and
`wyrd-spec/src/analytics.rs`. Reuse existing owner tests/journeys to capture
constant metadata reads at 1/24 panels, identical-query reuse, concurrency,
typed selections, viewer refusals, revision pins, schema drift, cancellation
and output caps. EXPLAIN changed built-in SQL/metadata reads; a generic page
example cannot certify arbitrary saved SQL. No new harness or benchmark.

## Scope and readiness

No StatStrip rewrite is included. Implement the approved saved Chart-panel
execution and SQL-owned source bounds at the existing owners. Production wiring,
native SQL/EXPLAIN and integrated read-budget verification remain execution work;
there is no additional fixed Dashboard query inventory to approve.
