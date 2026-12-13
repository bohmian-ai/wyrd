---
name: wyrd-change-review
description: Independently audit an immutable integrated Wyrd change against its approved specification, task verdicts, cross-task seams, actual diff, and verification evidence, then complete it on approval.
---

# Wyrd Change Review

Determine whether the immutable integrated repository satisfies the approved
specification exactly. Review remains read-only; completion is a separate
automatic handoff.
The maintainer initiates this review; implementation does not launch it.

## Establish the subject

Require unambiguous base and target commits, the complete active change packet,
task-review verdicts, execution evidence, and delivery context when supplied.
Read these directly from the target. Read `AGENTS.md`, the nested `AGENTS.md` files for every directory the diff touches,
[spec-driven development](../../../changes/spec-driven-development.md),
and applicable architecture and testing references. Follow CodeGraph
instructions and inspect the complete diff plus enough surrounding code to
evaluate integrated impact.
Read the diff from git with `git diff <base>...<target>`; never write a diff,
patch, or source archive into the review directory, which holds reports only.

The reviewer must be fresh relative to implementation and integration. If the
current context participated in either, delegate this audit to one fresh
reviewer; otherwise review directly. Give the reviewer the approved spec,
original tasks, actual integrated diff, relevant repository rules, and
verification results. Its scope is cross-task seams, resolution drift,
aggregate behavior, public and durable contracts, security and reliability
boundaries, required journeys, and integrated regressions. Do not provide an
intended verdict or rely on implementation summaries.

Change review is where the full user-journey suites and broad aggregates run,
once, on the integrated candidate. Task verification is deliberately narrow, so
run the full journey lanes for every surface the change ships before judging
journey obligations.

## Audit acceptance

Check that integrated consumers use the selected shared owners, the task reuse
maps match actual source, and obsolete parallel implementations were removed.
Independently compare new machinery with existing workflows even when a task
prescribed it. A task instruction cannot override repository authority or
justify duplicate state, traversal, validation, transport, or lifecycle logic.

Build a matrix for every `REQ-*`, `INV-*`, `AC-*`, constraint, and non-goal:

| Obligation | Implementation evidence | Verification evidence | Result |
|---|---|---|---|
| `<obligation>` | `<source/diff>` | `<test/check or N/A>` | `PASS | FAIL` |

Confirm every task has a credible `PASS` review bound to code present in the
integrated target. Re-review an affected task when conflict resolution or other
integration changes prevent ancestry or exact-patch equivalence from proving
that its approved candidate is unchanged.

Trace each runtime task to its accepted proof, including remediation.
Apply the shared [transition rule](../../../changes/spec-driven-development.md#executable-acceptance)
to previously completed work and preserve any reported process violations.
Compare integrated tests, support, selectors and measurement sources against
the accepted identities. Require renewed acceptance review for changed proof
and rerun results invalidated by integration, including shared fixtures,
dependencies and configuration. Check deferred controls and confirm cross-task
callers still exercise real owners. Reconcile the task inventories of added
or moved hot-path waits with the integrated diff and sanctioned boundaries.

Use the shared review contract: distinguish implementation defects (`MISSING`,
`INCORRECT`, `DRIFT`, `VIOLATION`, `REGRESSION`) from `EVIDENCE_GAP` and contract
ambiguity. Check scenario coverage against the spec, independently of passing
task tests. The matrix references existing requirements; it creates none.
Behavior needs executable proof, while structural constraints may use source
inspection. Follow the shared ambiguous-wording rule instead of choosing new
semantics. Omit optional improvements, preferences, unrelated debt, and
speculative hardening. Each finding names its requirement or authority,
starting conditions and trigger, expected and actual behavior or missing proof,
exact location, evidence, consequence, and closure scenario.

Reject unearned complexity. Where a standard and conventional way exists (a
published standard such as an RFC, or the established practice of comparable
widely used projects), prefer it when it satisfies approved Wyrd behavior.
Classify duplicate ownership or machinery serving no approved outcome as
`DRIFT`, identifying the deletion or existing mechanism that preserves the
contract. A different conventional implementation alone is not a defect.

## Verdict and routing

Return `PASS`, `FIX_REQUIRED`, `SPEC_REVISION_REQUIRED`, or `BLOCKED`.

- `FIX_REQUIRED`: write a self-contained remediation task under a new
  `changes/active/<slug>/review/<review-name>/` directory using the same compact
  contract as `$wyrd-task-review`. Return it to the caller. Route missing
  tests through separate acceptance authorship and independent review before
  `$wyrd-implement`. An evidence gap may require only a test or valid execution
  evidence; do not demand production changes without a code defect.
- `SPEC_REVISION_REQUIRED`: route to `$wyrd-spec` for explicit human approval.
- `BLOCKED`: report the exact missing subject, authority, review, or evidence.
- `PASS`: immediately load and execute `$wyrd-complete` with the reviewed
  identities, acceptance matrix, task-review closure, and completion evidence.

Lead with the verdict and list only material findings and verification limits.
Review does not implement, merge, push, or deploy.
