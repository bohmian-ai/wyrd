---
id: TASK-022
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-005, REQ-007, REQ-010]
depends_on: [TASK-018, TASK-019]
---

# Deliver a recorded outcome without judging again

[Design](../design/notes.md#behavior-through-the-extraction) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 160–300 handwritten lines

Use 019's restored decision and 018's required flush in the existing
[conclusion path](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1740). Move selection and redelivery into
Vala. The recording adapter supplies actual receipts. The host retains
physical result construction and token-fenced settlement. Keep one
writer. A result can be retried independently of graph execution.

## Acceptance

1. **REQ-001, REQ-004, REQ-005** Use real PostgreSQL and Scribe in the [redelivery](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L3078)
   and [last-attempt](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L2288) cases.
   Hold result acknowledgement after the decision is durable. Completion
   must wait. On lost reply or restart compare ID, times and detail to
   the original and count actual judgments. No second judgment, including
   on the exhausted attempt. A recorded failure remains terminal.
2. **REQ-005, REQ-007, REQ-010** Check the existing held-persistence observation. Started
   work drains before compute is released. Claim capacity and renewal
   remain through delivery and settlement. Reuse 018 for the checkpoint
   barrier. The result path adds no request wait.
