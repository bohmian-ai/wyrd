---
id: TASK-005
kind: implementation
status: done
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-006, REQ-007, REQ-009, REQ-010]
depends_on: [TASK-004]
---

# Keep Arrow and scoring outside evaluation

[Design](../design/notes.md#execution-boundaries) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice)

Use 004's check output at [DriftChecks](../../../../crates/vala/vala-verify-eval/src/drift.rs).
Move the batch and fitted-state scoring path to `vala-drift`. The host
supplies authorized windows. Evaluation consumes the existing [typed report](../../../../crates/wyrd-spec/src/verification.rs#L330-L350)
or missing-data reason with provenance. Update the current graph to
use this boundary before moving the walk. Leave fitting and selection intact.

## Acceptance

1. **REQ-001, REQ-006, REQ-007** Move the [Drift requirement cases](../../../../crates/vala/vala-verify/src/blocks/engine/tests.rs#L2593)
   to their owners. At scoring, a supplied report wins, nulls in the
   selected Custom metric stay unscored and a missing baseline keeps its
   reason. At evaluation check verdict, feature counts, detail and
   window. Reuse real samples only on the scoring side.

   Evidence, working tree on the staged 004 index: the cases moved to
   `vala-drift` `window::tests` (three, real Arrow samples) and
   `vala-verify-eval` `drift::tests` (two, typed values). One graph case,
   `drift_requirements_judge_supplied_scores`, keeps the wiring. `dev:test`
   passed 50 in `vala-drift`, 37 in `vala-verify-eval` and 1 in `vala-verify`.
2. **REQ-009, REQ-010** Compile the hosted producer against that result. Inspect
   for a single scoring pass, no extra fetch or serialization, and no
   Arrow or Drift package in the evaluator's isolated graph.

   Evidence, same tree: `dev:lint` passed on the four packages, hosted
   producer included. Reports are scored once in `DriftEngine::checks`, then
   moved through `WindowScores` to the evaluator without a read. The former
   whole-report JSON round trip is gone and only `evidence` is encoded, since
   its wire type is JSON. The `normal,build,dev` tree of `vala-verify-eval` has
   no Arrow or Drift. `check:deps` and `lint:workspace:governance` (base `HEAD`)
   passed.
