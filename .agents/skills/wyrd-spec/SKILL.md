---
name: wyrd-spec
description: Record the agreed behavior of one Wyrd change for human approval, or revise its existing contract.
---

# Wyrd Spec

Read `AGENTS.md`, the finalized design and relevant supplements. Check the
owning authority and actual consumers. Reuse an approved spec that already
covers the request. If only a roadmap exists or a material choice remains,
return the precise gap to [design](../wyrd-design/SKILL.md).

Follow the [specification contract](../../../changes/spec-driven-development.md#specification-contract)
in `changes/active/<slug>/spec.md`. Write for the
[maintainer's decision](../../../changes/spec-driven-development.md#write-for-maintainer-approval).
For each promise, identify what the caller relies on and how a broken
result would be detected. Give bounds units and measurement boundaries.
For structural outcomes, name the artifact and observable property.

Check [scope discipline](../../../changes/spec-driven-development.md#scope-discipline).
Keep guarantees with their current owners. For example, requiring a build
to use current inputs leaves the tool's freshness algorithm alone unless
the approved decision changes it. Omit speculative defenses and private
recipes. Preserve explicit architectural, safety and proof constraints.

Complete the [independent comprehension pass](../../../changes/spec-driven-development.md#independent-comprehension-pass).
Report path, revision, status, outcome, proof, limitations and the decision
requested. Only explicit human approval moves a draft to `approved`.
Hand the approved packet to [planning](../wyrd-plan/SKILL.md) only within
the requested scope.
