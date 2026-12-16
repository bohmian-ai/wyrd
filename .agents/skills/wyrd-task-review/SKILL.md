---
name: wyrd-task-review
description: Independently review Wyrd implementation readiness, scenarios and applicable baseline tests before production edits or verify a completed task candidate and prepare remediation.
---

# Wyrd Task Review

Use **acceptance mode** for proposed scenarios and any baseline tests and
**candidate mode** for implemented tasks and fixes. Identify the mode and
covered scope in the verdict. The maintainer initiates review. Return the
verdict to the caller without launching implementation or another review.

The approved spec defines behavior. Tasks define scenarios, implementation
records evidence, and review independently verifies all three against source.
A task can omit required behavior or prescribe invalid mechanics. Neither its
wording, passing tests, nor a finding creates new product authority. This is an
acceptance audit, not an opportunity to improve, redesign, or refactor.

## Establish the subject

For acceptance of a new capability the review subject is the proposed task
and its starting source. No test-only candidate or code diff is required.

Require every touched repository root (including sibling fork repositories in
multi-repo candidates), unambiguous identities for the base and any candidate (committed
`<base>...<candidate>` refs, or `WORKING_TREE` pinned by base `HEAD` plus a
diff/untracked checksum when reviewing uncommitted work), the governing
contract (approved spec revision and original task, or active plan and
companion phase specs for phased/experimental changes), applicable diffs, governing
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

## Acceptance mode

Review the pinned task against the starting source. Use fresh discovery
and validation for the initial review. Exclude the author and implementer
from judging their work. Apply steps 1 and 2 below to every scenario and
step 4 to available baseline proof. Keep the same reports and matrix.
Acceptance establishes readiness for production edits.

- Apply [implementation readiness](../../../changes/spec-driven-development.md#implementation-readiness).
  The primary reviewer and validator each reconstruct the path from the task
  and its references before relying on the tests. Check it against actual
  producers and consumers. Ask what a small model at high reasoning effort
  would have to guess. For any material gap, cite the competing implementations,
  their different outcomes and the authority that resolves them. Leave
  equivalent private choices open. Record the decision and proof assessment
  in the verdict for each covered scope. Apply [executable acceptance](../../../changes/spec-driven-development.md#executable-acceptance)
  per case against the actual baseline.
- **New capability.** Trace the proposed journey from real inputs through
  the planned owner to the consumer. Check expected results, negative cases,
  prohibited side effects and whether an incomplete implementation would be caught.
  Review the scenario alone. Do not require test source, guessed selectors,
  stand-ins, baseline runs or RED/GREEN. Mark TDD `NOT_APPLICABLE`.
- **Existing behavior.** For changed behavior check the expected baseline
  failure. For preserved behavior check existing proof.

Apply these checks only to existing executable paths.

- Compare the starting source with the proposed tests, including inline
  edits and untracked files. Reject production changes bundled into test
  authoring. On a dirty base, a diff against HEAD alone cannot establish
  this.
- Trace the actual test trigger through production ingress, planner, worker
  or lifecycle, dependencies and consumer. Identify what would pass if the
  owner were bypassed. Check each new or changed adapter, fixture, comparator
  and probe semantically. Reject substitute loops, hardcoded outputs and
  uncontrolled shared mutable test state. Import restrictions cannot prove
  that production ran.
- Follow each measurement from the real producer through collection and
  comparison. Confirm scope, positive execution, independent bounds and
  rejection of absent samples, skipped selectors and incomplete runs.
- Run the focused selection where executable. Verify the expected cases and
  the precise behavioral failure or existing guarantee. Inspect or reproduce
  a demonstrated control per distinct probe and material bypass risk.
- Check material decisions, superseded expectations and remaining coverage.
  Reuse verified shared harness evidence only for equivalent inputs and use.

For late review of either path, use the shared
[recovery rules](../../../changes/spec-driven-development.md#tdd-execution)
and record the actual sequence. Write `verdict.md` with the spec revision,
covered scenarios, pinned base and task identity, readiness, applicable test
identities and controls, reviewer assignments and limitations. Apply [acceptance integrity](../../../changes/spec-driven-development.md#acceptance-integrity).
Return one of the following and stop before the candidate verdict procedure.

- `ACCEPTANCE_READY` releases only the verified scope for production edits.
- `ACCEPTANCE_FIX_REQUIRED` identifies the missing task decision or inadequate
  proof, the plausible divergence or shortcut and the correction to resubmit.
- `SPEC_REVISION_REQUIRED` identifies an unresolved material contract decision.
- `BLOCKED` identifies missing access, subject or independent validation.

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

In candidate mode require applicable `ACCEPTANCE_READY` verdicts. For work
completed before the workflow changed, apply the shared
[transition rule](../../../changes/spec-driven-development.md#executable-acceptance).
For new capabilities compare the implementer's tests directly with each
accepted scenario. Require real execution, positive observations, failure
controls and results at the agreed tier. Missing executable proof now blocks
acceptance. For existing behavior also compare reviewed tests and support
with the delivered candidate, including inline changes and selectors.
Require renewed review for changes to accepted proof. Verify actual selected cases.
Invalidate affected results after changes to relevant inputs. Check earlier
journeys, structural checks and any authorized comparisons independently.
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

Record behavioral verification, TDD compliance and prior acceptance review
history separately. Where required, RED evidence must show the expected missing behavior before production changes; compilation
or setup errors do not establish RED. Later mutation checks may strengthen
assertions but cannot establish test-first history. Preserve TDD violations in
the verdict; never require historical RED or production churn to repair them.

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
Report behavioral verification, TDD compliance and any missed or late
acceptance review separately. Return:

- `PASS`: every assigned requirement and applicable invariant has credible
  implementation and proof, non-goals remain excluded, required independent
  coverage is complete, and no validated blocking finding remains. Preserve any
  recorded TDD violation; behavioral acceptance does not erase process history.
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
  with expected observations and affected checks. Include actual locations,
  selectors and failure evidence for applicable regression tests. For execution-only gaps name
  the missing run and expected evidence.

An implementation defect needs a correction at its owner. An evidence gap may
need only a test or valid execution evidence; do not demand production changes
without a code defect. Settle shared root cause, sibling callers, material signatures, state
ownership, invariant ordering and error propagation for the correction.
Leave equivalent helpers and decomposition open. Clarify ambiguous contracts
before prescribing remediation. Never add product requirements through findings.

Classify the correction against the reviewed candidate. Reuse accepted
proof when sufficient. For a still absent capability, specify the missing
scenarios for independent acceptance and leave test code to implementation.
For an executable defect, finish the immutable verdict first. Prepare missing
regression tests separately against the reviewed source or return the proof
specification to `$wyrd-plan` through the caller. Never edit the reviewed
tree or store patches in reports. Require fresh independent acceptance of
changed scenarios or baseline proof. No reviewer judges their own tests.

Use focused journey tests where required, not full journey suites or broad
aggregates; those run on the integrated candidate at change review. Include
bounded mandatory documentation corrections without creating style-only rounds.
Return the verdict, verdict path, remediation path if present, finding IDs,
and material clarification or verification limits. `PASS` is the task's
completion gate. Review does not implement, merge, push, or deploy.
