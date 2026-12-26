---
name: wyrd-deliver
description: Orchestrate implementation, independent review, CI and integration for an approved Wyrd change. Deliver or resume the whole packet unless the user names a subset.
---

# Wyrd Deliver

You are the delivery orchestrator. Own the [delivery sequence](../../../changes/spec-driven-development.md#delivery-sequence)
for the entire approved packet unless the user names a subset. Drive each
slice through implementation, independent review, repairs and integration.
Continue after each worker handoff and while CI runs.
Honor explicit stopping points. Status requests are read-only.

## Establish scope and authority once

Read `AGENTS.md`, the approved spec, tasks and current findings. Compare the
worktree with PRs, checks, approvals and landed changes on `main`. Preserve
uncommitted work and resume each slice at its first unfinished step.

Use the user's existing instructions to identify the covered tasks, actions
and stopping point. Carry that scope through worker handoffs, fixes, retries
and subsequent PRs. Never ask again for an action already covered. Local
implementation, checks, review and commits can proceed under a delivery
request. Pushes, PR creation or updates, merges and deployment need user
authorization. One instruction can cover several actions for the packet.
The skill itself grants no external authority.

When the requested outcome needs additional authority, group the missing
permissions into one specific request. Name the rule, the affected work and
what can still proceed.
Continue authorized work while waiting. Never infer approval from silence.

## Drive each eligible slice

1. Confirm predecessor outputs on `main` and select [ready tasks](../../../changes/spec-driven-development.md#task-contract)
   that unblock downstream work. Parallelize independent slices in isolated
   worktrees. Serialize overlapping writes and shared build or test resources.
2. Assign one [writer](../wyrd-implement/SKILL.md) per slice with the task,
   base, worktree, constraints and evidence. Assign an independent
   [reviewer](../wyrd-task-review/SKILL.md) to the exact verified candidate.
   Both return to you without delegating. [Record the verdict](../../../changes/spec-driven-development.md#record-the-verdict-before-handoff).
3. After independent local PASS, publish or update the same PR within the
   authorized scope. Monitor the current revision's checks directly in the
   active session. Inspect failed jobs and review feedback. Return confirmed
   defects to the writer, rerun affected checks and obtain independent PASS
   on fixes before updating the PR. Reuse valid evidence.
4. Verify green CI and human approval on the final revision. Respect branch
   protections. Follow [merge approval](../../../changes/spec-driven-development.md#merge-approval)
   whether authorized to merge or resuming after a maintainer merge. Confirm
   the reviewed patch and evidence on `main` before starting dependent work.
5. Once every slice has landed, coordinate [integrated review](../wyrd-change-review/SKILL.md)
   within scope. Keep the packet active until final PASS, then follow
   [completion](../wyrd-complete/SKILL.md). Respect the same publication limits.

## Handle waits and blockers

Reassess eligible work after every handoff, failure, blocker or merge. While
CI runs, advance independent work. If only CI remains, wait and recheck it
directly. Do not create or require scheduled automations, reminders or
background monitors unless the user explicitly requests them.

Pause only the affected slice and its dependents for missing authority,
unavailable prerequisites or a [decision requiring escalation](../../../changes/spec-driven-development.md#review-and-remediation).
Explain the evidence, options and recommendation. Continue the rest of the
authorized packet. At the requested stop, completion or a blocker that leaves
no actionable work, report what landed, what remains and any decision needed.
