---
id: SPEC-agentic-delivery-workflow
revision: 2
status: approved
---

# Establish the agentic delivery workflow

A contributor should be able to deliver one approved change across reviewed
slices while reusing valid evidence.
[PR 1](design/notes.md) establishes this process using the existing
repository guidance, skills and change records.

## Required behavior and acceptance

- **REQ-001 — Delivery.** Follow the contributor instructions and the Wyrd
  skills from scope selection through human spec approval, planning and
  authorized delivery. Both must lead to the same [delivery sequence](../../spec-driven-development.md#delivery-sequence).
  One writer owns a slice. Independent local PASS precedes publication and
  each repair push. A dependent slice waits for the reviewed result on
  `main`. Recheck fixes and affected behavior. Escalate to the maintainer
  when fixes repeatedly fail, the cause remains unclear or a design decision
  is needed. Keep the packet active until all slices merge and the integrated
  result passes review. Coordination grants no Git authority.
- **REQ-002 — Verification.** For a focused change and a required broad run,
  the guidance must select [affected checks](../../../TESTING.md#which-lane-do-i-run),
  reuse still-valid evidence and limit manual assertion review to new or
  changed assertions, acceptance proof and affected regressions. Required
  checks, real journeys and negative cases remain mandatory.
- **REQ-003 — Continuity.** From the [roadmap](../../initiatives/test-gate-runtime/roadmap.md),
  readers must reach the unchanged approved revision 2 obligations, original
  research, retired 20-task plan and [startup design](../ci-recovery/design/notes.md#locked-startup).
  The old tasks confer no implementation authority. The startup design
  remains separate from this change.
- **REQ-004 — Recovery.** Apply the [temporary policy](../../initiatives/test-gate-runtime/design.md#temporary-ci-recovery-policy)
  to the baseline PR. Only demonstrated pre-existing CI failures may remain
  red. Missing review, a regression or an unexplained failure blocks merge.
  The exception for this PR cannot excuse a failed installation in PR 2 or
  carry over to later process edits.

Verify the actual skill definitions, entry points, links and instructions
together against these cases. Preserve human approvals and branch protection.
Exclude changes to CI execution, mise, product code, platform-console and
deployment. This revision grants no publication or merge permission.
