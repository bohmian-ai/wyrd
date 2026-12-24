---
id: TASK-016
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-006, REQ-007, REQ-010]
depends_on: [TASK-003, TASK-012]
---

# Keep each claim’s live transitions in Vala

[Design](../design/notes.md#host-contract) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 180–330 handwritten lines

Make `vala-verify::RunState` the single memory owner for 003's decoded
value and 012's callbacks. Move the [live mutation rules](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L633)
and retained charges. Let the existing writer observe those changes
through the recording boundary. Keep its drain policy in place for now.
Switch all state consumers together so session, publication, decision
and graph updates cannot diverge.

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
