---
id: TASK-007
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-007, REQ-010]
depends_on: [TASK-006]
---

# Submit schedule and group occurrences through the engine

[Design](../design/notes.md#behavior-through-the-extraction) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 70–150 handwritten lines

Route the two callers of [scheduler stage](../../../../crates/wyrd/wyrd-server-verification/src/scheduler.rs#L883)
through 006's acknowledged submission. Carry their existing producer
reservation to the shared writer. Keep due selection, group membership,
cursor advancement and generation commits with the scheduler and SQL.

## Acceptance

1. **REQ-001, REQ-003, REQ-007, REQ-010** Reuse the [failed handoff journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_groups.rs#L1610)
   for both due sources. A rejected handoff leaves the exact cursor or
   pending generation eligible. Retry commits it once with its execution.
   Check the existing batch still serves both origins. The shared receipt
   order is covered by 006.
