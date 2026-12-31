---
name: wyrd-implement
description: Implement one assigned Wyrd slice, bounded direct change or repair and return focused evidence for independent review.
---

# Wyrd Implement

Follow `AGENTS.md`, applicable architecture and the
[execution contract](../../../changes/implementation-execution.md#change-contract).
Confirm the assigned worktree, base, required predecessor outputs and
stopping point. For a repair, start with the finding and its evidence.

Reuse valid evidence at the same pinned base. Probe the base before editing
only to reproduce an existing defect or when touching unstable SQL logic
tests. Otherwise run the candidate first and compare failures against the
base under equivalent conditions. Record the baseline disposition before
handoff, including why a comparison was unnecessary or which exact failures
and diagnostics match. Resolve new or changed failures.

Trace the failure through the real owner. Make the smallest change that
can demonstrate the result to a caller. Before adding state or coordination,
check the [existing owner's guarantees](../../../changes/spec-driven-development.md#reuse-evidence-and-task-conflicts).
Use the [execution classes](../../../changes/implementation-execution.md#three-execution-classes)
to simplify private mechanics autonomously and surface material decisions.

Verify the first useful path before widening the change. Reuse valid proof
and apply [focused verification](../../../changes/implementation-execution.md#focused-verification).
For each changed assertion, identify the real regression it catches.
If a fix starts defending an unnecessary mechanism, revisit the cause
under [failure routing](../../../changes/implementation-execution.md#failure-routing).

Before handoff audit every changed production Rust item against
[the rustdoc policy](../../../agent_docs/rust.md#rustdoc). Check applicable
`# Errors` and `# Panics` sections, private invariants, trait implementations,
unchecked indexing and panic conditions inherited from callees.

Record [evidence](../../../changes/implementation-execution.md#execution-record)
in place. Audit the [final diff](../../../changes/implementation-execution.md#final-diff-audit)
and return the candidate under the [completion standard](../../../changes/implementation-execution.md#completion-standard).
An assigned writer returns to the caller without delegating or self-approving.
