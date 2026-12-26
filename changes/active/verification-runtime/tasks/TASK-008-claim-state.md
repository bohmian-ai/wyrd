---
id: TASK-008
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-005, REQ-006, REQ-007, REQ-010]
depends_on: [TASK-001, TASK-003, TASK-004]
---

# Keep live claim state and snapshot progress in Vala

[Design](../design/notes.md#host-contract) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice)

Move [live mutations](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L633)
and [snapshot scheduling](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L354)
together into `vala-verify::RunState`. Start from 003's decoded value,
implement 004's callbacks and use 001's recording contract for physical
writes and receipts in both hosts. Keep the existing cumulative format,
bounded encoding lane, outbox and physical retries. Switch the graph,
session, publication and decision callers together. The runner consumes
the same required flush result for every transition.

## Acceptance

1. **REQ-001, REQ-004, REQ-007** Move the relevant state library cases. Apply transitions
   to a recovered claim and inspect its next snapshot. Retain attempt
   and spend, settlement order, frozen control and approval occurrence.
   A lost claim cannot mutate it. Keep the same charge through selection
   or release. No transition waits on the writer.
2. **REQ-004, REQ-006, REQ-010** Reuse [publication custody](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L1869) for a
   replayed call and changed arguments. This case uses JSON. Verify File
   identity with the real lost-reply journey at integrated review, or
   here if the hosted publication path changes.
3. **REQ-001, REQ-004, REQ-007** Use [held writer cases](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L1454) to observe
   in-memory progress while the first snapshot is pending. There is
   at most one outstanding per claim. The next snapshot covers every
   intervening change. The charged payload survives until drain and
   encoding waits for the bounded CPU lane outside the graph.
4. **REQ-004, REQ-005, REQ-010** Hold the required revision at the runner's common flush
   boundary. No retry, deferral, park or settlement can outrun it.
   Reuse refusal and lease-loss cases to detect false acknowledgement
   or another write after loss. Do not repeat this hold per caller.
