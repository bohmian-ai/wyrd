---
name: wyrd-deliver
description: Deliver or resume an approved Wyrd change through independently reviewed PRs to main. Use for the whole packet or a named subset.
---

# Wyrd Deliver

Follow the [delivery sequence](../../../changes/spec-driven-development.md#delivery-sequence)
for the entire packet unless the user names a subset. Respect the requested
stop. This skill grants no push, PR, merge or deployment authority. Status is read-only.

Read `AGENTS.md`, the approved spec, tasks and current findings. Compare the
worktree with PRs, checks, approvals and landed changes on `main`. Preserve
uncommitted work and resume from the first unfinished step.

1. Select [ready tasks](../../../changes/spec-driven-development.md#task-contract)
   as capacity opens. Confirm landed inputs and check active writes and
   test resources. Favor work that unblocks downstream delivery. Follow
   the delivery sequence for isolation and shared resources. Apply the
   remaining steps per slice without waiting for a whole group.
2. Assign one [writer](../wyrd-implement/SKILL.md) the task, base, worktree
   and evidence. Have an independent [reviewer](../wyrd-task-review/SKILL.md)
   check the verified candidate. Record the verdict.
3. Return confirmed findings to the writer. Follow the
   [fix and escalation rules](../../../changes/spec-driven-development.md#record-the-verdict-before-handoff)
   for local, CI and PR findings.
4. Publish or update the same PR only after independent local PASS and
   authorization. Apply the [merge approval rules](../../../changes/spec-driven-development.md#merge-approval)
   before merging or when resuming after a maintainer merged the PR.
   Confirm the reviewed patch and evidence on `main`.
5. Reassess eligibility on handoff, merge or blockage. Continue independent
   work during review, CI and approval waits.
   After all slices merge, coordinate [integrated review](../wyrd-change-review/SKILL.md)
   when authorized. Keep the packet active until final PASS.

Report what landed, what remains and any decision needed.
