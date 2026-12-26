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

Map the remaining gaps to one acceptance list per task. Distinguish focused
local checks, reusable evidence and selected CI or integrated results.
Apply [verification scope](../../../TESTING.md#which-lane-do-i-run).
Justify broad local runs by the required gate or uncovered risk. Leave
private implementation and execution scheduling to the writer.

Complete the [independent comprehension pass](../../../changes/spec-driven-development.md#independent-comprehension-pass)
on spec and tasks together. Resolve gaps and remove redundant work.
Report task paths, dependency order, evidence and limits with
`TASKS_PROPOSED`, `PLAN_BLOCKED` or `SPEC_REVISION_REQUIRED`. Hand off to
[delivery](../wyrd-deliver/SKILL.md) when authorized. Readiness review is optional.
