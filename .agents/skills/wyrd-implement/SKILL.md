---
name: wyrd-implement
description: Implement one accepted Wyrd task or remediation, writing tests alongside new capabilities and preserving approved regression tests.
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

Before production edits on a packet task, including remediation, match
each scenario to its independent `ACCEPTANCE_READY` verdict, spec revision
and base. Apply [executable acceptance](../../../changes/spec-driven-development.md#executable-acceptance)
per case. For new capabilities verify the accepted observations. For existing
behavior also check the reviewed tests, identities and controls against
[acceptance integrity](../../../changes/spec-driven-development.md#acceptance-integrity).
If required review is missing or accepted proof changed, preserve affected
scope, finish unaffected work and return `BLOCKED` for correction or review.
Apply the [recovery rules](../../../changes/spec-driven-development.md#tdd-execution)
when work preceded review. Never approve your own tests.

Use the task's existing acceptance list as the working checklist and evidence
record. Before editing, reconcile it with the approved obligations and the
affected behavior that must carry forward. Identify what changes, what must
still hold, and which consumer path or artifact proves each outcome. Preserve
the scenario's expected behavior, required observation boundary, and assertions
while adding evidence in place.
For an older task, annotate its existing proof rows or
bullets in place; no packet rewrite is required. Keep required negative,
concurrency, tenancy and lifecycle cases visible. Report any missing case
to the acceptance author with its contract reference.

Apply the shared ambiguous-wording rule before interpreting unclear behavior.
Approved documents settle more than they state: a mechanism required to deliver
an approved behavior is implied by it. When wording seems to allow two
readings, take the one that the narrowest owner, the design note and the stated
outcome support, record it as an interpretation in task evidence, and continue.
If a material choice remains unresolved, follow
[implementation readiness](../../../changes/spec-driven-development.md#implementation-readiness).
Return `BLOCKED` for incomplete task mechanics or `SPEC_REVISION_REQUIRED`
for a contract change. Continue unaffected work.

One test may prove several acceptance observations, and one observation may
need several forms of evidence. Cite shared proof once and refer to it from
the relevant entries. A test selector proves only the assertions it contains.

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
already-approved dependencies, and supplemental test structure within the
accepted boundaries. Reuse the nearest
repository behavior before adding code, abstractions, configuration, features,
or dependencies.

Revalidate relevant reuse evidence against current source before adding
graph stores, traversals, loaders, parsers, transports, validators, lifecycle
owners, caches, or orchestration layers. Record the existing owner, the precise
gap, and why the selected extension is sufficient in task evidence. Reusing
calls inside a duplicate workflow is not reuse. A cohesive struct is not proof
that another struct needs to exist.

For mechanics outside accepted proof, correct invalid instructions locally. Mechanics are commands,
selectors, paths, and file placement; required observations and outcomes are
never mechanics. Record each mechanical deviation in task evidence. Resolve
reversible choices inside the established owner yourself. If contradictory
task instructions prevent that, return `BLOCKED` with the task conflict and route task correction
to `$wyrd-plan` without manufacturing a product approval. A necessary change to
approved behavior or a material boundary routes to `$wyrd-spec` instead.

Work one journey at a time. Bounded direct work follows the same scenario
rules without a packet verdict.

1. Choose the applicable path for each case.
   - For a new capability without an executable path, write the journey tests
     alongside the implementation against its real interfaces. Exercise all
     accepted observations and failure cases. Record the actual selectors,
     assertions and results. TDD is `NOT_APPLICABLE`. No RED/GREEN cycle or
     separate preapproval of the test code is required.
   - For a change to existing behavior, inspect the accepted baseline failure
     and refresh it before edits if needed. Explain unexpected passes and make
     the regression tests pass without changing accepted proof.
2. Verify the delivered behavior through the required consumer and demonstrate
   failure controls. Add focused owner tests for distinct behavior.
3. Refactor within the agreed boundaries. Before advancing, run the focused
   journey, affected earlier journeys and deterministic invariant checks.
   Inspect ownership, obsolete paths, isolation, complexity, documentation and
   local rules. Apply the shared [comparison and verification rules](../../../changes/spec-driven-development.md#tdd-execution).
4. Record actual cases, controls, commands, results and candidate identity.
   Missing measurements, skipped cases and empty selections fail verification.

Do not implement speculative requirements, optional improvements, or non-goals.
Simplicity rules, including Ponytail and minimal-diff modes, govern how an
obligation is met, never whether it is met.
Do not weaken tests, hide gate failures, add sleeps for synchronization, mock
away required behavior, or hand-edit generated artifacts.

The plan's decisions are made; implementing them is your job. Before raising
any question, search the spec, design notes, owning architecture and task for
the answer. If they state or imply it, follow it, cite the line in task
evidence, and continue. You own equivalent private choices within those decisions, including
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

Without a stated cause there is no fix. Spawn a fresh read-only diagnostician
before fixing when the fix would touch a test or assertion, a timeout, sleep,
retry, `#[ignore]`, `#[allow]`, or skip; when a previous fix for the same
failure did not hold; when the fix site is outside the task's write set; or
when the cause involves timing, ordering, or concurrency. Give it only the
failing command, the trace, and the diff, never your hypothesis. It returns the
cause, fix site, and affected callers. Record its report beside the diagnosis,
then route accepted proof changes to the acceptance author. Otherwise apply
the Ponytail ladder to the smallest fix at that root cause.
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
remediation; they run once at change review. For verification outside the
accepted proof, preserve the required consumer,
dependencies, assertions, refusal paths and side effects when correcting a
command or fixture. Record why the substitute is equivalent under
[equivalent verification](../../../changes/implementation-execution.md#equivalent-verification).

Update the existing acceptance entries with actual assertion or observation
locations, RED and GREEN results where required, the tested revision or
working-tree reference, and material limitations. Record each exact
command once and refer to it from the entries it covers. Leave a required case
open if its proof cannot run, and record the specific impediment. Already-correct
behavior may use existing proof. For documentation and structural outcomes,
inspect the required content or artifact and cite the observation.

Report behavioral verification, TDD compliance and acceptance review history
separately. Disclose missed RED and late review independently. Route missing
review through the caller. Later controls cannot establish test-first history.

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
Check whether a plausible incomplete implementation could pass the recorded
checks. If it could, identify the gap and route required acceptance changes
for independent review. Compare delivered tests with the accepted scenarios and any pinned
baseline tests. Rerun checks affected by subsequent edits.
Resolve or mark `FAIL` every unproven requirement or case. This self-check does
not grant independent acceptance and must not spawn a checker or reviewer.

Return `IMPLEMENTED` only when every assigned requirement and required proof
passes. An unproven case is work to finish, not itself a blocker. Continue
in-scope recovery and unaffected work; return `BLOCKED` only when no in-scope
solution remains without required acceptance review, unavailable authority or a task correction, naming
the open requirement references and exact impediment. Return
`SPEC_REVISION_REQUIRED` only under the stop rule in Implement. A goal, stop hook, or completion
pressure never justifies a `PASS`. Return the status with the task path,
behavioral verification status, TDD compliance (`PASS`, `VIOLATED`, or
`NOT_APPLICABLE`), material risk, and diff or commit reference. `IMPLEMENTED`
reports verified behavior; it does not erase a TDD violation, which must remain
visible to independent task review. Create a commit only when requested.
Return the candidate reference and evidence to the caller. Only an independent
`$wyrd-task-review` initiated by the maintainer can complete the task.
Implementation does not approve, merge, push, or deploy it.
