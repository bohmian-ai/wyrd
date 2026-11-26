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
- Limit: physical expiry is TASK-009's (REQ-031). Its proof waits on TASK-009's reviewed output, and none was built here.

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

### S03a — Workbench run

Maps: REQ-006.

Browse/filter actual authorized schemas, edit/run/cancel SQL with typed binds, vary range/limit and inspect/export Results/Chart/Details through shared owners. Assert actual bounded results.

Proof owner/tier: Production browser → actual query and analytics APIs → server/Postgres/Bifrost journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence:
- Browser journey `ui-pages.integration.test.ts` "the Query workbench browses the schema, runs one profiled query per Run, and reopens its profile". It uses a real BFF build, `WyrdTestServer`, repository Postgres and Chromium. The journey covers:
  - The schema tree lists every visible namespace. The queried `traces.spans` table is open and marked. Its own fields are listed apart from `Wyrd envelope · 2`.
  - The filter narrows by column (`duration_nano`).
  - Opening `logs.records` describes it once, through `?/describe`.
  - The example binds `$1`/`$2` to the range.
  - Run sends exactly one `?/run` POST. The page shows `✓ success · 1 rows · … · max_rows 1,000` with this tenant's `ui-agent` row only (no `foreign-agent`). Headers are typed (`service_nameUtf8`, …) and the CSV is RFC 4180.
  - Chart (`Chart settings`) and Details (`max_rows 1,000`, CLI line) send no further run.
  - Limit 100 and another example change only URL and local state. `$3` is `bucketFor(RANGE)`.
  - An edited SQL runs through Ctrl+Enter, bounded `max_rows 100`.
  - Cancel during a delayed run shows `Cancelled; no result was kept.` and keeps no rows.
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
AWAITING_DEPENDENCY: TASK-003 owns save and the Service handoff (contract at 24d4f5ea5, not merged here). The History tab stays disabled with the title "Query history is not available yet".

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
  - Cancel is covered under S03a.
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

## Final verification (candidate 8910a6c69)

Recorded on the merged candidate (`change/wyrd-ui-refresh` at 0fcf7c6da merged as 5a148f7d2, then 8910a6c69 for fmt/clippy only):
- `mise run fmt` → pass. `CARGO_BUILD_JOBS=8 mise run lints` → pass. The first run on 5a148f7d2 failed on this task's own code: a missing `;` in `oracle/profile.rs`, and `Duration::from_secs(n * 86_400)` in the `config.rs` retention test, now `from_hours`. Fixed in 8910a6c69.
- Rust tests touched by 8910a6c69: `cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/oracle::profile::tests::/)'` → 4 passed; `-p wyrd-server --lib -E 'test(/query_profile_retention_defaults_overrides_and_validates/)'` → 1 passed; `-p wyrd-tonic --lib` → 38 passed.
- `mise run codegen:check` → pass (5a148f7d2).
- `mise run ui:check` → svelte-check 0 errors / 0 warnings (package and host); vitest 11 files, 127 tests passed (5a148f7d2; 8910a6c69 changes no UI file).
- Browser journeys: `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Query|authenticated traces and spans'` → 3 passed (UI code identical to the candidate).
- `git diff --check change/wyrd-ui-refresh...HEAD` → clean.
- Oracle/SDK/MCP profile journeys: recorded under S01a–S02f, unchanged since.

## Page → queries (Query route)

| Moment | Bifrost reads | Predicates | Concurrency |
|---|---|---|---|
| Load (`+page.server.ts` load) | `bifrost.list_tables`; `bifrost.describe_table` for the table the SQL names; `bifrost.query_profile {request_id}` only when the URL has `request=` | tenant from the session; describe is one table; profile by request id under source rights | one executor batch |
| Run (`?/run`) | exactly one `bifrost.query {sql, params, max_rows, profile:true}` | the user's SQL and binds; `$1`/`$2` are the range, `$3` the bucket; `max_rows` is the Limit; server default deadline | one |
| Profile tab after Run | none: the profile is the run's terminal `profile` | — | — |
| Reload / shared link to a profile | `bifrost.query_profile` once (in the load batch) | request id | batched with load |
| Open a table in the schema | one `bifrost.describe_table` (`?/describe`), cached per table for the page | one table | one |
| Results/Chart/Details tabs, examples, Limit, range, bind edits, graph select/pan/zoom | none (local state plus `replaceState`) | — | — |

The user's query never runs on load. No describe fan-out: other tables are described on expand. Enforced by "Query reads: …" in `ui-pages.test.ts`.

## Mock differences (rulings pending)

1. Envelope: only the 2 correlation fields describe returns (`subject_card_uid`, `run_id`). The mock's 5 managed columns are not in the describe contract.
2. The filter matches table names plus columns of tables already described. Describing every table to filter would be a fan-out.
3. The Profile tab and view have no mock (REQ-026). They follow the board's panel, kv and table idiom.
4. Run and Cancel running state: `Running…` disabled plus `■ Cancel`. The mock shows only the idle Run.
5. SQL and binds are editable (textarea over the highlight; bind inputs are dotted-underlined). The mock is a static rendering.
6. `← Back` shows only when a handoff passed `back=`. The mock has none.
7. Empty, failure, cancelled and missing-recording states are not in the mock. They use the shared `EmptyState`.
8. History is shown disabled. Its save and reopen belong to TASK-003 (S03b). Profile reopen uses `request=`.
9. The authored-SQL `RecordTable` gains typed headers, row numbers, `NULL` and the footer, per the mock. The TASK-004 exact-text assertions were updated to the same semantics: authored names stay raw, with no pills or times.
10. Example SQL is verbatim from the mock. Values and namespaces are real tenant data, not mock sample rows.
11. The range picker label shows the applied absolute range (or a handed-off `$1`/`$2`) where the mock shows `Last 6 hours`.
12. Type names are the server's (`Bool`, `Binary(16)`). The mock shows `Boolean`.

## Shared files touched

Shared Oracle seams, to be checked when integrating with TASK-003:
- `crates/vala/vala-bifrost-redux/src/oracle/mod.rs`: the `OracleBuildConfig.profiles` field and the engine recorder, `prepare_query_attempt` `.recorded_by`, the `classify_one_build` `classified` line, the `run_sql_query` error-path `finish_unopened`, the extracted `query_attribution`, and `authorize_resolved_tables` source permissions. No entry-point signature changed.
- `crates/vala/vala-bifrost-redux/src/oracle/query_stream.rs`: `settle_and_finish_stream` now calls `finish`.

Other shared files:
- `vala-bifrost-redux/src/tables/mod.rs` (BUILTIN_TABLES `query_profiles`)
- `wyrd-server` `scribe_outbox.rs`, `boot/mod.rs`, `state.rs`, `config.rs`, `test_support.rs`, `query/service.rs`, `query/routes.rs`, `query/collect.rs`, `mcp/mod.rs`, `mcp/bifrost.rs`
- `wyrd-spec` `error.rs`, `vala/api.rs` (request-field guard test), the new `vala/query_profile.rs`, and `examples/gen_schemas.rs`
- `scripts/gen_ts_types.py` and generated TS `card-types.ts`, `error-codes.ts`, `index.d.ts`/`.d.cts`
- TS `index.ts` and native `lib.rs`; the Python SDK client/stubs/native; the `wyrd-client` query facade
- `wyrd-queue` `json_result.rs` and `wyrd-tonic` `query_conversion.rs`
- `wyrd-mcp` discovery/connectivity tests and docs `mcp-tools.md`
- `wyrd-testing` `src/server.rs` and `tests/bifrost/oracle/{main,profile,mcp}.rs`
- `architecture/bifrost-design.md` (Read audit and terminal contract) and `architecture/wyrd-security-posture.md` (Resource and retained-data visibility)
- UI package: `packages/ui/src/lib/contract.ts` (`profile` on `bifrost.query`, op `bifrost.query_profile`), `node.ts`, `mcp.ts`, `observe.ts` (`rowsCsv`), `components/RecordTable.svelte` (authored-SQL grid)
- UI host: `src/lib/ui-pages.test.ts`, `src/lib/ui-library.test.ts` (TASK-004 sql-mode assertions), `src/lib/ui-pages.integration.test.ts` (Observe Open in Query handoff plus the Query journeys), the Query route `src/routes/t/[tenantKey]/query/+page.{svelte,server.ts}`; new `src/lib/query-host.ts`, `src/lib/query-profile.ts`, `src/lib/query/*.svelte`
