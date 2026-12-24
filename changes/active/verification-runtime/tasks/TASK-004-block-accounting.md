---
id: TASK-004
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-007, REQ-009, REQ-010]
depends_on: []
---

# Share one attempt ledger across the graph and executors

[Design](../design/notes.md#move-decisions-to-their-owners) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 170–300 handwritten lines

Create `vala-verify-eval` around [block calls and outputs](../../../../crates/vala/vala-verify/src/blocks.rs#L240)
and the provider-free [tool spend and drain handles](../../../../crates/vala/vala-verify/src/blocks/tools.rs#L135).
Move executor contracts, retained values with their inherent operations,
and required errors including `EngineError` and `ExecError`. Switch the
current graph and hosted callers in the same PR.
Leave Skald registry and media code with their current owners.

## Acceptance

1. **REQ-001, REQ-007, REQ-010** Run the affected library cases for refused attempts and
   cancellation. After a partially spent refusal the next attempt has
   only the remaining calls. Outstanding work retains charges until drain.
   Reuse the [fanout case](../../../../crates/vala/vala-verify/src/blocks/engine/tests.rs#L5872) for the last
   binding. Keep the existing `ByteCharge` with the buffer.
2. **REQ-009, REQ-010** Switch [GitHub extraction](../../../../crates/wyrd/wyrd-server-github/src/extraction.rs#L21)
   to the same typed block error and compile that caller. Register the
   evaluator with its Hakari exclusion. Run its moved ledger tests alone.
   No provider or tool registry is needed to test accounting.
