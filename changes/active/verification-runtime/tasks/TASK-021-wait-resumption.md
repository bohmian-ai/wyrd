---
id: TASK-021
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-006, REQ-007, REQ-010]
depends_on: [TASK-016, TASK-020]
---

# Resume a parked execution without losing a wake

[Design](../design/notes.md#behavior-through-the-extraction) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 120–220 handwritten lines

Use 020's waiting outcome and 016's occurrence state to move the
[park and recheck decision](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L594) into Vala. Keep authorized
approval reads and evidence lookup in the host. Both waits use the same
existing flush obligation, regardless of whether 018 has landed.

## Acceptance

1. **REQ-001, REQ-004, REQ-006, REQ-007, REQ-010** Use [approvals](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_approvals.rs) and
   [deferred evidence](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_deferred_evidence.rs#L257). Accept a decision
   while independent work runs. The recheck resumes that exact occurrence
   without another wake. Supply the missing evidence to its waiting slot
   and observe one continuation of the same execution. Keep the bounded
   deadline and source authorization on resume.
