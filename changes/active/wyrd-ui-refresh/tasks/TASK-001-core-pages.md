---
id: TASK-001
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 2
obligations: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-030]
start_after: []
review_after: []
---

# Home and exact-version Service, Model and Data pages

## Outcome and scope

An engineer opens Home, identifies failed verification or active Services, and
opens the exact Service/component with its declared facts and observed evidence.
Own all production Home and Service/Model/Data overview composition, real actions,
backend read support needed by those pages, and browser/journey proof. Service
Charts persistence is TASK-003; Query is TASK-007; do not duplicate their owners.

## Existing owners and connected flow

Reuse tenant `+page` and `cards/detail/+page` loaders/pages, Card facts/relationships,
existing verification/Observe reads, object inventory/artifact reads and Change
Request workflows. Inputs are registered exact Cards, server-derived relationships,
verification results, telemetry and repository changes. Outputs are authorized
page projections and navigable actions. TASK-003 consumes the Service host and exact
selection context. Share its stable insertion point early; TASK-003 owns Charts.
Do not create another Card renderer or derive server verdicts in the browser.

## Ownership and dependencies

Own `wyrd-ui/src/routes/t/[tenantKey]/+page.*`, the Service/Model/Data composition
inside `cards/detail/`, and page-specific loaders/components. Coordinate shared
shell, common components and Card spec projections through the orchestrator.
Use `design/notes.md` and `design/mock/src/pages/{Home,Service,Model,Data}.svelte`.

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

### S01a — Home counts

Maps: REQ-002.

Register Cards in the real tenant server and open Home. Assert source-matching Card counts rather than fixture totals.

Proof owner/tier: Browser journey in `wyrd-ui/src/lib/ui-pages.integration.test.ts`, backed by actual server data; component tests for display states.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S01b — Actions and activity

Maps: REQ-002.

Add failed verification, Service/Observe activity and recent registrations. Open Home and assert the corresponding source-matching projections, then follow an action item to real evidence without browser-derived judgments.

Proof owner/tier: Browser journey in `wyrd-ui/src/lib/ui-pages.integration.test.ts`, backed by actual server data; component tests for display states.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S01c — New Change Request

Maps: REQ-002.

With the existing repository workflow configured, invoke New Change Request from Home. Assert it opens that real workflow in the current tenant.

Proof owner/tier: Browser journey in `wyrd-ui/src/lib/ui-pages.integration.test.ts`, backed by actual server data; component tests for display states.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02a — Exact Service navigation

Maps: REQ-003.

Register multiple exact Service releases with different direct components. Select each and follow component, Versions and YAML links; assert exact declaration identity throughout.

Proof owner/tier: Card/Service SDK journey plus production browser journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02b — Service evidence and changes

Maps: REQ-003.

Add real verification, telemetry and repository changes to those Services/components. Open the overview and follow evidence/Change Request links. Assert each component shows its own evidence, current permissions and declared-versus-observed meaning.

Proof owner/tier: Card/Service SDK journey plus production browser journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03a — Model detail

Maps: REQ-004.

Register a Model with interface/signature, artifacts and relevant bound drift evidence. Open its exact detail page and assert declaration, telemetry, artifact permissions, relationships/metadata and version/YAML navigation.

Proof owner/tier: Real Card/client journey and browser detail coverage;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03b — Data detail and absent drift

Maps: REQ-004.

Register a Data declaration/schema and applicable baseline/feature drift windows. Inspect its exact detail page, then omit observations. Assert the actual bound evidence and explicit absence rather than invented telemetry or drift.

Proof owner/tier: Real Card/client journey and browser detail coverage;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S04a — Missing or denied source

Maps: REQ-001, REQ-002–004.

Open these pages with restricted source authority, no telemetry and partial/unavailable reads. Assert explicit states, no healthy zero and preservation of independently available sections.

Proof owner/tier: Browser/component tests and visual comparison; existing behavior uses inspection rather than manufactured RED.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S04b — Narrow visual layout

Maps: REQ-001, REQ-002–004.

Compare approved mock and production in both modes at 320/390/768/1000/1440px. Assert action-first Home, readable work regions, contained diagrams/tables and no badge bleed.

Proof owner/tier: Browser/component tests and visual comparison; existing behavior uses inspection rather than manufactured RED.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

## Verification and handoff

Card journeys and UI production browser runner; relevant existing Bifrost Observe/server lane if read support changes.

Owning lanes: `mise run ui:check`.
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
