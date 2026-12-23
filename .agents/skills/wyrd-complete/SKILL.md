---
name: wyrd-complete
description: Finalize a passed Wyrd change by writing one compact completed record and removing its active specification and task packet. Automatically invoked by wyrd-change-review after PASS.
---

# Wyrd Complete

Retire one active packet after final change PASS. Use the
[completion rules](../../../changes/spec-driven-development.md#completion)
for the record contents and publication boundary. Completion grants no
authority to commit, push, merge, release or deploy.

## Verify the handoff

Require the final review payload with the pinned revision, exact packet
path, task closure, review round, acceptance evidence and known delivery references.
Use only a direct child of `changes/active/` named by the reviewed packet.
Require a single slug matching `[a-z0-9]+(-[a-z0-9]+)*`. Reject path
traversal, symlinks that redirect the operation and ambiguous paths.
Use the completion date for `changes/completed/<year>/<slug>.md`. Preserve the original date
and destination on retry.

Check both paths before writing. Compare any existing record with the same
reviewed target and payload. If the record matches and the packet is already
retired, verify the result before returning `COMPLETE`. If it matches but retirement
was interrupted, resume only the remaining work. Block on a conflicting
record, unexplained missing packet or ambiguous edits. Never overwrite
unrelated work.

## Write and verify

Before changing either path, require the reviewed HEAD and verify that
the active packet still matches the reviewed tree.
Use the slice branch for combined review or a separate worktree at the
reviewed trunk commit for integrated work. Check staged, unstaged and
untracked changes at both paths before any write or deletion. Leave the
user’s main checkout alone. Verify lasting behavior is already documented by its owner. Return
missing or contradictory authority to the caller for remediation.

Write the compact record from the approved spec, design rationale, task
evidence and final payload. Include the reviewed revision, actual landed
references or pending merge, and any initiative link. For a pending combined
PASS, pair the reviewed commit with the round from the handoff. Validate the
record against the payload before removing only the reviewed packet.
Preserve the initiative. Coordinate updates
to its links with the caller before validating the complete diff.
Never change production code, tests or architecture during retirement.

Inspect the full diff including untracked files, run `mise exec -- git diff --check`
and confirm the record exists, the packet is absent and links resolve.
Report `COMPLETE` or `BLOCKED`, the target, record path, checks and any
remaining action. Review record edits before publication.
