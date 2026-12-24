---
id: TASK-013
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-007, REQ-009, REQ-010]
depends_on: [TASK-009, TASK-010, TASK-011, TASK-012]
---

# Run both modes through the isolated graph

[Design](../design/notes.md#move-decisions-to-their-owners) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 160–320 handwritten lines

The graph now has native judgments (009), typed Drift (010), evidence
(011) and synchronous checkpoints (012). Move the remaining
[walk](../../../../crates/vala/vala-verify/src/blocks/engine.rs#L375), private scope, readiness, fanout,
attempts, trace and ordering into evaluation. They share private live
state and cannot execute in two crates. Update both modes and the
[metrics consumer](../../../../crates/wyrd/wyrd-server-foundation/src/metrics.rs#L90).
Lifecycle still selects when to invoke the graph.

## Acceptance

1. **REQ-001, REQ-004, REQ-007, REQ-010** Relocate existing graph cases by behavior. Run the
   dependency, frozen fanout and trace cases through the evaluator alone.
   Observe exact order, chosen branch and judgment. Keep started work
   charged through cancellation and drain. Compile both consumers.
   Preserve the existing metric and a single graph path.
2. **REQ-009** The old walk and test files exceed the [new-path ceiling](../../../../scripts/checks/workspace-governance.py#L127).
   Keep private binding and outcome code in cohesive modules. Group
   moved tests by behavior. Keep tests using a real tool registry or
   provider media with their caller. Verify the populated evaluator's
   isolated test graph, including no dependency back to lifecycle.
