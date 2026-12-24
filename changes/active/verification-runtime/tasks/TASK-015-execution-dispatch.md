---
id: TASK-015
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-006, REQ-007, REQ-010]
depends_on: [TASK-010, TASK-014]
---

# Use one scoped dispatcher for direct and queued work

[Design](../design/notes.md#execution-boundaries) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 160–300 handwritten lines

Use 010's Drift results and 014's execution resources and lazy
Agent. Move [the action and check switches](../../../../crates/wyrd/wyrd-server-verification/src/hosted/blocks.rs#L550)
to `vala-verify` for both modes. Select code, extraction, Agent and
publication tools within one execution. Native checks stay in evaluation.
Leave protected operations and authority enforcement with the host.

## Acceptance

1. **REQ-001, REQ-006, REQ-007, REQ-010** Run focused dispatch cases with scoped resources. Check
   code action versus check output, pinned evidence versus PR source,
   and refusal before acquisition for an absent source. A human approval
   cannot run an executor. Verify cancellation stops new calls and
   concurrent scopes cannot share a workspace or receipts. Inspect that
   the host switch is gone and real calls retain their authority.
   Use [integrated authority proof](README.md#integrated-review) for the
   live integrations. Run affected host journeys here if their enforcement
   or resource behavior changes.
