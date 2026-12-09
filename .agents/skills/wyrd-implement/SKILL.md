---
name: wyrd-implement
description: Implement and verify one bounded Wyrd task or review-produced remediation task, owning reversible local decisions and making the smallest sufficient change.
---

# Wyrd Implement

Implement one task, prove it, and inspect the final diff. Own reversible local
technical decisions. Do not expand the task into another implementation plan.
Return the result to the caller. Do not spawn acceptance checkers or reviewers,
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

Use the task's existing acceptance list as the working checklist and evidence
record. Before editing, reconcile it with the approved obligations and the
affected behavior that must carry forward. Identify what changes, what must
still hold, and which consumer path or artifact proves each outcome. Preserve
the scenario's expected behavior, required observation boundary, and assertions
while adding evidence in place.
For an older task, annotate its existing proof rows or
bullets in place; no packet rewrite is required. Keep required negative,
concurrency, tenancy and lifecycle cases visible. Add a missing required case
only with its contract reference, without expanding approved scope.

Apply the shared ambiguous-wording rule before interpreting unclear behavior.
Resolve reversible private choices yourself. If the spec and owning authority
leave materially different behavioral readings, report the exact wording,
competing interpretations, and smallest decision needed; continue unaffected
work. Do not guess, omit required behavior, or invent a promise to close the gap.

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
already-approved dependencies, and test or fixture structure. Reuse the nearest
repository behavior before adding code, abstractions, configuration, features,
or dependencies.

Revalidate relevant reuse evidence against current source before adding
graph stores, traversals, loaders, parsers, transports, validators, lifecycle
owners, caches, or orchestration layers. Record the existing owner, the precise
gap, and why the selected extension is sufficient in task evidence. Reusing
calls inside a duplicate workflow is not reuse. A cohesive struct is not proof
that another struct needs to exist.

Do not obey invalid task mechanics literally. Mechanics are commands,
selectors, paths, and file placement; required observations and outcomes are
never mechanics. Record each mechanical deviation in task evidence. Resolve
reversible choices inside the established owner yourself. If contradictory
task instructions prevent that, return `BLOCKED` with the task conflict and route task correction
to `$wyrd-plan` without manufacturing a product approval. A necessary change to
approved behavior or a material boundary routes to `$wyrd-spec` instead.

Choose cohesive implementation increments; acceptance scenarios define coverage,
not a mandatory execution sequence. Batch related tests and changes when they
exercise the same behavior. For bug fixes, reproduce the defect with a focused
failing regression test before the fix where practical. For new behavior,
prefer focused test-first work when useful, without requiring a RED/GREEN cycle
per scenario or temporary production scaffolding to obtain a runtime failure.
Record actual failures and results honestly; compilation and setup errors do
not establish behavioral RED.

During iteration, run focused tests for affected behavior rather than routine
baseline suites. Prepare required server and SDK native artifacts once, then
rebuild when relevant native inputs, dependencies, features, toolchains or build
settings change. Reuse current artifacts for language-test-only edits and runs;
do not rerun native setup merely because another scenario is being verified.
Preserve repository-managed services and required language-boundary proof.

Do not implement speculative requirements, optional improvements, or non-goals.
Simplicity rules, including Ponytail and minimal-diff modes, govern how an
obligation is met, never whether it is met.
Do not weaken tests, hide gate failures, add sleeps for synchronization, mock
away required behavior, or hand-edit generated artifacts.

Stop with `SPEC_REVISION_REQUIRED` only when correctness requires changing an
approved outcome, public or persisted contract, architectural boundary,
cross-service or concurrency semantics, security or tenancy rule,
compatibility requirement, or another expensive-to-reverse decision. Otherwise
resolve repository-local details and continue.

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
then apply the Ponytail ladder to the smallest fix at that root cause.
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

A subagent receives the verbatim task text and the acceptance entries it
owns, plus the repository rules for its write set, never a paraphrase. It
returns evidence for those entries; verify the assertions or inspect the cited
non-runtime proof, as appropriate, before accepting its work.

## Verify and record evidence

Run one final affected verification set: focused named tests (related tests may
share an exact selector), owner checks needed for proof outside those tests,
applicable boundary, format and lint checks, `git diff --check`, and a final
tracked and untracked diff audit. Reuse passing results while their relevant
inputs remain unchanged; do not add overlapping lanes or repeat checks as a
checklist. Do not run full user-journey suites or broad aggregates for a task or
remediation; they run once at change review. A corrected command, test, or
fixture may stand in only if it preserves the required consumer path or artifact,
dependency boundary, and assertions, including relevant refusal paths and side
effects. Record why the substitute is equivalent under
[equivalent verification](../../../changes/implementation-execution.md#equivalent-verification).

Update the existing acceptance entries with actual assertion or observation
locations, results, the tested revision or working-tree reference, and material
limitations. Record observed pre-fix failures when available. Record each exact
command once and refer to it from the entries it covers. Leave a required case
open if its proof cannot run, and record the specific impediment. Already-correct
behavior may use existing proof. For documentation and structural outcomes,
inspect the required content or artifact and cite the observation.

Report required behavioral proof, not a per-scenario TDD compliance verdict.
Production preceding a failing test is not itself a violation under this
workflow. Preserve historical evidence honestly and never manufacture RED
history or undo correct code to obtain it. Older task instructions requiring
one RED/GREEN cycle per scenario are superseded execution mechanics; preserve
their required observations and test tiers.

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
checks. If it could, strengthen the proof at the required boundary.
Resolve or mark `FAIL` every unproven requirement or case. This self-check does
not grant independent acceptance and must not spawn a checker or reviewer.

Return `IMPLEMENTED` only when every assigned requirement and required proof
passes. An unproven case is work to finish, not itself a blocker. Continue
in-scope recovery and unaffected work; return `BLOCKED` only when no in-scope
solution remains without unavailable authority or a task correction, naming
the open requirement references and exact impediment. Return
`SPEC_REVISION_REQUIRED` when closing one needs clarification of approved
behavior or an expensive-to-reverse decision. A goal, stop hook, or completion
pressure never justifies a `PASS`. Return the status with the task path,
behavioral verification status, material risk, and diff or commit reference.
`IMPLEMENTED` reports verified behavior. Create a commit only when requested.
Return the candidate reference and evidence to the caller. Only an independent
`$wyrd-task-review` initiated by the maintainer can complete the task.
Implementation does not approve, merge, push, or deploy it.
