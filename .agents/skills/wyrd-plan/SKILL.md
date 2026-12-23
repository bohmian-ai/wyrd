---
name: wyrd-plan
description: Turn an approved Wyrd spec and finalized design into bounded tasks with observable acceptance criteria, without adding requirements.
---

# Wyrd Plan

Translate the approved contract and agreed design into executable work. Carry
the selected approach into tasks; decompose the flow without enlarging the
agreement or designing a replacement solution. Leave unsettled reversible
coding choices to `$wyrd-implement`.

Requirements stay defined once in the approved spec. This plan owns the
scenarios that exercise them, not a second formulation of the promises.

Review owns the current remediation entry. Correct task wording when requested and
leave implementation and regression tests to `$wyrd-implement`.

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

Follow the [task contract](../../../changes/spec-driven-development.md#task-contract).
Give each independently testable slice one owner and one observable result.
Keep its necessary contracts, projections, consumers and tests together.
Reconsider estimates above the sizing guideline. Explain unavoidable coupling.
For a shared design, make the first task exercise a real consumer end to end.
Require its independent acceptance before repeating the pattern. Never make a
single task the first review point for several independently testable owners.

Identify disjoint work by actual dependencies, state, write sets and proof.
Sequence the rest. Distinguish internal integration from release constraints.
Return a material change in delivery promises for approval.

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
separate scenarios. Within a journey, separate required cases when their
triggers, observation boundaries or failure conditions differ. Use a compact
table when prose would obscure those differences. Order journeys by real
dependencies and identify the first usable input.

Map every assigned obligation to proof in the existing acceptance list.
For structural or documentation outcomes, name the artifact and property to
inspect. For each journey, reference its approved requirements or governing authority
and state the actor, starting state, real input and source, trigger, expected
result and required absence of side effects, and its cases. Identify the
journey test's tier and consumer path, any focused owner test for distinct
behavior, and the expected missing-behavior failure. Leave equivalent private
mechanics open. For static or already-correct behavior, identify appropriate
proof without manufacturing tests or production changes.

Keep one acceptance list. Define what must be true before code is written.
For each material risk describe the incorrect result the assertion catches.
For a read budget, for example, specify the expected rows as well as the
statement ceiling and how to tell the counter was active. At a task boundary
require the downstream consumer to use the actual predecessor output.

Look for existing proof before assigning new work. For each gap identify
the missed regression and least expensive faithful boundary. Share one test
across related criteria and test shared mechanics once at their owner.
Separate task checks from [integrated checks](../../../TESTING.md#which-lane-do-i-run).
List only checks needed for the affected behavior and mandatory gates.

Follow [test command precision](../../../changes/spec-driven-development.md#test-command-precision).
Identify the existing harness and required checks. Leave new test names,
fixtures, commands and execution evidence to implementation. Do not write
test patches, run baseline suites or request separate test approval in planning.

## Check and hand off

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
Hand the proposed tasks to the caller. If requested, `$wyrd-task-review`
checks readiness against the approved spec and actual dependencies.

Return `TASKS_PROPOSED`, `PLAN_BLOCKED`, or `SPEC_REVISION_REQUIRED`, followed by
task paths and a short summary of the work, verification, and any material
blocker or remaining comprehension-review limitation.
