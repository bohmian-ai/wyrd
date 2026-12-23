# TASK-003 r2 verdict

FIX_REQUIRED

The population correction and the implementation fixes are closed. Two prior
findings remain partially closed: the Dashboard page lacks actual Bifrost
query-count regression assertions, and several closed Python analytics shapes
remain broad dictionaries. Their complete retained definitions are recorded
once in findings-validation.md. No new finding or specification decision is
introduced.

## Immutable subject and authority

- Checkout: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-003-r2.
- Candidate: 1ca8045d7b6c155ad6387d9438d431d29d31eb96, detached HEAD.
- Cumulative task base: bcf54e2bcf82007d0e020af2151313c19cdea55d.
- Prior candidate: f5aef60f6f2b62f9100d371046f2615957550040.
- Task branch: task/wyrd-ui-refresh/TASK-003.
- Original task: changes/active/wyrd-ui-refresh/tasks/TASK-003-saved-analytics.md.
- Approved contract: SPEC-wyrd-ui-refresh, spec.md revision 4.
- Integrated predecessors: TASK-001, TASK-004, TASK-005, TASK-006, TASK-007,
  TASK-009.

The cumulative range is git diff bcf54e2bc 1ca8045d7. The remediation comparison
is git diff f5aef60f6 1ca8045d7, interpreted with the subsequently merged
predecessors; their unrelated changes are not reopened as TASK-003 discovery.
Prior records remain at review/TASK-003-r1/. The original review returned
SPEC_REVISION_REQUIRED and did not prescribe population semantics in a
remediation task. The maintainer subsequently settled the union without a
spec revision and directed the bounded fixes recorded in the task's r1
remediation section.

Authority comprises AGENTS.md and applicable directory rules, approved spec,
original task, implementation-plan.md hard rules and Orchestrator decisions,
owning Saved analytics sections of architecture/wyrd-design.md and
architecture/wyrd-security-posture.md, Oracle scope and expiration ownership
in architecture/bifrost-design.md, agent_docs/maintainer-style.md and the UI
skill. The revised review skill, TESTING.md, changes/implementation-execution.md
and changes/spec-driven-development.md were read from the maintainer-designated
wyrd-ui-refresh checkout. Historical task revision-2 frontmatter and strict
RED/GREEN ordering do not supersede revision 4 or current proof requirements.

## Independent coverage

One fresh ponytail-rev performed the focused remediation review, covering
prior closure, changed owners and affected callers, assertions, execution
evidence, UI mock alignment, query counts, authorization/persistence and
client projections. Its reports are findings-validation.md and
review-summary.md. The latter contains the complete route/action query table
and navigation of affected owners. The orchestrator consolidated these
independent conclusions without originating or validating source findings.

No additional specialist was selected: the bounded fixes use previously
reviewed owners and introduce no new security, persistent-data, lifecycle,
failure-recovery or abstraction boundary. The remediation reviewer directly
checked exact revision traversal, TenantConn transactions, request-local
memoization and Oracle population. Valid unchanged primary and specialist
evidence from r1 is carried forward. No new blocker required separate focused
validation. This follows the revised skill's single-reviewer remediation path.

## Reconciled acceptance matrix

Rows reference existing requirements/scenarios and reuse prior source-backed
proof where unchanged. Passing rows do not imply task acceptance.

| Requirement / scenarios | Implementation and assertions/execution evidence | Result |
|---|---|---|
| REQ-007; S01a/e | Analytics create/get/revisions, TenantConn immutable storage; saved_assets_persist_as_pinned_immutable_revisions reopens through start_replica and verifies stored definitions and pins. Valid r1 proof carried forward. | PASS |
| REQ-007; S01b/c/d/f | RangeSpec::resolve rejects malformed ASCII/multibyte ranges without byte slicing; conform validates column types and stat cardinality. Spec/unit negatives and pg_analytics unsaved-definition/structural-save assertions cover refusal and unchanged stored definitions. FIND-1/2 closed. | PASS |
| REQ-008; S02a/b | Conditional revision append, exact reference resolution, browser stale-draft retention, explicit pinned updates and independent copy. Valid prior server/browser proof carried forward. | PASS |
| REQ-008/009; S02c/d/e/f | update checks current save authority; check_references counts retained archived pins; grant traverses exact asset/revision pairs. Real pg_analytics tests refuse manager save without data authority, reject added archived placement, and identify/share an older private dependency. FIND-3/4/5 closed. | PASS |
| REQ-009; S02d/e/f | Viewer-authorized execution, creator deactivation, maintenance recovery without telemetry rights and revocation remain covered by prior real journeys and unchanged owners. | PASS |
| REQ-010; S03a/c/d | Oracle restrict_service_population installs one workload OR exact-component predicate per scan. Both-column test keeps rows 1/2/4; connected browser population expectations are 4/5/3; scoped Query handoff retains exact UID, SQL and binds. Population closed under explicit ruling. | PASS |
| REQ-001/010; S03b/S05a | editedBindings preserves declared typed binds or refuses unsupported SQL edits; chartsDefinitions batches all declarations at 24 panels; ServiceCharts uses mock proportions and shared scoped preview. Boundary tests, browser version/binding/schema assertions and recorded light/dark captures support FIND-6/7/11/12 closure. | PASS |
| REQ-011; S04a/b | Read-only panel allowlist, 12-column/24-panel validation, typed range/variables and pinned placements; prior real server/browser save/reopen/duplicate/layout proof remains valid. | PASS |
| REQ-011 and hard rule 2; S04c | run_panels memoizes exact chart/query pins and identical reads, with cap four; loadCharts starts family execution independently. Repeated-pin integration assertions and recorded cap-test execution close FIND-8/9 and the cap subgap. | PASS for these subclaims |
| REQ-011 and hard rule 2; S04c | Service browser counts 5/6 and preview 1 are added, but the connected Dashboard journey still measures only HTTP requests rather than actual Bifrost reads. FIND-TASK-003-13 remains partially open. | FAIL |
| REQ-011; S04d | Previously reviewed failure isolation and cancellation implementation remain carried forward. The maintainer rejected additional in-flight supersession proof; no such obligation is reinstated. | PASS within narrowed review scope |
| REQ-030; S01d/S05a | HTTP/Rust/Python/TS/MCP/CLI shared analytics, including unsaved execution, retain real shipped-surface proof. Python list forwards exact release/family/kind filters with real release-only reader proof. Required rustdoc corrections are present. FIND-14/16 closed. | PASS for these subclaims |
| REQ-030; Python authored projections | Definition/create/update/execution shapes are now precise; sharing, copy, maintenance, revision/reference/access envelopes remain incompletely typed. FIND-TASK-003-15 remains partially open. | FAIL |
| REQ-031; integrated seam | Existing TASK-009 Forge/expiration ownership remains; TASK-003 adds no expiration lookup/wait to ingest/query and no separate policy surface. Prior seam evidence remains applicable. | PASS |

## Query audit and proportionality

The independently traced route table is in review-summary.md. Service load and
range changes run four fixed queries plus distinct declared reads per batch;
family panels execute separately and concurrently when their list resolves.
Dashboard open/range runs distinct prepared panel reads, capped at four
concurrently; its current two-panel identical-SQL fixture requires one read.
Libraries and local editor/layout actions perform no data queries. Preview
and scoped Query Run each submit one query. Saves/copies add their normal
destination reload; associated SQL may require EXPLAIN planning.

Fixed Service SQL has lower/upper time predicates and SQL aggregation; Oracle
retains tenant authority and applies Service scope before joins/aggregation.
Authored SQL retains its own range semantics. Exact pins now resolve once per
request rather than per placement; no cross-viewer result cache exists. No
additional fan-out, missing tenant predicate, inexact aggregate or unjustified
machinery was retained. The accepted bucket cost sum is not reopened.

FIND-10 is rejected. FIND-13 is limited to missing query-count assertions;
FIND-15 is limited to precise types for shapes this task added. Accepted mock
differences remain accepted. No generic fixture framework, coordination
protocol, durable state, new cancellation protocol or benchmark is requested.

## Verification, limits and convergence

- Supplied candidate-bound lints log at
  /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-003-r2-lints.log
  ends with Finished and exit 0.
- Cumulative git diff --check passes.
- Actual assertion bodies, task per-finding evidence, merge notes and valid
  prior execution records were independently inspected. No fresh runtime
  pass is inferred from source inspection.
- Initial mise invocation could not write trust state outside the sandbox.
  A focused UI test attempt subsequently failed during pnpm workspace setup
  because its SQLite store could not open. It did not execute tests. These
  setup limits are not product findings.
- No fresh Cargo, Postgres or browser pass is claimed. The supplied evidence
  is usable within the explicitly reported limits.
- TASK-007's known Query cancellation failure is excluded. Integrated MCP
  discovery order uses gateway.get_capture_policy before gateway.get_status.
- HEAD and production/test source remain unchanged; writes are confined to
  this review directory. No commit, push or Git configuration change occurred.

This is the first remediation review. It converges to two incomplete fixes,
not fix-induced regressions, missed new defects or expanded expectations.
The bounded continuation is TASK-003-R2-query-proof-and-python-shapes.md:
connected Dashboard count assertions and authored Python stub completion.

FIX_REQUIRED
