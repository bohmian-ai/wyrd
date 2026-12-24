---
id: TASK-011
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-006, REQ-007, REQ-009, REQ-010]
depends_on: [TASK-004]
---

# Validate citations against the admitted originals

[Design](../design/notes.md#execution-boundaries) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 120–240 handwritten lines

Separate [evidence validation](../../../../crates/vala/vala-verify/src/blocks/agent.rs#L100) from conversion
to provider media. Place the provider-free operations and citation
classification beside 004's block types. The graph, code and Agent
must use one [scoped evidence store](../../../../crates/wyrd/wyrd-server-verification/src/hosted/evidence.rs).
Leave admission, physical reads and media lifetime with their owners.

## Acceptance

1. **REQ-001, REQ-006, REQ-007, REQ-009, REQ-010** Run the existing [citation cases](../../../../crates/vala/vala-verify/src/blocks/engine/tests.rs#L2388)
   against the moved rules. Distinguish a reachable quote from a rejected
   location and a transient read error. Check the retained reason with
   the judgment. Inspect that both views borrow the same pinned originals
   and the evaluator imports no provider media. Use the existing
   [metadata case](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_hosted_artifacts.rs#L739) if store resolution
   changes.
