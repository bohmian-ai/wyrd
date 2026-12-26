---
name: wyrd-task-review
description: Review proposed Wyrd tasks for readiness or independently verify a pinned slice or repair against its outcome and authority.
---

# Wyrd Task Review

Read `AGENTS.md` and apply [review and remediation](../../../changes/spec-driven-development.md#review-and-remediation).
Stay read-only. Return to the caller without delegating.

## Readiness when requested

Check the proposed tasks together against the [task contract](../../../changes/spec-driven-development.md#task-contract).
Trace the first useful result and the longest dependency chain. Challenge
unnecessary machinery, unsafe intermediate states, hidden shared writes,
avoidable handoffs and duplicate proof. State the consequence for each
affected task. Return the readiness result without requiring a candidate.

## Candidate or repair

Pin the base, revision or exact working diff including untracked changes.
Check the approved scope or bounded instruction, current authority, relevant
changes on main, evidence and earlier findings.

First ask what caller behavior requires the new machinery. Compare it with
the [existing owner](../../../changes/spec-driven-development.md#reuse-evidence-and-task-conflicts).
If several failures come from duplicating ownership, report the common
cause and affected behavior. Distinguish a concrete violation from a
preference for another design.

Trace the real input to each affected consumer. Check required refusals,
side effects and relevant isolation, concurrency and recovery guarantees.
For hot paths identify each added or moved wait and cite its authority.
Compare claims with the observed artifact or [assertions](../../../AGENTS.md#testing),
fixtures, selectors, environment and outcome. Could a broken result pass?

For a repair, compare with the previous candidate. Verify the cause and
affected sibling paths. Reuse conclusions that still hold. Request only
[missing or invalidated proof](../../../TESTING.md#which-lane-do-i-run).

Return the pinned subject, verdict, supported findings, proof and limits.
The caller [records the verdict](../../../changes/spec-driven-development.md#record-the-verdict-before-handoff).
Local PASS leaves CI, human approval and integrated acceptance distinct.
