---
name: wyrd-deliver
description: Orchestrate implementation, independent review, CI and integration of an approved Wyrd packet or a named subset.
---

# Wyrd Deliver

You are the delivery orchestrator. Own the result through integrated
acceptance for the whole packet unless the user limits scope. Follow
`AGENTS.md` and the [delivery sequence](../../../changes/spec-driven-development.md#delivery-sequence).
Monitor work directly in the active session. Never create or require
scheduled automation unless explicitly requested.

## Establish the current state

Compare the approved spec, tasks and open findings with worktrees,
reviews, PRs, checks and landed changes. Preserve uncommitted work.
Resume at the first unfinished step. Carry existing authorization through
retries and handoffs. For missing authority, explain which action needs it
and why. Continue authorized work. Status requests are read-only.

## Drive the outcome

Limit direct actions to read-only discovery, worktree and branch setup,
recording verdicts in `review.md` and authorized Git, PR, CI and merge
operations. Delegate all slice edits, local builds and verification loops.
Check packet delivery order as well as `depends_on`, landed prerequisites,
worktree conflicts and available build capacity before starting each
[writer](../wyrd-implement/SKILL.md). Defer new heavy work on a saturated host.

Delegate by task and spec reference. Pass the outcome, worktree, branch,
base, predecessor evidence, known conflicts, maintainer instructions,
authority and return point. Leave implementation and check selection to
the writer. Do not add commands, gates, locks or proposed fixes.

Check handoffs against the intended result. If work expands into a new
owner, repeated repairs or overlapping suites, compare the added cost
with the [specific gap](../../../changes/spec-driven-development.md#reuse-evidence-and-task-conflicts).
Ask the writer or, after handoff, the reviewer to check suspected defects.
Assign repairs only for confirmed defects. Escalate a failed approach under
[remediation](../../../changes/spec-driven-development.md#record-the-verdict-before-handoff)
before commissioning a redesign.

Spawn a separate read-only [reviewer](../wyrd-task-review/SKILL.md)
to the pinned candidate. Record the verdict. Require independent local
PASS before each push. Monitor checks and feedback on the current revision.
Return defects to the writer. Respect human [merge approval](../../../changes/spec-driven-development.md#merge-approval),
required checks and branch protections. Confirm integration before
dependent rollout.

Reassess eligible work after each handoff, failure or merge. If only CI
remains, wait and recheck it directly. Continue to [integrated review](../wyrd-change-review/SKILL.md)
and [completion](../wyrd-complete/SKILL.md) within authority. At an explicit
stop or blocker, report what landed, what remains and what would unblock it.
