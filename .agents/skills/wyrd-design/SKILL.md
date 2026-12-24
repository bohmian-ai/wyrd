---
name: wyrd-design
description: Scope a Wyrd initiative, feature or change with the user. Agree on the complete outcome and evidence for one approval decision.
---

# Wyrd Design

Agree with the user on the outcome, how it will work and what will prove it.
The user owns material decisions and finalization.

## Find the scope

Read `AGENTS.md`, apply [scope classification](../../../changes/spec-driven-development.md#change-artifact-lifecycle)
and check for an existing owner before creating files. State the proposed
scope and why. Work in place, using short lowercase slugs with hyphens.

- For an initiative or feature spanning changes, keep shared decisions,
  constraints and sequencing in `changes/initiatives/<slug>/design.md` and
  a short `roadmap.md`. Recommend the next change. Wait for selection before
  opening its packet.
- For a selected change, use `changes/active/<slug>/design/notes.md`.
  Describe the complete outcome the maintainer can accept together. A request
  to start with one step sets the order. Leave the task and PR split to planning.

Use one conversational agent by default. Design alone grants no authority
to implement, run experiments, switch branches, stage or commit.

## Resolve the design

Trace the current flow through the relevant authority, owners, consumers
and tests. Start with the user's approach. Explain the proposed flow from
real input to observable result, what stays true, what is excluded and
where the first useful result can safely land. Distinguish integration,
activation and release. Identify the invariant behind any atomic cutover.

Settle choices that affect correctness, ownership, state lifetime, cost,
concurrency, failure recovery or required proof. Explain which existing
owner can do the work, what becomes obsolete and why new machinery is
necessary. Preserve continuing guarantees when replacing existing tests.
For a refactor, state the intended structure and preserved caller behavior.

Use repository evidence and primary sources where they affect the decision.
Separate measurements from estimates. Describe what would settle an unknown.
Ask only about unresolved material choices. Explain the consequences, compare
viable options, recommend one with reasons and ask for the specific decision.
Record the user's decision and update the notes. Silence grants no approval.

If a proposal conflicts with a standard, cite the rule, explain the tradeoff
and record whether the user keeps it, requests revision or leaves it open.
Resolve required authority updates before spec approval. Never silently
change a standard to fit the design.

## Hand off

Keep notes concise and self-contained. Link evidence and shared decisions.
Remove superseded proposals. Add supplements only when needed. Use
`Status: exploring` while revising. Set `Status: finalized` only with user
agreement and no material questions left. Report paths, agreed flow, proof,
limits and remaining decisions. Leave private choices to implementation.
Continue to specification only when requested.
