---
id: TASK-007
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 2
obligations: [REQ-001, REQ-006, REQ-025, REQ-026, REQ-030]
start_after: []
review_after: [TASK-003, TASK-009]
---

# Query workbench, executed profiles and history

## Outcome and scope

An engineer writes/runs SQL, inspects results/chart/details and the actual
executed operator graph, reopens authorized profile history, and saves reusable
analytics. Own query protocol/profile retention/client and complete workbench UI.
TASK-003 supplies shared definitions/save APIs and structured Service context;
profile/backend/editor work can start before those dependencies integrate.

## Existing owners and connected flow

Reuse Oracle QueryProfile/exec/planner/query stream, distributed metric rewrite,
existing Bifrost query protocol/client, RecordTable/Chart and current query page.
Current fold_plan collapses operator names and cannot provide the required graph;
extend actual execution snapshots, not a hidden Explain/Analyze rerun. The selected
executed plan → bounded terminal QueryExecutionProfile → asynchronous Scribe history
→ UI graph and authorized reopen. TASK-003 output supplies save operations and
Service-population handoff; preserve its minimal Query integration when replacing
the page. See query section of `design/gateway-performance-query.md`, decision 5
and corrected `design/mock/src/pages/Query.svelte`.

## Ownership and dependencies

Own Oracle profile/protocol/history implementation, corresponding client/SDK
projections and `wyrd-ui/.../query/+page.*` workbench/Profile. Reuse shared tables/
charts; TASK-003 owns definition semantics and scan-population restriction. Coordinate
Oracle planning entry points, terminal codecs, outbox/table registries, schema/error
catalogs and generators. No Arrow buffers/results/plan retained for history.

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

### S01a — One execution

Maps: REQ-025.

Profile one actual SDK query and inspect its terminal document/results. Assert actual node facts from one execution without hidden rerun or retained plan/Arrow buffers.

Proof owner/tier: Oracle/profile unit/seam and real distributed Bifrost query journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- Unit/seam: `crates/vala/vala-bifrost-redux/src/oracle/profile.rs` `tests::requested_profile_snapshots_distinct_executed_nodes` snapshots the executed root (`ProfileGraph::of`) after execution. RED, observed before `ProfileGraph::of` existed: `assertion left == right failed: two filters stay two nodes, left: 0, right: 2` (profile.rs:512). GREEN: `CARGO_BUILD_JOBS=8 mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/oracle::profile::tests::/)'` → 4 passed.
- Distributed journey: `crates/wyrd/wyrd-testing/tests/bifrost/oracle/profile.rs` `profiled_query_reports_and_records_its_own_execution` runs on 3 BifrostQuery pods plus 1 BifrostIngest. It asserts exactly one admitted attempt (no rerun), the same rows as the unprofiled run, the Analytical class and actual `output_rows`; reopening equals the terminal document with no attempt or lease advance. The history row holds only the JSON document; no Arrow buffers, result rows or plan are retained (`ScribeWrite::QueryProfile` row in `scribe_outbox.rs`). GREEN: `CARGO_BUILD_JOBS=8 mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test oracle -P journey --run-ignored=all -E 'test(/^profile::|agent_profiles_a_query/)'"` → 4 passed (the 3 `profile::` journeys and the MCP profile journey).
- Surfaces: Rust (`Bifrost::sql_profiled`/`profile`), Python `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/bifrost/test_bifrost_e2e.py -k profiled"` (after `mise run py:setup` and `mise run build:server`) → passed; TypeScript `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/query-bifrost.test.ts -t profiled"` (after `mise run ts:build ts:build:testing build:server`) → passed; MCP `bifrost.query` `profile: true` + `bifrost.query_profile` in `oracle/mcp.rs` `agent_profiles_a_query_and_reopens_it_through_mcp` → passed. All surfaces also assert binds are redacted (`secret_bind_value` absent).
- TDD: the unit RED was observed. The journeys were written after the behavior existed, so they are retained proof, not manufactured RED.

### S01b — Distinct nodes and stages

Maps: REQ-025.

Profile repeated operator types/distributed work and compare ordinary opt-out. Assert distinct node/stage/edge identities, actual/estimated markers and opt-in behavior.

Proof owner/tier: Oracle/profile unit/seam and real distributed Bifrost query journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `requested_profile_snapshots_distinct_executed_nodes` (two FilterExecs stay two nodes with unique ids and parents) and `unrequested_profile_has_no_document` (opt-out yields `None`), RED as in S01a; the same unit test asserts the memory source carries an `estimated_rows` metric with `Estimated` basis beside `Actual` `output_rows` (estimated assertion added after behavior existed: retained proof). GREEN: `CARGO_BUILD_JOBS=8 mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/oracle::profile::tests::/)'`. The distributed journey asserts ≥2 `AggregateExec` nodes, unique node ids, present stages, edges that reference real nodes, `Actual` output rows, and that the unprofiled terminal has no profile (repeated in the Python, TS and MCP journeys). GREEN: `CARGO_BUILD_JOBS=8 mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test oracle -P journey --run-ignored=all -E 'test(/^profile::|agent_profiles_a_query/)'"`.

### S02a — Partial terminal

Maps: REQ-025, REQ-026.

Cancel/timeout a profiled query or lose worker metrics. Assert bounded partial coverage/truncation without extending the existing deadline.

Proof owner/tier: Real query/server/Scribe history/authorization journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `partial_executions_report_their_gaps` (unit) asserts `not_completed`, `distributed_metrics_unavailable` and `node_limit` gaps, truncation counted with `truncated_nodes`, and the coverage `partial`/`unavailable`. RED was observed with S01a. The journey `profiled_query_reports_and_records_its_own_execution` (S02a block, profile.rs) pauses a follower with `arm_execute_pause`, runs a profiled query with a 3 s deadline, and asserts `WYRD_VALA_504_QUERY_TIMEOUT` at that deadline (not extended) and a recorded profile with outcome Failed, coverage not Complete and the `NotCompleted` gap. RED (journey): `profile … was never reopenable` (a pre-first-batch timeout recorded nothing while recording lived in the server stream inspect). Fixed by moving recording into Oracle (`QueryProfile::finish`/`finish_unopened` via the `OracleBuildConfig.profiles` recorder); orchestrator accepted. GREEN: `CARGO_BUILD_JOBS=8 mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test oracle -P journey --run-ignored=all -E 'test(/^profile::|agent_profiles_a_query/)'"`.

### S02b — History lifecycle

Maps: REQ-025, REQ-026.

Persist/reopen/expire a compact profile under configurable seven-day default; fail recording for another successful query. Assert no SQL reexecution/result or plan retention, visible loss and unchanged successful result. Read-time visibility remains owned here; TASK-009 owns physical expiry under REQ-031 using the seven-day deployment-configurable policy. Only the physical-expiry proof waits for its reviewed Forge/policy output.

Proof owner/tier: Real query/server/Scribe history/authorization journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: profile.rs `profiled_query_reports_and_records_its_own_execution`:
- Persist and reopen without rerun, as in S01a.
- Recording loss: `WyrdTestServer::lose_next_query_profile_recording` makes one write fail. The query's rows and terminal profile are unchanged, a later witness query's profile is recorded, and the lost id reopens as `WYRD_VALA_404_QUERY_PROFILE_NOT_FOUND`. The loss is counted through the Scribe outbox loss counters.
- Expiry visibility: `profile_history_hides_profiles_past_retention` overrides the window to 5 s (`set_query_profile_retention_for_test`). The old profile is then NOT_FOUND and the current one is still OK. The default is 7 days (`bifrost.oracle.query_profile_retention_days`, env `WYRD_BIFROST_ORACLE_QUERY_PROFILE_RETENTION_DAYS`), and the read binds a `recorded_at` lower bound.
- GREEN: `CARGO_BUILD_JOBS=8 mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test oracle -P journey --run-ignored=all -E 'test(/^profile::|agent_profiles_a_query/)'"`.
- Physical expiry (r1 FIND-TASK-007-S02b, coordinator ruling B). Forge expires `query_profiles` after the configured `bifrost.oracle.query_profile_retention_days` (default 7), so the physical horizon equals the read window and never undercuts it.
  - Mechanism: one `ForgeConfig.query_profile_horizon` field (default `QUERY_PROFILE_DEFAULT_HORIZON`, 7 days). Boot sets it from the Oracle retention days after any test override. `ForgeExpiration::declaration` consults it only where Forge resolves `query_profiles`' declaration. The server's expiration view (`bifrost/expiration.rs`) reports the same horizon. Config validation now refuses values beyond `ExpirationHorizon`'s 36500-day bound.
  - Journey `forge` `partition_expiry::query_history_expires_after_the_configured_window`. It configures a 10-day window and stages profiles 12, 8 and 1 days old. The view reports owner `deployment` and `{amount:10, unit:"days"}`. One production maintenance pass keeps the 8-day partition, which the 7-day default would remove, and removes the 12-day one. The surviving files are a strict subset of the files before, so the commit was metadata-only.
  - RED: the first run (before boot applied the horizon after the test-support Forge config override) failed `only the partition older than the configured window expired`: left `{1-day}`, right `{8-day, 1-day}`. The 8-day partition was removed under the default.
  - GREEN: `CARGO_BUILD_JOBS=8 mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test forge -P journey --run-ignored=all -E 'test(/partition_expiry::/)'"` → 2 passed (the existing tenant-horizon journey still passes). Unit: `cargo nextest run --locked -p wyrd-server --lib -E 'test(/query_profile_retention/) | test(/resolve_forge_config/)'` → 4 passed; `cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/expir/)'` → 24 passed.

### S02c — Creator with source rights

Maps: REQ-025, REQ-026.

As creator retaining original table/Card/payload permissions, reopen the profile. Assert access succeeds without executing SQL.

Proof owner/tier: Real query/server/Scribe history/authorization journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: profile.rs `profile_history_requires_reader_authority_and_current_source_rights`, "S02c" marker. The creator is a service account with a table-scoped `bifrost_query:read` on `traces.spans` plus an unrelated admission scope, and it reopens via `await_recorded`. The administrator creator reopen is also asserted in the distributed journey. GREEN: `CARGO_BUILD_JOBS=8 mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test oracle -P journey --run-ignored=all -E 'test(/^profile::|agent_profiles_a_query/)'"`.

### S02d — Source rights alone denied

Maps: REQ-025, REQ-026.

As another viewer with all source permissions but neither creator identity nor explicit history authority, read the profile. Assert permission denial.

Proof owner/tier: Real query/server/Scribe history/authorization journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: same journey, "S02d" marker. A viewer holding identical source roles but neither creator identity nor `audit:read` gets `WYRD_VALA_403_QUERY_PROFILE_FORBIDDEN`. The Python, TS and MCP journeys repeat the stranger denial. GREEN: `CARGO_BUILD_JOBS=8 mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test oracle -P journey --run-ignored=all -E 'test(/^profile::|agent_profiles_a_query/)'"`.

### S02e — Explicit history authority

Maps: REQ-025, REQ-026.

Grant that viewer explicit query-history authority while preserving source rights, then read. Assert successful authorized access without rerun.

Proof owner/tier: Real query/server/Scribe history/authorization journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: same journey, "S02e" marker. Granting the viewer `profile_history` (`audit:read`) makes the reopen succeed (`await_outcome(.., None)`), and the read runs no SQL against the source (one bounded SYSTEM read of `query_profiles`). GREEN: `CARGO_BUILD_JOBS=8 mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test oracle -P journey --run-ignored=all -E 'test(/^profile::|agent_profiles_a_query/)'"`.

### S02f — Revoked source rights

Maps: REQ-025, REQ-026.

Revoke original source permissions for the creator or explicitly authorized reader. Assert denial on either access path, including an administrator label; history authority cannot bypass source checks.

Proof owner/tier: Real query/server/Scribe history/authorization journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: same journey, "S02f" marker. Revoking `profile_source` from the viewer (history holder) gives FORBIDDEN, and revoking it from the creator also gives FORBIDDEN. The administrator label is covered too: a profile that read gateway payload is reopened through a narrowed admin user key (ceiling `bifrost_query:read`, `bifrost_table:read`, `audit:read`, so no payload read) and gets FORBIDDEN. GREEN: `CARGO_BUILD_JOBS=8 mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test oracle -P journey --run-ignored=all -E 'test(/^profile::|agent_profiles_a_query/)'"`.

Source sets larger than one document (r1 FIND-TASK-007-5). Truncating the source permissions at `MAX_QUERY_PROFILE_SOURCE_PERMISSIONS` (64) would let history keep admitting a reader after an omitted source was revoked. History now fails closed: `QueryProfile::finish` records the profile only when its distinct source permissions fit one document. Otherwise it logs a warning and still returns the bounded terminal profile, so the query and its live profile are unchanged. No contract or limit changed.
- Unit `oracle::profile::tests::history_records_only_complete_source_permissions`: 63, 64 and 65 distinct Card-family permissions, each seen twice. The document validates and carries min(n, 64); the recorder is called for 63 and 64 and not for 65.
- Journey `profile::profile_history_never_retains_an_incomplete_source_set`: a creator holding 65 Card-family execution reads runs a profiled `verification.results` count. The query succeeds with a 64-permission terminal profile. After an admin's witness query is recorded, both the admin and the creator get `WYRD_VALA_404_QUERY_PROFILE_NOT_FOUND` for the overflowing id.
- Root cause found by that journey: verification row masking (`restrict_verification_rows`) joined a reader's grants as a left-deep OR chain, one nesting level per grant. Planning 65 grants overflowed a 2 MiB worker stack (SIGABRT; passes with `RUST_MIN_STACK=32 MiB`). The grants are now joined as a balanced OR tree (`any_of`), logarithmic depth, same predicate. Masking tests `cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/verification/) | test(/masked/) | test(/oracle::profile::/)'` → 11 passed.
- GREEN: `CARGO_BUILD_JOBS=8 mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test oracle -P journey --run-ignored=all -E 'test(/^profile::/)'"` → 4 passed on default stacks.

### S03a — Workbench run

Maps: REQ-006.

Browse/filter actual authorized schemas, edit/run/cancel SQL with typed binds, vary range/limit and inspect/export Results/Chart/Details through shared owners. Assert actual bounded results.

Proof owner/tier: Production browser → actual query and analytics APIs → server/Postgres/Bifrost journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- Browser journey `ui-pages.integration.test.ts` "the Query workbench browses the schema, runs one profiled query per Run, and reopens its profile". It uses a real BFF build, `WyrdTestServer`, repository Postgres and Chromium. The journey covers:
  - The schema tree lists every visible namespace. The queried `traces.spans` table is open and marked. Its own fields are listed apart from `Wyrd envelope · 7`, which the server grouped in `envelope_fields`.
  - The filter narrows by column (`duration_nano`).
  - Opening `logs.records` describes it once, through `?/describe`.
  - The example binds `$1`/`$2` to the range.
  - Run sends exactly one `?/run` POST. The page shows `✓ success · 1 rows · … · max_rows 1,000` with this tenant's `ui-agent` row only (no `foreign-agent`). Headers are typed (`service_nameUtf8`, …) and the CSV is RFC 4180.
  - Chart (`Chart settings`) and Details (`max_rows 1,000`, CLI line) send no further run.
  - Limit 100 and another example change only URL and local state. `$3` is `bucketFor(RANGE)`.
  - An edited SQL runs through Ctrl+Enter, bounded `max_rows 100`.
  - Cancel during a delayed run shows `Cancelled; no result was kept.` and keeps no rows.
- r1 remediation, FIND-TASK-007-1/2/3. Each bind has its own type select (`string`, `number`, `boolean`, `null`); a boolean is a true/false select, a null input is disabled, and an emptied number is null but stays a number. SQL and bind edits call `replaceState` with the typed `params`, reading nothing. Chart settings are bound to the workbench (`ChartSettings`), so they survive Results and Details. A new run or another example starts the chart again.
  - Browser journey "the Query workbench keeps authored SQL, typed binds and chart settings across reload and views, reading nothing for them". It authors `SELECT $1 AS n, $2 AS b, $3 AS z, $4 AS s …` with `42` number, `true` boolean, null and `"42"` string. The URL holds that SQL and `params=[42,true,null,"42"]` with 0 runs. A reload restores every value and type with 0 runs. One Run returns headers `nInt64`, `bBoolean`, `zNull`, `sUtf8` and the row `42 true NULL 42`, and Details shows `$1 42 $2 true $3 null $4 "42"`. Stat, unit `spans` and title `Typed binds` survive Results and Details, and the run count stays 1.
  - Component test "Query authoring: SQL and typed binds follow the URL without a read, and chart settings outlive a view switch": the last `replaceState` URL round-trips through `readQuery` to the typed binds, the hidden `params` input matches, the chart settings survive a view switch, a picked example resets them, and no `bifrost.query` runs.
- r1 remediation, FIND-TASK-007-4. Browser journey "the Query workbench cancels an executing query: the server settles it, no late result lands, and the next Run answers". It runs a nine-way `traces.spans` cross-join count, waits until the server lists it as admitted or running for this tenant (`Bifrost.running()`), then clicks `■ Cancel`. The status reads `Cancelled; no result was kept.`, the server's running list drops that request id, no rows land afterwards, and the next Run answers `✓ success · 1 rows`. The early-abort case above stays.
- RED: the new UI tests were written after the fixes, so no pre-fix failure was captured for them. The r1 review's reproduction is the RED (bind type fixed by the value, URL unchanged after an edit, chart reset on view switch).
- The existing journeys now address binds with `{ exact: true }`, because `Bind $N` also prefixes `Bind $N type`. The extra select overflowed 320 px (scrollWidth 376) until a bind may shrink to the row (`max-width: 100%`, input `min-width: 0`).
- Observe "Open in Query" (in "authenticated traces and spans") now asserts the editor SQL, `Bind $1` = the Observe range, a rerun with `success · 1 rows`, and `← Back` restoring Observe.
- Query-count regression test `ui-pages.test.ts` "Query reads: the page never runs SQL, a run sends one profiled bounded query, and views read nothing":
  - Load is exactly `[list_tables, describe_table(bifrost.traces, spans)]`, plus `query_profile` once when `request=` is set. No `bifrost.query` runs on load.
  - Run is exactly `[{op:'bifrost.query', sql, params, max_rows:100, profile:true}]` with no deadline (server default 2 h).
  - A malformed run makes 0 calls.
  - Rendering and switching Results, Chart, Details, Profile and node selection add 0 calls.
- Unit test "Query state round-trips through the URL, and an example binds its range": URL state, foreign `back` refused, handed-off binds give the picker's range.
- Commands: `mise run ui:check` (component lane), focused: `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t Query`; `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Query|authenticated traces and spans'` (after `mise run ts:build ::: ts:build:testing ::: build:server`, built once) → 3 passed. Commit 442b79e25 is the pre-merge code; the merged candidate is recorded under Verification.
- Pre-fix failures observed, recorded honestly:
  - First browser run: Observe's Time range dialog showed two `Last 6 hours` buttons. Cause: a handed-off query had exact binds but no range, so the Query picker committed a default `last 6h` into Recent. Fixed in `readQuery`: ISO `$1`/`$2` binds are the shown range.
  - Test-side fixes: a hydration race in a tree read (now polled); a UUIDv4 request id (the server accepts UUIDv7 only); the footer sitting outside the grid region; a duplicate `status` role while running.

### S03b — Shared save and Service context

Maps: REQ-006.

After TASK-003 integrates, save/reopen query/chart and follow Service Open in Query. Assert real shared definitions and preserved exact population/bindings.

Proof owner/tier: Production browser → actual query and analytics APIs → server/Postgres/Bifrost journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
Implemented on TASK-003's real owners: the analytics asset API (`POST /analytics/assets`, `GET`/`PUT /analytics/assets/{id}` with `base_revision`, `GET …/revisions/{n}`) and its `AnalyticsDefinition` query and chart specs. There is no new durable state or route.
- The header's `Save` opens a form with `Save query` and `Save chart` (`… revision` once saved). The route's `save` action (`query/+page.server.ts`) builds the definition through `queryDefinition`/`chartDefinition` in `query-host.ts`:
  - Range-following binds keep their `range_start`/`range_end`/`bucket` roles. Every other bind is a typed `variable` whose default is its exact value.
  - A chart carries its visualization, unit and the query inline.
  - It PUTs the next revision of the reopened asset of the same kind, and POSTs otherwise.
- `asset=` in the address reopens the work. The load reads the asset, and the chart's referenced revision when there is one. It restores the SQL, the binds and the chart settings through `reopened`, and runs nothing. A draft `sql=` in the address overrides the saved SQL but keeps the base revision, so a stale save is refused with 409 and the draft stays on the page and in the address.
- `service_uid` is carried beside `asset`, so a reopened query runs against the same release population.
- History stays disabled with the title "Query history is not available yet".

RED, with only the four implementation files reverted to 7a875f1fb and the new journeys kept: `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'saves its work|Service Charts'` → 2 failed. Both failed at `TimeoutError: locator.click: Timeout 30000ms exceeded … waiting for getByRole('button', { name: 'Save', exact: true })` (lines 5081 and 5700).

GREEN journeys:
- "the Query workbench saves its work as shared queries and charts, reopens them exactly, and keeps a stale draft":
  - Save query → `Saved Span count · query revision 1`. The SDK `Analytics.get` returns the exact SQL and `[{binding: variable, name: p1, value_type: integer, default: 2}]`.
  - `asset=` reopen restores the SQL and typed bind with zero `?/run` requests.
  - An edit saves revision 2. After an SDK update to revision 3, a further save is refused with "saved by someone else since you opened it; your draft is kept". The draft stays in the editor and `sql=`, and the server keeps revision 3 unchanged.
  - Save chart creates a separate shared chart, listed by `Analytics.list({kind: 'chart'})`, with `{visualization: {type: stat, y: spans}, unit: spans, query: {inline: …}}`. Reopening it and running once shows Stat, the unit and the title.
- "a Service Charts tab reads only its exact release…": after S03d's scoped run, saving from the Service handoff stores the handed-off SQL and its exact binds. Reopening with `asset=` and `service_uid` restores both, and the Run reports `chart-desk@2.0.0 · 1 declared component`.
- Service-scoped cancellation, in the same journey:
  - The slow query is admitted or running on the server. `■ Cancel` shows "Cancelled; no result was kept.", the server's running list drops it, and no rows land.
  - The next scoped Run answers 5 rows' count for that release's population.
  - The slow query is a 14-way self cross join of the scoped spans. The recursive CTE used on the unscoped path is correctly refused there by the Oracle ("Oracle refused a Service-scoped query over a table without a population column"), and the population filter keeps statistics from answering the count.
- Unit: `ui-pages.test.ts` "Query save: …" covers the definition and reopen round trips: ranged and variable binds, chart mapping, and the `asset=` URL state with invalid ids dropped.

### S04a — Graph selection

Maps: REQ-026.

Open Profile for that same run; fit/pan/zoom/select nodes and inspect row-flow/stages. Assert detail identifies the selected executed node.

Proof owner/tier: Execution-document/client and production profiler browser journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- Browser journey (same test as S03a):
  - Profile for the same run shows the `request_id` from the run's terminal in `Profile summary`, with `outcome success`. The `?/run` count stays 1.
  - Clicking the second node sets `aria-pressed=true`, and `Selected operator` names that executed node.
  - `Zoom in` changes the graph transform; `Fit` restores it exactly. A pointer drag pans it, and `0` refits.
  - Reload reopens the recorded profile via `bifrost.query_profile {request_id}` (`recorded YYYY-MM-DD…`) without a second run.
- Component test "Query reads…" uses a distributed fixture:
  - Selecting `FilterExec #3, stage 1` shows its kv, `#4 1,000 rows` in-flow and redacted `status_code@1 = ?`.
  - The ranking reads `FilterExec #3 6 µs · 60%`.
- Unit test "Query profile evidence…": `layout` depths are 0–4. The exchange edge is flagged only across the stage boundary.
- Commands: `mise run ui:check` (component lane), focused: `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t Query`; `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Query|authenticated traces and spans'` (after `mise run ts:build ::: ts:build:testing ::: build:server`, built once).

### S04b — Metrics and redaction

Maps: REQ-026.

Inspect expensive-node ranks and scan/pruning/spill/memory evidence. Assert units, unknown missing, wall versus summed compute, evidence-backed insights and redacted expressions/binds/locators without retained result rows.

Proof owner/tier: Execution-document/client and production profiler browser journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- Unit test "Query profile evidence: ranks, statistics, unknowns and insights come from measured values":
  - The ranking uses actual `elapsed_compute` only: shares 0.6, 0.3, 0.1. 2 operators are unreported (unknown, not zero).
  - Scan and pruning families come from actual metrics. Spill and memory are empty, and the page says `Unknown: no operator reported a spill metric.`
  - Insights are exactly: top compute share, `row groups pruned statistics skipped 3 of 4.`, `FilterExec #3 kept 10 of 1,000 input rows.`, and `The planner estimated 5 rows …; it produced 1,000.`
  - A partial profile adds the coverage gap and truncated-node notes.
  - The summary keeps `wall time 20 µs` apart from `summed compute 10 µs`. A history reopen shows `recorded … UTC`.
- Expressions render as the server redacted them (`literals and binds shown as ?`). The profile holds no rows; Results and Profile are independent.
- Commands: `mise run ui:check` (component lane), focused: `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t Query`.

### S05a — Keyboard responsive layout

Maps: REQ-001, REQ-006.

Compare Query with the corrected mock at 320/390/768/1000/1440 in both modes. Operate schema disclosure/editor resize by keyboard and assert readable work areas/contained overflow.

Proof owner/tier: UI browser/component proof and visual comparison; missing profiler mock is not claimed as an approved unseen layout.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- Browser journey at 390×844:
  - The schema folds behind the `Schema and examples` button: `aria-expanded=false`, then Enter makes it `true` and the tree is visible.
  - The `Resize the SQL editor` separator grows by 24 px with ArrowDown.
  - `scrollWidth ≤ 390`.
- "Query matches the approved board at every width in light and dark" asserts `data-mode` and no horizontal overflow after a run, on Results and on Profile, at 320/390/768/1000/1440 × light/dark. With `WYRD_UI_CAPTURE_DIR` set it writes captures.
- Side-by-side (mock | production Results | production Profile) at all 10 width/mode pairs was compared by eye. Production at 1440 and 390 matches the mock's structure, labels, typed headers, row numbers, footer, examples, bind row and status line. The Profile view has no mock and is not claimed as an approved layout.
- Commands: `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Query|authenticated traces and spans'` (after `mise run ts:build ::: ts:build:testing ::: build:server`, built once).

### S05b — Query/profile failure states

Maps: REQ-001, REQ-006.

Exercise denial/error/cancellation and missing recording. Assert independent result/profile status without claiming an unseen profiler layout approved.

Proof owner/tier: UI browser/component proof and visual comparison; missing profiler mock is not claimed as an approved unseen layout.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- Component test "Query failure states: a denied run, a missing recording and an unprofiled failure each say so on their own":
  - A denied run shows `WYRD_PERMISSION_403_DENIED_RBAC` in Results. Profile then shows `No profile is retained for this request` (404 `WYRD_VALA_404_QUERY_PROFILE_NOT_FOUND`).
  - A forbidden reopen shows its code.
  - A failed run with no recording shows `The run returned no profile`.
- Browser journey:
  - An unrecorded UUIDv7 `request=` shows the retained-absent state.
  - A no-role principal sees the schema denied and a Run denied with `WYRD_PERMISSION_403_DENIED_RBAC` in both the status and Results.
  - Cancel is covered under S03a, including a server-executing query (r1 FIND-TASK-007-4).
- Commands: `mise run ui:check` (component lane), focused: `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t Query`; `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Query|authenticated traces and spans'` (after `mise run ts:build ::: ts:build:testing ::: build:server`, built once).

## Verification and handoff

Oracle query/profile owners, real Rust/Python/TypeScript/MCP query consumers as shipped, and production Query browser runner.

Owning lanes: `mise run ui:check`, `mise run test:bifrost:journey:oracle`, `mise run codegen:check`, `mise run check:tenant-isolation`.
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

## r5 remediation verification (TASK-007-R3; merged change/wyrd-ui-refresh at 31cae14b7)

- FIND-TASK-007-7. `writeQuery` now writes `ranged=1` beside the params of authored range-following SQL. `readQuery` honours it: `$1`/`$2`/`$3` resolve from the current range again, and the stale timestamps are never taken as a handed-off range. A manual bind edit still sets `ranged=false`, which writes exact values. Owners are `query-host.ts` `readQuery`/`writeQuery`. A page opened as `?sql=` with no params was already range-following (its Run bound the range), so the existing "Query authoring" assertion now expects the address to say so.
- FIND-TASK-007-9. `loadWorkbench` takes an optional promise of the reopened state. `list_tables` and the optional `query_profile` start at once, and only `describe_table` chains on the restored SQL. The load awaits the asset, the restored state and the reads with one `Promise.all`. A URL carrying draft `sql=` passes no promise, so its whole batch starts immediately. The pinned revision GET stays behind the chart GET in `reopen`.
- FIND-TASK-007-8. "Query saved assets: …" in `ui-pages.test.ts` asserts:
  - an unresolved asset GET with list and profile already started and no describe;
  - after it resolves, exactly one describe of the restored table;
  - the pinned chart's exact two GETs;
  - a refused reopen;
  - one POST and one PUT with exact bodies;
  - zero `bifrost.query` throughout.
  The page-to-queries table has the new rows, including the associated-asset EXPLAIN case.
- RED, with only `query-host.ts` and `query/+page.server.ts` reverted to 3ff8fdfd1:
  - browser `-t 'saves its work'` failed `expected [ 'variable', 'variable' ] to deeply equal [ 'range_start', 'range_end' ]` at the reread after reload and resave (`ui-pages.integration.test.ts:5167`);
  - unit `-t 'Query'` failed at `ui-pages.test.ts:1846` (URL round trip) and `:1874` (`expected [] to deeply equal [ 'bifrost.list_tables', …]`, nothing started before the asset answered).
- GREEN:
  - `mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts` → 48 passed.
  - `mise run ui:check` → svelte-check 0 errors (660 and 1313 files); vitest 14 files, 161 tests passed.
  - `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Query|Service Charts'` → 6 passed, 36 skipped. The save journey now also saves range-following SQL, reopens it, runs it (URL sync), reloads, saves revision 2 and rereads `['range_start', 'range_end']` through `Analytics.get`. The stale-draft, Service reopen and scoped-cancel assertions are unchanged and pass.
  - `CARGO_BUILD_JOBS=8 mise run fmt` → pass. `git diff --check` → clean. No generator input changed.
- `CARGO_BUILD_JOBS=8 mise run lints` → pass. Log:
  ```
  [lints] $ cargo clippy --locked --workspace --all-features --all-targets -- -D warnings
      Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.62s
  [lints] $ cargo clippy --locked -p wyrd-server --bin wyrd-server -- -D warnings
      Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.35s
  ```

## S03b verification (merged change/wyrd-ui-refresh at 7a875f1fb, a fast-forward)

- `mise run ts:build ::: ts:build:testing ::: build:server` → pass. It is needed after the merge for the SDK and testing dist.
- `CARGO_BUILD_JOBS=8 mise run fmt` → pass, no changes. `CARGO_BUILD_JOBS=8 mise run codegen:check` → pass.
- `mise run ui:check` → svelte-check 0 errors; vitest 14 files, 160 tests passed. A `ui-library.test.ts:339` `mark` error seen with plain svelte-check came from a stale `packages/ui/dist` built before the merge. `ui:check` rebuilds it and the error is gone; no source change.
- `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Query|Service Charts'` → 6 passed, 36 skipped.
- `git diff --check` → clean.
- `CARGO_BUILD_JOBS=8 mise run lints` → pass. Log:
  ```
  [lints] $ cargo clippy --locked --workspace --all-features --all-targets -- -D warnings
      Finished `dev` profile [unoptimized + debuginfo] target(s) in 3m 27s
  [lints] $ cargo clippy --locked -p wyrd-server --bin wyrd-server -- -D warnings
      Finished `dev` profile [unoptimized + debuginfo] target(s) in 1m 57s
  ```

## Cancel journey regression (candidate 30acc7289)

Merged `change/wyrd-ui-refresh` at bcf54e2bc (TASK-006 and TASK-004), a fast-forward. The browser journey "the Query workbench cancels an executing query…" timed out clicking `■ Cancel` because the query finished first.

Diagnosis: (b). The count was correct, and the query really executed.
- The tenant fixture has 3 spans (`SELECT count(*) FROM bifrost.traces.spans` → 3). `EXPLAIN ANALYZE` of the nine-way cross join shows eight executed `CrossJoinExec` nodes ending at `output_rows=19.68 K`, with join times in microseconds, and the query returns `19683` = 3^9.
- The "119,683" read from the page is the grid's row number `1` followed by `19,683`.
- Earlier passes were a race: the query finished in about 2 ms, before the Cancel click.

Making the slow query genuinely execute exposed a real defect. RED: with a query that runs, the journey failed `expected true to be false` at the server running-list poll. The server kept executing the query for more than 30 s after `■ Cancel`.
- Cause: SvelteKit's node `getRequest` aborts `request.signal` only when the request body is cut off before it ends. A `?/run` POST whose body has fully arrived never aborts when the browser closes the connection, so the BFF kept reading the stream.
- Fix at the run action (`routes/t/[tenantKey]/query/+page.server.ts`): the run also aborts when adapter-node's `platform.req.socket` closes, through `AbortSignal.any([request.signal, closed.signal])`. The listener is removed when the run settles. `App.Platform` declares `req`.
- Slow query: `WITH RECURSIVE steps(i) AS (SELECT 1 FROM (SELECT 1 FROM bifrost.traces.spans LIMIT 1) UNION ALL SELECT i + 1 FROM steps WHERE i < 1000000000) SELECT count(*) AS steps FROM steps`. Statistics cannot answer it, it materializes little, and it does not depend on fixture size. The Oracle needs a Bifrost table reference, hence the span seed. A probe showed it still `admitted` on the server after 8 s, ending only on cancel. No sleeps were added and no assertions changed.
- GREEN: `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Query'` (after `mise run ts:build ::: ts:build:testing ::: build:server`) → 4 passed. The cancel journey alone passed on 2 further runs.
- `mise run ui:check` → svelte-check 0 errors / 0 warnings (660 and 1293 files); vitest 12 files, 149 tests passed. `git diff --check` → clean.
- `CARGO_BUILD_JOBS=8 mise run lints` at 30acc7289 → pass. Log:
  ```
  [lints] $ cargo clippy --locked --workspace --all-features --all-targets -- -D warnings
      Finished `dev` profile [unoptimized + debuginfo] target(s) in 2m 55s
  [lints] $ cargo clippy --locked -p wyrd-server --bin wyrd-server -- -D warnings
      Finished `dev` profile [unoptimized + debuginfo] target(s) in 1m 29s
  ```
- S03b stays AWAITING_DEPENDENCY on TASK-003.

## r2 remediation verification (candidate f5fa482cd)

FIND-TASK-007-6: the retention bound sat in the API-only branch of `WyrdServerConfig::validate`, so a maintenance target, which runs Forge, accepted 0 or 36501 days. The `ExpirationHorizon::days(..).is_valid()` check now runs on every target before Forge starts, with the error `bifrost.oracle.query_profile_retention_days must be between 1 and 36500`. Maintenance's other API-only exemptions are unchanged. Boot and Forge propagation did not change, so the Forge journey under S02b carries forward.
- `config::tests::maintenance_validation_ignores_api_only_settings` now also asserts that, on the peer-mode maintenance fixture, 0 and `MAX_DAYS + 1` are refused with that setting named, and 1, 2, 7 and `MAX_DAYS` are accepted.
- `CARGO_BUILD_JOBS=8 mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=config::tests::query_profile_retention_defaults_overrides_and_validates) | test(=config::tests::maintenance_validation_ignores_api_only_settings) | test(=config::tests::api_roles_reject_forge_worker_only_validation_bypass) | test(=boot::tests::resolve_forge_config_defaults_match_compiled_defaults) | test(=boot::tests::resolve_forge_config_applies_supplied_overrides) | test(=boot::tests::resolve_forge_config_zero_value_is_rejected_by_validate)'` → 6 passed.
- `mise run fmt` → pass. `git diff --check` → clean. `CARGO_BUILD_JOBS=8 mise run lints` at f5fa482cd → pass. Log:
  ```
  [lints] $ cargo clippy --locked --workspace --all-features --all-targets -- -D warnings
      Finished `dev` profile [unoptimized + debuginfo] target(s) in 22.46s
  [lints] $ cargo clippy --locked -p wyrd-server --bin wyrd-server -- -D warnings
      Finished `dev` profile [unoptimized + debuginfo] target(s) in 8.00s
  ```

## r1 remediation verification (candidate b4e773f88)

Merged `change/wyrd-ui-refresh` (TASK-001 and TASK-009) as d42b5e31b, then c82934049 (FIND-5), b136b91dd (S02b physical expiry), b4e773f88 (FIND-1/2/3/4).
- `mise run fmt` → pass.
- `CARGO_BUILD_JOBS=8 mise run lints` at b4e773f88 → pass. Log:
  ```
  [lints] $ cargo clippy --locked --workspace --all-features --all-targets -- -D warnings
      Finished `dev` profile [unoptimized + debuginfo] target(s) in 3m 41s
  [lints] $ cargo clippy --locked -p wyrd-server --bin wyrd-server -- -D warnings
      Finished `dev` profile [unoptimized + debuginfo] target(s) in 1m 57s
  ```
- `mise run ui:check` → svelte-check 0 errors / 0 warnings (658 and 1264 files); vitest 11 files, 133 tests passed.
- Focused: `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t Query` → 5 passed.
- Browser: `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Query|authenticated traces and spans'` (after `mise run ts:build ::: ts:build:testing ::: build:server`) → 5 passed.
- Oracle profile journeys → 4 passed; Forge partition-expiry journeys → 2 passed (commands under S02b and S02f).

## Final verification (candidate a1f2ec35a)

Recorded on the merged candidate (`change/wyrd-ui-refresh` at 64c0668ab merged as 594c2ab6c, then a1f2ec35a for clippy only):
- `mise run fmt` → pass. `CARGO_BUILD_JOBS=8 mise run lints` → pass. The run on 594c2ab6c failed on this task's code: `clippy::struct_field_names` on `DescribedFields` (every field ended in `_fields`). Fixed in a1f2ec35a by naming them `user`, `correlation` and `envelope`. The internal struct changed; the wire did not.
- `cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=catalog::wire::tests::stored_schema_projection_classifies_every_correlation_column)'` → 1 passed (a1f2ec35a).
- `mise run codegen:check` → pass. `mise run docs:check` → pass.
- `mise run ui:check` → svelte-check 0 errors / 0 warnings (package and host); vitest 11 files, 127 tests passed.
- `mise run py:format`, `py:lints`, `py:typecheck`, `ts:typecheck`, `check:tenant-isolation` → pass (594c2ab6c). The `py:format` reflow of `test_register_a_table_from_a_model.py` is committed in a1f2ec35a.
- Envelope journeys (7363f9bbc; a1f2ec35a renames only internal fields):
  - Rust `wyrd-testing` describe;
  - MCP `agent_discovers_only_authorized_tables_and_layout`;
  - Rust SDK `bifrost_lists_tables_and_describes_on_demand`;
  - Python `-k table_configuration_preserves_versions_and_values`;
  - TS `-t 'table configuration preserves versions and values'`;
  - all pass.
- Browser journeys: `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Query|authenticated traces and spans'` → 3 passed.
- `git diff --check change/wyrd-ui-refresh...HEAD` → clean.
- The Oracle, SDK and MCP profile journeys are recorded under S01a–S02f and have not changed since.

## Page → queries (Query route)

| Moment | Bifrost reads | Predicates | Concurrency |
|---|---|---|---|
| Load (`+page.server.ts` load) | `bifrost.list_tables`; `bifrost.describe_table` for the table the SQL names; `bifrost.query_profile {request_id}` only when the URL has `request=` | tenant from the session; describe is one table; profile by request id under source rights | one executor batch |
| Run (`?/run`) | exactly one `bifrost.query {sql, params, max_rows, profile:true}` | the user's SQL and binds; `$1`/`$2` are the range, `$3` the bucket; `max_rows` is the Limit; server default deadline | one |
| Profile tab after Run | none: the profile is the run's terminal `profile` | — | — |
| Reload / shared link to a profile | `bifrost.query_profile` once (in the load batch) | request id | batched with load |
| Open a table in the schema | one `bifrost.describe_table` (`?/describe`), cached per table for the page | one table | one |
| Results/Chart/Details tabs, examples, Limit, range, bind edits, graph select/pan/zoom | none (local state plus `replaceState`) | — | — |
| Reopen a saved query or inline chart (`asset=`) | 1 analytics `GET /analytics/assets/{id}` (Postgres); Bifrost: `list_tables` and the optional `query_profile`, started alongside the GET; then 1 `describe_table` for the restored SQL's table; 0 `bifrost.query` | tenant and access by the asset API; describe is one table | list/profile overlap the GET; only describe waits for the restored SQL |
| Reopen a chart pinning a saved query revision | 2 dependent analytics GETs: the chart, then `/revisions/{n}` of the referenced query; same Bifrost metadata; 0 `bifrost.query` | exact revision | the revision GET waits for the chart; metadata as above |
| Reopen refused (missing or forbidden asset) | the 1 GET; `list_tables` plus the page's own SQL's describe; 0 `bifrost.query` | — | as above |
| Save new work (`?/save`) | 1 analytics `POST /analytics/assets`; 0 Bifrost | — | one |
| Save a revision, or a stale save refused 409 (`?/save`) | 1 analytics `PUT /analytics/assets/{id}` with `base_revision`; 0 Bifrost, except that a Service-family-associated asset's server-side update plans its bindable query once with a planning-only EXPLAIN (no rows read; 0 if binding fails). New UI saves carry no association. | — | one |

The user's query never runs on load or save. No describe fan-out: other tables are described on expand. Enforced by "Query reads: …" and "Query saved assets: …" (call lists, start order and zero `bifrost.query`) in `ui-pages.test.ts`.

## Mock differences and maintainer rulings

1. Envelope. **Ruling: server owns the grouping.** `describe_table` now returns `envelope_fields`: all 7 managed columns, in stored order, with field ids (`workload_card_uid`, `subject_card_uid`, `run_id`, `sub_principal_id`, `act_principal_id`, `wyrd_request_id`, `wyrd_ingested_at`). The UI groups `Wyrd envelope · 7` from that answer and hardcodes no schema. Projected once in `catalog/wire.rs` `described_fields_from_stored_schema` from `MANAGED_COLUMNS`. Updated:
   - `wyrd-spec` `BifrostTableDescription`;
   - the generated TS `card-types.ts`;
   - the Python `TableDescription`;
   - docs (`write-and-query-custom-data-with-bifrost.md`, `mcp-tools.md`) and `architecture/bifrost-design.md`.

   Journeys asserting the grouping against a real server:
   - Rust `wyrd-testing --test scribe` `describe::described_canonical_and_dynamic_schemas_reach_exact_physical_schema`, for canonical and dynamic tables;
   - Rust SDK `wyrd-ai --test integration` `sdk_client_instantiation::bifrost_lists_tables_and_describes_on_demand`;
   - Python `test_register_a_table_from_a_model.py::test_table_configuration_preserves_versions_and_values`;
   - TypeScript `register-a-table-from-a-model.test.ts` "table configuration preserves versions and values";
   - MCP `wyrd-mcp --test mcp` `discovery::pg_tests::agent_discovers_only_authorized_tables_and_layout`;
   - UI browser "the Query workbench…", which shows the 7 columns under the envelope and none among the fields.

   All passed. Unit coverage: `stored_schema_projection_classifies_every_correlation_column` (envelope = `MANAGED_COLUMNS` order) and the `wyrd-spec` round trip.
2. The filter matches table names plus columns of tables already described. **Accepted.**
3. Profile tab and view with no mock (REQ-026). **Accepted.**
4. Run and Cancel running state. **Accepted.**
5. Editable SQL and bind inputs. **Accepted.**
6. `← Back` only with `back=`. **Accepted.**
7. Empty, failure, cancelled and missing-recording states. **Accepted.**
8. History disabled until TASK-003; profile reopen uses `request=`. **Accepted.**
9. RecordTable authored-SQL mode. **Accepted.** TASK-004's semantic assertions are intact (raw authored headings, no pill, bar, time or error row, sorting in the page, WyrdView panel). Only its exact header and row text changed, for the type line, row number and digit grouping.
10. Example SQL verbatim, real values. **Accepted.**
11. The range picker shows the applied or handed-off range. Data-driven under the standing rule.
12. Server type names (`Bool`, `Binary(16)`). Server data under the standing rule.
13. A type select beside each bind (r1). The mock shows bind values only; the spec's typed binds need a way to choose the type, so each bind carries a small muted select.
14. Save control (S03b). The mock has no Save. `Save` sits in the header beside `⧉ Copy SQL` and opens a one-line form below it (title plus `Save query`/`Save chart`). History stays disabled.

## Shared files touched

S03b: `wyrd-ui` `src/lib/query-host.ts` (`ChartSettings` moved here from `ChartBuilder.svelte`, plus the save/reopen mapping), `src/lib/query/{Workbench,ChartBuilder}.svelte`, `src/routes/t/[tenantKey]/query/+page.server.ts` (`save` action and `asset=` load; the run action is unchanged), `src/lib/ui-pages.test.ts`, and `src/lib/ui-pages.integration.test.ts` (new Query save journey; the TASK-003 Service Charts journey gains the S03b save/reopen and the scoped cancel after S03d).

Shared Oracle seams, to be checked when integrating with TASK-003:
- `crates/vala/vala-bifrost-redux/src/oracle/mod.rs`: the `OracleBuildConfig.profiles` field and the engine recorder, `prepare_query_attempt` `.recorded_by`, the `classify_one_build` `classified` line, the `run_sql_query` error-path `finish_unopened`, the extracted `query_attribution`, and `authorize_resolved_tables` source permissions. No entry-point signature changed.
- `crates/vala/vala-bifrost-redux/src/oracle/query_stream.rs`: `settle_and_finish_stream` now calls `finish`.

Other shared files:
- `vala-bifrost-redux/src/tables/mod.rs` (BUILTIN_TABLES `query_profiles`); `catalog/wire.rs` and `catalog/bifrost_catalog.rs` (describe `envelope_fields`)
- `wyrd-server` `scribe_outbox.rs`, `boot/mod.rs`, `state.rs`, `config.rs`, `test_support.rs`, `query/service.rs`, `query/routes.rs`, `query/collect.rs`, `mcp/mod.rs`, `mcp/bifrost.rs`
- `wyrd-spec` `error.rs`, `vala/api.rs` (request-field guard test; `BifrostTableDescription.envelope_fields`), the new `vala/query_profile.rs`, and `examples/gen_schemas.rs`

r1 remediation, shared seams:
- `vala-bifrost-redux/src/forge/expiration.rs`: one `declaration` method used at the two `table_expiration` call sites (TASK-006 edits these lines too). `forge/compact.rs`: `ForgeConfig.query_profile_horizon`.
- `vala-bifrost-redux/src/tables/{mod.rs,audit/mod.rs,audit/query_profiles.rs}`: `QUERY_PROFILE_DEFAULT_HORIZON` and its re-export.
- `vala-bifrost-redux/src/oracle/mod.rs`: `restrict_verification_rows` joins grants through `any_of` (balanced OR).
- `wyrd-server` `boot/mod.rs` (horizon applied after the test override), `config.rs` (retention bound), `bifrost/expiration.rs` (tenant view reports the configured horizon).
- `wyrd-ui` `ui-pages.test.ts` and `ui-pages.integration.test.ts`; Query route `Workbench.svelte` and `ChartBuilder.svelte`.
- `scripts/gen_ts_types.py` and generated TS `card-types.ts`, `error-codes.ts`, `index.d.ts`/`.d.cts`
- TS `index.ts` and native `lib.rs`; the Python SDK client/stubs/native; the `wyrd-client` query facade
- `wyrd-queue` `json_result.rs` and `wyrd-tonic` `query_conversion.rs`
- `wyrd-mcp` discovery/connectivity tests and docs `mcp-tools.md`
- `wyrd-testing` `src/server.rs`, `tests/bifrost/oracle/{main,profile,mcp}.rs` and `tests/bifrost/scribe/describe.rs`
- `wyrd-client` `bifrost/query.rs` and `observe/tests.rs` fixtures; `wyrd-mcp` `tests/bifrost/mcp/discovery.rs`
- SDK journeys: `sdks/wyrd-sdk-rust/tests/integration/sdk_client_instantiation.rs`, Python `tests/integration/bifrost/test_register_a_table_from_a_model.py` and `tests/typecheck/bifrost_contracts.py`, TS `tests/integration/register-a-table-from-a-model.test.ts`
- Docs: `reference/mcp-tools.md`, `build-and-verify/observe/write-and-query-custom-data-with-bifrost.md`, and the generated `api/errors.md` and `llms-full.txt`, which now list this task's two profile error codes
- `architecture/bifrost-design.md` (Read audit and terminal contract) and `architecture/wyrd-security-posture.md` (Resource and retained-data visibility)
- UI package: `packages/ui/src/lib/contract.ts` (`profile` on `bifrost.query`, op `bifrost.query_profile`), `node.ts`, `mcp.ts`, `observe.ts` (`rowsCsv`), `components/RecordTable.svelte` (authored-SQL grid)
- UI host: `src/lib/ui-pages.test.ts`, `src/lib/ui-library.test.ts` (TASK-004 sql-mode assertions), `src/lib/ui-pages.integration.test.ts` (Observe Open in Query handoff plus the Query journeys), the Query route `src/routes/t/[tenantKey]/query/+page.{svelte,server.ts}`; new `src/lib/query-host.ts`, `src/lib/query-profile.ts`, `src/lib/query/*.svelte`

## UI performance remediation (audit `review/ui-performance-audit/TASK-007.md`; pre-fix ea8f60ea1, fix b595559da)

### Fixes

- **UIPERF-007-1, closed.** `BifrostQueryRequest.row_limit` (`1..=u32::MAX`; wyrd-spec, gRPC field 7, Rust client, TS native and SDK `stream({ rowLimit })`). Oracle `plan_logical` puts it on the plan root as `Limit(0, n)` after the restrict passes and before optimization. The optimizer folds it into a sort's TopK, and a smaller authored `LIMIT` still wins. The workbench Run sends `row_limit: limit` beside `max_rows`. So a Run whose result is larger than Limit now answers its first Limit rows; before, it failed with 413. The collector's row and byte bounds are unchanged.
- **UIPERF-007-2, closed.**
  - Migration `20261126007000_bifrost_tables_fqn_order.sql` adds `(data_tenant_id, fqn COLLATE "C")`. `vala_sql::list_table_page` is one keyset SELECT: prefix as a byte range, `> after`, `ORDER BY`, `LIMIT`, with compact columns only and no layout JSON.
  - `GET /v1/bifrost/tables?prefix&after&limit` (`ListTablesQuery`, maximum 500, `WYRD_SPEC_400_VALIDATION` outside 1..=500) and MCP `bifrost.list_tables` arguments expose the page. With no argument they still return the whole list.
  - The workbench reads one page of `TABLE_PAGE + 1 = 101` on open and shows 100 plus More tables. Enter in the filter posts `?/tables` with `prefix = bifrost.<text>`; More tables posts `?/tables` with `after = <last fqn>`. The local filter still narrows loaded tables and described columns. `namespaces()` now appends in place.
- **UIPERF-007-3, closed.** `GET /v1/analytics/assets/{id}/query` returns `AnalyticsAssetQuery { asset, query }` from one UNION ALL SELECT (`ASSET_QUERY_SQL`). That SELECT joins the chart's current revision, through `analytics_asset_references`, to the exact pinned query revision.
  - Access is decided and audited for the chart and then for the pinned query, each like a direct get.
  - A missing or unreadable reference is 404 with `details.id`, and a dashboard is 400 `WYRD_ANALYTICS_400_INVALID_DEFINITION`.
  - The BFF `reopen` makes that one request.
- **Managed-column ruling.** None applicable. No changed query rebuilds Service, version, environment or Card membership. The journey's bounded-run query filters spans on `start_time_unix_nano` only.
- **Not changed.**
  - The Service-scoped Run branch, inherited from TASK-003, still runs through `/analytics/execute` with its 5,000-row ceiling, as the audit's boundary note records.
  - Surface parity: the Python SDK exposes neither `row_limit` nor table paging, and MCP `bifrost.query` takes no `row_limit`. These are not owed surfaces. The spec names the row limit and table browsing only as Query workbench controls (`spec.md:146-148`, REQ-006: "browse/filter authorized tables … select range/row limit"). REQ-030 asks only to preserve existing SDK/MCP ownership (`spec.md:484`). `agent_docs/agent-surfaces.md:19` says the approved spec names a capability's surfaces. The UI consumer's own path is projected: HTTP, the Rust client, and the TS native and SDK client the BFF calls. MCP `bifrost.list_tables` took the page arguments because its listing is the same route. An MCP agent bounds a query with SQL `LIMIT` and `max_rows`.

### Closure table

| Finding / required proof | Test | Assertion | Selector | Result |
|---|---|---|---|---|
| 007-1: ordered query bounded to Limit | `oracle::tests::row_limit_bounds_the_executed_root` | ordered statement with `row_limit 100` plans `TopK(fetch=100)`; none without | `cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=oracle::tests::row_limit_bounds_the_executed_root)'` | PASS |
| 007-1: grouped example bounded | same | grouped statement's logical plan root `Limit: skip=0, fetch=100` | same | PASS |
| 007-1: smaller authored limit stays smaller | same | authored `LIMIT 5` plans `fetch=5`, never `fetch=100` | same | PASS |
| 007-1: one backend query per Run with the bound | ui-pages.test.ts `Query reads: the page never runs SQL, a run sends one profiled bounded query, and views read nothing` | `ran.calls == [{op:'bifrost.query', sql, params, row_limit:100, max_rows:100, profile:true}]` | `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t 'Query'` | PASS (9 Query tests) |
| 007-1: more than 100 qualifying rows answer at most 100 successfully, one run | ui-pages.integration.test.ts `the Query workbench browses the schema, runs one profiled query per Run, and reopens its profile` | 3 spans × `unnest(range(200))` = 600 rows at Limit 100 → `✓ success · 100 rows · … · max_rows 100`; `runs` has length 3 | `scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'the Query workbench'` | PASS (4 passed); pre-fix the same request is 413 (latency table) |
| 007-2: open reads one bounded listing and only the selected describe | `Query reads: …` | `opened.calls == [{op:'bifrost.list_tables', limit:101}, {op:'bifrost.describe_table', bifrost.traces/spans}]` | vitest selector above | PASS |
| 007-2: more tables than a page → bounded rows and a next page | ui-pages.test.ts `Query tables: the schema browser reads one bounded page per opening, search or next page` | 101 listed → 100 table items, no `t100`, More tables shown; 3 listed → no More tables | vitest selector above | PASS |
| 007-2: search and next page are exactly one listing request each, no auto-pagination | same | two `?/tables` actions → exactly `[{prefix:'bifrost.traces.', limit:101}, {prefix, after:'bifrost.traces.spans', limit:101}]` | vitest selector above | PASS |
| 007-2: browser search issues one request per submit | `the Query workbench browses …` | Enter on `traces.` → 1 POST `?/tables`, tree drops `logs`; empty Enter → 2nd POST, `logs` back | browser selector above | PASS |
| 007-2: one bounded SELECT, cursor, byte order, tenant isolation, index range | vala-sql `pg_olap_catalog::pg_tests::table_page_is_one_bounded_tenant_range_in_byte_order` | limit 2 → `[Spans, events]`; after `events` → `[spans]` (excludes `bifrost.tracesx.*` and the other tenant's row); unbounded prefix → all 5 in byte order; `EXPLAIN` of the page predicate uses `bifrost_tables_fqn_bytes_idx` with no Sort | `scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p vala-sql --test integration -E 'test(table_page_is_one_bounded_tenant_range_in_byte_order)'` | PASS |
| 007-2: HTTP/Rust SDK page and limit refusal | wyrd-ai `verify_in_real_time::retired_verification_contracts_are_refused` | `bifrost.verification.` pages of 1 then `after` cover the namespace's listing exactly in name order; limit 501 → `WYRD_SPEC_400_VALIDATION` | `scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(retired_verification_contracts_are_refused)'` | PASS |
| 007-2: MCP page | wyrd-mcp `discovery::…::agent_discovers_only_authorized_tables_and_layout` | `{prefix:'bifrost.bifrost.', limit:1}` → exactly 1 entry in `bifrost.bifrost`; unknown keys still invalid params (query.rs refusals) | `scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-mcp --test mcp --run-ignored=all -E 'test(/discovery::\|query::/)'` | PASS (13) |
| 007-3: exactly one resolved-asset request, no revision follow-up, one describe, zero `bifrost.query` | ui-pages.test.ts `Query saved assets: reopening reads the asset beside the table list and profile, describes the restored SQL, and a save writes once` | api calls `== ['GET /analytics/assets/{id}/query']`; executor ops `== [list_tables, describe_table]`; no `bifrost.query` | vitest selector above | PASS |
| 007-3: exact old revision, forbidden reference, unreadable chart, unknown id, dashboard | wyrd-server `pg_analytics::reopening_resolves_the_query_an_asset_runs_in_one_read` | pinned chart returns rev-1 SQL after the query moved to rev 2; bob unreadable → 404; dependency grant → 200; revoked query grant → 404 `details.id == q`; unknown → 404 `WYRD_ANALYTICS_404_ASSET_NOT_FOUND`; dashboard → 400 | `scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --test integration -E 'test(/pg_analytics::/)'` | PASS (7) |
| 007-3: the reopen is exactly one analytics SELECT, apart from auth and transaction statements | wyrd-server `pg_analytics::reopening_resolves_the_query_an_asset_runs_in_one_read` | `StatementCapture::installed(&["analytics.asset.query"])` records sqlx statements inside the handler span (auth middleware runs outside it). `take_touching(&["wyrd.analytics_asset"])` around the pinned-chart GET has `len() == 1` and starts with `SELECT` (BEGIN/tenant bind/COMMIT excluded) | `scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --test integration -E 'test(/pg_analytics::/)'` | PASS (7). Revert check: a second `analytics_asset_query` call added temporarily to `Analytics::query_of` failed the assertion with `left: 2, right: 1` at `pg_analytics.rs:1019`; the line was then removed and the test passes |
| 007-3: another tenant's asset is not found and leaks nothing | same test | carol in tenant `rq-other` opens her own query (200). Alice opening carol's asset id, and carol opening alice's pinned chart, each → 404 `WYRD_ANALYTICS_404_ASSET_NOT_FOUND`, `details == {"id": <asked id>}`, no `asset`/`query` key, and the body holds neither the foreign SQL nor the chart's table | same selector | PASS |
| 007-2: one table page is one bounded SELECT, apart from auth and transaction statements | wyrd-testing server `query::table_page_is_one_bounded_catalog_statement` | `StatementCapture::installed(&["bifrost.table.list"])`; for `GET /v1/bifrost/tables?prefix=bifrost.datasets.<p>&limit=2` and then `&after=<2nd fqn>`, `take_touching(&["vala.bifrost_tables"])` has `len() == 1` and contains `LIMIT`; the pages are `[p0, p1]` then `[p2]` | `scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all -E 'test(table_page_is_one_bounded_catalog_statement)'` | PASS |
| Shared capture still pins TASK-009's listing | wyrd-testing server `expiration::expiration_listing_pages_through_every_table_once` (capture moved to `wyrd_testing::StatementCapture`) | one expiration-domain statement per page and per write, unchanged | `… --test server -P journey --run-ignored=all -E 'test(expiration_listing_pages_through_every_table_once)'` | PASS |
| Surface parity for `row_limit` and table paging | none: not an owed surface | Python and MCP `bifrost.query` are not named for this capability; see the parity note under Not changed (`spec.md:146-148`, `spec.md:484`, `agent_docs/agent-surfaces.md:19`) | — | Cited, not projected |

### Before / after

Counts follow the audit's conventions: BFF → backend HTTP, application SQL, describe = 3 SELECTs. "Before" counts come from the audit's source derivation, confirmed by the request assertions the pre-fix tests made (`pinned.calls`/`api.mock.calls`). "After" counts come from the request-count tests above. Latency was timed with Playwright `page.request` against the BFF, the seeded `wyrd-server` and Postgres, at ea8f60ea1 and at b595559da: 1 warm-up, then the median of 5. The seed was the browser-journey fixture tenant alone: 17 visible Bifrost tables and 3 spans in RANGE. The timing test was added temporarily and not committed.

| Page / interaction | HTTP requests before -> after | SQL/Bifrost statements before -> after | Sequential waves before -> after | Measured load latency before -> after |
|---|---|---|---|---|
| Query open (default example) | 2 -> 2 (list ∥ describe) | 4 SELECT, listing unbounded -> 4 SELECT, listing `LIMIT 101` | 1 -> 1 | 87.2 ms -> 72.6 ms |

| Page / interaction | HTTP requests before -> after | SQL/Bifrost statements before -> after | Sequential waves before -> after | Measured load latency before -> after |
|---|---|---|---|---|
| Reopen chart pinning a saved query | 4 -> 3 | 8 SELECT -> 5 SELECT | 3 (chart → revision → describe) -> 2 (resolved read → describe) | 101.2 ms -> 67.1 ms |

| Page / interaction | HTTP requests before -> after | SQL/Bifrost statements before -> after | Sequential waves before -> after | Measured load latency before -> after |
|---|---|---|---|---|
| Run, 600 qualifying rows, Limit 100 | 1 -> 1 | 1 Bifrost, unbounded production, ends 413 -> 1 Bifrost, root limit 100, 100 rows | 1 -> 1 | 95.0 ms (413 too large) -> 77.6 ms (200, 100 rows) |

| Page / interaction | HTTP requests before -> after | SQL/Bifrost statements before -> after | Sequential waves before -> after | Measured load latency before -> after |
|---|---|---|---|---|
| Schema search submit / More tables | 0 (local filter over the whole list) -> 1 | 0 -> 1 bounded SELECT | 0 -> 1 | n/a (no action before; the pre-fix POST is 404) -> 57.2 ms |

At 17 tables the listing's size does not dominate open latency. The bound matters as table count grows.

### Commands

- `mise run codegen:regen` → wrote 834 wire types. `mise run codegen:check` → pass.
- `cargo check --locked --workspace --tests` → pass. `mise run fmt`, `mise run ts:format` → clean. `mise run lints` → pass after merging a duplicate match arm and naming `ListTablesQuery::default()`. `mise run ts:lints`, `mise run ts:typecheck` → pass.
- `mise run ui:check` → 14 files, 169 tests passed. Vitest `-t 'Query'` → all Query tests pass.
- `mise run ts:build ::: ts:build:testing ::: build:server` → pass. Browser `-t 'the Query workbench'` → 4 passed. `-t 'Query matches the approved board'` → 1 passed.
- `scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-spec -p wyrd-client -p wyrd-tonic -p vala-bifrost-redux -p vala-sql -p wyrd-server --lib` → 2926 passed, 22 failed.
  - No failure is in a file this change touches.
  - 21 are `vala-bifrost-redux scribe::*` (`accepted rows are not meterable: a batch has no wyrd_ingested_at column`).
  - 1 is `wyrd-server mcp::gateway::tests::gateway_catalog_annotates_every_administration_operation` (`no entry found for key`).
  - The wyrd-spec request-field pin `query_terminal_projects_path_without_request_selector` was updated for `row_limit` and passes.
- pg lanes listed in the closure table → pass. `mise run docs:generate` regenerated `llms-full.txt` for the MCP tool row.
- Gap closure (after merging change/wyrd-ui-refresh at 09af99829). TASK-009's private capture moved to `wyrd_testing::StatementCapture`. The list and reopen handlers gained the spans `bifrost.table.list` and `analytics.asset.query`. `mise run fmt` → clean. `mise run lints` → pass. The `pg_analytics::` selector → 7 passed. The wyrd-testing `server` journeys `table_page_is_one_bounded_catalog_statement` and `expiration_listing_pages_through_every_table_once` → 2 passed. The 22 library failures above are left to the coordinator.
