---
name: wyrd-complete
description: Retire an accepted Wyrd packet into a compact historical record after final PASS on main.
---

# Wyrd Complete

Require [final PASS](../wyrd-change-review/SKILL.md) on the integrated
revision. Apply the [completion rules](../../../changes/spec-driven-development.md#completion)
in a separate worktree from that revision. Verify the packet matches the
accepted change and the destination is available.

Keep the outcome, rationale, evidence and landed references useful to a
future maintainer. Confirm lasting guarantees already live with their
owners. Link them. Leave transient plans and repair history in Git and
the PRs. If a lasting decision is missing from its owner, report the gap
before retiring the packet.

Update initiative references and remove only the named direct child of
`changes/active/`. Stop on ambiguity, redirected symlinks, conflicting
records or unrelated edits. Inspect the diff, links, record and removal.
Run `mise exec -- git diff --check`. Report the result, record path and
pending publication. Completion grants no external action authority.
