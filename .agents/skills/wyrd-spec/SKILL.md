---
name: wyrd-spec
description: Turn finalized Wyrd design notes and supplements into a concise human-approved behavioral contract, preserving settled decisions without adding requirements or redesigning the solution.
---

# Wyrd Spec

Record one human-approved contract for the whole change. Read `AGENTS.md`,
the [specification contract](../../../changes/spec-driven-development.md#specification-contract)
and the finalized design and relevant supplements. Check the owning authority
and actual consumers for the affected boundary.

## Find the agreement

Reuse an approved spec covering the request. An additional task or PR within
that contract needs no new spec. If only a roadmap exists or a material choice
remains, return the precise gap to [design](../wyrd-design/SKILL.md).
Preserve existing approved packets without recreating their design history.

## Write the draft

Use `changes/active/<slug>/spec.md` and the workflow's revision metadata.
Follow [scope discipline](../../../changes/spec-driven-development.md#scope-discipline)
and [maintainer guidance](../../../changes/spec-driven-development.md#write-for-maintainer-approval).
Link the design. State the outcome, scope, exclusions and material constraints.
Describe each promise once with a stable ID. Include what must keep working
between merges, the integrated result and any conditions for activation.

For each promise, connect the real trigger and starting conditions to what
the consumer observes, including relevant refusals and prohibited effects.
Explain what proves the intended work ran and what would fail if it did not.
For a bound, name the units, limit and measurement boundary. For a structural
change, name the artifact and property to inspect. Leave scenarios, PRs and
verification scheduling to planning.

## Approval

Complete the [independent comprehension pass](../../../changes/spec-driven-development.md#independent-comprehension-pass)
before handoff. Return the path, revision, status, outcome, proof and decision
requested. Disclose any review limitation.

Only explicit human approval moves a draft to `approved`. A material revision
requires renewed approval. Once approved, hand the same packet to
[planning](../wyrd-plan/SKILL.md) within the user's requested scope.
