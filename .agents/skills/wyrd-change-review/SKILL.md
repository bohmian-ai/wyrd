---
name: wyrd-change-review
description: Verify an approved Wyrd change on main after every slice merges. Reuse task reviews and complete the packet on final PASS.
---

# Wyrd Change Review

Apply [final change verification](../../../changes/spec-driven-development.md#final-change-verification).
Read `AGENTS.md`, the approved revision, tasks, verdicts and evidence. Identify
the `main` commit containing the active packet and all merged slices. If a
slice is missing, report the outstanding work and leave the packet active.

Match the accepted patches to the landed results, including squash or rebase
merges. Apply the [merge approval rules](../../../changes/spec-driven-development.md#merge-approval)
when a maintainer merged without a separate approving review.
For an unchanged single slice, reuse its independent review and
confirm the merge. Have an independent reviewer check any unverified
interactions between slices or relevant intervening changes. Run only
missing or invalidated [checks](../../../TESTING.md#which-lane-do-i-run).

Return the reviewed commit, packet path, approved revision, merged PRs or
commits and evidence for the integrated outcome. An assigned reviewer
returns to the caller without editing or delegating.

On a blocker the caller keeps the packet open and follows
[review and remediation](../../../changes/spec-driven-development.md#review-and-remediation).
On final PASS the caller invokes [completion](../wyrd-complete/SKILL.md)
with the verified result.
