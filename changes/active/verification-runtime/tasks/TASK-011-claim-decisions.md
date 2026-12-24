---
id: TASK-011
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-005, REQ-006, REQ-007, REQ-010]
depends_on: [TASK-008]
---

# Restore a claim and decide whether it can continue

[Design](../design/notes.md#behavior-through-the-extraction) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice)

Move the [runner’s decision loop](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L514)
to Vala for both normal and refused claims. Restore 008's state, honor
recorded terminal decisions before expiry or exhaustion, and preserve
the original remaining deadline. Move [failure classification](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1976),
attempt limits and [park and recheck](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L594)
together. The runner applies the returned decision after the required
flush. Leave target resolution inside the claim transaction, authorized
reads and [SQL conversion](../../../../crates/wyrd/wyrd-server-verification/src/engines.rs#L17)
in the host. Pass claim facts into Vala without SQL rows. The current
conclusion path still delivers the selected outcome.

## Acceptance

1. **REQ-001, REQ-004, REQ-007** At the Vala boundary observe no recovery read on first
   claim. On reclaim, restore the decoded value or start fresh on
   successful empty read. Unavailable and incompatible reads defer
   with their distinct reasons and no graph effect or terminal write.
   A stale change follows the existing retry path.
2. **REQ-004, REQ-005, REQ-010** Use the [target load case](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L1827)
   for actual elapsed loading and handoff against the original deadline.
   Retain refused-target errors and prior decisions. Missing SYSTEM
   errors without a substitute identity, state write or judgment.
   Confirm recorded decisions precede expiry and exhaustion.
3. **REQ-001, REQ-004, REQ-005, REQ-007, REQ-010** Use focused owner cases on the actual classifier.
   The same retryable failure below and at the limit must respectively
   retry and terminate with its reason. A capacity refusal defers without
   consuming a retry. Preserve typed waits, invalid input and timeout
   without inventing a verdict. Reuse the runtime's committed retry
   and deferral assertions at integration. No second error table.
4. **REQ-001, REQ-004, REQ-006, REQ-007, REQ-010** Use [approvals](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_approvals.rs) and
   [deferred evidence](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_deferred_evidence.rs#L257). Accept a decision
   while independent work runs. The recheck resumes that exact occurrence
   without another wake. Supply the missing evidence to its waiting slot
   and observe one continuation of the same execution. Keep the bounded
   deadline and source authorization on resume.
