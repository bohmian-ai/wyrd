---
id: TASK-006
kind: implementation
status: done
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-007, REQ-009, REQ-010]
depends_on: [TASK-004, TASK-005]
---

# Run both modes through the isolated evaluator

[Design](../design/notes.md#move-decisions-to-their-owners) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice)

With 004's block contracts and 005's typed Drift results, the remaining
[walk](../../../../crates/vala/vala-verify-eval/src/graph.rs) can move
without pulling in Skald or Arrow. Move its private scope, readiness,
fanout, attempts, approval waits, trace (including [InMemoryTraceSource](../../../../crates/vala/vala-verify-eval/src/trace.rs))
and ordered judgment together.
Both modes use one evaluation implementation. Update the [metrics consumer](../../../../crates/wyrd/wyrd-server-foundation/src/metrics.rs#L90)
and fixtures with the move. Lifecycle still decides when to run the graph.

## Acceptance

1. **REQ-001, REQ-004, REQ-007, REQ-010** Relocate existing graph cases by behavior. Run the
   dependency, frozen fanout and trace cases through the evaluator alone.
   Observe exact order, chosen branch and judgment. Keep started work
   charged through cancellation and drain. Compile both consumers.
   Preserve the existing metric and a single graph path.

   Evidence, working tree on the staged 002-005 index: all 62 graph cases and
   the scope case moved to `vala-verify-eval` `graph::`. `dev:test` ran 100
   there: 97 passed and 3 failed. The failures are
   `authored_abstention_is_applicable_and_server_owned`,
   `pull_request_passages_are_checked_against_the_settled_extraction` and
   `abstention_never_masks_operational_failures`. `VerifierSpec` rejects their
   `citation_precision` and `allow_uncited_inconclusive` fields, as it did
   before the move. The same three failed in `vala-verify` beforehand.
   `dev:test` passed the 4 lifecycle cases in `vala-verify`. A token comparison
   of the moved production code shows only visibility, module and `Budget::new`
   changes. Host-work cases register settlement through `ToolCalls::defer`, the
   call a real session makes; `blocks_agent.rs` keeps the real-session cases.
   `dev:lint` passed on the four packages and `wyrd-testing`'s
   `server_verification` target compiles.
2. **REQ-009** The old walk and test files exceed the [new-path ceiling](../../../../scripts/checks/workspace-governance.py#L127).
   Keep private binding and outcome code in cohesive modules. Group
   moved tests by behavior. Keep tests using a real tool registry or
   provider media with their caller. Verify the populated evaluator's
   isolated test graph, including no dependency back to lifecycle.

   Evidence, same tree: the largest new file is 1,019 lines against the 2,500
   ceiling. `lint:workspace:governance` (base `HEAD`), `check:deps` and
   `check:workspace-hack` passed. The `normal,build,dev` tree of
   `vala-verify-eval` holds only `wyrd-error-derive`, `wyrd-runtime`,
   `wyrd-semver`, `wyrd-skald-spec` and `wyrd-spec` from the workspace. Schema
   acceptance of an authored Verdict stays with its decoder as `vala-verify`
   `authored_verdict_cannot_assign_server_detail`.
