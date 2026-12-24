---
id: TASK-020
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-005, REQ-007, REQ-010]
depends_on: [TASK-004]
---

# Classify graph failures and spend retries once

[Design](../design/notes.md#behavior-through-the-extraction) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 90–170 handwritten lines

Use 004's error types to move [graph failure classification](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1976)
and the [attempt-limit decision](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L571) into lifecycle.
Switch preparation and dispatch callers together. The runner still
performs the requested transition and persists it. Keep [SQL terminal status](../../../../crates/wyrd/wyrd-server-verification/src/engines.rs#L17)
and failure conversion at the host. Vala returns the logical outcome.

## Acceptance

1. **REQ-001, REQ-004, REQ-005, REQ-007, REQ-010** Use focused owner cases on the actual classifier.
   The same retryable failure below and at the limit must respectively
   retry and terminate with its reason. A capacity refusal defers without
   consuming a retry. Preserve typed waits, invalid input and timeout
   without inventing a verdict. Reuse the runtime's committed retry
   and deferral assertions at integration. No second error table.
