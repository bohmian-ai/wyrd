---
id: TASK-006
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 2
obligations: [REQ-001, REQ-020, REQ-021, REQ-022, REQ-023, REQ-024, REQ-030]
start_after: []
review_after: [TASK-009]
---

# Platform metrics, private server diagnostics and dashboards

## Outcome and scope

A platform administrator can explain fleet pressure and inspect sampled
wyrd-server-specific traces inside Wyrd without customer content or tenant Observe
access. Own safe collection, reserved-owner/peer extension, platform APIs/client,
Prometheus adapter/configuration, Performance and trace UI as one task.

## Existing owners and connected flow

Reuse existing ServerSampler, OperatorExport/TenantExport, canonical span storage,
ServerSpanSink try-stage pattern, process ScribeOutbox, PlatformCaller/
PlatformAuthorization, Platform client facade and existing trace renderer. Existing
traffic separation remains; extend its operator destination rather than invent a
platform outbox. Historical series come from configured Prometheus-compatible
backend, not a new store or host sampler. Inputs are trusted callsites/closed metrics;
outputs are safe platform DTOs and bounded views. `design/platform-performance.md`
and decision 4 contain the agreed full flow, authority extension and initial limits.

## Ownership and dependencies

Own operator projection/self-collection, safe private writer/peer validation,
SYSTEM_OWNER diagnostic binding, platform telemetry resource/permission/provisioning,
platform read/metrics owners and `/platform/ui/performance` plus private trace view.
Coordinate common tracing/outbox/query/catalog roots, platform shell destination,
boot wiring, migrations and authority sections. No tenant data token/selector or
arbitrary SQL/PromQL request enters this surface.

Each task has one implementer in its own worktree. You are not alone in the
codebase: do not revert another task's work. Coordinate overlap and preserve the
approved spec. `review_after` names real integrated inputs required for complete
review; it does not prevent independent scenarios from starting. Shared-file
coordination and the review/remediation loop are in
[the orchestrator runbook](../implementation-plan.md).

## Ordered acceptance and execution evidence

Follow one RED → GREEN → REFACTOR scenario at a time. Add actual assertion locations,
exact focused commands, observed RED/GREEN results and limitations directly beneath
each entry. Test-owner paths identify runners, not invented test names. Do not
claim missing-behavior RED from setup/compilation errors.

Scenario suffixes divide existing acceptance groups into individual cycles; they
do not add tasks or requirements. Retain existing proof where behavior already
holds rather than manufacturing RED.

### S01a — Native trace

Maps: REQ-021, REQ-023.

Enable native self-collection alone, execute one real SDK/server operation and read its sampled graph via platform API/client/browser without tenant credentials or external OTLP.

Proof owner/tier: Real single/multi-replica server/peer/Bifrost journey and platform browser read;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S01b — Collector lifecycle

Maps: REQ-021, REQ-023.

Exercise boot/shutdown/peer delivery and disable local collection/operator ratio. Assert tenant/external independence, duplicate-free node identity and seven-day visibility. Read-time visibility remains owned here; TASK-009 owns physical expiry under REQ-031 using deployment configuration. Only the physical-expiry proof waits for its reviewed Forge/policy output.

Proof owner/tier: Real single/multi-replica server/peer/Bifrost journey and platform browser read;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02a — Projection privacy

Maps: REQ-022, REQ-023.

Inject recognizable tenant values in SQL/prompts/names/paths/errors/baggage/nested attributes and fake service.name. Inspect stored rows/DTOs and assert only trusted allowlisted static/numeric data.

Proof owner/tier: Production storage/API security and peer seam tests plus platform client journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02b — Platform authority

Maps: REQ-022, REQ-023.

Attempt tenant credentials, missing grants, revoked cached reads and caller-selected owner/SQL. Assert current platform checks deny each bypass.

Proof owner/tier: Production storage/API security and peer seam tests plus platform client journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02c — Feedback exclusion

Maps: REQ-022, REQ-023.

Read/write diagnostics through real owners. Assert no recursive platform projection while audit/normal metrics remain active.

Proof owner/tier: Production storage/API security and peer seam tests plus platform client journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03a — Metric adapter

Maps: REQ-020.

Query a configured panel through the real server adapter and controlled Prometheus-compatible backend. Assert typed safe results, units and server-only credentials.

Proof owner/tier: Real HTTP adapter seam plus platform API/browser journey; use actual emitted server series for connected panels, not only adapter fixtures.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03b — Metric populations

Maps: REQ-020.

Exercise resets, partial replicas, histogram aggregation, absent CPU/RSS and unexpected labels. Assert correct matched populations/units, unknown missing values and closed dimensions; connect panels to actual emitted server series as well as seam fixtures.

Proof owner/tier: Real HTTP adapter seam plus platform API/browser journey; use actual emitted server series for connected panels, not only adapter fixtures.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S04a — Sink bounds

Maps: REQ-024.

Fill/fail the diagnostic sink and emit oversized records. Assert counted loss and unchanged customer outcomes without capacity/ACK/remote waits; record bounded projection cost in source/wait audit.

Proof owner/tier: Deterministic owner/seam and real customer-operation journey; source-based wait audit records the bounded projection cost rather than zero-overhead claims.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S04b — Read bounds

Maps: REQ-024.

Exercise specified metric/trace response, series, points, concurrency/deadline bounds and cache authorization. Assert retryable overload, stable pagination, partial ancestry and no fabricated completeness.

Proof owner/tier: Deterministic owner/seam and real customer-operation journey; source-based wait audit records the bounded projection cost rather than zero-overhead claims.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S05a — UI refresh and source outage

Maps: REQ-001, REQ-020–024.

Open all sections and native trace view, change range/replica, hide page and fail either source. Assert visible-only refresh/cancellation and independent available sources with explicit unconfigured/stale/missing/partial status.

Proof owner/tier: Production platform browser journey, client/schema tests and visual comparison;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S05b — Visual and authority closure

Maps: REQ-001, REQ-020–024.

Compare actual platform views with approved light/dark responsive mock and inspect owning authority/deployment docs for the agreed extension and safe navigation.

Proof owner/tier: Production platform browser journey, client/schema tests and visual comparison;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

## Verification and handoff

Operator telemetry, platform authorization and private peer/Bifrost owners; local Prometheus backend seam and real platform client/browser journeys. No new benchmark gate.

Owning lanes: `mise run ui:check`, `mise run test:principals:integration`, `mise run test:bifrost:journey:server`, `mise run codegen:check`, `mise run check:tenant-isolation`.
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
