---
id: TASK-008
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-012, REQ-013, REQ-014, REQ-015]
depends_on: [TASK-005, TASK-006, TASK-007, TASK-007-remediation]
---

# Activate one hosted format on a fresh installation

Switch the proven paths from the prerequisite tasks through the [normal installation](../design/notes.md#activation-and-acceptance)
and real server entry points. This is one inseparable production change.
A migration alone breaks existing SQL callers. A writer alone strands
readers. Keep behavior and focused tests in the earlier owners so review
here can concentrate on wiring, removal and production-path evidence.
Apply the [shared checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence).

## Integration verification

This task owns the combined journeys. Start with the changed activation
seams. Map each remaining acceptance gap to an existing result or the
smallest covering integration run. Use the normal migration lane for
installation and Chromium for actual browser traffic. Reuse equivalent
selected CI results for shipped surfaces and run only uncovered cases.
Do not replay every earlier task's local commands or run all families
because their packages appear in the diff. After repairs repeat only
invalidated checks. Preserve required CI and final integrated acceptance
on main. No benchmark or rebuild closeout gate in this packet.

## Acceptance

1. **REQ-001–003.** Move the proven migration into wyrd-sql once. Switch
   all relation users including approvals, PRs, drift baselines, target,
   dispatch and workspace deletion. Activate both Bifrost registrations,
   grants, outbox, runtime hosting and queue-only paths, scheduler, worker,
   publisher, Oracle, downstream consumers and fixtures together. Remove
   superseded physical registrations, cumulative recovery, separate result
   retries and obsolete isolated wiring. Inspect normal dependencies,
   startup and registered tables. Expose only the two execution names in
   [REQ-011](../spec.md#readers-and-downstream-work). Remove superseded
   SQL registrations and update all callers, examples and grant guidance.
   Show how to update saved SQL for lifecycle and history, including
   judgment filters and required grants. Preserve independent stores.
   No compatibility paths.
2. **REQ-001–003, REQ-008–010, REQ-015.** On empty stores run the normal
   leased sequence twice. Inspect one application, unchanged schema and
   checksums, startup rejection of incorrect schema or RLS, grants, tenant
   isolation, invalid pairs, index plans, lease functions and cancellation
   notification. Exercise renewal, wakeup, release and single and batched
   completion across two tenants. Cover pg_migration and affected SQL clients via test:sql.
   An already migrated dev:journey database alone cannot establish this.
3. **REQ-004–011, REQ-015.** On that installation run the normal server
   through direct and queued single and multi-step verification. Compare
   judgments, ordered detail and citations. Reuse 001's restart through
   production wiring, delayed publication and live and published readback.
   Count actual effects and check result identity and retained queue rows.
   Exercise pg_hosted_compaction, pg_hosted_artifacts, pg_deferred_evidence
   and File recovery across tool publication, lost authority, missing
   SYSTEM and live source refusal. Verify accepted ceilings, no same-digest
   substitution and no false judgment. Compare Oracle local and peer
   visibility across memory and persisted sources. Reuse 004's expressions,
   joins, counts and paging with disjoint grants, revoked access and a
   different tenant. Check filtering before aggregation.
4. **REQ-005, REQ-009–014.** Run the combined schedule, group, PR and
   Operator journeys. Check cursor and generation handoff, group verdict,
   webhook redelivery and cancellation, extraction reuse and independent
   report and dispatch status. In pg_approvals drive green CI, restart,
   approval and retry. Require one execution, occurrence and durable receipt.
5. **REQ-012, REQ-015.** Use the [Chromium Verify journey](../../../../crates/wyrd/wyrd-server/wyrd-ui/tests/board.integration.test.ts#L1357-L1400)
   via `mise run test:board:ui`. Extend missing observations. Prove three
   parallel warm requests with Status and Verdict explicitly open together.
   Assert both fields share one values request. Verify two warm requests
   with facets closed. Allow at most one earlier cold session request.
   Observe actual overlap, paging,
   sorting, regrouping, uncached opening, cached reopening and closing.
   For [007 F2](TASK-007-discovery.md#revision-for-f2--two-execution-sources-and-one-discovery-query)
   open a running filter in Query, execute it
   as the same scoped caller and compare expected rows on stable data.
   Edit and rerun it. Verify ordinary grant enforcement and hidden columns
   locally and on a peer using item 3's existing coverage.
   Match 007's statement evidence. dev:journey alone omits the SPA.
6. **REQ-011–015.** Reconcile selected CI and integration evidence for
   HTTP, CLI, MCP and Rust, Python and TypeScript against repository
   Postgres. Require success, refusal and access denial separately through
   supported operations, including wait timeout, cancellation, feedback
   and pending detail where applicable. Check actual cases in server_verification,
   test:cli:journey, test:bifrost:journey:mcp and the SDK durable work,
   orchestration, capacity and real-time suites. Run gaps explicitly.
   Reuse unchanged evidence from earlier owners and selected CI. Recheck
   invalidated paths and costs and confirm combined evidence on main.
   Verify docs, check:deps and check:tenant-isolation. Leave retirement,
   performance claims and release outside this packet.
