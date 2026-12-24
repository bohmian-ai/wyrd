---
id: TASK-005
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-007, REQ-010]
depends_on: [TASK-001]
---

# Reserve and transfer the direct recording once

[Design](../design/notes.md#behavior-through-the-extraction) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 160–300 handwritten lines

Use 001's `execute` to order direct admission and recording through
`VerificationRecording`. Keep permission decisions, ingress resources
and [physical staging](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L1144) in the host. Supply
the same reservation and transfer operations in memory. No queue change.

## Acceptance

1. **REQ-001, REQ-002, REQ-007** Preserve [refusal order](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L769).
   After eligibility and authorization, reserve input and result together
   without blocking. Only then check Bifrost ingress and direct capacity.
   Exhausted item or byte capacity returns `VerificationStagingFull` even
   with ingress blocked. No effects or partial staging. Reuse existing
   refusal cases. On later refusal, timeout or disconnect release unused
   capacity once and start no further work.
2. **REQ-002, REQ-007, REQ-010** Use [the held outbox journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L1988).
   With capacity available return the compact judgment while delivery
   remains pending. Verify original inputs, detail with added evidence
   and summary reach the existing writer once. Keep its retries and loss
   accounting. Late delivery failure cannot change the reply.
