---
id: TASK-003
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 2
obligations: [REQ-001, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-030]
start_after: []
review_after: [TASK-001]
---

# Reusable saved analytics, Service charts and Observe dashboards

## Outcome and scope

An engineer saves a query/chart, attaches it to a Service or dashboard, shares it
explicitly and reopens it with stable revisions and their own data authority.
Own the entire analytics contract/persistence/execution/client/UI journey, including
Service Charts and Observe Dashboards. Supply Overview-copy and Query-save APIs to
TASK-002/TASK-007; do not create separate foundation or frontend tasks.

## Existing owners and connected flow

Reuse wyrd-spec contracts, wyrd-sql TenantConn/RLS, authorization/audit, common
Oracle logical-plan restrictions, ChartInputSchema and WyrdView. Existing charts
render but do not persist or resolve revisions; extend these owners rather than
add a second chart/layout engine. Build tenant-owned SavedQuery/SavedChart/Dashboard
resources with immutable revisions, reference/sharing rules and typed execution.
TASK-001 supplies the Service exact-selection host; TASK-003 supplies optional
ServiceSpec.charts, family placements, structured scan population, and minimal
existing Query handoff support so Service Open in Query actually preserves scope.
TASK-007 subsequently owns the full Query route. Consumer inputs are real Cards,
SQL/binds and authorized source tables; outputs are saved definitions and actual
viewer-scoped charts. Publish interface shapes to the orchestrator early, not as
an extra task. See `design/observe-rum-dashboards.md` and decision 1.

## Ownership and dependencies

Own new analytics server/SQL/client modules and projections, ServiceSpec chart
contract, shared definition/execution loaders, chart save/picker/editor, Service
Charts and Observe dashboard routes. TASK-001 owns Card overview; TASK-002 owns
Overview save action; TASK-007 owns Query workbench save actions. Coordinate
Oracle planning entry points, public permission catalogs, route registries,
SDK export/codegen roots, migrations and architecture sections before overlap.

Each task has one implementer in its own worktree. You are not alone in the
codebase: do not revert another task's work. Coordinate overlap and preserve the
approved spec. `review_after` names real integrated inputs required for complete
review; it does not prevent independent scenarios from starting. Shared-file
coordination and the review/remediation loop are in
[the orchestrator runbook](../implementation-plan.md).

Required predecessor outputs are named above. Early UI/transport fixtures are
development aids only; completion proof must consume those real integrated outputs.

## Ordered acceptance and execution evidence

Follow one RED → GREEN → REFACTOR scenario at a time. Add actual assertion locations,
exact focused commands, observed RED/GREEN results and limitations directly beneath
each entry. Test-owner paths identify runners, not invented test names. Do not
claim missing-behavior RED from setup/compilation errors.

Scenario suffixes divide existing acceptance groups into individual cycles; they
do not add tasks or requirements. Retain existing proof where behavior already
holds rather than manufacturing RED.

### S01a — Save one query

Maps: REQ-007.

Through the real server client, save/list/get one query and reopen it after a server lifecycle transition. Assert tenant-qualified persistence without results/secrets.

Proof owner/tier: SDK/HTTP/MCP/CLI journeys against WyrdTestServer/Postgres as shipped; pure validation tests.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: HTTP journey `pg_analytics::saved_assets_persist_as_pinned_immutable_revisions` saves, lists and gets assets, then reopens them through `start_replica`. Unit: `cargo nextest run --locked -p wyrd-spec --lib -E 'test(/^analytics::tests::/)'`. Command: `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration -E 'test(/^pg_analytics::/)'"`. GREEN: 4/4. TDD: RED not observed. Cargo was gated while the server was written, so the journey was added after the implementation and was GREEN on its first passing run. The only earlier failures were fixture problems (table-less SELECT, read count). Limits: HTTP surface only. Rust/Python/TS SDK, MCP and CLI journeys are not shipped yet.

### S01b — Structural validation

Maps: REQ-007.

Save valid and invalid definitions without executing their SQL. Assert structural validation and no query execution or result persistence.

Proof owner/tier: SDK/HTTP/MCP/CLI journeys against WyrdTestServer/Postgres as shipped; pure validation tests.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `pg_analytics::saved_assets_persist_as_pinned_immutable_revisions` asserts that `SELECT $2` with one parameter gives 400 `WYRD_ANALYTICS_400_INVALID_DEFINITION` (field `parameters`) and that nothing executes. Unit: `analytics::tests::structural_validation_never_needs_execution`. Command: `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration -E 'test(/^pg_analytics::/)'"`.

### S01c — Inline chart

Maps: REQ-007.

Save/reopen a chart with an inline shared query definition and preview it against an authorized source. Assert the shared query/column/unit semantics.

Proof owner/tier: SDK/HTTP/MCP/CLI journeys against WyrdTestServer/Postgres as shipped; pure validation tests.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `pg_analytics::sharing_never_publishes_a_private_dependency` and `dashboard_panels_run_independently_as_the_viewer` execute inline-query charts against `bifrost.traces.spans`, asserting the populated result and the unit/column mapping. Command: `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration -E 'test(/^pg_analytics::/)'"`.

### S01d — Referenced chart

Maps: REQ-007.

Save a chart referencing an exact persisted query revision through each shipped machine surface. Reopen it and assert real reference resolution and tenant isolation.

Proof owner/tier: SDK/HTTP/MCP/CLI journeys against WyrdTestServer/Postgres as shipped; pure validation tests.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `pg_analytics::saved_assets_persist_as_pinned_immutable_revisions`: the chart pins query revision 1 and reopens on a replica still pinned; `/references` reports the pin. Tenant isolation: RLS migration 20261125003000 plus `mise run check:tenant-isolation` (passed). Command: `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration -E 'test(/^pg_analytics::/)'"`.

### S01e — Dashboard persistence

Maps: REQ-007.

Save/list/get a dashboard containing the real chart and reopen after a server lifecycle transition. Assert its layout/definition and pinned references persist.

Proof owner/tier: SDK/HTTP/MCP/CLI journeys against WyrdTestServer/Postgres as shipped; pure validation tests.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: Same journey: a dashboard with two placements of the chart reopens on a replica with its layout and pins intact. Command: `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration -E 'test(/^pg_analytics::/)'"`.

### S01f — Preview schema drift

Maps: REQ-007.

Change the authorized source schema so the saved chart mapping no longer fits. Preview and assert an explicit schema problem without deleting its definition.

Proof owner/tier: SDK/HTTP/MCP/CLI journeys against WyrdTestServer/Postgres as shipped; pure validation tests.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `pg_analytics::dashboard_panels_run_independently_as_the_viewer`: a chart mapping `y: p95` over a result without it reports `schema_mismatch` and its stored definition is unchanged. Unit: `components::analytics::service::tests::schema_drift_is_reported_without_touching_the_definition`. Command: `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration -E 'test(/^pg_analytics::/)'"`.

### S02a — Concurrent edit

Maps: REQ-008, REQ-009.

Have two clients save from one base revision. Assert one new immutable revision and a stale-editor conflict with draft retention.

Proof owner/tier: Real Postgres/authorization journeys plus browser editing;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `saved_assets_persist_as_pinned_immutable_revisions`: two saves from base 1 give revision 2 and then 409 `WYRD_ANALYTICS_409_REVISION_CONFLICT` with `details.current_revision = 2`. Browser draft retention: pending (UI).

### S02b — Pinned update and copy

Maps: REQ-008, REQ-009.

Place one chart twice, edit its library revision and update only one placement. Assert the other remains pinned and Save as copy creates an independent resource.

Proof owner/tier: Real Postgres/authorization journeys plus browser editing;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: Same journey: the chart stays pinned to query revision 1 after the query moves to revision 2, and `POST /copy` creates an independent asset with `provenance.copy`. Per-placement update in the browser: pending (UI).

### S02c — Private dependencies

Maps: REQ-008, REQ-009.

Share a dashboard referencing private query/chart dependencies. Assert no implicit publication; share explicitly or create an authorized shared copy.

Proof owner/tier: Real Postgres/authorization journeys plus browser editing;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `pg_analytics::sharing_never_publishes_a_private_dependency`: a dashboard grant gives 409 `WYRD_ANALYTICS_409_PRIVATE_DEPENDENCY` naming the private chart, and the recipient still gets 404. With `include_dependencies` the chart is shared explicitly. Command: `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration -E 'test(/^pg_analytics::/)'"`.

### S02d — Viewer authorization

Maps: REQ-008, REQ-009.

Open the definition as a viewer without source rights, then revoke definition/source grants. Assert current independent checks and refusal rather than author-credential execution.

Proof owner/tier: Real Postgres/authorization journeys plus browser editing;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: Same journey: the recipient reads but gets 403 on edit, executes with their own data authority, and gets 404 immediately after revocation. A user without authority gets the non-enumerating 404. `archive_blocks_new_placements_and_recovery_grants_no_data` shows that a definition-only reader's execution outcome is `denied`, so the author's credentials are never used.

### S02e — Archive and creator lifetime

Maps: REQ-008, REQ-009.

Archive a referenced asset and deactivate/delete its creator. Assert no new placements, preserved authorized references and no silent deletion/publication.

Proof owner/tier: Real Postgres/authorization journeys plus browser editing;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `pg_analytics::archive_blocks_new_placements_and_recovery_grants_no_data`: placing an archived query gives 409 `WYRD_ANALYTICS_409_ASSET_ARCHIVED`, while the existing pinned chart still executes. `created_by`/`maintainer` have no foreign key to the account tables (migration), so deactivation neither deletes nor publishes. An explicit creator-deactivation journey is pending.

### S02f — Asset recovery

Maps: REQ-008, REQ-009.

Recover orphan maintenance/access with tenant asset-management authority. Assert no new source telemetry rights.

Proof owner/tier: Real Postgres/authorization journeys plus browser editing;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: Same journey: a tenant-wide `analytics_manager` reassigns the maintainer, while that user's execution is `denied` and their create is 403, so they gain no source rights. Unit: `builtin_roles` boundary asserts.

### S03a — Service family placement

Maps: REQ-010.

After TASK-001 integrates, save a workspace chart as a family editor and repeat with version-only authority. Assert family-edit refusal for the latter and current selected-version/reference read authority.

Proof owner/tier: Real Service SDK/Oracle/Bifrost journey and browser Service Charts/Query handoff;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: browser journey `ui-pages.integration.test.ts` › `a Service Charts tab reads only its exact release, saves new charts to the family and registers a new version for a declared edit`. An administrator uses + New chart on `chart-desk` 1.0.0, which saves a chart associated with `service_family: chart-desk` and places it on the family dashboard (created on the first chart). Release 2.0.0 shows the same chart. A principal with Card read and write scoped only to release 1.0.0, plus `bifrost_query:read`, reads that family chart through `GET /v1/analytics/assets?kind=dashboard&service_uid=<1.0.0 uid>`, but saving gets 403 (`data-state="unauthorized"`) and the chart list still holds only the administrator's chart. Server: `analytics.list` resolves `service_uid` and judges family read as Card read on the viewed exact version (`access(..., Some(&CardPermissionScope::exact(..)))`). Command: `mise run ts:build ::: ts:build:testing ::: build:server`, then `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'a Service Charts tab'`. No RED recorded: the consumer did not exist before this change.

### S03b — Declared and recorded charts

Maps: REQ-010.

Register optional ServiceSpec.charts and actual metrics; render built-in, observed and declared charts through the shared renderer. Edit the declaration through a new-version flow without mutating its old version.

Proof owner/tier: Real Service SDK/Oracle/Bifrost journey and browser Service Charts/Query handoff;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: same journey. Releases 1.0.0 and 2.0.0 each declare one `ServiceSpec.charts` stat (`span-count`, a CTE over `bifrost.traces.spans`). The built-in charts (verification by verdict, model usage, signals), one chart per custom metric (release 1.0.0 exports gauge `queue.depth`; 2.0.0 shows the OTEL hint and no metric chart) and the declared charts are all drawn by the shared Chart from one unsaved definition through `POST /v1/analytics/dashboards/execute`. Editing the declared chart on 2.0.0 registers 2.1.0 with the new title, and the reader lands on 2.1.0's Charts tab. `cards.get` shows 2.0.0 still `Spans recorded` and 2.1.0 `Spans in this release`. Unit: `src/lib/service-charts.test.ts` (binds, panel ids, metrics split, single-currency cost total, next minor version). Command: `mise run ts:build ::: ts:build:testing ::: build:server`, then `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'a Service Charts tab'`; `mise run ui:check`.

### S03c — Scoped scans

Maps: REQ-010.

Run charts across data from multiple Service versions/components, including CTEs/joins. Assert exact selected population intersected with viewer authority and refuse unsupported-source attachment.

Proof owner/tier: Real Service SDK/Oracle/Bifrost journey and browser Service Charts/Query handoff;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: same journey. Release 1.0.0 exports one trace (2 spans) and 2.0.0 two traces (4), each under its own workload, both declaring the same agent component; one span per trace names that agent as `subject_card_uid`. A row belongs when `workload_card_uid` is the release or `subject_card_uid` is one of its declared components (r1 population ruling: one OR predicate per scan). The declared CTE stat reads `4` on 1.0.0 (2 own + 2 agent spans of 2.0.0), `5` on 2.0.0 (4 + 1) and `3` on the new 2.1.0 (its declared agent's spans only): the execution's `selections.scope.service_uid` restricts every scan to that population. The Oracle unit adds a table carrying both columns: a row whose workload is another release but whose subject is a declared component is included, a row matching neither is not. Joins, subqueries and CTEs: Oracle unit `service_scoped_reads_see_only_the_selected_population` (`cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/service_scoped_reads_see_only_the_selected_population/)'`). Attachment refusal: create or update with a family association plans the query once (EXPLAIN with a stand-in population, nothing executed) and refuses a source without population columns with `WYRD_VALA_400_QUERY_POPULATION_UNSUPPORTED`. Limit: every admitted `bifrost.*` source carries the managed population columns, and table functions are refused at admission, so no real source reaches that refusal. `pg_analytics::unsaved_definitions_run_in_one_request` pins that a family-associated `generate_series` query and a spans query both save. The refusal is proven at the Oracle unit plus its wiring.

### S03d — Query handoff

Maps: REQ-010.

Open a scoped Service chart in the existing Query page using this task’s minimal handoff support. Assert the structured population/bindings stay visible and enforced without changing source permissions.

Proof owner/tier: Real Service SDK/Oracle/Bifrost journey and browser Service Charts/Query handoff;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: the Query page reads `service_uid`, shows the population rule, and runs the SQL as a draft saved query through `POST /v1/analytics/execute` with its binds as typed `variable` defaults and `selections.scope.service_uid`. The server applies the Service-scoped population at every scan on top of the viewer's authority; the result shows the resolved Service and component count. The unscoped path is unchanged. Browser proof: browser journey `ui-pages.integration.test.ts` › `a Service Charts tab reads only its exact release, saves new charts to the family and registers a new version for a declared edit` opens Query from the Signals built-in chart on release 2.0.0 and asserts `service_uid` is that release's uid, the SQL is the chart's own, and the three page binds are carried. Server scope enforcement is S03c. No RED recorded: written before its consumer exists.

### S04a — Dashboard layout

Maps: REQ-011.

Create/rearrange/resize/save/reopen/duplicate a dashboard containing saved charts. Assert persisted pinned placements; reject more than 24 panels and non-read-only content.

Proof owner/tier: Browser → shared analytics/executor → real Oracle journey, with narrow deterministic concurrency tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: browser journey `ui-pages.integration.test.ts` › `a dashboard reads every panel in one execution per range, edits as a draft, merges a stale save and duplicates`: lists, opens, moves a panel by keyboard, places a saved chart (placeholder until saved), is refused a stale save that names r2 and keeps the draft, saves over r2 to r3 with the exact pinned placements (asserted through the TS SDK), duplicates, and a never-shared reader gets `WYRD_ANALYTICS_404_ASSET_NOT_FOUND`. Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'a dashboard reads every panel'` (after `mise run ts:build ::: ts:build:testing ::: build:server`). PASS 1/1 (20.9 s). The 24-panel and read-only limits are server-side (pg_analytics). Recorded failures while building it, all fixed in the page: an Edit navigation re-resolved a relative range and re-ran it; a redraw aborted and re-requested an in-flight execution (unit regression `a redraw while the range is still reading keeps that one request`, fails without the fix); the placeholder result lacked `terminal`.

### S04b — Typed common variables

Maps: REQ-011.

Execute with range/bucket/Service/environment and declared scalar variables. Assert shared range, typed bindings, viewer-authorized choices and no shared-definition mutation from selections.

Proof owner/tier: Browser → shared analytics/executor → real Oracle journey, with narrow deterministic concurrency tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `pg_analytics::dashboard_panels_run_independently_as_the_viewer`: the `1h` range resolves once (bucket `1 minute`), variable `n=42` binds as typed `params: [42]`, and the default applies when none is selected. The definition revision is unchanged by selections, and an undeclared variable gives 400. Unit: `analytics::tests::binding_resolves_typed_values_without_interpolation`.

### S04c — Bounded scheduling

Maps: REQ-011.

Execute enough real panel reads and identical queries to exercise scheduling. Assert at most four concurrent reads, request-local dedup and no cross-authority result cache reuse.

Proof owner/tier: Browser → shared analytics/executor → real Oracle journey, with narrow deterministic concurrency tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: Same journey, query-count guard: 5 panels give exactly 1 Bifrost read decision (`bifrost_read_decision_count` delta). Four panels share one exact read, and the fifth fails at planning. Concurrency is capped at `MAX_CONCURRENT_PANEL_READS = 4` via `buffer_unordered`, and deduplication is request-local, keyed by the exact `ExecutedQuery` (SQL, params, population) and run as the viewer. The 4-concurrent cap has no deterministic test yet.

### S04d — Failure and cancellation

Maps: REQ-011.

Change range during execution and fail/deny another panel. Assert obsolete reads cancel and independent working panels remain useful.

Proof owner/tier: Browser → shared analytics/executor → real Oracle journey, with narrow deterministic concurrency tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: Same journey: a failing panel is `failed` while the others stay `populated`. Cancellation uses a request-scoped `CancellationToken` drop guard, so a superseded request (dropped connection) cancels its reads. A browser range-change cancellation journey is pending (UI). Browser: a range change aborts the running execution once no panel waits on it and reads once for the new range (`dashboards-host.test.ts`, 8 tests); the journey asserts exactly one `/run` and one server execute per range change.

### S05a — Consumer and visual closure

Maps: REQ-001, REQ-007–011.

Render real persisted definitions through shared components, exercising shipped clients and the Service family association after TASK-001. Compare corrected Service editor layout in both modes/target widths; return real copy/save/execution contracts for TASK-002/TASK-007/TASK-008 without claiming unseen layouts approved.

Proof owner/tier: Production browser journeys, client projections and matched mock comparison; no new unapproved RUM/dashboard visual design is claimed.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: the same journey drives the shipped TS SDK path through the BFF. The Rust SDK (`saved_analytics`), Python (`test_saved_analytics.py`), TypeScript (`saved-analytics.test.ts`), MCP (`analytics.execute_dashboard_definition`) and CLI (`wyrd analytics run-dashboard-definition`) journeys each run an opened board's definition unsaved and compare rows with the saved execution. Visual: `checkLayout` passes with no sideways scroll at 320/390/768/1000/1440 in light and dark (`WYRD_UI_CAPTURE_DIR=<dir>` writes `core-service-charts-<mode>-<width>.png`). These were compared with the mock's `service-charts-*-1440` and `service-charts-editor-*` shots (`mise exec -C changes/active/wyrd-ui-refresh/design/mock -- node build.mjs && … node selfcheck.mjs --shots`). Differences are listed under Service Charts below. No RUM or dashboard visual design is claimed. Commands (inside `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && …"`): `cargo nextest run --locked -p wyrd-server --test integration -E 'test(/^pg_analytics::/)'` (5/5); `cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(/^analytics::/) | test(/^discovery::/)'` (3/3); `cargo nextest run --locked -p wyrd-cli --test cli -P journey --run-ignored=all -E 'test(/^analytics_journey::/)'`; `cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(/^saved_analytics::/)'`; `(cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/saved-analytics.test.ts)`; `(cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_saved_analytics.py)` after `mise run py:setup`.

### Service Charts: page → queries and mock differences

Measured by the journey's request tap (BFF → server, `/v1/analytics*` and `/v1/query`).

| Interaction | Server requests | Bifrost reads |
|---|---|---|
| Open the Charts tab, no family dashboard | `GET /analytics/assets?kind=dashboard&service_uid=…` and `POST /analytics/dashboards/execute` (one per 24 panels: built-ins and metrics plus 20 declared charts in the first), concurrent | 4 + distinct declared reads; the journey measures 5 Bifrost read decisions for 1 declared chart |
| Open the Charts tab, with a family dashboard | as above; the family `POST /analytics/dashboards/{id}/execute` starts when the list answers, beside the unsaved execution | plus the family's distinct reads; the journey measures 6 |
| Change range | one reload, as above | as above |
| + New chart, Edit (editor open, fields edited) | none | 0 (journey: no tapped request) |
| Preview in the editor | one `POST /analytics/execute`, scoped to the release | 1 (journey-measured) |
| Save to family | `POST /analytics/assets` (chart), `GET` + `PUT` (or `POST` on first chart) of the family dashboard, then one reload | one EXPLAIN per associated create/update, then the reload |
| Save a declared edit | `GET /cards/…`, `POST /cards` (next minor), then the new version's load | as a load |
| Open in Query | none until Query runs | 0 |

Mock differences (coordinator rulings recorded in implementation-plan.md):
1. The editor is structured fields with a read-only YAML preview, not an editable YAML block (diff 1, accepted).
2. The "shape · checked against the result schema · nothing executed" list is omitted; the server reports schema mismatch per panel on execution (diff 2, accepted).
3. Open in Query is the shared Chart's action (diff 3, accepted).
4. Verification and usage use the timeseries `mark: bar`, stacked by series. Drift PSI and its threshold line are not surfaced (diff 4, ruling).
5. The usage caption shows the cost total only when every costed row shares one currency (diff 5, ruling).
6. A "Saved to the {family} family" section shows the family dashboard's charts (diff 6, accepted).
7. The population note names `workload_card_uid`, or `subject_card_uid` among the components, as the server applies it (diff 7, accepted).
8. There is no NEEDS ATTENTION pill on the header (TASK-001 ruling).
9. Declared charts follow the mock's proportions (r1 FIND-11): a wrapping row where a chart takes `flex: 2` with a 320px minimum and a stat `flex: 1` with a 200px minimum; the edited one is outlined and the Edit button sits under each declared chart.

### Dashboards UI: page → queries and mock differences

Measured by the journey's request tap (BFF → server, `/v1/analytics*` and `/v1/query`) and the browser `/run` count.

| Interaction | Server requests | Bifrost reads |
|---|---|---|
| Library load | `GET /analytics/assets?kind=dashboard` | 0 |
| Open a dashboard | `GET /analytics/assets/{id}`, `GET /analytics/assets?kind=chart`, `POST /analytics/dashboards/{id}/execute`, concurrent (execute waits for the definition only when `var.*` selections need typing) | one execution: ≤ 4 concurrent, identical reads merged, tenant- and range-bound |
| Change range / selections | one `/run` → one execute | as above |
| Edit, move, resize, add a saved chart, open Duplicate / New chart | none (load reads the URL untracked) | 0 |
| Open Share | `GET .../access` | 0 |
| Grant / revoke | the mutation + `GET .../access` | 0 |
| Save | `PUT`, then one reload (asset, charts, execute) | one execution |
| Chart preview | one `POST /analytics/execute` | one read |

Mock differences: there is no approved Dashboards mock. The pages are composed only from existing vocabulary (Observe crumbs/tabs, console list/table/drawer, TimePicker, WyrdView, Chart). Ruling requested at the midpoint check-in; pending. Screenshots: light and dark at 1280 and 390 for library, view and edit (captured by the journey with `WYRD_UI_CAPTURE_DIR`). The journey's Spare panel binds a timestamp as a bar's x and shows the per-panel validation error beside working panels.

## r1 remediation

Review records: `review/TASK-003-r1/` (verdict.md, findings-validation.md) and the coordinator's dispositions.

| Finding | Disposition | Change | Proof |
|---|---|---|---|
| Population | Fix to the union in REQ-010 and the design | Oracle `restrict_service_population` adds one predicate per scan: `workload_card_uid = release OR subject_card_uid IN components`, using whichever column the table has, refusing a table with neither; `bifrost-design.md` and the Query page say the same | Oracle unit `service_scoped_reads_see_only_the_selected_population` (both-columns table, rows 1/2/4 kept); browser S03c stats 4/5/3 |
| FIND-1 | Fix | `RangeSpec::resolve` parses the suffix with `strip_suffix` over ASCII `m`/`h`/`d` and 1–5 ASCII digits, no leading zero; never slices bytes | spec unit `wire_shape_and_bucket_rule` (`"é"`, `"1é"`, `"+5m"`, `"100000d"`, …); `pg_analytics::saved_assets_persist_as_pinned_immutable_revisions` creates `default_range.last: "1é"` → 400 `WYRD_ANALYTICS_400_INVALID_DEFINITION`, list empty |
| FIND-2 | Fix | server `conform` applies the UI `shapeChart` rules: temporal x and numeric y for timeseries, text x for bar, text series, one numeric column and at most one row for a stat | unit `schema_drift_is_reported_without_touching_the_definition`; `pg_analytics::unsaved_definitions_run_in_one_request`: integer x → `x column "n" is Int64`, a two-row stat → `a stat reads one row; the result has 2`, a one-row stat populates. Journey fixtures now select `max(wyrd_ingested_at) AS t` |
| FIND-3 | Fix | `update` first runs the audited `bifrost_query:read` save check, as create does | `pg_analytics::archive_blocks_new_placements_and_recovery_grants_no_data`: the recovering analytics manager PUTs → 403, revision stays 1 |
| FIND-4 | Fix | `check_references` counts the base revision's placements per archived pin; an update may keep that many, never add one | `pg_analytics::an_update_keeps_archived_placements_but_adds_none`: rearranged archived placement → revision 2; adding a second placement → 409 `WYRD_ANALYTICS_409_ASSET_ARCHIVED`, definition unchanged |
| FIND-5 | Fix | grant traversal keys on `(asset, revision)`, so two pinned revisions of one chart contribute both query trees | `pg_analytics::sharing_never_publishes_a_private_dependency`: the recipient reads the chart and its current query; a dashboard pinning revisions 1 and 2 → 409 naming only the older query; with dependencies it is shared |
| FIND-6 | Fix | a declared edit keeps the chart's own typed bindings while its SQL is unchanged (`editedBindings`); new SQL that would drop a typed variable is refused with 400 and nothing registers; the editor lists typed binds as `name: type = default · declared` | unit `service-charts.test.ts`; browser S05a: the declared stat binds `offset: integer = 0`; changing its SQL → alert, no version; a title-only edit registers 2.1.0 with the identical query and bindings |
| FIND-7 | Fix | `chartsDefinitions` batches built-ins and every declared chart into executions of at most 24 panels; no declaration is dropped; a later batch's refusal is shown in place of its charts | unit: 20 declared → `[24]`, 21 → `[24, 1]` with `declared-20` in the second |
| FIND-8 | Fix | `run_panels` memoizes each exact saved chart and saved query pin within the request | `pg_analytics::dashboard_panels_run_independently_as_the_viewer`: a chart placed three times → 4 `analytics.dashboard.execute` decisions (dashboard + 3 distinct charts) |
| FIND-9 | Fix | the family execution chains from the list, beside the unsaved execution | browser load counts unchanged (one list, two executes) |
| FIND-10 | Rejected by ruling | the cost total stays summed from the fetched buckets | — |
| FIND-11 | Fix | mock proportions for declared panels (mock difference 9) | captures `core-service-charts-*` and `core-service-charts-editor-*` at 320/390/768/1000/1440, light and dark |
| FIND-12 | Fix | the editor's Preview reuses the dashboards preview route, which now forwards an optional `scope`; it runs once in the release's scope and never gates saving | browser: + New chart Preview draws the chart with 1 read and one `POST /v1/analytics/execute`; a declared edit mapping `y: missing` previews `y column "missing" is not in the result` and changes nothing |
| FIND-13 | Narrowed: query counts only | the TS harness gains one probe, `bifrostReadDecisionCount`, over the existing Rust `bifrost_read_decision_count` | browser: 5 reads per load, 6 with the family dashboard, 0 for editor open/fill, 1 per Preview. Cap test `components::analytics::service::tests::panel_reads_never_exceed_the_concurrency_cap` passed |
| FIND-14 | Fix | Python `Analytics.list` takes keyword-only `kind`, `service_family`, `service_uid` | `test_saved_analytics.py::test_a_release_reader_lists_its_family_assets` |
| FIND-15 | Narrowed | precise TypedDicts for the shapes this task added | `mise run py:lints` (stub check) |
| FIND-16 | Fix | rustdoc with `# Errors` on every new fallible item, private helpers included; `# Panics` on the spec test helper | review of the diff |

Merge of `change/wyrd-ui-refresh` (TASK-007): `QueryArguments` keeps both `population` and `profile`; the analytics read runs unprofiled. TASK-007's Query workbench now carries `service_uid` in its state (`readQuery`/`writeQuery`), shows the population note, and a Run with it executes as a scoped draft query through `/analytics/execute`; the browser journey runs the handed-off query and reads `chart-desk@2.0.0 · 1 declared component`. The MCP discovery list has 80 tools, including `bifrost.query_profile` and `gateway.get_status` before `gateway.get_capture_policy`.

Merge of `change/wyrd-ui-refresh` at `bcf54e2bc` (TASK-006, TASK-004): `Resource` carries both `Analytics` and `Usage`; the MCP catalog extends analytics, then usage; the discovery list has 81 tools in the integrated server's order (`gateway.get_capture_policy` before `gateway.get_status`, then the analytics read tools and `usage.read`); the TS harness carries `bifrostReadDecisionCount` and `projectUsage`; `card-types.ts` and `native.d.cts` are regenerated.

## r2 remediation

Record: `review/TASK-003-r2/TASK-003-R2-query-proof-and-python-shapes.md`. Reviewed candidate `1ca8045d7`.

| Finding | Change | Proof |
|---|---|---|
| FIND-13 | The dashboard browser journey counts actual Bifrost reads in its own tenant. `bifrostReadDecisionCount` takes an optional tenant id and routes to the existing `bifrost_read_decision_count_for_tenant`. The journey also resizes the table panel (Shift+ArrowDown) beside the move, and the saved layout asserts `h`. HTTP assertions are unchanged and there is no production change | `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'a dashboard reads every panel'` → 1 passed, 40 skipped. Opening the two identical panels = 1 read; the 15-minute range = +1; move, resize and add without saving = 0 |
| FIND-15 | `wyrd/analytics/__init__.pyi`: `GrantAssetAccessRequest` requires `subject: BindingSubject` (reused from `wyrd.auth`) and `level`; new `CopyAnalyticsAssetRequest`, `SetMaintainerRequest`, `AssetRevisionSummary`/`AssetRevisionList`, `AssetReference` (functional form for `from`)/`AssetReferenceList`, `AssetAccessGrant`/`AssetAccessList`. `revisions`, `copy`, `references`, `access`, `grant`, `revoke` and `set_maintainer` use them. Open result cells and `Problem.details` are unchanged. The integration test's grant subject is now typed | `mise run py:lints` and `mise run py:typecheck` pass (typecheck first caught the untyped test subject) |

Also: `mise run ui:check` passes, `mise run fmt`/`py:format` are clean, `git diff --check` is clean, and `cargo clippy -p wyrd-sdk-ts-testing --all-features --all-targets -D warnings` passes. `native.d.cts` was regenerated by `ts:build:testing`.

## UI performance remediation

Requirement: `review/ui-performance-audit/TASK-003.md` (UIPERF-003-1..8). Base `ea8f60ea1`.

Selectors below run under `mise exec -- scripts/postgres/with-test-postgres.sh --` with `CARGO_TARGET_DIR=<worktree>/target`. `PGA` is `cargo nextest run --locked -p wyrd-server --test integration -E 'test(=pg_analytics::<name>)'`. Statement counts come from the shared `wyrd_testing::StatementCapture`, installed once per test binary with the analytics handler spans (`HANDLERS` in `pg_analytics.rs`); it keeps every sqlx statement executed inside those spans, so authentication middleware and background work are excluded. `StatementLog` in the test file only takes the capture around one request; `count("analytics_")` counts the executed handler statements touching analytics tables, and `count("")` counts all of them. Bifrost reads are `bifrost_read_decision_count` deltas. Files are the `oracle_query_files_scanned_total` telemetry delta, which counts distinct files per plan.

### Fixes

| Finding | Fix |
|---|---|
| UIPERF-003-1 | Oracle `restrict_scan_range` adds `time_column >= from AND < to` to every table scan of a dashboard/chart read (CTEs, joins, unions and subqueries included), using each table's declared partition time column. A read touching a table with no time column is refused, never widened. `QueryArguments` carries the resolved range; the general Query workbench stays unbounded |
| UIPERF-003-2 | `run_groups` dedups pins, then reads every chart pin in one `unnest` key join and every query pin those charts name in one more |
| UIPERF-003-3 | `LIST_SCOPE_BINDINGS_SQL`: one scope- and role-filtered join to roles and service accounts that projects the subject kind. Grant walks dependency layers with one pin batch and one grant batch per layer, then makes one set-based binding INSERT. Revoke reads once after the delete. The UI uses the access list returned by the mutation. Migration `20261126060000_auth_role_bindings_scope_key.sql` adds the stored generated `scope_key TEXT GENERATED ALWAYS AS (scope::text)` and `auth_role_bindings_by_scope (data_tenant_id, scope_key)`; the list matches `b.scope_key = ANY($1::jsonb[]::text[])`, so the jsonb-to-text conversion applies only to the parameter and the column qual is leakproof `texteq` (closure row 3c) |
| UIPERF-003-4 | `list_query` puts kind, family, keyset cursor, maintainer/grant/family visibility and `LIMIT 101` in SQL. Pages are 100 with `next_cursor`, and `after` rejects a malformed cursor with 400. Migration `20261126003000_analytics_listing_indexes.sql` adds `analytics_assets_listing (data_tenant_id, kind, updated_at DESC, id DESC)` and replaces the family index with `analytics_assets_family_listing (data_tenant_id, service_family, kind, updated_at DESC, id DESC)`. The family dashboard is chosen by its own `LIMIT 1` query |
| UIPERF-003-5 | `DashboardExecution.asset` returns the authorized definition, and `variable_text` types `var.*` on the server. The loader makes one execute call, plus a GET only when the execution is refused. The chart picker is read through `observe/dashboards/charts` only while editing. Save, copy and archive build their responses from `RETURNING` and the submitted content |
| UIPERF-003-6 | `check_references` batch-reads distinct pins once, keeping the per-pin multiplicity for archived placements. Copy reads its source once. Archive is `UPDATE … RETURNING`. `check_population_support` plans each distinct `(sql, binds)` once. `place_on_family_dashboard` creates the chart and places it on the family dashboard in one server transaction |
| UIPERF-003-7 | `ExecuteDashboardDefinitionRequest` gains `batches` and `family: true`. The Card page sends one request. The server resolves the Service and range once, selects the family dashboard with one `LIMIT 1`, and runs every group through one `run_groups` call, so dedup and the four-read cap span the whole composition |
| UIPERF-003-8 | The declared-chart action uses `node:fs/promises` (`mkdtemp`, `writeFile`, `rm` in `finally`) |

### Closure

| # | Finding: required proof | Test | Assertion | Selector | Result |
|---|---|---|---|---|---|
| 1a | 003-1: a parameterless chart under 15m with old and in-range partitions is bounded, one statement, no old-partition scan | `pg_analytics::a_dashboard_range_prunes_the_partitions_a_chart_scans` | spans at now−5m and now−3d; `SELECT count(*) AS n FROM bifrost.traces.spans` gives n=1 under 15m and n=2 under 4d; Bifrost reads = 1 per run; `all_files − recent_files == 1` (observed 3 vs 4) | `PGA` | PASS |
| 1b | 003-1: joins, CTEs, and the UNION shape | same test, and Oracle unit `oracle::tests::range_bounded_reads_see_only_rows_inside_the_range` | integration: CTE (1, 2), CROSS JOIN (1, 4) and UNION ALL (2, 4) for 15m vs 4d. An unbounded scan would give 2 and 3. Each has 1 read per run and a file difference of 1. Unit, over `spans` and `logs` tables: plain, count, explicit predicate, CTE, join, `spans UNION ALL logs` (the signals shape) and IN-subquery return only in-range rows | `PGA`; `cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/oracle::tests::(range_bounded_reads_see_only_rows_inside_the_range\|service_scoped_reads_see_only_the_selected_population)/)'` | PASS |
| 1c | 003-1: refuse a chart that cannot meet the bound | Oracle unit above | a table with no time column, alone or joined, is refused with `QueryExecutionFailed`, never widened; an unbounded read keeps every row | as 1b | PASS |
| 2a | 003-2: 1 vs 24 distinct charts/queries ≤3 PG; repeated placements add none | `pg_analytics::dashboard_pins_cost_constant_statements_whatever_the_panel_count` | execute `count("analytics_")` = 3 at 1, 24 distinct and 24 identical placements | `PGA` | PASS |
| 2b | 003-2: ≤4 scoped | `pg_analytics::service_charts_and_their_family_dashboard_run_in_one_request` | `[count("FROM wyrd.cards"), count("analytics_")] == [1, 2]` | `PGA` | PASS |
| 2c | 003-2: Bifrost reads = unique semantic reads | 2a and 2b tests | 24 identical-SQL panels give 1 read; 25 distinct Service panels plus 1–3 family charts repeating built-in 0 give 25 | `PGA` | PASS |
| 3a | 003-3: 1 and 50 machine subjects give the same access-list statement count | `pg_analytics::the_access_list_costs_the_same_however_many_accounts_it_names` | `[count(""), count("analytics_"), count("scope_key = ANY")]` equal at 1 and 50 service accounts | `PGA` | PASS |
| 3b | 003-3: Open Share = 2 PG reads | same | `[1, 1]`: one asset read, one joined grant read | `PGA` | PASS |
| 3c | 003-3: unrelated tenant bindings must not increase fetched scope rows | `queries::auth::role_bindings::pg_tests::an_access_list_reads_only_its_scopes_however_many_bindings_the_tenant_holds` | 60,000 bindings at other scopes plus 1 at the asked-for scope, analyzed; `EXPLAIN (FORMAT JSON) LIST_SCOPE_BINDINGS_SQL` on a tenant connection (FORCE RLS): the only `auth_role_bindings` node uses `auth_role_bindings_by_scope`; running the statement returns exactly that one scope. RED: with the old `b.scope = ANY($1::jsonb[])` qual and the index present, the plan is a Seq Scan filtering all 60,001 rows (left `[Null]`) | `cargo nextest run --locked -p wyrd-sql --lib -E 'test(=queries::auth::role_bindings::pg_tests::an_access_list_reads_only_its_scopes_however_many_bindings_the_tenant_holds)'` | PASS |
| 3d | 003-3: 24 dependencies give batch statements and one grant INSERT | `pg_analytics::sharing_dependencies_costs_the_same_however_many_there_are` | `count("")` equal for 1 vs 24 charts each pinning its own query; `count("INSERT INTO wyrd.auth_role_bindings") == 1`; the recipient then lists `1 + 2·count` assets | `PGA` | PASS |
| 3e | 003-3: grant/revoke = 1 HTTP; the response updates the drawer without page execution | `ui-pages.test.ts` `a grant and a revoke each make one call and answer the access list it returned`; pg 3a | one call each (POST access / DELETE access/b1) returning `access`; the enhance callback uses `invalidateAll: false`. Server: the grant answers `index+1` grants; the revoke answers 49 with 1 `scope_key = ANY` read | `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.test.ts`; `PGA` | PASS |
| 4a | 003-4: a readable asset behind 2,000 unreadable newer assets appears on the correct page | `pg_analytics::a_list_page_reaches_readable_assets_past_unreadable_ones` | 2,001 private assets; Bob's first page holds only the shared asset, with no `next_cursor` | `PGA` | PASS |
| 4b | 003-4: 1 listing statement, page size, cursor progression | same | Bob's listing `count("analytics_") == 1`; Alice's page is 100, newest first; walking `after` yields 2,002 titles ending with `shared`; `after=nope` gives 400 | `PGA` | PASS |
| 4c | 003-4: plans against many unrelated kinds/families use the new index with no tenant-wide sort | `queries::analytics::pg_tests::listings_walk_their_index_in_order_however_large_the_tenant` | 60,000 assets over 3 kinds and 50 families: kind=dashboard uses `analytics_assets_listing`; family-4 and `LATEST_FAMILY_DASHBOARD_SQL` use `analytics_assets_family_listing`; no Sort node | `cargo nextest run --locked -p wyrd-sql --lib -E 'test(=queries::analytics::pg_tests::listings_walk_their_index_in_order_however_large_the_tenant)'` | PASS |
| 4d | 003-4: family selection ≤1 summary; view mode fetches no picker | 4c; 2b; `opening a dashboard is one execution…`; dashboard journey | `LIMIT 1` plan on the family index; the loader returns no `charts`; the journey's open is only `POST …/execute`, and the picker `GET …?kind=chart` appears only on Edit | 4c; UI unit; journey (below) | PASS |
| 5a | 003-5: empty and 24-panel opens are 1 backend request and read their root definition once | `ui-pages.test.ts` `opening a dashboard is one execution that answers its definition, typing URL variables on the server`; pg 2a; dashboard journey | UI: `calls` = the one execute; pg: 24 panels = 3 analytics statements (1 root); an empty dashboard gives `count("analytics_") == 1`; journey: `tap.take() == [POST …/execute]` | UI unit; `PGA`; journey | PASS |
| 5b | 003-5: typed variables add no GET | UI unit above | `var.n=42` is sent as `variable_text: {n: '42'}` in the single execute; only a refused execution adds `GET /analytics/assets/board-1` | UI unit | PASS |
| 5c | 003-5: save = one mutation + one execution | dashboard journey; `ui-pages.test.ts` `saving and archiving a dashboard each make one call` | journey: after `Save over r2`, `tap.take() == [PUT /v1/analytics/assets/<id>, POST /v1/analytics/dashboards/<id>/execute]`; duplicate gives `[POST …/<id>/copy, POST …/dashboards/<copy>/execute]`; UI unit: save → `PUT`, archive → `POST …/archive`, one call each | journey; UI unit | PASS |
| 6a | 003-6: 1, 24 identical and 24 distinct placements give constant counts, ≤3 save, ≤4 copy, archive 2 | pg 2a | `[execute, save, copy, archive]` `count("analytics_") == [3, 3, 3, 2]` for all three | `PGA` | PASS |
| 6b | 003-6: exactly one reference INSERT | pg 2a | `[save, copy].count("INSERT INTO wyrd.analytics_asset_references") == [1, 1]` | `PGA` | PASS |
| 6c | 003-6: archived-placement multiplicity and conflict behavior kept | `pg_analytics::an_update_keeps_archived_placements_but_adds_none`, `pg_analytics::saved_assets_persist_as_pinned_immutable_revisions` | rearranging an archived placement → revision 2; adding a second → 409 `WYRD_ANALYTICS_409_ASSET_ARCHIVED`; stale base → 409 | `PGA` | PASS |
| 6d | 003-6: identical inline SQL in an associated definition plans once | `pg_analytics::an_associated_save_plans_each_distinct_query_once` | 3 identical inline panels + 1 distinct give 2 planning reads | `PGA` | PASS |
| 6e | 003-6: family save request count pinned apart from the reload | `ui-pages.test.ts` `saving a Service chart is one create that places it on the family dashboard`; `pg_analytics::a_family_chart_is_placed_on_its_family_dashboard_in_one_request`; Service Charts journey | UI: 1 call, `place_on_family_dashboard: true`; pg: first save creates `checkout charts` with 1 panel, second places panel 2, a query with the flag gives 400; journey: `[POST /v1/analytics/assets, POST /v1/analytics/dashboards/execute]` | UI unit; `PGA`; journey | PASS |
| 7a | 003-7: 21 declared charts over two chunks plus family charts repeating an inline query: 1 analytics request, 1 Service lookup, 1 family selection, 1 Bifrost read for the duplicate | pg 2b; Service Charts journey | 1 POST returns 25 populated panels and `family` holding 1/2/3 placed charts; `[cards, analytics] == [1, 2]` (family selection + chart pins); reads = 25 at every family size; journey: each load `tap.take() == [POST /v1/analytics/dashboards/execute]`, 5 reads, 6 with the family chart | `PGA`; journey | PASS |
| 7b | 003-7: peak read concurrency 4 across the whole composition | `components::analytics::service::tests::panel_reads_never_exceed_the_concurrency_cap` + source | unit: `run_bounded` over 12 reads peaks at exactly 4, each outcome in its own slot. Source: the definition, its batches and the family dashboard are one `groups` slice passed to a single `run_groups` (`service.rs:2275`), which calls `run_bounded` once (`:2422`) | `cargo nextest run --locked -p wyrd-server --lib -E 'test(=components::analytics::service::tests::panel_reads_never_exceed_the_concurrency_cap)'` | **Limit: composition-level runtime peak not pinned.** An integration sampler over the 25-read composition saw a peak of 1 (the test server's reads finish before the next starts), so it could not observe the cap and was removed. The cap is proved at its one shared owner, and the composition reaches it through one call |
| 8a | 003-8: one Card GET and one declaration submission | `ui-pages.test.ts` `editing a declared chart reads the Card once, declares once and stages its file without blocking` | `Cards.connect` spy: `get` ×1, `declareFromPath` ×1, 303 to version 1.3.0 | UI unit | PASS |
| 8b | 003-8: no synchronous filesystem operations; awaited async staging | same + source | the staged file is readable inside `declareFromPath` and is `ENOENT` after the action returns; the action imports only `mkdtemp, rm, writeFile` from `node:fs/promises`, with no `*Sync` call in `cards/detail/+page.server.ts` | UI unit | PASS |

Journey selector: `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'a dashboard reads every panel|a Service Charts tab reads only its exact release'` → 2 passed, 41 skipped.

Merge of `change/wyrd-ui-refresh` at `c76e32a83` (TASK-007 reopen and row limit, TASK-010): the Oracle plan applies `restrict_scan_range` and then the Query workbench `row_limit`; `Analytics::query_of` decides each read through the existing `admit` instead of a second decide helper; `analytics_asset_query` sits beside this task's batch reads; `pg_analytics.rs` drops its own thread-filtered capture for the shared `StatementCapture`; the design section keeps both the batched/family request and Reopen.

### Before and after

Before values are the audit's call-site counts at C = Q = 24 distinct pins and S = 50; after values are the assertions above. Latency is the median of 5 timed runs after one warm-up, measured by the scratchpad script `latency.mjs`. It ran on the same seed against one in-process test server and repository Postgres. Before is the pre-fix server (`d8fe1a381`, whose server code is identical to `ea8f60ea1`) issuing the requests the pre-fix BFF issued; after is this change. Seed: 24 saved queries, 24 charts each pinning one, a 24-panel dashboard of them, 120 more private queries (about 145 assets), 12 accounts already holding read access, and one Service `lat-svc` with 2 declared charts and a family dashboard holding one family chart.

| Page / interaction | HTTP requests before -> after | SQL/Bifrost statements before -> after | Sequential waves before -> after | Measured load latency before -> after |
|---|---|---|---|---|
| Open dashboard (24 distinct pins) | 3 -> 1 | 101 PG (`5+2C+2Q`) + U Bifrost -> 3 PG + U unique Bifrost | 1 (2 with typed `var.*`) -> 1 | 153.89 ms -> 29.37 ms |
| Open empty dashboard | 3 -> 1 | 5 PG -> 1 PG | 1 -> 1 | not measured |
| Range / selection change | 1 -> 1 | 98 PG (`2+2C+2Q`) -> 3 PG; every scan time-pruned | 1 -> 1 | not measured (same execute as Open) |
| Edit (open picker) | 0, picker preloaded on open -> 1 page of charts | 1 listing -> 1 listing | 0 -> 1 | not measured |
| Save dashboard (24 placements) | 4 (PUT + 3 reload reads) -> 2 (PUT + execute) | 55 PG PUT (`6+E+2R`) + 101 reload -> 3 PG PUT + 3 execute | 2 -> 2 | 276.23 ms -> 46.44 ms |
| Duplicate dashboard | 4 -> 2 (copy + execute) | `6+E+2R` + destination -> 3 PG + 3 execute | 2 -> 2 | not measured |
| Archive dashboard | 1 + 3 reload -> 1 + 1 execute | 3 PG + reload -> 2 PG + execute | 2 -> 2 | not measured |
| Dashboard library | 1 -> 1 per page of 100 | 1 SELECT over ≤2,000 candidates, no cursor -> 1 index-ordered listing per page | 1 -> 1 | 9.64 ms -> 8.10 ms (145 assets) |
| Open Share | 1 -> 1 | `2+S` = 52 PG -> 2 PG; the grant read is an index lookup on `auth_role_bindings_by_scope` instead of a Seq Scan over every tenant binding | 1 -> 1 | not measured |
| Grant one account | 2 (mutation + GET) -> 1 | `6+A+S` + per-dependency `3+S`, 2 per insert, + `2+S` -> constant (equal at 1 and 24 dependencies, 1 INSERT) | 2 -> 1 | 1134.42 ms -> 68.50 ms (24 dependencies, 12 existing grants) |
| Revoke | 2 -> 1 | `7+S_before+2·S_after` -> 1 grant read after the delete | 2 -> 1 | not measured |
| Service Charts load (after the header) | `1+B+F` = 3 analytics -> 1 | `2+B+3F+2C+2Q` PG, Service read 3 times -> 1 Card + 2 analytics; one read per distinct query across the composition | 2 (list -> family execute) -> 1 | 145.01 ms -> 121.22 ms |
| Save a Service family chart | 3 sequential (create, GET dashboard, PUT) -> 1 | grows with existing placements -> one server transaction | 3 -> 1 | 75.01 ms -> 26.26 ms |
| Save a declared Service edit | Card GET + declaration -> same | unchanged | 2 -> 2; synchronous temp-file IO -> awaited `fs/promises` | not measured |

### Dashboard journey layout failure

Symptom: `a dashboard reads every panel…` expected panel-3 at y=8 after the table moved to y=1/h=7, but it was saved at y=6. Cause: the editor aside takes a fixed 340px column, which leaves WyrdView 664px wide at 1280. That is under its 720px NARROW threshold. Once WyrdView measured its width it turned editing off and dropped its grips, so the keyboard move/resize never reached the draft. The journey only passed when its key presses beat the first measurement. Fix (`[id]/+page.svelte`): `.work.editing` wraps (`flex-wrap`), `.grid { flex: 999 1 720px; min-width: 0 }` and `.editor { flex: 1 0 340px }`, so the grid keeps at least 720px and the editor wraps below when there is no room. The assertion is unchanged.

### Bifrost managed columns

None applicable. Service scope already filters on the managed `workload_card_uid`/`subject_card_uid` (`restrict_service_population`). The built-in charts already bound the managed time columns, and the new range bound uses each table's declared time column. A `service_name` filter would drop rows from other releases whose subject is a declared component, so it was not added. No membership is rebuilt through trace_id joins, attribute maps or per-row Card lookups.

### Accepted behavior changes

The chart picker shows the first page (100) of charts and reads each older page only when the editor presses More charts (UIPERF r1). A validation failure in any batch fails the whole Service Charts execution. Range bounds apply to dashboard and chart reads, not to the Query workbench. Redundant post-write reads were dropped. The design section (`architecture/wyrd-design.md`, dashboard execution) now states the range bound and the batched/family request.

### Commands

| Command | Result |
|---|---|
| `PGA` with `-E 'test(/pg_analytics::/)'` | 15 passed (includes the change branch's `reopening_resolves_the_query_an_asset_runs_in_one_read`) |
| wyrd-sql scope-index plan test (3c) | 1 passed |
| wyrd-sql plan test (4c) | 1 passed |
| Oracle unit tests (1b) | 2 passed |
| concurrency cap unit (7b) | 1 passed |
| `cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(/^(saved_analytics\|rum)::/)'` | 9 passed |
| `bash -lc 'mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q tests/integration/test_saved_analytics.py'` (after `py:setup`, `build:server`) | 2 passed |
| `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.test.ts` | 61 passed |
| journey selector above (after `ts:build`, `ts:build:testing`) | 2 passed, 41 skipped |
| `mise run fmt`, `lints`, `codegen:check`, `ui:check`, `ts:format`, `ts:lints`, `py:lints`, `docs:check`; `git diff --check` | all clean |

## UIPERF r1 remediation

Record: `review/uiperf-003-r1/TASK-003-R1-bounded-share-and-chart-picker.md`. Reviewed candidate `e48371cea`; merged `change/wyrd-ui-refresh` at `21a88d55d` first (no conflicts).

| Finding | Change |
|---|---|
| FIND-TASK-003-17 | `GET /v1/analytics/assets/{id}/access` takes `ListAssetAccessQuery { after }` and `AssetAccessList` gains `next_cursor` (wyrd-spec; Rust client `access(id, &query)`, Python `access(id, *, after=None)`, TS `access(id, { after })`, CLI `--after`, MCP `{id, after?}`, regenerated `card-types.ts`, docs). `LIST_SCOPE_BINDINGS_SQL` is now one page: `scope_key = $1::jsonb::text`, `b.id > COALESCE($3, nil)`, `ORDER BY b.id LIMIT $4`; `access_of` fetches `LIST_PAGE_SIZE + 1`, returns 100 and names the 100th binding id as the cursor. The unmerged migration `20261126060000` now indexes `(data_tenant_id, scope_key, id)`, matching the page predicate and order. Grant's dependency check no longer reads dependency grant lists: `SUBJECT_SCOPES_SQL` (`subject_scopes`, `Analytics::held`) returns, in one statement per layer, the dependency scopes at which the recipient's own columns hold a binding, at most one row per dependency. Grant and revoke answer the first page. BFF `access` and `charts` forward `after`; the Share drawer appends pages with More grants; the picker keeps its loaded charts and appends the next page with More charts |
| FIND-TASK-003-18 | as above: the picker's `charts` BFF forwards the listing cursor; the page keeps `chartsCursor` and appends without dropping earlier charts or the draft |

| # | Scenario: required observation | Test | Assertion | Selector | Result |
|---|---|---|---|---|---|
| 17a | many unrelated bindings plus more grants than a page: plan uses the migrated index for scope and order; bounded fetch; every grant once | `queries::auth::role_bindings::pg_tests::an_access_list_reads_only_its_scopes_however_many_bindings_the_tenant_holds` | 60,000 other-scope + 150 asked-for bindings, analyzed, tenant connection under FORCE RLS: page plan root is `Limit`, no `Sort`, its only bindings node is `auth_role_bindings_by_scope`; the recipient lookup also reads only through it; LIMIT 101 pages fetch 101 then 50, and keeping 100 per page walks all 150 ids once in id order; the lookup returns exactly the recipient's held scope | `cargo nextest run --locked -p wyrd-sql --lib -E 'test(=queries::auth::role_bindings::pg_tests::an_access_list_reads_only_its_scopes_however_many_bindings_the_tenant_holds)'` | PASS |
| 17b | Share pages through the handler: bounded returned page, cursor progression, constant statements | `pg_analytics::the_access_list_costs_the_same_however_many_accounts_it_names` | 105 grants: each grant answers `min(n, 100)` grants and a `next_cursor` from the 101st; GET at 1 and 105 grants costs the same `[count(""), count("analytics_"), count("scope_key = $1")]`, `[1, 1]` analytics/grant reads; page 1 = 100 with a cursor, page 2 = 5 without; the walk equals the 105 accounts in grant order; `after=nope` is 400 | `PGA -E 'test(=pg_analytics::the_access_list_costs_the_same_however_many_accounts_it_names)'` | PASS |
| 17c | dependency permission past the first page is recognized; no duplicate or omitted grant; refusals exact; revoke updates with one operation | same test, plus existing `sharing_never_publishes_a_private_dependency`, `sharing_dependencies_costs_the_same_however_many_there_are` | granting a chart pinning `shared` to the account whose `shared` grant is on page 2 is 200 with one binding INSERT and page 2 still holds 5 (no duplicate); a recipient without it gets 409 with `details.dependencies == [shared]`; revoking the chart's root grant answers `grants: []`; revoking a `shared` grant answers the first 100 of 104 with a cursor after one grant read. The existing tests keep scope/source/role refusals and 1 vs 24 dependency costs | `PGA -E 'test(/pg_analytics::/)'` | PASS (15) |
| 17d | BFF forwards the cursor; grant/revoke answer the list in one call | `ui-pages.test.ts` `the Share drawer and the chart picker read one page per request, forwarding its cursor`; existing `a grant and a revoke each make one call and answer the access list it returned` | access GET with and without `after=b100` is exactly one backend `GET …/access[?after=b100]`; grant/revoke one call each returning `access` (the drawer replaces its list with it, `invalidateAll: false`) | `mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.test.ts` | PASS |
| 18a | ≥101 readable charts: view makes no picker read; Edit reads one page; an older chart is reachable in one more listing; earlier charts kept; add, save, reopen persists and renders the exact pin | dashboard journey `a dashboard reads every panel…` | Spare is the oldest of 101 charts; open = only `POST …/execute`; Edit = only `GET /v1/analytics/assets?kind=chart`, 100 chart options, no Spare; More charts = one `GET …?kind=chart&after=<cursor>`, 101 options, no More button; adding issues nothing; Save = `PUT` + `POST …/execute`; saved panel-3 pins `{spare.id, 1}` and the Spare region renders | journey selector below | PASS |
| 18b | the picker BFF forwards the cursor | 17d unit test | charts GET with and without `after=c100` is one backend `GET /analytics/assets?kind=chart[&after=c100]` | as 17d | PASS |

Limit: the More grants control in the Share drawer is proved through its BFF and the handler (17b–17d), not by a browser run over 101 real grants.

| Interaction | HTTP before → after | Statements / rows before → after |
|---|---|---|
| Open Share (G grants) | 1 → 1 per page | 2 PG, the grant read fetching all G rows → 2 PG, the grant read fetching at most 101 rows in index order |
| Grant (D dependencies, G_d grants each) | 1 → 1 | per layer one grant read fetching every grant on every dependency (ΣG_d rows) → one recipient lookup returning ≤ D rows; still one binding INSERT; answer is the first page |
| Revoke | 1 → 1 | one grant read of all G rows → one page read of ≤ 101 rows |
| Picker, chart N > 100 | unreachable → 1 listing per page asked for | 1 listing → 1 listing per page; no eager reads |

No latency was measured for this remediation.

Commands (all under `mise exec -- scripts/postgres/with-test-postgres.sh --` where Postgres is needed, `CARGO_TARGET_DIR=<worktree>/target`):

| Command | Result |
|---|---|
| 17a selector | 1 passed |
| `PGA -E 'test(/pg_analytics::/)'` | 15 passed |
| `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.test.ts` (via `ui:check`) | passed (176 UI unit tests) |
| `env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'a dashboard reads every panel'` (after `ts:build`, `ts:build:testing`) | 1 passed, 42 skipped |
| `cargo clippy -p wyrd-sql -p wyrd-server -p wyrd-client -p wyrd-cli -p wyrd-spec --all-targets -D warnings`; `mise run fmt`, `codegen:check`, `ui:check`, `ts:format`, `ts:lints`, `py:lints`, `py:typecheck`, `docs:check`, `check:tenant-isolation`; `git diff --check` | clean |

## UIPERF r2 merge-hold: sharing reads after a write

- Symptom: the full `pg_analytics::` suite failed about 1 run in 3. Each run failed a
  different recipient read straight after a grant or revoke (404 vs 200, 200 vs 404,
  an empty list); every test passed alone.
- Evidence: temporary stderr events around the cache hit/miss, the notification and
  the access commit showed, in every failing test, `access write committed rev=N`,
  then the recipient's `authority hit rev=N-1` about 1 ms later, then `notified rev=N`
  1–10 ms after that. An independent read-only diagnosis reached the same conclusion
  from that trace and diff. The events were removed before commit.
- Cause: a server's `AuthorityCache` learned its own access writes only from its own
  `wyrd_authorization` NOTIFY. A request answered before that notification was
  authorized against the pre-write snapshot.
- Fix site: `AuthorityCache::observe` (`wyrd-auth/src/authority.rs`) is now public.
  The analytics grant/revoke (`commit_access`) and principal access writes
  (`commit_change`) call it with the revision they advanced, after commit. The next
  request misses once and takes the shared read-through. Hits still issue no SQL,
  and other replicas still learn the revision by NOTIFY.
- Open, same class: these writers discard their revision and still rely on NOTIFY
  in-process: the `wyrd-sql` user, service-account, API-key and revocation writers;
  `wyrd-auth` roles, callback and issuance; and platform provisioning.
- Before: 6 failing runs of 21 (runs 3, 4, 8, 10, 12, 21). After: 8 of 8 clean, with
  `scripts/postgres/with-test-postgres.sh -- mise exec -- cargo nextest run --locked -p wyrd-server --run-ignored all --no-fail-fast -E 'test(/pg_analytics::/)'`.
  The principal role journeys passed: `-E 'test(/pg_principal_roles::|components::principals::/)'`, 11/11.

## Verification and handoff

Analytics SQL/server owners, real client journeys on shipped Rust/Python/TypeScript/MCP/CLI surfaces, and production UI browser runner.

Owning lanes: `mise run ui:check`, `mise run test:sql`, `mise run test:bifrost:journey:oracle`, `mise run codegen:check`, `mise run check:tenant-isolation`.
Use the focused subset while iterating, plus applicable format/lint/typechecks and
changed storage/SQL/dependency boundaries from the runbook. Full integrated journey
lanes belong to closeout; do not rerun broad aggregates as a checklist per scenario.
For every new test record its exact supported runner/selector before RED, with
repository-managed services. Do not add benchmarks or weaken gates.

Update owning architecture/contracts and consumed generated/client projections
within this task's scope (REQ-030). UI changes use `$wyrd-ui` and compare actual
production against the approved mock where one exists. New durable/client behavior
requires real user journeys on every surface it ships, not disconnected fixtures.

Return IMPLEMENTED with evidence and behavioral/TDD status to the orchestrator;
that is not task PASS. The orchestrator invokes independent Codex `$wyrd-task-review`
on an immutable candidate. On FIX_REQUIRED, the original implementer uses
`$wyrd-implement` with the review-produced remediation, fixes it in the same worktree,
updates evidence and returns for focused re-review. Do not self-review, merge, push,
spawn a reviewer or rewrite approved behavior. A material ambiguity returns
SPEC_REVISION_REQUIRED with the exact missing decision; ordinary private mechanics
remain implementation-owned.
