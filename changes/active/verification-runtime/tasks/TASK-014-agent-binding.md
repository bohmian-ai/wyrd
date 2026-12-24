---
id: TASK-014
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-006, REQ-007, REQ-009, REQ-010]
depends_on: [TASK-001, TASK-009, TASK-011]
---

# Construct the Agent on first use inside Vala

[Design](../design/notes.md#execution-boundaries) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 180–340 handwritten lines

Create `vala-verify-agent` with [AgentExecutor](../../../../crates/vala/vala-verify/src/blocks/agent.rs#L195),
Skald bindings, media and the schema conversion shared with
[code checks](../../../../crates/wyrd/wyrd-server-verification/src/hosted/sandbox.rs#L1391). Use 009's operators and
011's evidence view. Move the [lazy binding](../../../../crates/wyrd/wyrd-server-verification/src/hosted/blocks.rs#L435)
into 001's lifecycle handle. The existing switch calls it until 015. The server
supplies the gateway caller, scoped capability handles and current
session access. Keep model turns and compaction in Skald.

## Acceptance

1. **REQ-001, REQ-006, REQ-007** At the real Vala binding observe resource use with in-memory
   resources. A native check creates no Agent. Model-only work obtains
   no Python worker. A missing required tool refuses before model spend.
   Use the [existing tool refusal](../../../../crates/vala/vala-verify/tests/integration/blocks_agent.rs#L1050)
   and held-media cases in the Agent integration binary. Add only missing
   operation counts at the real binding.
2. **REQ-006, REQ-009, REQ-010** Run the moved schema and transformation library cases.
   Code and Agent use one prepared conversion for a valid verdict and
   malformed response. Keep the media charge through use. Compile both
   callers and affected fixtures. Group the oversized Skald test file
   by behavior under the Agent owner within the new-path limit.
   Only this verification adapter imports
   Skald directly. Neither host construction nor an adapter dependency
   on lifecycle or history may remain.
