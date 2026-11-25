---
id: TASK-002
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 2
obligations: [REQ-001, REQ-005, REQ-030]
start_after: []
review_after: [TASK-003]
---

# Observe Overview and removal of obsolete GenAI navigation

## Outcome and scope

An engineer opens Observe Overview, selects range/Service/environment and follows
coherent signal summaries into existing investigations. Own Overview composition,
server aggregates, navigation removal and its Save as dashboard integration.
Existing Logs/Metrics/Traces continue to work; no second signal implementation.

## Existing owners and connected flow

Reuse `observe/+layout.*`, `observe-host.ts`, `src/lib/server/support.ts` and
`packages/ui/src/lib/observe.ts` signal/query owners. Inputs are authorized canonical
telemetry and one resolved absolute range. Outputs are independently loaded sections,
labelled observed populations and contextual links. TASK-003 supplies saved-dashboard
creation for Overview copies; implement the independent Overview first, then exercise
the real copy API before review. Never use the mock's weighted quantile approximation.

## Ownership and dependencies

Own `wyrd-ui/src/routes/t/[tenantKey]/observe/` Overview/nav and its specific
loaders. TASK-003 owns dashboard routes/components, TASK-008 RUM routes/components.
Coordinate shared Observe layout edits. References: `design/observe-rum-dashboards.md`
Overview section and `design/mock/src/observe/Overview.svelte`.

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

### S01a — Root count

Maps: REQ-005.

Ingest a real root and nested children, then open Overview for that range. Assert a unique observed-root request count without nested-span inflation.

Proof owner/tier: Real Bifrost/client journey plus loader seam tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S01b — Filtered errors and pooled latency

Maps: REQ-005.

Add unequal duration populations and error roots across Services/environments/buckets. Filter Overview and assert aligned populations, pooled percentiles and labelled sampling/coverage rather than averaged quantiles.

Proof owner/tier: Real Bifrost/client journey plus loader seam tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02a — Contextual investigation

Maps: REQ-005.

Change range/Service/environment, reload and navigate Back, then follow trace/log/metric and Service links. Assert URL-preserved investigation context.

Proof owner/tier: Production browser journey and source-authorized server tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02b — Section isolation

Maps: REQ-005.

Revoke one source permission or omit/fail a signal. Assert current scopes, explicit missing/denied states and independently working sections.

Proof owner/tier: Production browser journey and source-authorized server tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03a — Copy Overview

Maps: REQ-005.

With TASK-003 integrated, Save as dashboard and reopen/edit the persisted copy. Assert the real shared analytics API/Postgres definition and viewer execution; built-in Overview stays unchanged.

Proof owner/tier: Browser → actual analytics API/Postgres → dashboard journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S04a — Navigation and visual proof

Maps: REQ-001, REQ-005.

Open Overview and existing signal pages in both modes and narrow/desktop widths. Assert GenAI is absent, existing routes remain usable, missing telemetry is not zero and approved Overview composition is preserved.

Proof owner/tier: Existing UI component/browser runner and visual comparison; retain existing signal proof.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

## Verification and handoff

Observe signal loaders and production UI browser runner; include server/SDK read journeys where a new read contract ships.

Owning lanes: `mise run ui:check`, `mise run test:bifrost:journey:observe`.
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
