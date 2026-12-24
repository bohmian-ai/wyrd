---
id: TASK-018
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-005, REQ-007, REQ-010]
depends_on: [TASK-016]
---

# Coalesce progress behind one acknowledged snapshot

[Design](../design/notes.md#behavior-through-the-extraction) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 150–280 handwritten lines

Move [writer scheduling and coverage](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L354) for 016's live
state into Vala. Have the existing runner consume its flush result.
Supply snapshot operations through `VerificationRecording` in memory
and through the existing host CPU lane, encoding, outbox and receipts.
Keep today's cumulative format and physical retries.

## Acceptance

1. **REQ-001, REQ-004, REQ-007** Use [held writer cases](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L1454) to observe
   in-memory progress while the first snapshot is pending. There is
   at most one outstanding per claim. The next snapshot covers every
   intervening change. The charged payload survives until drain and
   encoding waits for the bounded CPU lane outside the graph.
2. **REQ-004, REQ-005, REQ-010** Hold the required revision at the runner's common flush
   boundary. No retry, deferral, park or settlement can outrun it.
   Reuse refusal and lease-loss cases to detect false acknowledgement
   or another write after loss. Do not repeat this hold per caller.
