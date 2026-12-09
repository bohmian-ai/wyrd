# Wyrd UI refresh

Status: CLOSE-001's [execution state](../closeout-001-state.md) owns its actual
acceptance/progress. CLOSE-002's [finalized design](closeout-002/README.md) and
existing task/review records own its reconciliation and remediation. CLOSE-003
is [finalized for planning](closeout-003/README.md) on 2026-12-01: agreed SQL
completions and specification revision 8 are reconciled. No implementation,
native-proof or CLOSE-002 PASS is implied by this documentation work.

## Problem and outcome

Close out the UI refresh with readable bounded queries and the necessary shared
server/storage foundations. An implementor can use the approved contracts without
reconstructing three days of conversation or redesigning page behavior.

## Governing purpose

All three closeout tasks are the final reconciliation of TASK-001–TASK-010 and
their remediation work. Reuse correct integrated behavior and tests, simplify or
replace what the approved design rejects, remove obsolete machinery, integrate
selected outstanding work and verify the combined result. These are not fresh
implementations of the earlier tasks. Each closeout task owns its assigned
portion; final cross-task reconciliation completes in CLOSE-003.

## Scope and task sequence

Exactly three sequential tasks are approved:

1. CLOSE-001: server/storage/contracts, generic OSS policy/accounting foundations,
   selective PR-REVIEWS integration and retained Oracle/Bifrost fixes.
2. CLOSE-002: Observe and Verify page implementations.
3. CLOSE-003: Cards, Home and settings, then integrated verification.

Per-page SQL remains under closeout-001-sql, one section folder and one file per
page. That folder name does not move all UI implementation into CLOSE-001.
Experiment page work is deferred to verdict-response-mapping.

## Current contract owners

| Owner | Approved responsibility |
|---|---|
| [CLOSE-002 design](closeout-002/README.md) | Finalized Observe/Verify reconciliation, consumer map, dependencies and observable proof |
| [CLOSE-003 design](closeout-003/README.md) | Finalized remaining-page contracts, administration/analytics SQL and integrated-proof scope |
| [Closeout](closeout.md) | Three-task boundary and simplicity/read-budget/test/review standards |
| [Tenant policy](closeout-001-tenant-policy.md) | Versioned contracts, activation, operator/tenant authority and resolved audit decisions |
| [Policy flow](closeout-001-tenant-policy-flow.md) | Shared admission integration, lifecycle, caches, background batches, claims and snapshot schema |
| [Resource accounting](closeout-001-resource-accounting.md) | Non-overlapping ingress/storage categories, resource/pricing contracts and precision |
| [Storage recording](closeout-001-storage-recording.md) | Shared physical mutation recording, self-recording exception, timestamps, deletion and recovery |
| [PR schema](closeout-001-schema.md) | Approved flat PR metadata linked by execution_id/verifier_card_uid |
| [Branch disposition](closeout-001-disposition.md) | Existing branch behavior to keep/adapt/defer/exclude and required integrated checks |
| [Per-page SQL](closeout-001-sql/README.md) | Approved page behavior, sources, SQL, pagination, filters, loading and read ceilings |
| [Existing native proof](closeout-001-runtime-sql-proof.md) | Actual RUM evidence and its limits, not proof of all pages or published-file pruning |

## Settled audit dispositions

- PR work is approved. The existing UIPERF-PR-REVIEWS branch is the integration
  source, not a fresh feature to propose again. Reuse it selectively and adapt
  its nested member writer to the approved flat schema. Do not import dirty
  FIND-8 recovery or PR-history acknowledgment prerequisites. Verification is
  independent; PRs only trigger ordinary queued admission.
- Budgets are optional, default AllowAndReport and reject only by explicit opt-in.
  Operator rules are separately protected from tenant edits; both sources share
  existing effective-revision, worker and cache machinery. Preserve the approved
  public TenantPolicyRevision.document contract. No replacement public wrapper.
- Bifrost data is charged/measured as ingress with storage included. Standalone
  Cards/artifacts/Files use storage-time, not upload ingress. Provider spending
  is separate. OSS owns generic contracts/enforcement; enterprise supplies terms.
- Resource price changes take effect next UTC calendar month; historical
  estimates retain their revision. Reuse existing decimal precision. Exact
  measurements do not imply infinitely exact decimal cost representation.
- storage.objects inventories confirmed managed object effects, including
  Bifrost files, except its own backing files. file_list/Iceberg keep their
  existing custody and reference roles. Shared recording replaces per-producer
  emitters, with existing bounded outbox/recovery mechanisms.
- Cards and completed standalone Files never auto-expire. Explicit authorized
  Card deletion owns attached files. Standalone File DELETE uses existing
  UploadId and explicitly assigned admin storage:delete authority. Inventory
  deletion follows confirmed physical deletion.
- Existing body limits and contract validation are the bounds foundation.
  Invented 256-rule caps, new numeric/recovery frameworks, PromQL/server metric
  functions and additional review loops remain excluded.

## Specification alignment

[The existing spec](../spec.md) has been reconciled in place with these subsequent
maintainer approvals for accounting, OSS scope, policy, retention and deletion.
The prior extra spec-delta file has been removed; it is not another source to
hand to a planner. Per-page/contract details remain in their existing owners.

## Handoff

CLOSE-001 acceptance and delivered inputs remain tracked by its existing
task/state; do not reopen its design or alter its worktrees. CLOSE-002's finalized
amendments are recorded in [spec revision 7](../spec.md), and
[its single proposed task](../tasks/CLOSE-002-observe-verify-reconciliation.md)
implements Observe/Verify queries and page reconciliation after the predecessor
supplies its reviewed output. Native SQL/read-budget/journey proof remains
execution work. CLOSE-003's finalized design and [specification revision 8](../spec.md) retain
RUM and all other assigned pages plus final cross-task proof. Its administration
and analytics SQL owners adopt the existing sketches with the agreed contract
completions. [The proposed CLOSE-003 task](../tasks/CLOSE-003-cards-settings-integrated-closeout.md)
carries these outcomes and their connected acceptance scenarios. Execution waits
for accepted CLOSE-002 output; planning initiates no implementation or review.
