---
name: wyrd-implement
description: Implement and verify one bounded Wyrd task or review-produced remediation task, owning reversible local decisions and making the smallest sufficient change.
---

# Wyrd Implement

Implement one whole task, prove it, record the evidence in the task file, and
inspect the final diff. Work within the approved spec and accepted scope.
Own reversible implementation choices. Keep the original task as the plan. Return to the caller once,
when the task is done or a stop rule below applies. Do not spawn acceptance checkers or reviewers,
invoke task/change review, or automatically launch a review workflow. The
maintainer initiates reviews; diagnosticians investigate failures only.

## Establish the contract

Read the approved spec, the original task, and applicable repository authority.
For remediation, also read the review verdict and the remediation task under
`changes/active/<slug>/review/<review-name>/`. The approved spec and governing
authority define behavior; the task and validated findings identify work and
proof gaps within it. Preserve portions already satisfying the contract.

Read `AGENTS.md`, the nested `AGENTS.md` files for every directory the diff touches,
[spec-driven development](../../../changes/spec-driven-development.md),
[implementation execution](../../../changes/implementation-execution.md),
[maintainer style](../../../agent_docs/maintainer-style.md),
and [testing](../../../TESTING.md).
Load only references applicable to the changed surface. Follow CodeGraph
instructions and inspect the nearest owner, callers, consumers, tests,
manifests, generated projections, and `mise.toml`.

Check that the assigned task has settled outcomes and its required inputs
are available. Reuse existing tests and prior findings under
[implementation and verification](../../../changes/spec-driven-development.md#implementation-and-verification).
No separate test approval is required.

Use the task's existing acceptance list as the working checklist and evidence
record. Before editing, reconcile it with the approved obligations and the
affected behavior that must carry forward. Identify what changes, what must
still hold, and which consumer path or artifact proves each outcome. Preserve
the scenario's expected behavior, required observation boundary, and assertions
while adding evidence in place.
For an older task, annotate its existing proof rows or
bullets in place; no packet rewrite is required. Keep required negative,
concurrency, tenancy and lifecycle cases visible. Add any missing required case
with its contract reference. Never change the expected outcome to fit the code.

Apply the shared ambiguous-wording rule before interpreting unclear behavior.
Approved documents settle more than they state: a mechanism required to deliver
an approved behavior is implied by it. When wording seems to allow two
readings, take the one that the narrowest owner, the design note and the stated
outcome support, record it as an interpretation in task evidence, and continue.
Do not omit required behavior or invent a promise to close a gap.

One test may prove several acceptance observations, and one observation may
need several forms of evidence. Cite shared proof once and refer to it from
the relevant entries.

A conversation summary is not the contract. After any context compaction, and
again before recording evidence, re-read the task file and reconcile the
checklist against it.

A bounded direct instruction may be implemented without a change packet when
the caller explicitly requests it and no expensive-to-reverse decision remains.
Never use that exception to bypass an active approved spec.

## Implement

Implement the smallest cohesive change satisfying the acceptance criteria. Make
local decisions yourself, including helper decomposition, private signatures,
module placement inside the established owner, local control flow, use of
already-approved dependencies, and test structure within the
accepted boundaries. Reuse the nearest
repository behavior before adding code, abstractions, configuration, features,
or dependencies.

Revalidate relevant reuse evidence against current source before adding
graph stores, traversals, loaders, parsers, transports, validators, lifecycle
owners, caches, or orchestration layers. Record the existing owner, the precise
gap, and why the selected extension is sufficient in task evidence. Reusing
calls inside a duplicate workflow is not reuse. A cohesive struct is not proof
that another struct needs to exist.

Correct invalid mechanics locally. Mechanics are commands,
selectors, paths, and file placement; required observations and outcomes are
never mechanics. Record each mechanical deviation in task evidence. Resolve
reversible choices inside the established owner yourself. If contradictory
task instructions prevent that, return `BLOCKED` with the task conflict and route task correction
to `$wyrd-plan` without manufacturing a product approval. A necessary change to
approved behavior or a material boundary routes to `$wyrd-spec` instead.

Drive the task in focused increments, including remediation:

1. Select the next observable behavior. Reuse or write the smallest test at
   the required tier that distinguishes success from a plausible defect.
   Reproduce bugs before fixing them where practical. For a missing interface,
   start with the first runnable boundary. Avoid throwaway scaffolding.
2. Check the failure cause when available. A setup error or missing symbol
   proves no behavior. Investigate an unexpected pass before changing code.
3. Make the test pass, refactor and rerun affected checks. Before marking a
   case complete, inspect the executed assertion and identify the plausible
   incorrect behavior it would detect. Confirm the required setup occurred,
   the real caller reached the owner and the specified trigger caused the
   observation. For a limit, verify useful work occurred and the probe would
   count prohibited behavior. Missing prerequisites must fail the required
   selection, never silently skip the case. Leave unsupported claims open.
4. Record results in place and continue through the entire task. Batch related
   cases when they exercise the same change. Keep independent expected values
   and existing safeguards intact.

Do not implement speculative requirements, optional improvements, or non-goals.
Simplicity rules, including Ponytail and minimal-diff modes, govern how an
obligation is met, never whether it is met.
Use mocks where the test tier permits them without bypassing required behavior.
Do not weaken tests, hide gate failures, add sleeps for synchronization or
hand-edit generated artifacts.

The plan's decisions are made; implementing them is your job. Before raising
any question, search the spec, design notes, owning architecture and task for
the answer. If they state or imply it, follow it, cite the line in task
evidence, and continue. You own every mechanism behind an approved outcome:
private types, algorithms, internal and pod-local on-disk formats (WAL
records, manifests, staging files) provided existing data still recovers, and
order of work within settled constraints.

Stop with `SPEC_REVISION_REQUIRED` when task or packet text contradicts
`architecture/`, a locked decision, or repository rules on a boundary, or when
no reading consistent with the approved documents exists and closing the gap
would change an approved outcome or number, an architectural boundary, a
public or wire contract, a PostgreSQL schema or migration, a cross-service
contract, or a security or tenancy rule. Never edit `architecture/` to match
code written in the same change. The report names the
documents searched, why none settles it, and your recommended choice; continue
every unaffected journey before returning.

## Keep going

Your job is the whole task: every assigned journey and checkpoint implemented,
proven, and recorded in the task file, then one return. Recording evidence in
the task file is part of each step, not a step that waits for anyone. Do not
return to list remaining work, confirm a plan the task already states, or ask
permission for a step it already orders.

A redesign replaces an approved design decision or the approach a journey's
task text names. It is not a redesign to fix a regression your own change
caused, to restore required behavior that change broke, to choose a mechanism
inside the approved design, or to fix a lane you turned red. Diagnose those,
fix them at the root cause, record the diagnosis, and continue. Stop for a
redesign only when the approved approach itself cannot meet a requirement;
the report names the failed approach, the evidence, and your recommendation.

## Diagnose unexpected failures

An unexpected test, lane, or check failure is a defect to diagnose, not a gate
to satisfy. Before editing to fix it, re-run it with tracing on (`WYRD_LOG`,
else `RUST_LOG`), read the trace, and append a diagnosis to the task evidence:

- **Symptom:** what failed and where;
- **Evidence:** the trace lines or source locations that show the failure;
- **Cause:** the code-level reason it fails; "flaky" or "timing" is not a
  cause; and
- **Fix site:** the shared owner where the fix belongs and the other callers
  checked there.

Correct routine fixture, selector and setup errors locally while preserving
the planned assertions. If the cause remains unclear after tracing, a fix
failed repeatedly, or concurrency makes the evidence ambiguous, use a fresh
read-only diagnostician for that failure. Supply the command, trace and diff.
Record its diagnosis and correct the shared cause. A conflict with required
behavior follows the task or spec correction rules above.
The diagnostician does not audit acceptance, issue a completion verdict, or
become a reviewer. Expected missing-behavior RED failures need no diagnostician.

## Never invent complexity

If there is already a standard and conventional way to do something (a
published standard such as an RFC, or the established practice of comparable
widely used projects), reuse it when it satisfies the approved behavior and
repository authority. Add machinery only for a demonstrated contract gap.
A different conventional implementation is not itself a defect, and convention
does not override an explicit Wyrd requirement. Route an actual conflict through
the shared task/spec correction rules; do not invent another obligation.

## Delegate by acceptance scenario

A subagent receives the verbatim task text and the journeys or owner pieces
it owns, plus the repository rules for its write set, never a paraphrase. It
returns evidence for those entries; verify the assertions or inspect the cited
non-runtime proof, as appropriate, before accepting its work.

## Verify and record evidence

Run one final affected verification set: focused named tests (related tests may
share an exact selector), owner checks needed for proof outside those tests,
applicable boundary, format and lint checks, `git diff --check`, and a final
tracked and untracked diff audit. Reuse passing results while their relevant
inputs remain unchanged; do not add overlapping lanes or repeat checks as a
checklist. Do not run full user-journey suites or broad aggregates for a task or
remediation; they run once at change review. Preserve the required consumer,
dependencies, assertions, refusal paths and side effects when correcting a
command or fixture. Record why the substitute is equivalent under
[equivalent verification](../../../changes/implementation-execution.md#equivalent-verification).

Update the existing acceptance entries with actual assertion or observation
locations, results and any observed pre-fix failure, the tested revision or
working-tree reference, and material limitations. Record each exact
command once and refer to it from the entries it covers. Leave a required case
open if its proof cannot run, and record the specific impediment. Already-correct
behavior may use existing proof. For documentation and structural outcomes,
inspect the required content or artifact and cite the observation.

Use evidence appropriate to the claim: runtime assertions at the required test
tier for behavior, cited source/diff inspection for structural constraints,
content review for documentation, and generated-output checks for projections.
A successful build or docs check alone does not prove required behavior or
document content. Shared evidence may cover multiple obligations; identify the
cases it proves without duplicating the evidence. A grouped row passes only
when every required case has proof. An obligation without adequate cited proof
is `FAIL`; "known limit", "deviation", "covered by design", or "covered elsewhere"
alone is not `PASS`.

Also confirm that every non-goal remained excluded and no unrelated file was
changed. Record commands and material limits without narrating implementation.

Before returning `IMPLEMENTED`, inspect your own diff and reconcile the assigned
spec requirements, task scenarios, assertions, and recorded execution results.
Strengthen inadequate proof and rerun affected checks before returning.
Resolve or mark `FAIL` every unproven requirement or case. This self-check does
not grant independent acceptance and must not spawn a checker or reviewer.

Return `IMPLEMENTED` only when every assigned requirement and required proof
passes. An unproven case is work to finish, not itself a blocker. Continue
in-scope recovery and unaffected work; return `BLOCKED` only when no in-scope
solution remains because access, authority or a task correction is needed.
Name the open requirements and impediment. Return `SPEC_REVISION_REQUIRED`
under the stop rule in Implement. Include the task path, behavioral results,
material risks and diff or commit reference. Commit only when requested.
Return the candidate reference and evidence to the caller. Only an independent
`$wyrd-task-review` initiated by the maintainer can complete the task.
Implementation does not approve, merge, push, or deploy it.
