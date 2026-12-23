---
name: wyrd-deliver
description: Coordinate or resume delivery of an approved Wyrd change or named tasks through implementation, local independent review, bounded fixes and authorized PR merges to main. Use for delivery status, sequencing and handoffs across slices.
---

# Wyrd Deliver

Coordinate the [delivery sequence](../../../changes/spec-driven-development.md#delivery-sequence)
for the whole approved packet by default. A named subset limits the tasks.
Invoking this skill grants no Git or deployment authority. Respect the
requested stopping point throughout. A status request is read-only.
Implementation alone ends at evidence handoff.

## Resume

Read `AGENTS.md`, the approved revision, tasks and current review entries.
For a pending combined PASS, use the completion record to locate the reviewed
packet and recover the round. Follow the [reopening rules](../../../changes/spec-driven-development.md#final-change-verification)
before withdrawing completion edits or assigning a repair.
Reconcile the worktree, branch, actual PR heads, check results, approvals
and landed patches on `main`. Preserve newer local evidence and repair counts.
Resolve conflicting or missing history before repeating an operation.
Never reset another writer’s work or infer permission from a past attempt.

## Deliver each eligible task

1. Apply the [task contract](../../../changes/spec-driven-development.md#task-contract)
   as inputs become available. Verify merged predecessor outputs before
   assignment. Report missing prerequisites outside the selected scope.
   Use separate worktrees for independent tasks. Serialize shared writes.
2. Assign one [writer](../wyrd-implement/SKILL.md) the base, worktree, task,
   approved obligations, evidence and any open findings. Retain that writer
   for ordinary repairs. Assign any required read-only diagnosis separately.
   Workers return to you without delegating or publishing.
3. Freeze the verified candidate. Coordinate [task review](../wyrd-task-review/SKILL.md)
   using the [review rules](../../../changes/spec-driven-development.md#review-and-remediation).
   For eligible combined review use the same reviewers once. Follow the
   [verdict and repair rules](../../../changes/spec-driven-development.md#record-the-verdict-before-handoff).
   Return the current entry to the writer for repairs. Stop after two
   unsuccessful rounds and wait for a maintainer decision.
4. Publish only after independent PASS and within authorization. Match the
   committed patch to the reviewed candidate. Update the same PR for pre-merge repairs.
   Fix a merged defect on a new branch from current `main`.
   Check the final candidate against current trunk and apply the workflow’s
   merge rules. Reopen a confirmed defect at its recorded round. Route
   infrastructure failures to their owner. Retrying unchanged work consumes
   no repair round.
5. Confirm the landed patch and evidence on `main`. Continue with the next
   eligible task without restarting design or approval. A blocker holds
   dependent work. Advance independent work within the authorized scope.

## Finish

Keep the packet active while tasks remain. When the whole change is eligible
and final review is authorized, coordinate [integrated review](../wyrd-change-review/SKILL.md)
once, crediting any combined result. Follow its completion handoff. Report
merged PRs and commits, pending work, missing authority and concrete blockers.
Separate acceptance, integration and release.
