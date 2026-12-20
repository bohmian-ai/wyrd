---
name: wyrd-task-review
description: Check proposed Wyrd tasks for readiness or independently verify a completed task candidate and prepare remediation.
---

# Wyrd Task Review

The maintainer initiates review. For proposed tasks use readiness review
only. For implemented tasks and fixes use candidate review. Return the
verdict without launching implementation or another review.

The approved spec defines behavior. Tasks define scenarios, implementation
records evidence, and review independently verifies all three against source.
A task can omit required behavior or prescribe invalid mechanics. Neither its
wording, passing tests, nor a finding creates new product authority. This is an
acceptance audit, not an opportunity to improve, redesign, or refactor.

## Readiness review

Use one independent reader for the requested tasks together. Read the approved
spec, proposed tasks, applicable authority and
[workflow](../../../changes/spec-driven-development.md#review-and-remediation).
Check actual owners, consumers and available harnesses where needed. Confirm
that each task can finish with existing inputs or named predecessor outputs,
that the order works, and that no material decision is left to the implementer.
Check planned observations against the spec. Identify any plausible shortcut
that would satisfy the wording while violating the approved behavior.

Return a concise verdict with task references and the smallest necessary
corrections. Use `READY` for executable plans, `REVISE_TASKS` for missing cases,
unclear checks or dependency errors, `SPEC_REVISION_REQUIRED` for material
contract decisions and `BLOCKED` for unavailable inputs needed for review.
A named predecessor output suffices for planning. Verify it exists before
implementing the dependent task.
Do not require test files, runs, checksums, candidate reports or remediation
tasks. Stop here. The remaining instructions apply only to implemented work.

## Candidate review

Require every touched repository root (including sibling fork repositories in
multi-repo candidates), unambiguous base and candidate identities (committed
`<base>...<candidate>` refs, or `WORKING_TREE` pinned by base `HEAD` plus a
diff/untracked checksum when reviewing uncommitted work), the governing
contract (approved spec revision and original task, or active plan and
companion phase specs for phased/experimental changes), actual diffs, governing
authority, available verification results, and any optional implementer-supplied
supporting artifacts (CPU/memory profiles, benchmark outputs, trace logs,
layout/byte audits, or notes). Keep the pinned source immutable. Exclude only review outputs and
appended evidence from source checksums. If reviewed inputs change during
review, return `BLOCKED`.

Read `AGENTS.md`, nested `AGENTS.md` files for the changed directories,
[spec-driven development](../../../changes/spec-driven-development.md),
[maintainer style](../../../agent_docs/maintainer-style.md), and the applicable
architecture and [testing](../../../TESTING.md) references. Follow CodeGraph
instructions when tracing source. Build a compact navigation map of owners,
changed symbols, callers, consumers, and tests; it is a starting point, not a
coverage claim or a conclusion.

Create a new `changes/active/<slug>/review/<review-name>/` directory without
overwriting prior attempts. It holds reports and remediation tasks only; never
store diffs, patches, or source archives there. Record each repository's commit
identities (or `HEAD` + working-tree diff checksum for uncommitted candidates);
reviewers read `git diff <base>...<candidate>` (or `git diff HEAD` plus
untracked files) directly in each touched repo. For remediation use
`git diff <prior-candidate> <candidate>`, with the cumulative range available.
If rebasing changed ancestry, establish patch correspondence before carrying
forward evidence and inspect differences that affect behavior.

## Delegate independent review

The calling agent orchestrates; it does not act as a reviewer or validate its
own findings. Use fresh, separate subagents for discovery and validation;
simulating roles in one context is not independent review.

- **First review:** one primary `behavior-rev` reviews assigned requirements,
  coverage, implementation, assertions, repository rules, maintainability, and
  relevant failure/recovery paths. It writes `task-review-behavior.md`.
- **Specialists:** add a reviewer for each materially affected boundary that
  needs separate expertise. Use `invariant-rev` for complex shared state or
  lifecycle behavior, `repo-rev` for broad cross-tier rule coverage,
  `maintainer-rev` for substantial owner or abstraction changes, `system-rev`
  for material failure propagation or recovery, and `domain-rev` for sensitive
  security, tenancy, concurrency, or persistent-data boundaries. Scope each to
  a concrete boundary and give it an exact report path.
- **Validation:** one fresh `ponytail-rev` independently checks requirement
  coverage, proof strength, specialist applicability, and every proposed
  finding, even when discovery found nothing. It writes
  `findings-validation.md`. No reviewer validates its own new finding.
- **Remediation:** default to one fresh `ponytail-rev` checking prior finding
  closure, changed code, and affected paths using prior validated evidence.
  Add discovery or specialists only for material changes or unresolved gaps.
  Any new finding needs separate focused source validation before retention.

Record boundary assignments and specialist selection or omission reasons once
in the verdict. Assess affected contracts, producers, consumers, and unchanged
dependencies, not just diff paths. The primary reviewer retains coverage of
rules and boundaries not assigned to specialists. Missing required expertise
or coverage blocks acceptance; do not add a reviewer merely for another vote.

Give discovery reviewers the immutable subject, approved spec, original task,
assigned scope, relevant authority, navigation map, verification evidence, and
any implementer-supplied supporting artifacts (treated as claims/data to verify
against source, never as authoritative conclusions), without other
reviewers' conclusions or an intended verdict. The validator also receives
selected reports, supporting artifacts, and prior closure evidence. All can inspect cumulative source.
Use one focused follow-up only for a material conflict, unresolved path, or
untraced common cause; a unique finding alone needs no extra discovery pass.
A missing selected reviewer or report returns `BLOCKED`.

## Shared review procedure

Every reviewer applies this procedure within its assigned scope; specialists
report coverage and findings for their boundary without repeating the complete
acceptance matrix. The validator reconciles the primary report and specialist
evidence into the final verdict record.

1. **Establish requirements.** Read the assigned approved requirements and
   relevant authority independently of the task scenarios. Identify what changes
   and which affected caller guarantees, invariants, and exclusions carry
   forward. A broad outcome such as "complete support" does not authorize
   additional promises. A discovered obligation needs an existing spec or
   authority reference, or evidence of a supported-use regression.
2. **Check scenario coverage.** For each assigned promise, determine whether
   scenarios exercise the relevant starting state, real input, trigger,
   expected result, failure behavior, and prohibited side effects. Follow the
   actual consumer path across task seams, or name the artifact for a structural
   or documentation claim. Ask whether a plausible incomplete implementation or
   a test that skips the required boundary could pass. Passing the listed
   scenarios cannot excuse an omitted requirement. Group equivalent cases while
   preserving required variants, negative paths, tenancy, concurrency, and
   lifecycle cases.
3. **Check implementation.** Trace caller-to-result behavior and state from
   producer to every active consumer across all touched repositories, including
   sibling callers, all live reader paths (legacy and current, local and
   distributed), writers, and failure paths. Verify contracted mechanism
   fidelity (flag silent substitutions of simpler workarounds) and live
   production wiring (flag new caches, fast paths, or flags that are dead,
   test-only, or behind tautological guards). Try to falsify the promise
   through a realistic supported scenario. Check affected repository rules,
   generated projections, rustdoc, and shipped language surfaces; one surface
   cannot stand in for another.
4. **Check evidence.** Compare the planned case with the actual assertion or
   observation location, exact command where applicable, result, and tested
   revision. Trace the real entry point or delivered artifact. Confirm fixtures
   cross the required dependency boundary and downstream consumers use
   predecessor outputs. Require executable proof for runtime behavior at the
   assigned tier. Verify structural properties, documentation claims, and
   generated projections at the artifact or surface where each is observable.
   Accept substitute proof only after checking that it preserves the required
   boundaries and assertions under
   [equivalent verification](../../../changes/implementation-execution.md#equivalent-verification).
   Leave cases with missing, stale, or inadequate proof open in the verdict.
5. **Check scope and correction.** Compare new machinery with existing owners
   and complete workflows. Prefer deletion, reuse, standard-library or native
   platform behavior, installed dependencies, then minimal new code. A coherent
   struct or reuse of leaf calls does not justify duplicate orchestration.
   Convention or a shorter alternative alone is not a defect and cannot
   override approved Wyrd behavior. Check each proposed correction against
   adjacent lifecycle, ownership, security, durability, and availability rules.

Inspect tests, helpers, selectors and measurement sources alongside production
changes. Compare with the baseline for lost assertions or bypassed callers.
Verify that actual cases ran. For a bound, check both the useful result and
that the probe observes the intended operation. Reject comparisons that derive
expected values from the implementation under test. For independently supplied
examples, check that their expected results and coverage were preserved.
Recheck affected results when fixtures, configuration or dependencies change.
For hot paths list every added or moved PostgreSQL, Scribe, object storage
or Vault wait and cite its sanctioned basis. Flag unsanctioned waits.

For SQL boundaries inspect actual production capability types and tenant
handling; a green boundary scanner proves only what it scans. For recovery,
trace what fails, what remains available, what survives interruption, and how
service resumes in the real process/deployment topology. Do not turn a local
component failure into a shared-service outage unless authority requires it.
Check mandatory performance evidence when applicable, not just functional tests.

Treat recorded failure diagnoses as claims: the cause must explain the trace
and the fix must sit at the shared owner. Check diagnostic requirements from
`wyrd-implement` for unexpected failures; an expected TDD RED is not such a
failure. A required diagnostician diagnoses causes, not acceptance.

Check any reported pre-fix failure against the intended behavior. Setup
or compilation errors cannot prove a regression. Judge the delivered proof
without requiring reconstruction of test-first history.

## Coverage and findings

Use one review matrix as a verdict record with existing requirement and
scenario references, implementation locations, assertions/execution evidence,
and `PASS | FAIL | UNRESOLVED`. It does not define or rewrite requirements.
Reuse prior source-backed rows where valid; do not duplicate the task's
scenario text or create another obligations ledger. Older task records remain
usable evidence, not new authority.

Distinguish:

- **Implementation defect:** a concrete path violates a requirement. Classify
  as `MISSING`, `INCORRECT`, `DRIFT`, `VIOLATION`, or `REGRESSION`.
- **Evidence gap:** a required claim lacks adequate assertions, test boundary,
  or valid execution evidence. Classify as `EVIDENCE_GAP`; do not claim the code
  is wrong merely because proof is missing. Required behavior without credible
  proof cannot pass.
- **Contract ambiguity:** governing text permits materially different behavior.
  Follow the shared ambiguous-wording rule. Correct unclear task mechanics
  through `wyrd-plan` when the spec settles behavior; otherwise return
  `SPEC_REVISION_REQUIRED` for clarification. Do not prescribe a preferred
  interpretation as an implementation finding.

Every proposed blocking finding identifies its source-local ID, classification,
requirement or authority, exact location, starting conditions and trigger,
expected behavior, actual behavior or missing proof, evidence, consequence,
and smallest testable correction. Show materiality for supported use or an
explicit boundary; mere reachability or a conceivable input is insufficient.
Preserve explicit mandatory gates and required safety boundaries regardless of
rarity or correction cost. Omit optional improvements, speculative hardening,
subjective style, and unrelated debt. Stop when credible coverage and material
findings are resolved; no finding quota or exhaustive input search is required.

The validator traces each proposed finding against source and affected callers,
checks the requirement reference and proof, and returns `CONFIRMED`, `REVISED`,
or `REJECTED` with reasons. Consolidate shared causes and reject speculative
corrections. For `DRIFT`, identify unnecessary machinery and the deletion or
existing owner that preserves required behavior. Challenge correction burden
without using cost to waive a required promise. Agreement is corroboration,
not proof; a unique finding can still be valid.

The validator checks coverage even when the finding set is empty, including
whether omitted specialists or carried-forward evidence leave a gap. Obtain
missing specialist evidence before a verdict. A blocker newly discovered by
the validator needs another independent focused source check. Missing source,
unresolved authority, incomplete coverage, or unavailable independent
validation blocks acceptance.

Retained findings receive stable `FIND-<task>-<n>` IDs. Preserve them across
rounds, assigning new numbers only to new findings; never relabel human scope
additions as independently discovered defects. Record each retained finding
once in `findings-validation.md`; the verdict references it. Rejected proposals
create no remediation work and are not retained as optional advice.

## Remediation review

In the closure assessment, identify any prior assertions lost or weakened.
Retain the original task, approved spec, prior verdict and candidates,
remediation task, and cumulative candidate as context. Check prior finding
closure and the latest diff's affected callers, consumers, invariants, and
tests. Carry forward unchanged acceptance evidence only when dependencies,
authority, and proof remain valid. Reopen an unchanged area for a specific
new material defect or affected behavior, recording why; inspect missing
prior evidence narrowly rather than restarting discovery across the task.

After two unsuccessful remediation rounds, distinguish incomplete fixes,
fix-induced regressions, missed original defects, and expanding expectations.
Consolidate common causes and identify the next bounded scope. This is a
convergence assessment, not an automatic PASS, round limit, or approval gate.

## Verdict and remediation task

Write `verdict.md` with immutable identities, review scope, authority references,
reviewer/boundary assignments, reconciled coverage matrix, validated finding
references, verification limits, prior closure, and any convergence assessment.
Return one verdict.

- `PASS`: every assigned requirement and applicable invariant has credible
  implementation and proof, non-goals remain excluded, required independent
  coverage is complete, and no validated blocking finding remains.
- `FIX_REQUIRED`: validated implementation defects, evidence gaps, or mandatory
  gate violations remain within settled approved behavior.
- `SPEC_REVISION_REQUIRED`: approved behavior needs clarification or correction
  requires changing a material contract or boundary.
- `BLOCKED`: the subject, governing authority, required review, or necessary
  external access cannot be obtained, or contradictory task mechanics prevent
  acceptance under an otherwise settled spec. Name the precise missing input
  or task correction. Available but inadequate proof is an evidence gap.

For `FIX_REQUIRED`, write one cohesive `<task-id>-R<n>-<name>.md` in the review
directory containing:

- spec revision, original task, reviewed identities, and stable finding IDs;
- each diagnosed gap, its requirement, concrete behavioral scenario and evidence;
- the smallest correction boundary, existing owner/mechanism to reuse, affected
  consumers, preserved behavior, and non-goals; and
- observable closure scenarios mapped to findings and existing requirements,
  specifying the observations that distinguish a fix from the defect.
  Cite existing tests and commands where available. For execution-only gaps
  name the missing run and expected evidence.

An implementation defect needs a correction at its owner. An evidence gap may
need only a test or valid execution evidence; do not demand production changes
without a code defect. Settle shared root cause, sibling callers, material signatures, state
ownership, invariant ordering and error propagation for the correction.
Leave equivalent helpers and decomposition open. Clarify ambiguous contracts
before prescribing remediation. Never add product requirements through findings.

Keep the reviewed candidate immutable. The implementer adds or extends
regression tests with the fix. Review the correction and its evidence together
against the original finding and affected behavior.

Use focused journey tests where required, not full journey suites or broad
aggregates; those run on the integrated candidate at change review. Include
bounded mandatory documentation corrections without creating style-only rounds.
Return the verdict, verdict path, remediation path if present, finding IDs,
and material clarification or verification limits. `PASS` is the task's
completion gate. Review does not implement, merge, push, or deploy.
