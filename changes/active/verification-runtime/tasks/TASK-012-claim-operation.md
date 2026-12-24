---
id: TASK-012
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-005, REQ-007, REQ-010]
depends_on: [TASK-006, TASK-007, TASK-010, TASK-011]
---

# Drive a claim through durable delivery and fenced settlement

[Design](../design/notes.md#host-contract) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice)

Replace orchestration in [attempt](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1625)
and [conclude](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1740)
with one Vala operation per claim. Apply 011's decisions to authorized
preparation, 006's graph and 010's session-aware dispatcher. Drain work
and flush required state. For a selected result await its actual recording
receipt before settlement. Restore recorded selections directly to delivery.
Extend 007's queue contract with token-fenced settlement in both hosts.
This operation consumes an existing claim. Worker startup stays in 013.
Keep physical result construction, claim loop, renewal, batch commits
and downstream dispatch in the host.

## Acceptance

1. **REQ-001, REQ-004, REQ-005** Use real PostgreSQL and Scribe in the [redelivery](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L3078)
   and [last-attempt](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L2288) cases.
   Reuse the [result hold](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L1409)
   to rule out completion before acknowledgement. On lost reply or
   restart compare ID, times and detail to
   the original and count actual judgments. No second judgment, including
   on the exhausted attempt. A recorded failure remains terminal.
2. **REQ-005, REQ-007, REQ-010** Started work drains before compute
   is released. Reuse [claim capacity under pressure](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L2549)
   for pending delivery. Cover the remaining interval after receipt by
   holding settlement before the database write. With all permits held,
   observe renewal of the same token and no extra claim. Release the hold
   and verify one committed outcome. Reuse 008 for the checkpoint barrier.
   The result path adds no request wait.
3. **REQ-001, REQ-004, REQ-005, REQ-007, REQ-010** Use the [file readiness journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L1606)
   for real input preparation. Missing inventory exhausts retries with
   the correct error. Completing the upload during retry lets that
   execution finish. Use [scripted pressure](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L1704)
   only for the committed deferral and refunded attempt. Cancellation
   and timeout remain verdict-free. Inspect for one policy owner, no
   leaked SQL types or additional waits and a fence after required flush.
