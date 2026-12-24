---
id: TASK-009
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-007, REQ-009, REQ-010]
depends_on: [TASK-004]
---

# Use the evaluator for native assertions and operators

[Design](../design/notes.md#move-decisions-to-their-owners) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 70–160 handwritten lines

Switch the existing graph to 004's evaluation crate for
[assertion and operator evaluation](../../../../crates/vala/vala-verify/src/blocks/engine.rs#L70).
Move the expression and JSON path logic with it. Update the
[transformation caller](../../../../crates/vala/vala-verify/src/blocks/transform.rs#L31) and other direct
Rust consumers. Keep provider schema and verdict conversion outside.

## Acceptance

1. **REQ-001, REQ-007, REQ-009, REQ-010** Run the moved operator and assertion library cases for
   matched, failed and missing values. Follow one existing graph case
   through to captured actuals and reasons. A missing selection must
   retain its specific outcome. Inspect for one non-generic implementation
   and no provider dependency in the evaluator.
