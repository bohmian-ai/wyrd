# Bounded Implementation Execution

Use this guide for one writer's task, repair or bounded direct request.
The [delivery sequence](spec-driven-development.md#delivery-sequence)
owns coordination, independent review and integration.

## Authority

Apply the [shared authority](spec-driven-development.md#authority) and
applicable directory rules. Preserve existing work and explicit exclusions.

## Change contract

For planned work, start with the approved revision, relevant design
decisions and the assigned task or finding. Confirm prerequisite outputs
exist on the base. A direct implementation request can stand alone when
its outcome and limits are settled. It cannot override an applicable
approved contract or decide an open material question.

Identify the result the caller needs and the failure to prevent. Follow
the input through the existing owner, its tools, callers and tests.
Apply the [reuse rule](spec-driven-development.md#reuse-evidence-and-task-conflicts)
to the actual system. If it already works, show the evidence and narrow
the change to the remaining gap.

## Three execution classes

### Local and reversible

Choose the simplest complete implementation inside the current owner.
Delete redundant work, use existing tools and adjust private structure,
callers, fixtures, tests and documentation as needed. A suggested helper
or file list leaves these choices open. Respect explicit constraints.

### Bounded correction

Correct a stale recipe, provision repository-managed prerequisites or
fix an adjacent defect needed for the assigned outcome. Keep the proof
equivalent and explain material corrections in the existing evidence.
Leave unrelated changes alone.

### Material

A change in who owns a decision or coordinates a resource can be material
even with no public API change. Follow settled decisions. Pause affected
work if correctness requires an unresolved change to any of these boundaries.

- Public, wire, generated or persisted contracts, migrations or destructive operations
- Dependencies, Cargo features, ownership or dependency direction
- Authentication, authorization, tenancy, policy, audit, secrets or data loss
- Required behavior, coverage, acceptance conditions or explicit design constraints

Apply [scope discipline](spec-driven-development.md#scope-discipline).
Name the evidence, alternatives and decision needed. Continue independent
work. Never infer approval from a proposed solution.

## Execution record

Add proof in the task's acceptance entries or return it directly for a
bounded request. Record the tested revision or working diff, command,
observed result, assertion or artifact and limitations. Link shared runs
once. Preserve observed pre-fix failures and explain any material
correction or substituted proof. Leave missing results open.

## Failure routing

Read the trace or failing output before editing. Trace a required failure
to its owner, including outside the diff. Distinguish broken setup or
selection from a behavioral failure. Restore missing local prerequisites
or correct a defective command. Fix in-scope defects at their shared
cause and check affected sibling paths.

If the failure exists only because of new machinery, reconsider that
machinery before adding another guard. Simplify within the agreed approach.
For a failed approach, repeated unsuccessful fixes or an unclear cause,
follow [remediation](spec-driven-development.md#record-the-verdict-before-handoff)
before attempting a redesign.

A required failure stays required. Report a blocked gate and the precise
missing access, decision or out-of-scope correction. For an optional
failure, compare the trace and affected path with the change first.
Report unrelated failures separately and stop investigating them. If
the change could cause the failure, apply [verification scope](../TESTING.md#which-lane-do-i-run)
before running more checks.

## Repository-managed environments

Inspect the owning mise task, dependencies, environment and invoked scripts.
Start checked-in local services, apply repository-managed migrations and use
documented local-only settings when needed. A missing shell variable such as
`WYRD_DATABASE_URL` need not block a focused test when its mise task
provisions Postgres and sets the variable.

Never invent or expose credentials. Escalate missing external access when
no authorized local equivalent can establish the required proof.

## Equivalent verification

A corrected command must still exercise the required trigger, consumer,
target, features and environment with the same assertions, real dependencies
and negative cases. For example, replace a stale filter with the current
name and verify the intended case actually ran. A simulated orchestration
test can establish dispatch. It cannot prove that a real journey passed.

## Implementation and test integrity

Follow [implementation and verification](spec-driven-development.md#implementation-and-verification)
and [assertion review](../AGENTS.md#testing). Preserve ordering, errors,
side effects and invariants through concurrency, cancellation and retries.
Use deterministic synchronization. Never hide failures with skips, weaker
assertions, blanket allowances or substitutes for the required boundary.
If a required test conflicts with an approved material contract, report
the conflict.

## Focused verification

Apply [verification scope](../TESTING.md#which-lane-do-i-run) and
[test design](../TESTING.md#writing-a-test). Prepare compatible artifacts
once and rebuild when inputs or settings change. Reuse equivalent results.
Record the coverage gap before expanding a run. A failed required local
check blocks handoff. Once local proof passes, proceed to the final diff
audit. Keep pending CI or integrated observations explicit.

## Final diff audit

Inspect tracked and untracked work and run `mise exec -- git diff --check`.
Remove unnecessary machinery from your change. Check that each remaining
edit serves the outcome, stays within the approved boundaries and has
credible proof. Regenerate outputs at their source. Exclude unrelated
cleanup, debug artifacts, secrets and machine-specific values.

## Completion standard

Return the task or direct scope, outcome, candidate reference, relevant
evidence and remaining risks. Link existing results. Never accept your
own work.

- `IMPLEMENTED` means assigned local behavior and proof pass and the diff
  is clean for independent review. Identify later checks separately.
- `BLOCKED` identifies an unavailable prerequisite, conflicting task
  mechanics or required decision preventing progress under the contract.
- `SPEC_REVISION_REQUIRED` identifies an unresolved material contract or
  boundary decision. State exactly what the maintainer must resolve.
