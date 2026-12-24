---
id: TASK-017
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-006, REQ-007, REQ-010]
depends_on: [TASK-014, TASK-016]
---

# Resume Agent turns from the accepted compaction

[Design](../design/notes.md#execution-boundaries) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 140–260 handwritten lines

Replace [HostedSessionStore](../../../../crates/wyrd/wyrd-server-verification/src/hosted/session.rs#L45) with 014's
Agent-side `SessionMemory` adaptation over 016's queued state. Keep
Skald types inside the adapter and use existing state operations.
The host keeps the journal. Direct calls have no queued session.

## Acceptance

1. **REQ-001, REQ-006, REQ-007, REQ-010** Move the [session library case](../../../../crates/wyrd/wyrd-server-verification/src/hosted/session.rs#L289).
   Given an accepted compacted turn and trailing exchanges, the next
   request uses the validated continuation only, even at a small limit.
   Reuse the existing append and lease-loss checks.
2. **REQ-004, REQ-006** Use the [existing compaction case](../../../../crates/vala/vala-verify/tests/integration/blocks_agent.rs#L5979)
   for the Agent boundary. At the lifecycle boundary cover only the gap
   with the real graph and session adapter and a retry still available. Resume a compacted invocation with known prior spend.
   Observe the accepted continuation, next allowed attempt and remaining
   calls at the resource boundary. Do not supply a new attempt number or
   counter. [Hosted compaction](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_hosted_compaction.rs#L1802) sets
   those explicitly and only proves the conversation portion.
