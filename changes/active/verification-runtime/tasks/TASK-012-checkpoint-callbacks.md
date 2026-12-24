---
id: TASK-012
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-007, REQ-010]
depends_on: [TASK-004]
---

# Apply graph transitions without awaiting storage

[Design](../design/notes.md#behavior-through-the-extraction) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 90–190 handwritten lines

Place [Checkpoints](../../../../crates/vala/vala-verify/src/blocks.rs#L435) alongside 004's executors.
Make its memory-only calls synchronous in the graph, in the
[queued implementation](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L1059) and in test implementations
together. Keep the writer and explicit durability waits in place.

## Acceptance

1. **REQ-001, REQ-004, REQ-007, REQ-010** Use the existing graph interruption and server library
   [held persistence](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L1499) cases. A refused begin dispatches
   nothing. A settlement releases its eligible dependent while storage
   is still held. Independent ready work continues. Preserve synchronous
   spend and the direct path without a checkpoint store.
