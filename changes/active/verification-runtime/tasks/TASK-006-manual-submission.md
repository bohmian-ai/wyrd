---
id: TASK-006
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-007, REQ-010]
depends_on: [TASK-001]
---

# Hand off a manual submission after its own receipt

[Design](../design/notes.md#host-contract) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 180–320 handwritten lines

Add `submit` to 001's handle. Use [manual enqueue](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L985)
to bind `VerificationQueue` capacity and the input operation of
`VerificationRecording`. Extend the same recording contract as 005 in
either merge order. Keep [handoff](../../../../crates/wyrd/wyrd-server-verification/src/submissions.rs#L73), reply channels
and batched transactions in the host. Supply the in-memory operations
with this first consumer. Other origins keep their current callers.

## Acceptance

1. **REQ-001, REQ-003, REQ-007** Observe the in-memory handoff. Reserve queue capacity before
   staging one owned input. Refusal releases unused capacity. A different
   receipt cannot advance this input. Its own acknowledgement transfers
   custody once, even when the caller disconnects after staging.
2. **REQ-003, REQ-010** Reuse [keyed HTTP admission](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L492).
   Hold input delivery, then commit. No runnable row before acknowledgement
   or 202 before commit. For the disconnect gap, drop a real request after
   staging. Observe its committed runnable ID before retrying. The same
   scoped key must return that ID. Changed content conflicts without
   replacing it. Unkeyed calls keep fresh IDs.
