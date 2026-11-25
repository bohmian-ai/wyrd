---
name: wyrd-plan
description: Turn an approved Wyrd spec and finalized design into bounded tasks with observable behavioral scenarios ordered for test-first implementation, without adding requirements.
---

# Wyrd Plan

Translate the approved contract and agreed design into executable work. Carry
the selected approach into tasks; decompose the flow without enlarging the
agreement or designing a replacement solution. Leave unsettled reversible
coding choices to `$wyrd-implement`.

Requirements stay defined once in the approved spec. This plan owns the
scenarios that exercise them, not a second formulation of the promises.

Do not use this skill for review remediation. Validated implementation findings
go directly to `$wyrd-implement`; findings that change approved behavior go to
`$wyrd-spec`.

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
- the existing owner, missing behavior and implementation approach carried
  forward from the design;
- inputs and their actual sources, outputs and their consumers;
- an ordered acceptance scenario list mapped once to the approved obligations;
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

Order behavioral acceptance scenarios for test-first implementation. Start with
the smallest observable behavior, then add the required variants and failure
cases. For each scenario, reference its approved requirement or governing
authority and state the starting state, real input and source, actor or
trigger, expected result or state transition, and required absence of side
effects. Identify the test tier and actual consumer path, and what missing
behavior should make the test fail before production changes. Group
equivalent cases without hiding required negative, concurrency, tenancy or
lifecycle coverage. Each scenario is one test-first cycle, not a separate task.
Do not prescribe private implementation steps or predict refactoring. For
static or already-correct behavior, name the appropriate proof without
manufacturing tests or production changes.

This list is also the implementation evidence record: the implementer adds
actual assertion locations, focused commands, observed RED failures, GREEN
results, and material limitations in place. The expected behavior stays fixed.
Do not create a second obligations ledger or repeat the scenarios in a
separate verification table. An outcome label or test name alone is not a
scenario; a build or disconnected fixture cannot prove a delivered flow.

Proof must exercise the task's actual inputs and demonstrate its promised
outputs. At connected boundaries, establish that the downstream consumer uses
the predecessor's output through the agreed path. Preserve the end-to-end
acceptance journey; disconnected fixtures alone do not prove the delivered flow.

Identify the test owner, tier and existing runner. Include exact focused
commands for existing tests named in the task. Do not invent names or selectors
for tests that do not exist; the implementer records their actual focused
commands after adding them, before RED. List only the owner lanes, boundary
checks and format/lint checks needed for the task. Integrated change review
owns full journey lanes for shipped surfaces and any required broad aggregate.

A task that builds or changes UI pages with an approved mock includes proof
against that mock: source comparison plus production-vs-mock screenshots at the
mock's widths in light and dark (`wyrd-ui` § Matching an approved mock). The mock
is the source of truth. A task that adds or changes a UI route that reads Bifrost
includes a query-audit scenario (`wyrd-ui` § Frontend rules). That scenario
enumerates per-load and per-interaction queries, removes fan-out and duplicates,
proves pruning predicates and exact SQL aggregation, and adds a query-count
regression test.

Private helpers, signatures, module layout, algorithms, control flow, test
fixtures and use of already-approved dependencies remain implementation-owned.

## Check and hand off

Confirm coverage of approved obligations and the agreed flow without adding
new ones. Respect exclusions, check each input's source and dependency output,
and ensure the combined proof connects the delivered flow. Check that the first
behavioral scenario can drive implementation before later scenarios are added.
Apply the shared ambiguous-wording rule. Resolve unclear task wording from the
spec and authority; if materially different behavioral readings remain, return
the exact wording, interpretations, and smallest decision needed for spec
clarification. Do not pass an ambiguous behavioral contract to implementation.
Stop elaborating when the outcome, affected owner, material constraints and credible verification
are clear. A conceivable failure mode alone does not authorize another requirement.

Complete the shared independent comprehension pass over the spec and tasks.
Repair explanations without expanding approved semantics. Planning does not
implement, approve, merge or issue a separate readiness verdict.

Return `TASKS_PROPOSED`, `PLAN_BLOCKED`, or `SPEC_REVISION_REQUIRED`, followed by
task paths and a short summary of the work, verification, and any material
blocker or remaining comprehension-review limitation.
