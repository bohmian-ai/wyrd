---
id: TASK-009
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 2
requirements: [REQ-001, REQ-005, REQ-006, REQ-007, REQ-009, REQ-010, REQ-012, REQ-013, REQ-015]
depends_on: [TASK-005, TASK-007, TASK-007-remediation]
---

# Judge the group that the scheduler selected

005 admits a snapshot. The [selected runner](../../../../crates/wyrd/wyrd-server-verification/src/runner/selected.rs#L123-L141)
rejects its grouped claim as unreadable. Complete [group execution](../design/notes.md#1-evaluate-and-inspect-the-selected-group)
from that committed input through worker, settlement and authorized detail.
Keep scheduling and the selection digest unchanged. Follow [shared proof](TASK-001-hosted-restart.md#shared-proof).

## Acceptance

1. **REQ-001, 005, 007, 009, 013.** Extend
   [a_snapshot_holds_what_was_ingested_before_it_was_due](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_groups/selected.rs#L657).
   Let later evidence arrive after handoff. Interrupt the worker after a
   selected step and reclaim. Judge the original ordered slots, repeated
   references, supplied inputs even after refusal, missing values and
   named winning outcomes. Compare exact evidence on detail readback.
   No reselection, replay of a selected effect or private candidate.
   Only a later generation may include the new evidence.
2. **REQ-006, 007, 013, 015.** Share resolution between runner and detail
   outside the scheduling lock. At the reader, reuse a nested source across
   slots. Hold back a selected frame, then restore it under memory pressure.
   Missing data and temporary pressure defer without partial inputs,
   verdict or dispatch. Verify live charges cover buffers and decoded
   copies before retention and return to baseline through drain. Reuse
   005's separate five-minute incomplete-selection refusal.
3. **REQ-012, 013, 015.** Extend `a_selection_costs_one_statement_at_any_size`.
   Retain its locked selection ceiling. Capture the complete published
   detail request at 1 and 50 sources, including the initial one-statement
   history read and one batched selector read per nonempty level. Compare
   totals and waves at equal depth, check actual values and seeded pruning.
   A member-only probe misses the first read. Retain 004's live read limits.
4. **REQ-009, 010, 012, 013.** On integrated storage use the existing Rust
   and Python `grouped_refund_changes_verdict` journeys. Observe publication
   by the expected result identity before checking SQL. Require four exact
   executions in order, passed, failed, failed, passed, and dispatch only
   on changes. Completion alone cannot prove publication.

Locally select the two named `server_verification` cases in
`pg_verification_groups::selected` and the reader gap. 014 owns the SDK
runs once. Reuse 001's generic takeover and 005's scheduling matrix.
