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

Evidence: pending implementation.

### S03b — Declared and recorded charts

Maps: REQ-010.

Register optional ServiceSpec.charts and actual metrics; render built-in, observed and declared charts through the shared renderer. Edit the declaration through a new-version flow without mutating its old version.

Proof owner/tier: Real Service SDK/Oracle/Bifrost journey and browser Service Charts/Query handoff;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03c — Scoped scans

Maps: REQ-010.

Run charts across data from multiple Service versions/components, including CTEs/joins. Assert exact selected population intersected with viewer authority and refuse unsupported-source attachment.

Proof owner/tier: Real Service SDK/Oracle/Bifrost journey and browser Service Charts/Query handoff;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03d — Query handoff

Maps: REQ-010.

Open a scoped Service chart in the existing Query page using this task’s minimal handoff support. Assert the structured population/bindings stay visible and enforced without changing source permissions.

Proof owner/tier: Real Service SDK/Oracle/Bifrost journey and browser Service Charts/Query handoff;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: the Query page reads `service_uid`, shows the population rule, and runs the SQL as a draft saved query through `POST /v1/analytics/execute` with its binds as typed `variable` defaults and `selections.scope.service_uid`. The server applies the Service-scoped population at every scan on top of the viewer's authority; the result shows the resolved Service and component count. The unscoped path is unchanged. Browser proof from a Service chart waits for TASK-001's Service Charts host (the link source); server-side scope enforcement is S03c (TASK-001-dependent). No RED recorded: written before its consumer exists.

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

Evidence: pending implementation.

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
