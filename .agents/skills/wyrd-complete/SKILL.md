---
name: wyrd-complete
description: Replace an active Wyrd packet with one compact record after wyrd-change-review confirms the merged result on main.
---

# Wyrd Complete

Require final PASS from [change review](../wyrd-change-review/SKILL.md)
for the approved revision and all landed slices. Follow the
[completion rules](../../../changes/spec-driven-development.md#completion).
This skill grants no push, PR, merge or deployment authority.

Use a separate worktree at the reviewed `main` commit. Verify the active
packet matches that revision and the destination is available. Use only
the named direct child of `changes/active/` and its matching
`changes/completed/<year>/<slug>.md`. Stop on ambiguous paths, redirected
symlinks, conflicting records or unrelated edits at either path.

Confirm lasting decisions are documented by their owners. Write and check
the compact record against the accepted evidence and landed references.
Update initiative links and remove only the reviewed packet. Preserve
the initiative, architecture, tests and product code.

Inspect the diff including untracked files, run `mise exec -- git diff --check`
and verify links, the record and removal. Report the result, record path
and any remaining publication step.
