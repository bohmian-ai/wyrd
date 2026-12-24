---
name: wyrd-implement
description: Implement one assigned Wyrd slice or a bounded correction from its current review entry. Reuse existing coverage and run affected checks.
---

# Wyrd Implement

Implement one assigned slice or bounded repair. Follow `AGENTS.md`, the
[execution contract](../../../changes/implementation-execution.md#change-contract)
and applicable directory and architecture rules. An implementation request
ends with evidence for independent review.

## Establish the input

For planned work, read the approved revision, ready task and relevant
design decisions. Verify the base, worktree and merged predecessor outputs.
For fixes, read the finding and its evidence. Preserve existing work and
unrelated edits.
For a bounded direct instruction use the agreed scope and proof.

Trace the affected input through the existing owner, callers and tests.
Return a sequencing conflict if the slice would depend on an unmerged
successor to build or preserve behavior. Apply the
[execution classes](../../../changes/implementation-execution.md#three-execution-classes)
to distinguish private decisions from changes requiring approval.

## Implement and verify

Follow [implementation and verification](../../../changes/spec-driven-development.md#implementation-and-verification).
Work in focused increments within the same PR. Related acceptance
scenarios can share one change and covering run. Reuse the nearest owner
and valid proof. Keep fixes on the assigned worktree. If work expands
into another writer's files or shared fixtures, flag the overlap to the
coordinator before touching them. Continue unaffected work.
Fix defects at the shared cause and check affected sibling transitions.
A repeated local workaround warrants rechecking ownership. Keep durable
identities and lifecycle transitions consistent through failure and retry.

Use [verification scope](../../../TESTING.md#which-lane-do-i-run) and
[assertion review](../../../AGENTS.md#testing). Check the real trigger,
independent expected result and observation that detects a regression.
For example, cancellation cannot establish successful late completion.
For a measured limit, show useful work and a probe sensitive to prohibited
operations. For documentation, inspect the delivered instructions.

## Diagnose and hand off

Follow [failure routing](../../../changes/implementation-execution.md#failure-routing).
Read the trace first. Record the symptom, evidence, cause and affected owner
once for material failures. If the fix stalls, follow the
[escalation guidance](../../../changes/spec-driven-development.md#record-the-verdict-before-handoff).

Record results in the [existing acceptance entries](../../../changes/implementation-execution.md#execution-record).
Preserve expected outcomes when correcting a command or fixture. Inspect
the [final diff](../../../changes/implementation-execution.md#final-diff-audit),
including untracked work. Apply the [completion standard](../../../changes/implementation-execution.md#completion-standard)
and return the candidate, evidence, limitations and verdict to the caller.
Never accept your own work.
