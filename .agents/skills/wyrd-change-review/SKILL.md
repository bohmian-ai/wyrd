---
name: wyrd-change-review
description: Verify the integrated Wyrd outcome on main after all slices land and initiate completion on final PASS.
---

# Wyrd Change Review

Apply `AGENTS.md` and [final change verification](../../../changes/spec-driven-development.md#final-change-verification).
Locate the packet on `main` and match the reviewed patches to the landed
commits, including squash or rebase merges. Respect [merge approval](../../../changes/spec-driven-development.md#merge-approval).
Leave the packet active if a slice is missing.

Trace the approved outcome across the merged work. Check that the first
consumer actually uses its prerequisites and that changes between slices
did not split ownership, duplicate work or invalidate evidence. Reuse
independent verdicts for unchanged results. Have an independent reviewer
check outstanding interactions. Run only [missing or invalidated checks](../../../TESTING.md#which-lane-do-i-run).

Return the main revision, packet, landed references, evidence, gaps and
verdict. An assigned reviewer returns read-only without delegating.
The caller routes defects through [remediation](../../../changes/spec-driven-development.md#review-and-remediation)
or invokes [completion](../wyrd-complete/SKILL.md) on final PASS.
