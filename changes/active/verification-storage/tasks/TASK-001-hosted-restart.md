---
id: TASK-001
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-003, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-015]
depends_on: []
---

# Resume one hosted review and fence competing writers

Prove the [first useful result](../design/notes.md#first-useful-result).
Replace HostedClaim::stored_state's latest_state lookup in the isolated
path with Vala's selected reader. Exercise only the submit, approval,
bounded review and settlement path needed for this graph. Keep canonical
framing, validation and recovery in the [accepted engine](../../../completed/2026/verification-replay.md).

## Delivery order and shared evidence

Merge and verify 001 on main first. Its restart and takeover checks share
one claim, writer and reader. Keep admission with its pre-effect limits
in 002 and direct recording with its first authorized readers in 004.
Use focused checkpoints within each task.

| Task | Depends on | Result |
|---|---|---|
| 001 | — | Selected restart and takeover on isolated PostgreSQL and Scribe |
| [002](TASK-002-admission-and-limits.md) | 001 | Enforce admission and effect limits |
| [003](TASK-003-settlement-publication.md) | 001 | Settle and publish the winning disposition |
| [004](TASK-004-authorized-reads.md) | 003 | Record direct outcomes and authorize both modes |
| [005](TASK-005-consumer-selection.md) | 002, 004 | Select group sources and activate the snapshot |
| [006](TASK-006-github-delivery.md) | 002, 004 | Resume missing GitHub deliveries |
| [007](TASK-007-discovery.md) | 004 | Preserve discovery windows and query costs |
| [008](TASK-008-activate-storage.md) | 005, 006, 007 | Activate all paths together and verify integration |

Until 008, exercise the actual owners in isolated test composition only.
Keep ordinary hosted service, installation, grants and registrations intact.
No production toggle, second orchestrator, dual write or fallback. Coordinate
overlapping queue and scheduler edits in 002/003/005, PR edits in 002/006,
outbox edits in 003/004 and shared fixtures. These and shared Cargo or Postgres lifecycles
are scheduling conflicts, not extra dependencies.

For every task use [approved revision 1](../spec.md) and [verification scope](../../../../TESTING.md#which-lane-do-i-run).
Record tested revision, command, observed result and limits in the numbered
entries. Before 008 use the smallest owner tests and real-dependency checks
that catch each failure. Only 001 needs the complete restart trigger here.
Use `mise run dev:test -- <package> '<filter>'` for library cases and
`mise run dev:journey -- server_verification '<filter>'` for exact server
cases. It migrates ordinary stores first. Prove the intended isolated path
ran. Follow [SQL rules](../../../../crates/wyrd/wyrd-sql/AGENTS.md) for SQL tests.
Apply REQ-015 to each changed read at its owner with StatementCapture at
1 and 50, a known lookup, expected rows, seeded EXPLAIN, pruning, waves
and wait accounting. Keep applicable format, lint and boundary checks.
Save broad suites, cross-surface journeys and browser traffic for 008.
Reuse equivalent evidence once. No benchmarks or rebuild gate.

## Acceptance

1. **REQ-001–003, REQ-005–006.** On isolated fresh stores use a single
   prospective migration outside [automatic discovery](../../../../crates/wyrd/wyrd-sql/src/lib.rs#L48).
   Include the [approval reads and writes](../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions/approvals.rs#L19-L34)
   in the rename. Inspect both isolated Bifrost layouts, including the narrow lifecycle
   schema shared by 003 and 004. Verify the actual submitted input reaches Scribe, all
   frames are acknowledged before revision zero and the bounded review
   writes incremental private history. Check the claimed pair and bucket.
2. **REQ-007–008, REQ-015.** Extend pg_durable_verifier_work with a real
   worker. Stop after selecting review before park. Discard live memory.
   On the final claim expose only a predecessor and separately only a
   sibling. Preserve evidence and cancellation. Require zero new attempts,
   provider and tool calls or deadline extension. Restore the chain and
   approve. Only publish runs next. Compare exact receipts, spend, calls
   and ordered detail against uninterrupted work. Pin first claim and
   reclaim reads.
3. **REQ-007, REQ-009.** In the same journey restart after terminal
   selection before settlement on an expired final attempt. Recover the
   original ID, timing and detail without rejudging. 003 covers publication retries.
   Use focused adapter checks for the remaining cases.
4. **REQ-001, REQ-008, REQ-015.** Extend the held-batch case in
   pg_durable_verifier_work. Hold one frame ACK, then race takeover in
   both orders with a healthy sibling. Check coalescing, no early advance,
   required selection before release, retry or park and no lost approval
   wake. Require a one-step advance only from the exact predecessor under
   the current unexpired lease. Stale rows lose alone.
5. **REQ-008, REQ-015.** Drop append and commit replies independently,
   including receipt expiry. Compare identical retries, grouped ownership
   and pair reconciliation, stop on divergence and verify no losing branch
   becomes a predecessor. Verify grouped updates and reconciliation costs, with no progress
   locks held across storage IO.
6. **REQ-007.** Interrupt the hosted stream after valid frames, supply
   an unsupported format and corrupt a selected predecessor separately.
   Check distinct diagnostics, cancellation availability and zero dispatch
   or attempt spend even on the last claim. Preserve evidence. Require verified restoration
   before resuming.
