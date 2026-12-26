---
id: TASK-010
kind: implementation
status: proposed
spec: SPEC-bifrost-vortex-search-engine
spec_revision: 4
requirements: [REQ-004, REQ-008, REQ-009, REQ-010, REQ-011, REQ-012, REQ-015]
depends_on: [TASK-008]
---

# Maintain index coverage and reindex through Forge

[Source and acceptance rules](../plan.md#source-and-acceptance) · [Approved contract](../spec.md) · [Design](../design/notes.md#production-work-after-handoff)

**Deferred until [G](../plan.md#phase-2--integration-prerequisite-g).** Use the [integration rules](../plan.md#integration-proof) on the pinned merged base. No production edits before independent acceptance. Benchmark hold applies.

008 owns policy edits, definition versions and coverage reporting.
This task consumes that state to repair historical coverage only on
explicit request. Ordinary policy edits must remain job-free.

## From a retryable request to fenced replacements

Use 008's coverage and output definition. Expose `reindex`,
`reindex_status` and `cancel_reindex` through the Bifrost client and
existing management surfaces. Use the shared wire, dispatch and error
owners from the integration rules. Reuse `forge/{planner,scheduler,
worker,publication}.rs`, `forge/managed/{queue,handoff,executor}.rs`,
`crates/vala/vala-sql/src/queries/{forge_tasks,forge_operations}.rs`.
The only schema authority is [REQ-010](../spec.md#req-010--controlled-historical-reindexing)
for `crates/vala/vala-sql/migrations/20260910000010_forge_tasks.sql`.
Confirm unshipped and unapplied before editing. Otherwise stop for
specification revision. Keep the existing tenant task, scheduler and
lease. Ordinary size compaction cannot target a pinned coverage gap.
No new queue, forward migration or handler-side SQL.

## Acceptance in order

1. **Accept once (004, 008, 010, 015).** With a managed restriction
   and an authorized custom table, submit denied, stale and valid bounded
   requests. Inspect one durable job and exclusive claim before response.
   Include whole intersecting files, compatible files and a later append.
   Lose the response. Reuse the tenant/table/key before and after snapshot
   advance and termination. Require same ID and current status. Changed
   window/version with that key returns 409 without mutation. Another
   key sees contention. Verify the empty selection's completed receipt
   survives a new arrival and retry, with paired zeros, no publication or
   worker. Positive estimates remain mandatory for scheduled work.
2. **Finish or interrupt (009–012, 015).** Select multiple uncovered
   files. Read and append throughout. Observe replacements, remaining
   gaps by reason, bytes and lineage against pinned input. Cancel after
   the first commit, revoke authority, change version and expire lease
   in separate controlled runs. Check the actual precommit fence, no
   stale publish, bounded retries and release. Drop acknowledgment after
   publication and reconcile before retry or cancellation. A committed
   replacement stays exactly once. Force uncovered output and prohibit
   false completion. Verify no lost or resurrected rows and replay status
   across restart.

## Verification

Use the [integration proof and runner map](../plan.md#integration-proof). Record verified selectors, controls and revisions on the cases. Use Forge live rewrite and public support with repository Postgres, the SQL integration lane and client management journeys. New job TDD `NOT_APPLICABLE`. Preserve existing strategies and their estimate constraints. Before any changed executable constraint, pin its failing insertion and unaffected strategy control on the actual schema.
