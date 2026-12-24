---
id: TASK-010
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-006, REQ-007, REQ-009, REQ-010]
depends_on: [TASK-004]
---

# Judge Drift without putting Arrow in evaluation

[Design](../design/notes.md#execution-boundaries) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 130–240 handwritten lines

Use 004's check output in [DriftChecks](../../../../crates/vala/vala-verify/src/blocks/drift.rs).
The host supplies authorized windows. Keep fitted state, batches and
scoring in `vala-drift`. Evaluation consumes the existing typed report
or missing-data reason with provenance. Keep fitting and selection intact.

## Acceptance

1. **REQ-001, REQ-006, REQ-007** Move the [Drift requirement cases](../../../../crates/vala/vala-verify/src/blocks/engine/tests.rs#L2593)
   to their owners. At scoring, a supplied report wins, nulls in the
   selected Custom metric stay unscored and a missing baseline keeps its
   reason. At evaluation check verdict, feature counts, detail and
   window. Reuse real samples only on the scoring side.
2. **REQ-009, REQ-010** Compile the hosted producer against that result. Inspect
   for a single scoring pass, no extra fetch or serialization, and no
   Arrow or Drift package in the evaluator's isolated graph.
