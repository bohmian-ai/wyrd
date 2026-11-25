---
id: TASK-004
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 2
obligations: [REQ-001, REQ-012, REQ-013, REQ-014, REQ-015, REQ-016, REQ-030]
start_after: []
review_after: [TASK-009]
---

# Background ingress accounting and tenant Usage

## Outcome and scope

A tenant can read/export exact logical ingress by hour/day/source with honest
freshness, while ordinary appends keep their existing acceptance path. Own meter,
object completion integration, durable recovery, batching, read contracts/clients
and tenant Usage UI as one complete task. Commercial billing/caps stay enterprise-owned.

## Existing owners and connected flow

Reuse ImmutableGeneration/persistence, staged records/publication manifests,
publication SQL transaction, ObjectInventory and the existing process ScribeOutbox.
Accepted rows/completed inventory facts → background logical summaries → durable
unique publication contributions → immutable bulk deliveries → usage_hourly deltas
→ authorized tenant summaries/export. No second collector/outbox/request usage row.
Use `design/usage.md`, decisions 2 and the revision-2 contribution clarification.
Its accepted recovery details govern; private SQL names remain implementation-owned.

## Ownership and dependencies

Own usage types/table/read API/client/UI and background meter/delivery owner;
extend `scribe/persistence.rs`, `scribe/hot_stage.rs`, publication custody,
`components/storage/inventory.rs`, inventory completion producers and ScribeOutbox
as needed. Coordinate common outbox/peer/schema/catalog/module roots, SQL migration
numbers and shared architecture with TASK-005/TASK-006/TASK-007/TASK-008. Generic
new managed data is metered; platform diagnostic/accounting exclusions use trusted
identity, not caller attributes.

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

### S01a — Scalar meter

Maps: REQ-012.

Pass accepted scalars, Booleans, nulls and UTF-8/binary values through the owner. Assert exact logical widths/content lengths and integer-byte/decimal-GB units.

Proof owner/tier: Pure owner unit tests plus accepted-row integration;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S01b — Encoded and recursive values

Maps: REQ-012.

Meter containers, dictionaries/RLE, canonical Variant and equivalent slices/transport representations. Assert the agreed expanded logical-byte equivalence.

Proof owner/tier: Pure owner unit tests plus accepted-row integration;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S01c — Inclusion and recursion

Maps: REQ-012.

Meter generated evidence and trusted accounting/platform diagnostic identities. Assert evidence contributes, bookkeeping is excluded and source categories remain closed.

Proof owner/tier: Pure owner unit tests plus accepted-row integration;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02a — Staging custody

Maps: REQ-013.

Append via real SDK/Scribe, stage cross-hour generations and recover before/after staged durability. Assert original-hour summaries survive required WAL/staged retirement.

Proof owner/tier: Scribe/persistence/SQL seam tests and real Scribe recovery journey with existing fixture seams;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02b — Publication identity

Maps: REQ-013.

Recover/reconcile ambiguous publication and assert one identical contribution under its unique tenant-qualified publication identity.

Proof owner/tier: Scribe/persistence/SQL seam tests and real Scribe recovery journey with existing fixture seams;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02c — Foreground path

Maps: REQ-013.

Stall projection while normal admitted appends ACK. Audit/test for no added usage traversal, lock, send, WAL/fence field, SQL/sync or wait; separate source-based evidence from measured latency.

Proof owner/tier: Scribe/persistence/SQL seam tests and real Scribe recovery journey with existing fixture seams;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03a — Object intake

Maps: REQ-014.

Complete real opaque uploads and retained binary producers via ObjectInventory/shared meter. Assert accepted content length plus distinguishable metadata and no second usage event/collector/ACK.

Proof owner/tier: Storage completion → Scribe → meter integration and server/client storage journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03b — Object retry and rewrite

Maps: REQ-014.

Retry/reconcile completion across generations and perform reads/copies/compaction. Assert stable intake identity and no repeated charge.

Proof owner/tier: Storage completion → Scribe → meter integration and server/client storage journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S04a — Persisted batch

Maps: REQ-015.

Publish real contributions and aggregate matching keys. Assert immutable persisted delivery identity/membership and at most one delivery per contribution.

Proof owner/tier: Real publication/SQL/outbox/Scribe recovery journey and bounded owner tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S04b — Batch bounds

Maps: REQ-015.

Cross row/encoded-size limits with real contribution keys. Assert 4,096-row/1-MiB bounds and additional bounded deliveries instead of per-request rows.

Proof owner/tier: Real publication/SQL/outbox/Scribe recovery journey and bounded owner tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S04c — Ambiguous ACK and takeover

Maps: REQ-015.

Lose delivery ACK/checkpoint and transfer ownership. Assert identical retry/takeover delivery identity/content and exact totals once.

Proof owner/tier: Real publication/SQL/outbox/Scribe recovery journey and bounded owner tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S04d — Receipt cleanup and tenant progress

Maps: REQ-015.

Attempt cleanup with unresolved delivery while one tenant retries. Assert required source/dedup custody, safe resolved cleanup and progress for another tenant.

Proof owner/tier: Real publication/SQL/outbox/Scribe recovery journey and bounded owner tests;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S05a — Usage read/export

Maps: REQ-001, REQ-016.

Read actual hourly/daily sums and sources through API/client/tenant Settings and deny another tenant. Assert exact totals, separate physical storage/compression and no commercial cap.

Proof owner/tier: Real read API/client/browser journey, retention/SQL integration and matched light/dark responsive Usage mock;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S05b — Cutoff and retention

Maps: REQ-001, REQ-016.

Exercise accounting cutoff, legacy staged records, late original-hour projection and configured history retention. Assert no fabricated backfill and the specified late-hour/expiry behavior. TASK-009 owns physical expiry under REQ-031; this scenario consumes its reviewed Forge/policy output with the explicit 13-calendar-month default/minimum and longer configurable accounting retention.

Proof owner/tier: Real read API/client/browser journey, retention/SQL integration and matched light/dark responsive Usage mock;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S05c — Outage freshness

Maps: REQ-001, REQ-016.

Delay staging/projection or fail the sink. Assert backlog/oldest age/provisional status, missing distinct from zero, durable custody and no forced seals. Delivery count follows grouped keys, not requests.

Proof owner/tier: Real read API/client/browser journey, retention/SQL integration and matched light/dark responsive Usage mock;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S05d — Usage layout

Maps: REQ-001, REQ-016.

Compare actual populated/unavailable Usage in both modes/narrow widths against approved mock.

Proof owner/tier: Real read API/client/browser journey, retention/SQL integration and matched light/dark responsive Usage mock;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

## Verification and handoff

Meter/Scribe/publication owners, repository SQL/storage fixtures and real Usage SDK/HTTP/MCP consumers on shipped surfaces. No performance benchmark without explicit maintainer request.

Owning lanes: `mise run ui:check`, `mise run test:sql`, `mise run test:bifrost:journey:scribe`, `mise run test:storage:e2e`, `mise run codegen:check`, `mise run check:tenant-isolation`.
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
