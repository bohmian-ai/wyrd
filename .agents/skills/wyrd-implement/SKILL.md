---
name: wyrd-implement
description: Implement one assigned Wyrd slice, bounded direct change or repair and return focused evidence for independent review.
---

# Wyrd Implement

Follow `AGENTS.md`, applicable architecture and the
[execution contract](../../../changes/implementation-execution.md#change-contract).
Confirm the assigned worktree, base, required predecessor outputs and
stopping point. For a repair, start with the finding and its evidence.
Check suggested commands and locks against the task, maintainer instructions
and repository runners. A coordinator's suggestion alone creates no requirement.

Trace the failure through the real owner. Make the smallest change that
can demonstrate the result to a caller. Before adding state or coordination,
check the [existing owner's guarantees](../../../changes/spec-driven-development.md#reuse-evidence-and-task-conflicts).
Use the [execution classes](../../../changes/implementation-execution.md#three-execution-classes)
to simplify private mechanics autonomously and surface material decisions.

Verify the first useful path before widening the change. Choose checks by
[stage and target](../../../TESTING.md#which-lane-do-i-run). Reuse valid proof
and identify the specific missing coverage before expanding a run.
For each changed assertion, identify the real regression it catches.
If a fix starts defending an unnecessary mechanism, revisit the cause
under [failure routing](../../../changes/implementation-execution.md#failure-routing).

Once required local checks pass, stop testing. Record
[evidence](../../../changes/implementation-execution.md#execution-record)
in place. Audit the [final diff](../../../changes/implementation-execution.md#final-diff-audit)
and return the candidate under the [completion standard](../../../changes/implementation-execution.md#completion-standard).
An assigned writer returns to the caller without delegating or self-approving.
