---
id: TASK-006
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-007, REQ-009, REQ-010]
depends_on: [TASK-004, TASK-005]
---

# Run both modes through the isolated evaluator

[Design](../design/notes.md#move-decisions-to-their-owners) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice)

With 004's block contracts and 005's typed Drift results, the remaining
[walk](../../../../crates/vala/vala-verify/src/blocks/engine.rs#L375) can move
without pulling in Skald or Arrow. Move its private scope, readiness,
fanout, attempts, approval waits, trace (including [InMemoryTraceSource](../../../../crates/vala/vala-verify/src/trace_source.rs#L70))
and ordered judgment together.
Both modes use one evaluation implementation. Update the [metrics consumer](../../../../crates/wyrd/wyrd-server-foundation/src/metrics.rs#L90)
and fixtures with the move. Lifecycle still decides when to run the graph.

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
