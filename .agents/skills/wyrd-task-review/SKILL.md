---
name: wyrd-task-review
description: Check proposed Wyrd tasks for readiness or independently verify a completed task candidate and prepare remediation.
---

# Wyrd Task Review

The maintainer initiates review directly or through an authorized sequence. For proposed tasks use readiness review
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
Apply the [task contract](../../../changes/spec-driven-development.md#task-contract)
to missing and excessive work. For defects the planner can correct within
the approved contract, return `REVISE_TASKS`.

- **Scope.** Can one outcome be implemented, verified and committed safely
  before another? Require that split even under one owner. Check likely size
  against the actual work. Reject an oversized slice unless the task explains
  which invariant a smaller commit would break and the affected consumers
  support that explanation. Check that each PR leaves `main` safe to deploy
  and that dependent work follows the reviewed, merged first working path.
- **Behavior.** Check for missing cases, unclear observations, dependency
  errors and shortcuts that bypass the promised behavior. Flag mandates for
  private mechanics that the design and authority leave open.
- **Verification.** Compare proposed checks with existing assertions and
  [lane coverage](../../../TESTING.md#which-lane-do-i-run). Require revision
  for duplicate test requirements or lanes without a distinct uncovered
  risk, required environment or mandatory gate. Retain separate proof where
  caller behavior, trust boundaries or failure modes differ.

Name the affected task and smallest safe correction. Cite the split point
or existing coverage where relevant. Use `SPEC_REVISION_REQUIRED` for material
contract decisions and `BLOCKED` for unavailable inputs needed for review.
Return `READY` only when all checks hold.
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

Pin the `main` base and local candidate before publication. An open PR
is unnecessary. For PR updates identify the previous head too. Inspect
`git diff <base>...<candidate>` and, for a repair,
`git diff <prior-candidate> <candidate>`. For working trees include untracked
content. Keep cumulative context available and establish patch correspondence
after rebases. One reproducible candidate reference per repo is enough.
Use [current review entries](../../../changes/spec-driven-development.md#change-artifact-lifecycle).
Check the result against current trunk, including changes since the branch
point that affect the slice. Confirm required predecessors have landed, the
slice works without future PRs and unfinished behavior stays inaccessible.
Treat a broken intermediate state as a defect even if the planned final
state would work.

## Delegate independent review

Use fresh reviewers independent of implementation. The caller coordinates
and never validates its own work. Supply the immutable subject, assigned
obligations, relevant authority and evidence without suggesting a verdict.
Under [wyrd-deliver](../wyrd-deliver/SKILL.md) the coordinator assigns each
role directly and records the result. Assigned reviewers stay read-only,
perform only their role and return to the caller without delegating.

- First review uses one primary reviewer and one independent validator. The
  primary traces behavior, architecture and proof. The validator independently
  checks coverage and proposed findings even when none were raised.
- A narrow repair uses one fresh validator. Check closures, the latest diff
  and affected seams. Do not launch another discovery or specialist sweep.
  If the validator finds a new blocker, obtain one focused independent source
  check before retaining it. Never self-confirm a new finding.
- Use the relevant expertise in those roles. Reserve broader specialist audits
  for integrated review. If necessary expertise or independent confirmation
  is unavailable, return `BLOCKED` with the specific gap.

Return findings to the caller for one consolidated verdict. Do not require
separate reviewer files. For combined review, coordinate with
`$wyrd-change-review` so the same independent pair covers both scopes once.

## Shared review procedure

Apply these checks to the assigned scope. In a repair, retain unaffected
conclusions and focus on evidence invalidated by the change.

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
   distributed), writers, and failure paths. In the initial review, include an
   **ownership and transition assessment** for each affected durable identity
   or asynchronous workflow: its authoritative owner, valid
   states, prohibited transitions, and affected consumers, reviewing sibling
   transitions together (for example revision changes, history, pinned/latest
   saves, and pending/failed edits, or recorded cutoffs, result identities, and
   pagination) rather than as isolated checklist items. Verify contracted
   mechanism fidelity (flag silent substitutions of simpler workarounds) and
   live production wiring (flag new caches, fast paths, or flags that are dead,
   test-only, or behind tautological guards). Flag split mutable identities,
   component-local patch chains (refs, flags, `Set`/`Map` workarounds papering
   over broken ownership), and task/remediation IDs cited in production code.
   Try to falsify the promise through a realistic supported scenario. Check
   affected repository rules, generated projections, rustdoc, and shipped
   language surfaces; one surface cannot stand in for another.
4. **Check evidence.** Compare the planned case with the actual assertion or
   observation location, exact command where applicable, result, and tested
   revision. Every claimed closure must supply **falsifiable proof**: the exact
   production failure prevented, the real triggering action, the independently
   expected result, and the assertion that fails if that regression is
   reintroduced. Trace the real entry point or delivered artifact. Confirm
   fixtures cross the required dependency boundary and downstream consumers use
   predecessor outputs. Require executable proof for runtime behavior at the
   assigned tier. Browser journeys must establish which
   lifecycle event actually occurred (do not accept request cancellation as
   proof of successful late-response handling, nor fabricated continuation
   state, proxy triggers, self-derived expected values, or weakened probes).
   Verify structural properties, documentation claims, and generated
   projections at the artifact or surface where each is observable. Accept
   substitute proof only after checking that it preserves the required
   boundaries and assertions under
   [equivalent verification](../../../changes/implementation-execution.md#equivalent-verification).
   Leave cases with missing, stale, or inadequate proof open in the verdict.
5. **Check scope and correction.** Compare the actual diff with the agreed
   outcome, exclusions and necessary callers. Require correction of
   unauthorized product behavior and new machinery that materially violates
   repository rules. Identify the overreach, authority and consequence. Compare
   new machinery with existing owners and complete workflows. Prefer deletion,
   reuse, standard-library or native platform behavior, installed dependencies,
   then minimal new code. A coherent struct or reuse of leaf calls does not
   justify duplicate orchestration.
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

Reference the task's existing acceptance entries. Check assigned obligations
and cite gaps, carried proof and material exceptions. Reserve full matrix
reconciliation for final change review. Inspect actual results first and use
[verification scope](../../../TESTING.md#which-lane-do-i-run) for reruns.
Compare added tests and runs with existing proof. Challenge duplication
and exclude unnecessary reruns from any repair. Before requesting a new
test, name the concrete regression that existing assertions would miss or
the required boundary they skip. Prefer extending the closest faithful case.
If a sufficient test only lacks a valid run, request that run alone.
Distinguish a blind measurement probe from optional extra hardening.

Apply the same blocking criteria even when readiness review was skipped.
Size, redundant verification or a simpler alternative alone cannot trigger
`FIX_REQUIRED`. Keep optional observations out of the remediation queue.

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

The validator checks proposed findings against source and affected callers.
Reject speculation and consolidate shared causes. Keep stable `FIND-<task>-<n>`
IDs across repairs. Report only confirmed blockers and material limitations.
Check each new blocker independently against source. Keep optional advice
out of the required work.

## Remediation review

Apply the [shared remediation limit](../../../changes/spec-driven-development.md#review-and-remediation).
Check for lost assertions and invalidated inputs. Inspect all affected sibling
transitions and consumers, including those outside the diff. Reopen unchanged
work only with a concrete reason. On the second unsuccessful repair, stop
and obtain the independent cause assessment. Examine why the design allowed
recurrence and whether a correction at the existing owner can replace local
workarounds. No third assignment without a maintainer decision.

## Verdict and remediation assignment

Return one verdict with the reviewed range, spec revision, evidence, limits
and remaining findings. Separate code acceptance from pending PR checks
and approvals. A PASS never grants merge authority. The caller
[records it before handoff](../../../changes/spec-driven-development.md#record-the-verdict-before-handoff)
and follows the [delivery sequence](../../../changes/spec-driven-development.md#delivery-sequence).
Keep explicit packet locations. In combined review use the integrated entry
for non-passing outcomes and the completion payload for final PASS.

- `PASS` requires credible proof of all assigned obligations, independent
  coverage and no unresolved blocker.
- `FIX_REQUIRED` covers validated defects, proof gaps and mandatory gate
  violations within agreed scope and the repair limit.
- `SPEC_REVISION_REQUIRED` identifies a material ambiguity or boundary change.
- `BLOCKED` identifies a missing subject, authority, access, independent review,
  contradictory task mechanics or exhausted repair allowance. Distinguish
  inaccessible evidence from available but inadequate proof.

For `FIX_REQUIRED`, group confirmed gaps by owner in that entry. Reference the
task, finding IDs, source locations, authority, scenario, consequence and
evidence once. Give the affected callers and smallest observable closure
condition. For execution-only gaps name the missing run and expected result.
The entry is the assignment for `$wyrd-implement`.

Keep the reviewed candidate immutable. Reuse a test that already exposes the
regression. Add or extend proof only for an uncovered gap. Review the correction
and evidence together. Return the verdict, task and entry references, open IDs
and material limits. Review never implements, merges, pushes or deploys.
