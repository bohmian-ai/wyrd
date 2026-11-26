# TASK-007 review verdict

FIX_REQUIRED

Task: `changes/active/wyrd-ui-refresh/tasks/TASK-007-query.md`. Approved contract: SPEC-wyrd-ui-refresh revision 4. Review: first attempt, TASK-007-r1; no prior findings or remediation closure.

Immutable subject:

- Checkout: `/home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-007-r1`, detached.
- Base: `64c0668ab3d5f215ec086f8eb940bf74267aafa6`.
- Candidate: `1e377e7a122854d28e9b36ad6c892b3c89adaeb8`.
- Task branch: `task/wyrd-ui-refresh/TASK-007`; direct cumulative `git diff 64c0668ab 1e377e7a1` inspected. Candidate includes the merged change branch; no predecessor outputs are integrated.
- Candidate identity stayed unchanged; only this review directory was written.

## Scope and authority

Assessed assigned REQ-001, REQ-006, REQ-025, REQ-026 and REQ-030, their actual caller-to-result paths, the approved mock and shared consumers. Revision 4 removes Change Requests; revision 3 assigns physical expiration to REQ-031/TASK-009. Task frontmatter's older revision and per-scenario TDD wording do not override the current approved contract and revised workflow.

Authority: root and applicable nested AGENTS.md; spec.md; TASK-007-query.md and its evidence; implementation-plan.md Orchestrator decisions and Maintainer hard rules; architecture/README.md and owning Bifrost terminal/recording, security retained-data visibility and client-model sections; agent_docs topic guides; local wyrd-ui skill. The maintainer-designated revised skill, TESTING.md, changes/implementation-execution.md and changes/spec-driven-development.md were read from `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh`. Required behavioral proof was assessed; historical test ordering was not a gate.

Independent assignments: primary behavior review owns requirement/scenario coverage, workbench/mock behavior, assertions, wire/client consumers, repository rules and maintainability. Domain review owns Oracle capture/settlement, Scribe recording/loss, retained history tenancy/authorization/retention, and production query counts. A fresh validation pass independently checked coverage and every proposal, including actual mock host lifecycle. The calling role only orchestrated. Separate invariant/system/repo/maintainer reviews were unnecessary: lifecycle/security/persistence are covered by domain review and the remaining cross-tier/owner/rule checks by primary review; no new deployment/recovery architecture or separate state machine required another boundary assignment.

Navigation: Query load/action → query-host read planning → Node executor → Bifrost client → server query service/Oracle; Workbench → SqlEditor/SchemaBrowser/ChartBuilder/ProfileView/shared RecordTable. Oracle snapshot/finish → recorder → existing process ScribeOutbox → system.query_profiles → tenant SYSTEM read → creator/history and original-source checks. wyrd-spec terminal → protobuf/JSON projections → Rust/Python/TypeScript/MCP consumers. Details and evidence are in task-review-behavior.md, task-review-domain.md and findings-validation.md.

## Reconciled coverage

| Requirement / existing scenario | Implementation and strongest inspected assertions/evidence | Result |
|---|---|---|
| REQ-001, S05a | Workbench/SchemaBrowser/SqlEditor, ui-pages.integration.test.ts:4624 onward: phone disclosure/keyboard resize; ten width/mode combinations and contained overflow; task records same-width side-by-side review. Accepted mock differences applied. | PASS for reviewed layout/mode/keyboard behavior; Chart lifecycle defect tracked separately below. |
| REQ-006, S03a: schema/results/run/range/limit/export | query-host.ts, Query route, Workbench/shared RecordTable; browser assertions at ui-pages.integration.test.ts:4520–4563,4597–4610 cover server envelope, tenant rows, bounded profiled execution, CSV and terminal views. Query count assertions at ui-pages.test.ts:1719 onward. | FAIL: FIND-TASK-007-1, -2, -3 for typed editing and state preservation. Remaining listed behavior has credible source/assertion/execution coverage. |
| REQ-006, S03a/S05b: cancel | Workbench → run action → node.ts/SDK stream; ui-pages.integration.test.ts:4612–4622 only cancels an intercepted request before admission. | FAIL: FIND-TASK-007-4, evidence gap for accepted-query cancellation. |
| REQ-006, S03b | Shared saved definitions/save APIs and exact Service population handoff belong to unmerged TASK-003. Existing Observe handoff browser assertions cover its current SQL/bind/back path. | UNRESOLVED dependency, not a finding; verify real TASK-003 output after integration. |
| REQ-025, S01a–b | QueryProfile/ProfileGraph and terminal/protobuf/JSON/client projections; actual Oracle distributed journey asserts one attempt, unchanged rows, distinct repeated operators, real stages/metrics, opt-out and no rerun on reopen. Unit graph/estimate coverage plus Rust/Python/TS/MCP assertions and recorded passing focused executions under task S01a–b. | PASS. |
| REQ-025/026, S02a | Oracle finish_unopened/stream settlement and distributed metric snapshot; real held-follower 3-second timeout asserts typed timeout, retained partial coverage/NotCompleted. Unit coverage names missing remote metrics and node truncation. No wait is added for completeness. | PASS for the grouped timeout/partial scenario; this does not substitute for the browser cancellation proof above. |
| REQ-026, S02b: recording and read-time expiry | Value-only recorder → existing bounded Scribe outbox; real journey loses one recording, keeps successful rows/terminal, observes a later witness and missing lost ID; retention journey proves old-hidden/current-visible; configured default seven days. | PASS for this task's recording/read visibility. Physical expiration awaits TASK-009/REQ-031 and is not a finding. |
| REQ-026, S02c–f | service.rs:314–457 enforces creator/history and retained source rights under caller tenant; real journey covers creator/stranger/grant/revoked creator and viewer/narrowed admin payload. | FAIL: FIND-TASK-007-5, silent source-authority overflow bypasses the otherwise correct rechecks. |
| REQ-026, S04a–b | ProfileView/query-profile.ts; ui-pages.test.ts:1781 onward checks ranks, units, unknowns, measured insights, partial coverage and wall versus compute; real browser graph selection/pan/zoom/fit/reopen at integration lines 4565–4592; backend/SDK assertions check redaction and retained equality. | PASS for the reviewed graph/metrics/redaction behaviors. |
| REQ-001/006, S05b: denied/missing/error states | ui-pages.test.ts:1815 onward and real browser denied/missing-profile assertions distinguish result refusal, absent retained profile and unavailable profile; accepted unmocked layouts respected. | PASS except the separately retained cancellation evidence gap. |
| REQ-030 and shared invariants | Typed opt-in/terminal/error contracts, protobuf/JSON collector, shared client and all shipped SDK/MCP projections; generated outputs/stubs/docs/architecture updated; all seven envelope columns projected by server MANAGED_COLUMNS and asserted through SDK/MCP/browser; TASK-004 authored-SQL semantic assertions remain intact. Task records format/lint/codegen/docs/type/boundary checks. | PASS within this task's integrated scope; TASK-003/009 seams remain pending. |
| Maintainer hard rule 2 | Independent query audit in task-review-domain.md traces load/BFF/SDK/server, distinguishes metadata calls from SQL, and inspects predicates, aggregates/concurrency plus query-count regression assertions. | PASS; audit details below. |

## Actual Query read counts

Only the Query route implementation is touched; Observe changes are assertions for an existing handoff. A normal load makes one list and one first-table describe metadata request, zero analytical SQL. Without a recognized first table, it makes only the list request. A request-identity reload adds one profile endpoint call and exactly one internal SYSTEM SQL read, bounded by tenant authority, request-id Bloom predicate, recorded_at partition lower bound and LIMIT 1. It never reruns source SQL. Load operations run concurrently in one executor batch.

Run makes exactly one profiled bounded query; the custom action update disables automatic load invalidation. Malformed runs make zero calls. Table expansion makes one describe per uncached table, with an in-flight cache preventing fan-out/duplicates; shipped example changes reuse the already-described table. Result/chart/details/profile switching, edits, range/limit, export/sort and graph interactions make zero data reads. Cancel aborts the existing stream; cancellation/status controls are lifecycle operations and do not reexecute data SQL.

No N+1, repeated/combinable panel reads, serial independent data reads, missing tenant scope, or browser aggregate substitution was found. Shipped example queries bind timestamp lower/upper predicates and aggregate in SQL. Their approximate p95 is explicitly inexact; verbatim example SQL has an existing accepted ruling. Arbitrary authored SQL cannot be given a forced range predicate without changing its semantics. The query-count regression exists at ui-pages.test.ts:1719; the internal profile SQL count was separately traced at the server owner. See domain report for exact path/predicate accounting.

## Findings and verification limits

Retained findings are FIND-TASK-007-1 through FIND-TASK-007-5, defined once in findings-validation.md. Settled behavior can be corrected within existing owners; no spec revision is required. The remediation record is TASK-007-R1-query-state-and-history.md.

Supplied execution records were checked against actual assertions and source. Candidate `1e377e7a1` modifies task evidence only after `a1f2ec35a`; relevant earlier behavior/proof remains applicable. The final internal field rename has its focused test result recorded. `git diff --check 64c0668ab 1e377e7a1` independently passed.

Independent runtime reruns did not reach assertions: Docker socket access was denied; the focused pnpm Query invocation failed while opening its StoreIndex SQLite database during recursive dependency setup. Initial mise state-directory writes were redirected to temporary state for availability checks. These are setup limits, not product findings or failed behavioral tests. No Cargo build was started; the supplied warm cache is outside writable roots. No source/tests were changed, no commit or push occurred, and no production completion is claimed.

TASK-003 S03b and TASK-009 physical expiry are pending dependency proof, as explicitly directed. They do not cause this verdict. First review: no convergence assessment is needed.
