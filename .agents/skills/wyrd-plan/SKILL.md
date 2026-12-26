---
name: wyrd-plan
description: Turn an approved Wyrd spec and finalized design into bounded tasks with observable acceptance criteria, without adding requirements.
---

# Wyrd Plan

Plan the entire approved change in its existing packet. Read `AGENTS.md`,
the finalized design, approved spec revision, existing tasks and
[task contract](../../../changes/spec-driven-development.md#task-contract).
Check actual owners, callers, available tests, task runners and applicable
authority. Reuse covered work and preserve existing evidence. Stop before
writing tasks if the design is unresolved or the spec lacks human approval.

## Choose the PRs

Start with a coherent result and its first real consumer. Apply the task
contract to compare splitting with keeping related steps in one PR. Check
each intermediate state against the design. Trace the longest chain
across the whole plan. Combine unnecessary handoffs,
name the landed output each consumer uses and identify shared writes
that constrain parallel work. Respect explicit delivery constraints.

Keep tasks under `changes/active/<slug>/tasks/`. Use the task contract's
metadata and acceptance format. Map all approved obligations,
including proof that depends on the integrated result. Correct task scope or
mechanics here. Return a material contract change for renewed approval.

## Plan the proof

Write one ordered acceptance list per task. Follow the real input through
its owner to the consumer. Identify the regression each scenario catches
and the existing evidence or missing proof at that boundary. Check
[test design](../../../TESTING.md#writing-a-test) and
[verification scope](../../../TESTING.md#which-lane-do-i-run).
Distinguish the smallest local checks needed before handoff from evidence
supplied by selected CI jobs or integrated verification. Test shared
behavior once at its owner and cover each caller's distinct risk at the
cheapest tier that can catch it. For documentation and structural changes,
inspect the delivered artifact.

For CI, build or fixture changes, test selection, setup and failure handling
directly. Use a focused real consumer to verify changed wiring or artifacts.
Changing a shared prerequisite alone does not justify running every
downstream journey locally. For each broad local lane, name the mandatory
gate or the specific failure a narrower check would miss.

Reuse equivalent passing evidence across tasks and reviews. Count cases
actually covered by an aggregate once. After repairs, run only missing
or invalidated checks. Preserve required journeys, negative cases, distinct
environments and all mandatory gates. Leave implementation and execution
scheduling to the writer.

## Hand off

Complete the [independent comprehension pass](../../../changes/spec-driven-development.md#independent-comprehension-pass)
on the spec and tasks together. Ask which local runs can be narrowed or
covered by existing evidence. Resolve gaps and remove redundant runs.
Report task paths, dependency order, proof and limitations.
Return `TASKS_PROPOSED`, `PLAN_BLOCKED` or `SPEC_REVISION_REQUIRED`.

Hand the packet and explicit limits to [delivery](../wyrd-deliver/SKILL.md)
when authorized. A separate readiness review is optional.
