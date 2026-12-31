---
name: wyrd-task-review
description: Review proposed Wyrd tasks for readiness or independently verify a pinned slice or repair against its outcome and authority.
---

# Wyrd Task Review

Read `AGENTS.md` and apply [review and remediation](../../../changes/spec-driven-development.md#review-and-remediation).
Stay read-only. Return to the caller without delegating.

## Readiness when requested

Independently apply [per-task charter compliance](../wyrd-plan/SKILL.md#per-task-charter-compliance)
to each proposed task. Read the shared proof it inherits. Check that the
named lanes actually cover the claimed behavior and that a broken result
would fail each acceptance observation. Cite the task and consequence for
each gap. Do not require duplicate text, exact future test names or padding.

Check the proposed tasks together against the [task contract](../../../changes/spec-driven-development.md#task-contract).
Trace the first useful result and the longest dependency chain. Challenge
unnecessary machinery, unsafe intermediate states, hidden shared writes,
avoidable handoffs and duplicate proof. State the consequence for each
affected task. Return the readiness result without requiring a candidate.

Report **charter compliance** per task (group passing IDs) and **delivery
readiness** for the combined plan separately. Return READY only if both
pass for the pinned scope. Otherwise return BLOCKED with the missing proof
or correction. For incremental review identify unchanged evidence reused
and recheck every consumer of changed shared rules. Never carry forward a
pass for a dimension the prior review did not assess.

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

Apply [AGENTS.md](../../../AGENTS.md#code) and the
[rustdoc policy](../../../agent_docs/rust.md#rustdoc). Check production
caller obligations and private invariants. Ordinary test assertions, fixture
indexing and test setup helpers need no structured error or panic sections.
Group all documentation findings on the first pass. For documentation-only
repairs confirm the delta, check the affected docs and gates, and reuse valid
behavioral proof. Keep outstanding evidence gaps open.

For a repair, compare with the previous candidate. Verify the cause and
affected sibling paths. Reuse conclusions that still hold. Request only
[missing or invalidated proof](../../../TESTING.md#which-lane-do-i-run).

Return the pinned subject, verdict, supported findings, proof and limits.
The caller [records the verdict](../../../changes/spec-driven-development.md#record-the-verdict-before-handoff).
Local PASS leaves CI, human approval and integrated acceptance distinct.
