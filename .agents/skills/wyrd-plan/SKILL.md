---
name: wyrd-plan
description: Turn an approved Wyrd spec and finalized design into decision-complete tasks with scenarios for new capabilities and baseline tests for existing behavior for independent review before production edits, without adding requirements.
---

# Wyrd Plan

Translate the approved contract and agreed design into executable work. Carry
the selected approach into tasks; decompose the flow without enlarging the
agreement or designing a replacement solution. Leave unsettled reversible
coding choices to `$wyrd-implement`.

Requirements stay defined once in the approved spec. This plan owns the
scenarios that exercise them, not a second formulation of the promises.

Review owns remediation tasks. For an existing finding, author or correct
only the requested proof against the validated task. Never redesign the fix
or amend approved behavior here.

## Establish the contract

Require an explicitly approved `changes/active/<slug>/spec.md`. Read `AGENTS.md`,
applicable directory guidance, [spec-driven development](../../../changes/spec-driven-development.md),
[implementation execution](../../../changes/implementation-execution.md), and
[testing](../../../TESTING.md). Load only architecture references applicable to
the change. Follow CodeGraph instructions and inspect the owners, consumers,
tests, manifests and `mise.toml` tasks needed to locate the work and its proof.

Read the finalized design notes and relevant supplements alongside the approved
spec. Use the agreed implementation approach, flow and rationale to write the
tasks. Explicitly settled constraints and approved semantics govern;
illustrative private mechanics remain guidance. Revalidate research only where
it matters to the task. Existing approved packets without design notes remain
usable; do not invent a design or force retroactive artifacts.

Do not add product guarantees, supported cases, interfaces, operational features
or acceptance obligations. A newly discovered material need returns to
the design conversation, with `$wyrd-spec` revision and renewed approval when
the approved contract must change; optional improvements stay outside the plan.
Return `SPEC_REVISION_REQUIRED` when an unresolved decision materially changes
the outcome, public or persisted contract, required ownership, or safety
boundary. Ordinary implementation uncertainty is not a spec blocker.

## Decompose only as needed

Default to one task. Split for a real dependency, distinct behavioral owner, or
independently deliverable outcome. Each task includes the necessary consumer,
contract, generated projection and test updates for its outcome. Do not split
by file, agent, phase, mechanical update or arbitrary size target.

Identify the existing owner and missing behavior. Keep routine reuse references
brief. When proposing new machinery or a changed ownership boundary, compare
the existing owner's complete workflow and explain why extending it cannot
appropriately satisfy the outcome. Reusing leaf calls inside duplicate
orchestration is insufficient. Paths and symbols guide implementation; they
are not an allowlist.

## Write bounded tasks

Write tasks under `changes/active/<slug>/tasks/` with compact metadata for task
ID, status, approved spec revision, mapped obligations and real dependencies.
Use the smallest structure that conveys:

- outcome and scope, including relevant exclusions;
- exact production paths, owning types, entry points, affected callers,
  missing behavior, replacements and preserved coverage;
- material signatures, state lifetime, error propagation, admission and
  accounting order settled by design or authority;
- inputs and their actual sources, outputs and their consumers;
- an ordered list of user-journey scenarios mapped once to the approved
  obligations;
- credible verification at the required test tier; and
- any real dependency or material blocker.

Name the design sections or supplements that explain the selected approach.
Keep the task self-contained enough to execute without rediscovering the
solution. Do not require a fixed step count or empty sections. Do not repeat
the spec or invent extra cases to fill a template. Preserve the journeys,
language surfaces and safeguards required by applicable repository authority.

Each task implements an agreed part of the flow:
input and source → agreed change → output and consumer → observable proof.
An input comes from existing repository behavior or an identified predecessor
task's output. State which output a dependency supplies; do not add placeholder
tasks for capabilities that already exist or fabricate inputs to hide a gap.

Group the task's changes into user-journey scenarios. A scenario is one
actor's goal followed from real input through the delivered flow to the result
that actor observes, covering every agreed change the journey crosses. Write
one scenario per distinct user outcome; a change with no user outcome of its
own belongs to the journey it serves. Required variants, negative, tenancy,
concurrency, restart and lifecycle cases are cases inside their journey, not
separate scenarios. Order journeys so the first can drive implementation
independently of later journeys.

Map every assigned obligation to proof in the existing acceptance list.
For structural or documentation outcomes, name the artifact and property to
inspect. For each journey, reference its approved requirements or governing authority
and state the actor, starting state, real input and source, trigger, expected
result and required absence of side effects, and its cases. Identify the
journey test's tier and consumer path, any focused owner test for distinct
behavior, and the expected baseline failure for changed behavior. Leave equivalent private
mechanics open. For static or already-correct behavior, identify appropriate
proof without manufacturing tests or production changes.

Keep one acceptance list. The implementer appends results, tested revisions
and limitations without changing the agreed observations.

## Prepare acceptance by scenario

Apply [executable acceptance](../../../changes/spec-driven-development.md#executable-acceptance)
per case, including mixed tasks and remediation. Pin the starting source,
spec revision and task. Use real predecessor outputs when available.
Do not edit production behavior.

- **New capability with no executable path.** Describe the concrete cases,
  expected observations, test owner, tier, runner, setup and how to detect
  a plausible shortcut. Hand off scenarios only. Leave test code, fixtures,
  exact selectors and execution to the implementer. No stand-ins, baseline
  runs or RED/GREEN evidence. Record TDD `NOT_APPLICABLE`.
- **Changed executable behavior.** Reuse adequate proof or write the missing
  tests and support in the owning harness, separately from implementation.
  Record assertion sites, exact commands and selectors, actual behavioral
  RED, controls and limits. For preserved behavior record existing proof.
  Pin the test-only changes under [acceptance integrity](../../../changes/spec-driven-development.md#acceptance-integrity).
  Keep a missing dependency or setup failure visible as a blocker.

List the affected previously passing journeys, deterministic checks and
structural checks to repeat per journey. For explicitly requested benchmarks,
identify the frozen baseline, matching workload, comparison command and
independent approved criteria. Include applicable owner, boundary, format and
lint checks. Reserve full journey lanes and broad aggregates for change review.

## Check and hand off

Apply [implementation readiness](../../../changes/spec-driven-development.md#implementation-readiness)
before handing off each scope. Write for a small model at high reasoning
effort. Walk the actual interfaces in order, including a material failure.
Name where each consequential decision is settled. If two plausible
implementations diverge, resolve the decision in the task from its owner
or report the specific blocker. Never use a passing example to fill in a
missing decision. Identify deferred work separately.

Confirm coverage of approved obligations and the agreed flow without adding
new ones. Respect exclusions, check each input's source and dependency output,
and ensure the combined proof connects the delivered flow. Check that the first
behavioral scenario can drive implementation without depending on later scenarios.
Apply the shared ambiguous-wording rule. Resolve unclear task wording from the
spec and authority; if materially different behavioral readings remain, return
the exact wording, interpretations, and smallest decision needed for spec
clarification. Do not pass an ambiguous behavioral contract to implementation.
Stop elaborating when the outcome, affected owner, material constraints and credible verification
are clear. A conceivable failure mode alone does not authorize another requirement.

Complete the shared independent comprehension pass over the spec and tasks.
Ask whether a plausible incomplete implementation or a test that bypasses the
required boundary could still pass the scenario. If it could, tighten the
scenario around the required observation.
Repair explanations without expanding approved semantics. Planning never
edits production code, merges or grants readiness.
Return the pinned task and applicable baseline proof for maintainer-initiated
`$wyrd-task-review` in acceptance mode. Only `ACCEPTANCE_READY` releases
the corresponding runtime work.

Return `TASKS_PROPOSED`, `PLAN_BLOCKED`, or `SPEC_REVISION_REQUIRED`, followed by
task paths and a short summary of the work, verification, and any material
blocker or remaining comprehension-review limitation.
