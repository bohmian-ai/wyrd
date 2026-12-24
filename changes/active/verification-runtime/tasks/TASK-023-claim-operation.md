---
id: TASK-023
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-005, REQ-007, REQ-010]
depends_on: [TASK-006, TASK-013, TASK-015, TASK-017, TASK-021, TASK-022]
---

# Run the hosted claim through one Vala operation

[Design](../design/notes.md#host-contract) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 160–300 handwritten lines

Call Vala's per-claim operation from [the runner](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1625).
Extend 006's queue contract with fenced settlement. Apply a decision
only for the current token in both the memory queue and the host. Compose 013's
graph, 015's dispatcher, 017's sessions, 021's waits and 022's terminal
handling. Vala orders authorized input preparation, computation, drain
and settlement. Keep the existing host claim loop and renewal running.

## Acceptance

1. **REQ-001, REQ-004, REQ-005, REQ-007, REQ-010** Use the [file readiness journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L1606)
   for real input preparation. Missing inventory exhausts retries with
   the correct error. Completing the upload during retry lets that
   execution finish. Use [scripted pressure](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L1704)
   only for the committed deferral and refunded attempt. Cancellation
   and timeout remain verdict-free. Inspect for one policy owner, no
   leaked SQL types or additional waits and a fence after required flush.
