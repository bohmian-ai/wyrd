---
id: TASK-005
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 2
obligations: [REQ-001, REQ-017, REQ-018, REQ-019, REQ-030]
start_after: []
review_after: []
---

# Gateway metadata, pricing, controls and administration

## Outcome and scope

A tenant investigates Gateway calls, usage/cost, remaining policy capacity and
refusals, then manages deployments/pricing/controls using existing Secrets. Own
runtime metadata, pricing/budget integration, public projections and the whole
Gateway administration UI. This is one end-to-end task, not three handoffs.

## Existing owners and connected flow

Reuse gateway.calls, existing invocation/capture/accounting/telemetry, provider
adapters, governance snapshot/lifecycle, gateway pricing, credential APIs and the
merged Settings Secrets page. Runtime facts → independent metadata/outbox → tenant
analytics; background validated catalog/custom revisions → analytics/pinned budget
valuation → control APIs/UI. Capture policy remains independently controlled.
See `design/gateway-performance-query.md` section 2, decision 3 and the revision-2
quota display clarification. LiteLLM is comparison evidence, not extra scope.

## Ownership and dependencies

Own Gateway-specific spec/record/table/provider mapping, gateway pricing and
server governance/read contracts, clients and `settings/(admin)/gateway/` pages.
Extend existing Secrets only for missing binding/context integration. Coordinate
shared ScribeOutbox, Settings section list, schema generators, permission/SDK
exports and migrations; do not replace the Secrets lifecycle or other admin UI.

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

### S01a — Capture-disabled metadata

Maps: REQ-017.

Invoke one real local-provider call with payload capture disabled. Query gateway.calls and assert independent non-content facts without metadata-only slot/persistence waits.

Proof owner/tier: Existing gateway runtime/provider/outbox tests plus real Gateway → Bifrost SDK journeys;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S01b — Payload and terminal variants

Maps: REQ-017.

Exercise oversized/failed payloads, streaming, cancellation/errors and authenticated refusals. Assert independent metadata, actual-content TTFT/phase/generation facts and recording health.

Proof owner/tier: Existing gateway runtime/provider/outbox tests plus real Gateway → Bifrost SDK journeys;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S01c — Recording saturation

Maps: REQ-017.

Fill/fail metadata recording while successful calls finish. Assert visible loss/health without stalling/failing those calls.

Proof owner/tier: Existing gateway runtime/provider/outbox tests plus real Gateway → Bifrost SDK journeys;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02a — Attempts

Maps: REQ-017.

Fail a provider attempt then succeed by retry/fallback. Assert one logical call, bounded structured attempt outcomes/timing/stable errors and no call-plus-attempt cost duplication.

Proof owner/tier: Provider-adapter unit/seam tests and official-client/machine-surface journeys with local providers;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02b — Usage dimensions

Maps: REQ-017.

Exercise supported cache/reasoning/audio/token dimensions and unsupported variants. Assert correct translation, missing unknown and no overlapping sums or tenant fleet labels.

Proof owner/tier: Provider-adapter unit/seam tests and official-client/machine-surface journeys with local providers;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03a — Catalog activation

Maps: REQ-019.

Refresh a validated catalog and execute later calls. Assert prospective automatic analytics activation, historical provenance/cost preservation and no request-time price fetch.

Proof owner/tier: Pricing/governance unit and real SQL/server gateway journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03b — Refresh failure and override

Maps: REQ-019.

Fail refresh and apply custom/conditional rates. Assert last-good age, override precedence and unsupported conditions remain unpriced.

Proof owner/tier: Pricing/governance unit and real SQL/server gateway journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03c — Pinned enforcement

Maps: REQ-019.

Execute budgeted calls before/after analytics refresh and an explicit budget revision update. Assert enforcement stays pinned until policy change and dual provenance is retained where different.

Proof owner/tier: Pricing/governance unit and real SQL/server gateway journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03d — Unpriceable routes

Maps: REQ-019.

Execute an unpriced route with/without a monetary budget. Assert budget-covered work refuses without a usable price and permitted unbudgeted work remains visibly unpriced.

Proof owner/tier: Pricing/governance unit and real SQL/server gateway journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S04a — Admin operations

Maps: REQ-018.

Filter real calls and update authorized governance/deployment bindings from the Gateway tabs. Assert the public owner applies changes and unauthorized actions are refused.

Proof owner/tier: SDK/HTTP/MCP/CLI administration journeys as shipped and production browser forms;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S04b — Quota display

Maps: REQ-018.

Read limit, consumption, remaining, applicable reset and refusal reason. Assert enforcement-owner values, labelled freshness/approximation, unknown missing values, separate provider limits and preserved unhealthy-policy refusal/approximate cross-replica semantics.

Proof owner/tier: SDK/HTTP/MCP/CLI administration journeys as shipped and production browser forms;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S05a — Secrets owner

Maps: REQ-001, REQ-018.

Follow a binding to Secrets and create/replace/revoke/renew through its real owner, then return. Assert no readback/duplicate store, current permissions and independent payload controls.

Proof owner/tier: Real Secrets/Gateway client/browser journey and visual comparison; no duplicate credential store.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S05b — Gateway layout

Maps: REQ-001, REQ-018.

Compare actual known/unpriced/error Gateway views and forms in both modes/narrow widths against approved mock.

Proof owner/tier: Real Secrets/Gateway client/browser journey and visual comparison; no duplicate credential store.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

## Verification and handoff

Gateway/provider/pricing owners and current administration/inference journeys, including official clients and all shipped SDK/machine surfaces. SQL checks apply to durable pricing changes.

Owning lanes: `mise run ui:check`, `mise run test:gateway:journey`, `mise run codegen:check`, `mise run check:tenant-isolation`.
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
