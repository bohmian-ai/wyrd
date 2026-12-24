---
id: TASK-019
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-005, REQ-007, REQ-010]
depends_on: [TASK-016]
---

# Choose the starting state for a claimed execution

[Design](../design/notes.md#behavior-through-the-extraction) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 130–240 handwritten lines

Use 016's `RunState` in the runner's [normal and refused paths](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L646).
Move recovery and deadline decisions to Vala. Keep resolution inside
the host claim transaction. Pass claim facts, authorized reads and
remaining time through the contracts. Never pass the SQL row.

## Acceptance

1. **REQ-001, REQ-004, REQ-007** At the Vala boundary observe no recovery read on first
   claim. On reclaim, restore 003's decoded value or start fresh on
   successful empty read. Unavailable and incompatible reads defer
   with their distinct reasons and no graph effect or terminal write.
   A stale change follows the existing retry path.
2. **REQ-004, REQ-005, REQ-010** Use the [target load case](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L1827)
   for actual elapsed loading and handoff against the original deadline.
   Retain refused-target errors and prior decisions. Missing SYSTEM
   errors without a substitute identity, state write or judgment.
   Confirm recorded decisions precede expiry and exhaustion.
