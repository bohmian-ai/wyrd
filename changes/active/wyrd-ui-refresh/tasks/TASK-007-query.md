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

Evidence: pending implementation.

### S01b — Distinct nodes and stages

Maps: REQ-025.

Profile repeated operator types/distributed work and compare ordinary opt-out. Assert distinct node/stage/edge identities, actual/estimated markers and opt-in behavior.

Proof owner/tier: Oracle/profile unit/seam and real distributed Bifrost query journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02a — Partial terminal

Maps: REQ-025, REQ-026.

Cancel/timeout a profiled query or lose worker metrics. Assert bounded partial coverage/truncation without extending the existing deadline.

Proof owner/tier: Real query/server/Scribe history/authorization journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02b — History lifecycle

Maps: REQ-025, REQ-026.

Persist/reopen/expire a compact profile under configurable seven-day default; fail recording for another successful query. Assert no SQL reexecution/result or plan retention, visible loss and unchanged successful result. Read-time visibility remains owned here; TASK-009 owns physical expiry under REQ-031 using the seven-day deployment-configurable policy. Only the physical-expiry proof waits for its reviewed Forge/policy output.

Proof owner/tier: Real query/server/Scribe history/authorization journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02c — Creator with source rights

Maps: REQ-025, REQ-026.

As creator retaining original table/Card/payload permissions, reopen the profile. Assert access succeeds without executing SQL.

Proof owner/tier: Real query/server/Scribe history/authorization journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02d — Source rights alone denied

Maps: REQ-025, REQ-026.

As another viewer with all source permissions but neither creator identity nor explicit history authority, read the profile. Assert permission denial.

Proof owner/tier: Real query/server/Scribe history/authorization journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02e — Explicit history authority

Maps: REQ-025, REQ-026.

Grant that viewer explicit query-history authority while preserving source rights, then read. Assert successful authorized access without rerun.

Proof owner/tier: Real query/server/Scribe history/authorization journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02f — Revoked source rights

Maps: REQ-025, REQ-026.

Revoke original source permissions for the creator or explicitly authorized reader. Assert denial on either access path, including an administrator label; history authority cannot bypass source checks.

Proof owner/tier: Real query/server/Scribe history/authorization journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03a — Workbench run

Maps: REQ-006.

Browse/filter actual authorized schemas, edit/run/cancel SQL with typed binds, vary range/limit and inspect/export Results/Chart/Details through shared owners. Assert actual bounded results.

Proof owner/tier: Production browser → actual query and analytics APIs → server/Postgres/Bifrost journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03b — Shared save and Service context

Maps: REQ-006.

After TASK-003 integrates, save/reopen query/chart and follow Service Open in Query. Assert real shared definitions and preserved exact population/bindings.

Proof owner/tier: Production browser → actual query and analytics APIs → server/Postgres/Bifrost journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S04a — Graph selection

Maps: REQ-026.

Open Profile for that same run; fit/pan/zoom/select nodes and inspect row-flow/stages. Assert detail identifies the selected executed node.

Proof owner/tier: Execution-document/client and production profiler browser journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S04b — Metrics and redaction

Maps: REQ-026.

Inspect expensive-node ranks and scan/pruning/spill/memory evidence. Assert units, unknown missing, wall versus summed compute, evidence-backed insights and redacted expressions/binds/locators without retained result rows.

Proof owner/tier: Execution-document/client and production profiler browser journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S05a — Keyboard responsive layout

Maps: REQ-001, REQ-006.

Compare Query with the corrected mock at 320/390/768/1000/1440 in both modes. Operate schema disclosure/editor resize by keyboard and assert readable work areas/contained overflow.

Proof owner/tier: UI browser/component proof and visual comparison; missing profiler mock is not claimed as an approved unseen layout.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S05b — Query/profile failure states

Maps: REQ-001, REQ-006.

Exercise denial/error/cancellation and missing recording. Assert independent result/profile status without claiming an unseen profiler layout approved.

Proof owner/tier: UI browser/component proof and visual comparison; missing profiler mock is not claimed as an approved unseen layout.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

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
