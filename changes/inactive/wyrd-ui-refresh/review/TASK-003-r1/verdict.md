# TASK-003 r1 verdict

SPEC_REVISION_REQUIRED

The Service population contract needs one explicit decision before acceptance.
Sixteen independently validated defects or evidence gaps also remain within
settled behavior. They are recorded once in findings-validation.md; this verdict
references their stable IDs without redefining the requirements.

## Immutable subject

- Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-003-r1.
- Base: d2b87ea153f82be189d8532e2d4bd497cbc58010.
- Candidate: f5aef60f6f2b62f9100d371046f2615957550040, detached HEAD.
- Reviewed range: git diff d2b87ea15 f5aef60f6, the full cumulative task range.
- Task branch: task/wyrd-ui-refresh/TASK-003.
- Packet: changes/active/wyrd-ui-refresh/.
- Original task: tasks/TASK-003-saved-analytics.md.
- Approved contract: SPEC-wyrd-ui-refresh, spec.md revision 4.
- Integrated predecessors: TASK-001, TASK-009 and TASK-005.
- First full review; no earlier findings or remediation closures are carried forward.

The task's revision-2 frontmatter and per-scenario RED/GREEN mechanics are
historical. Revision 4 and the designated revised workflow govern. Historical
execution records were preserved and assessed as evidence, without requiring
per-scenario TDD order.

## Authority and independent assignments

Authority includes AGENTS.md and applicable nested rules; spec.md revision 4;
the original task; implementation-plan.md, including Orchestrator decisions and
Maintainer hard rules; design/mock/src/; the owning Saved analytics sections of
architecture/wyrd-design.md and architecture/wyrd-security-posture.md; Oracle
population and existing expiration ownership in architecture/bifrost-design.md;
agent_docs guidance; and .agents/skills/wyrd-ui/SKILL.md.

The revised wyrd-task-review/SKILL.md, TESTING.md,
changes/implementation-execution.md and changes/spec-driven-development.md were
read from /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/ as
instructed. The checkout's older execution-order rules were not substituted.
CodeGraph was consulted before source tracing; uncovered exact files were then
inspected directly.

Independent boundary assignments and reports:

- behavior-rev: complete requirement/scenario coverage, assertions, execution
  behavior, validation and ordinary failure paths; task-review-behavior.md.
- UI specialist: approved mock, Service Charts, Dashboards, Query handoff,
  actual query counts, concurrency and browser proof; task-review-ui.md.
- domain-rev: production SQL capability/RLS, authorization, revisions,
  references, sharing/archive/creator lifecycle, population and expiration seam;
  task-review-domain.md.
- repo-rev: HTTP/Rust/Python/TypeScript/MCP/CLI projections, generated contracts,
  required documentation and cross-tier rules; task-review-repo.md.
- ponytail-rev: fresh independent requirement coverage and source validation of
  all proposals, including rejected proposals; findings-validation.md.

Separate invariant, system and maintainer specialists were unnecessary:
the domain assignment covers persistent lifecycle/concurrency and tenancy;
the primary covers failure isolation and proportionality; and the repository
assignment covers cross-tier ownership and mandatory documentation. No new
recovery topology or separate substantial abstraction boundary required another
specialist. All selected reports are present. The orchestrator consolidated the
independent results and did not originate or validate implementation findings.

One focused domain follow-up checked the material population-authority conflict.
A focused primary check independently validated the validator's new execution
subgap concerning the existing four-read-cap test. No new finding was retained
solely on its discoverer's judgment.

## Population authority conflict

REQ-010 and finalized design/observe-rum-dashboards.md:189–201 describe matching
the exact Service workload UID or a directly declared exact component subject
UID. The candidate newly adds architecture/bifrost-design.md:1243–1251 wording
that uses workload matching whenever that column exists, and subject matching
only when the workload column is absent. Oracle implements that precedence.
Managed tables carry both columns.

These choices produce different results for an otherwise authorized row whose
subject is a declared exact component but whose workload UID is null or belongs
to another Service release. The same component may be declared by two releases.
The accepted population-note mock difference approves real dimension names;
it does not explicitly settle this row-selection choice. The candidate's
architecture amendment and 2/4-span test expectations cannot supply missing
approval themselves. The independent authority follow-up found no explicit
maintainer ruling that resolves the conflict.

Required decision: should that row be included by component matching, or excluded
by workload precedence? Align the approved specification and owning architecture
with that decision, then inspect implementation and assertions against it.
Neither widening population nor removing component matching is prescribed by
this review. This is a material contract clarification, not a task-mechanics
failure or an invitation to add coordination machinery.

## Reconciled acceptance matrix

PASS means credible proof for the stated subclaim, not task acceptance. FAIL
references settled validated findings. UNRESOLVED identifies the material
authority conflict. Implementation and assertion paths below are relative to
the repository root; existing scenario IDs remain the acceptance references.

| Requirement / existing scenarios | Implementation and assertion/execution evidence | Result |
|---|---|---|
| REQ-007; S01a/e, positive persistence | wyrd-spec analytics definitions; server Analytics create/get/revisions; SQL immutable revision storage; server integration pg_analytics::saved_assets_persist_as_pinned_immutable_revisions saves all kinds, reopens through start_replica, checks pinned layout and independent copy. Task records server pg_analytics 5/5. | PASS for persistence subclaim |
| REQ-007/030; S01b/c/d/f, structural validation and preview | QueryDefinition validation and server conform; missing-column assertions preserve stored definition, but same-name type/cardinality drift is accepted; malformed multibyte relative ranges panic. See FIND-TASK-003-1 and FIND-TASK-003-2. | FAIL |
| REQ-008; S02a/b, revision conflicts and pins | SQL conditional revision append and exact references; server immutable-revision journey; production dashboard browser journey preserves stale draft, saves over current revision and verifies persisted pins/copy through TS SDK. Recorded browser dashboard PASS 1/1. | PASS for stale-save/pinning/copy subclaim |
| REQ-008/009; S02c/d/e/f, sharing/access/archive | Server Analytics update/check_references/grant; real sharing and archive/recovery journeys assert private-dependency refusal, viewer denial, revocation, preserved archived references and recovery. Every-save permission, new archived duplicate placements and alternate pinned-revision dependencies remain defective: FIND-TASK-003-3 through FIND-TASK-003-5. | FAIL |
| REQ-009; S02e/f, creator lifetime and recovery subclaim | Actual archive/recovery test revokes creator, preserves recipient execution and maintenance history, refuses unshared reader, reassigns maintainer and denies telemetry/create rights. Stale pending prose does not erase these assertions. | PASS for inspected deactivation/recovery subclaim |
| REQ-010; S03a/c/d, exact selection and machine/browser flow | Exact Service resolution, family versus version authority, Oracle scan restriction and real Service browser journey; CTE/join unit proof and selected UID/SQL/binds handoff exist. Union versus workload-precedence contract remains unresolved. | UNRESOLVED |
| REQ-010/001; S03b/S05a, declared charts/editor/mock | ServiceSpec validation, lib/service-charts.ts and ServiceCharts.svelte; real new-version journey covers a no-parameter stat. Typed bindings are replaced on edit, accepted declarations beyond 20 disappear, desktop layout differs without a ruling and required query preview is absent: FIND-TASK-003-6, -7, -11 and -12. | FAIL |
| REQ-011; S04a/b, dashboard layout and typed selections | Closed read-only panel enum, 12-column/24-panel validation, typed QueryDefinition::bind; server journey checks shared range, variable/default/refusal and unchanged definition; browser journey moves/adds/saves/duplicates pinned placements and retains stale draft. Malformed range validation remains covered by FIND-TASK-003-1. | FAIL for complete claim; positive layout/binding proof retained |
| REQ-011 and hard query rule; S04c/d | run_panels/run_bounded, UI load/BFF paths and actual-query dedup assertions. Four-read cap test exists but lacks submitted execution evidence. Repeated pin resolution, serial independent family execution, browser cost aggregation and missing actual-page query/cancellation proof remain: FIND-TASK-003-8 through -10 and -13. | FAIL |
| REQ-030; S01d/S05a, first-class surfaces and repository gates | Shared Analytics handle; HTTP/OpenAPI, Rust, Python, TS, MCP and CLI include unsaved dashboard execution and real journey calls. Python context filters/types and mandatory Rust documentation remain incomplete: FIND-TASK-003-14 through -16. | FAIL |
| REQ-031, integrated predecessor preservation | No TASK-003 Forge/expiration policy owner or new expiry lookup/wait was added to query or ingest. Domain source audit preserves the existing TASK-009 ownership; no new expiration SDK/MCP/UI requirement is assigned to TASK-003. | PASS for TASK-003 seam only |

## Actual query audit

The independent route/action table, source paths, predicates and regression-proof
assessment are in task-review-ui.md. A dashboard POST is an execution request,
not one Bifrost query. Normal Service Charts loading without a family dashboard
runs four fixed Bifrost queries plus distinct declared reads: verification,
gateway usage, signals and metrics. The fixed queries have five table-scan
occurrences because signals reads spans and logs. The loaded declarations are
currently truncated to 20. A family dashboard adds its own distinct prepared
reads, deduplicated only within that execution request.

Dashboard library loads issue no Bifrost query. Opening/rerunning a dashboard
executes its distinct prepared queries with a per-request cap of four; invalid
or denied panels may stop before query admission. Chart preview and Query Run
each submit one SQL query; authored SQL determines its scan count. Editor/layout
operations alone issue no Bifrost reads. User-authored declarations are not
automatically time-filtered; the inspected count fixture intentionally queries
all retained data for the selected Service. Fixed queries bind lower and upper
time predicates, and Oracle installs tenant/Service restrictions before SQL
aggregation. No extra range semantics for authored SQL are invented here.

The repeated-pin metadata path performs 2 + 4P analytics SELECTs for P saved
placements whose charts reference saved queries, before scoped Service reads
and unrelated middleware metadata. Two repeated placements therefore perform
10 such SELECTs rather than six unique definition reads. The Bifrost dedup
does not remove this serial metadata N+1. Family execution also unnecessarily
waits for the independent built-in execution. Browser request-count taps cannot
protect actual per-page Bifrost counts. These issues and the SQL aggregation
boundary are retained under the validated finding IDs above.

## Validation disposition and proportionality

Retained: FIND-TASK-003-1 through FIND-TASK-003-16, with exact source locations,
authority, supported scenarios, evidence and smallest correction boundaries in
findings-validation.md. D4, the proposed denial of a maintainer's direct
definition read after Service-right revocation, is rejected: the security
authority grants maintainer access independently, and an exact-version-scoped
execution checks Service authority first. Rejected proposals create no work.

All retained corrections use existing owners, request-local reuse, ordinary
chart validation/pagination, precise authored types, required comments and
focused proof. No benchmark, cross-request cache, coordination protocol, extra
durable state, generic editor framework or exactly-once guarantee is requested.
UI binding correction preserves existing typed declarations; it does not demand
a new generic parameter editor. Evidence-only gaps do not demand production
changes unless focused tests demonstrate a defect.

No executable remediation packet selects population semantics in this round.
After the material decision is approved, package the settled findings and the
selected population behavior into the smallest authorized remediation scope.
The detailed settled findings remain usable without restarting full discovery.
This first review has no repeated-round convergence assessment.

## Verification and limits

- Supplied candidate-bound lint log:
  /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-003-r1-lints.log;
  inspected ending is Finished followed by exit 0.
- Cumulative git diff --check passed.
- Source, actual assertion bodies and supplied task execution records were
  inspected independently. The task records pg_analytics 5/5, MCP/discovery
  3/3 and dashboard browser PASS 1/1, plus scoped commands and evidence for the
  remaining SDK/CLI/UI journeys. No additional runtime pass is invented.
- Initial mise execution failed writing trust state outside writable roots.
  Task listing subsequently succeeded with temporary MISE_STATE_DIR and the
  explicit checkout trusted path. pnpm and Docker executables are present;
  no service or browser availability failure is asserted.
- No fresh Cargo, Postgres, SDK or browser test suite was executed in this
  review. The task's warm target is outside writable roots; no replacement
  build cache or source/test scaffolding was introduced. Actual gaps in
  submitted assertions/execution evidence are distinguished from this review
  rerun limit in FIND-TASK-003-13.
- The existing cap test needs only a candidate-bound result for its exact
  server library selector, not a new implementation or invented RED history.
- Final HEAD and write-boundary checks preserve the candidate. Only review
  records under review/TASK-003-r1/ were written; no production source, tests,
  packet authority, commits or Git configuration changed.

SPEC_REVISION_REQUIRED
