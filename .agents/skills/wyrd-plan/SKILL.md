---
name: wyrd-plan
description: Plan or revise independently deliverable tasks for an approved Wyrd change, including focused verification and integration evidence.
---

# Wyrd Plan

Read `AGENTS.md`, the finalized design, approved revision and existing
tasks. Confirm real owners, consumers, available tests and runner behavior.
If approval or a material design decision is missing, identify it before
writing tasks. Preserve active work and valid results.

Apply the [task contract](../../../changes/spec-driven-development.md#task-contract)
in `changes/active/<slug>/tasks/`. Plan the shortest safe path to the
integrated result. Start with the first real consumer of the change.
Keep coupled work together. Explain consequential splits, actual
dependencies, conflicting writes and proof that requires integration.

Apply the [reuse rule](../../../changes/spec-driven-development.md#reuse-evidence-and-task-conflicts).
Challenge any proposed subsystem or handoff that could disappear while
the outcome stays intact. Correct task mechanics in place. Return material
changes for renewed approval.

## Per-task charter compliance

The planner owns this pass. Before independent reading, check every task
against the approved revision, the task contract and the actual owners
and runners. Follow shared references as part of each charter.

Use a compact outcome charter for each implementation task. Aim for
60–80 lines without a hard ceiling. Name the outcome, owner, dependencies,
approved decisions, exclusions and applicable file and Clippy caps. Pair
each invariant or failure with its real trigger, independent expected result
and observation boundary. Omit predicted line numbers, private helper
designs and fixture file allowlists. Require justified fixture changes to
preserve the trigger, resource pressure, expected result and assertion strength.

Name required verification lanes and the affected surface or target.
Check what the runner selects, excludes and requires. Identify a missing
lane as work for its first consumer. Leave unverified baselines open. Require
the same failing cases and diagnostics under equivalent conditions for
[base parity](../../../AGENTS.md#changes).
Equal counts alone cannot establish parity.

Map the remaining gaps to one acceptance list per task. Distinguish focused
local checks, reusable evidence and selected CI or integrated results.
Apply [verification scope](../../../TESTING.md#which-lane-do-i-run).
Justify broad local runs by the required gate or uncovered risk. Leave
private implementation and execution scheduling to the writer.

For each acceptance item, identify the regression that would make it fail.
Keep later integration and release proof with its owner. Reference shared
proof once and identify which items must run for this task. Check the slice
can close on its declared inputs and delivery order. Correct omissions in
place. Metadata, line counts and requirement coverage alone cannot pass.

## Handoff

Complete the [independent comprehension pass](../../../changes/spec-driven-development.md#independent-comprehension-pass)
on spec and tasks together. Resolve gaps and remove redundant work.
After any corrections, repeat the planner pass on changed tasks and
affected consumers, including every task inheriting changed rules.
Report the tasks checked and unresolved gaps. Do not propose a plan with
an outstanding charter failure. A requested readiness review independently
checks the final packet and never substitutes for the planner's pass.
Report task paths, dependency order, evidence and limits with
`TASKS_PROPOSED`, `PLAN_BLOCKED` or `SPEC_REVISION_REQUIRED`. Hand off to
[delivery](../wyrd-deliver/SKILL.md) when authorized. Readiness review is optional.
