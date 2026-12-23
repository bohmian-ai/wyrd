# Bounded Implementation Execution

Use this guide to implement one ready task or a bounded direct instruction.
The [delivery sequence](spec-driven-development.md#delivery-sequence) owns
coordination, independent review and integration.

## Authority

Apply instructions in the order defined in
[spec-driven development](spec-driven-development.md#authority).

## Change contract

Before editing, identify the agreed outcome, exclusions, affected owner
and consumers, constraints, evidence and stopping point. Check existing
implementations against the [reuse rule](spec-driven-development.md#reuse-evidence-and-task-conflicts).

Use a ready task under an approved spec for planned work. Bounded direct
instructions remain valid outside that workflow when they are already
decision-complete and the caller explicitly requests implementation. Do not use
that exception to bypass an approved spec or unresolved material design.

## Three execution classes

### Local and reversible

Implement autonomously:

- private helpers and local structure;
- rustdoc, formatting, and diff-caused lint repairs;
- mechanical caller and test updates;
- current equivalents of private names and paths;
- existing fixtures and test-support seams;
- in-scope compile and test repairs.

These changes preserve behavior and remain inside the established owner.

### Bounded correction

Proceed, record, and continue:

- replacing a defective command or filter with equivalent non-weaker proof;
- adding a narrow adjacent private fixture or support file within the owner;
- repairing a small pre-existing defect in touched code;
- provisioning repository-managed local services, migrations, and test
  environment;
- recording repository discoveries with the execution evidence.

The expected file list is not a strict whitelist for adjacent private
implementation and verification support. Explicit prohibited material paths
remain prohibited.

### Material

Follow settled decisions and cite the owner. Stop affected work when
correctness requires an unresolved decision about any of the following.

- changing a public, wire, generated, or persisted contract;
- adding or changing a migration or destructive data behavior;
- adding a dependency or Cargo feature;
- changing authentication, authorization, tenancy, policy, audit, secret, or
  data-loss semantics;
- redesigning ownership or dependency direction;
- changing requirements or acceptance outcomes.

Report repository evidence, why no in-scope solution remains, and the exact
authority required to resume. Return `SPEC_REVISION_REQUIRED` when approved
behavior needs clarification or correctness requires a new material decision.

## Execution record

Add proof to the existing acceptance entries. Give the tested revision or
working-tree reference, actual assertions or observed artifact, command,
result and material limitations. Record shared commands once. Keep observed
pre-fix failures and identify the evidence, cause and result of any material
correction. For [equivalent verification](#equivalent-verification) explain
why the substitute preserves the same proof. Leave unverified cases open.

Preserve the original requirements, intended results, observation boundaries
and exclusions. Resolve a conflict through the [ambiguity rule](spec-driven-development.md#ambiguous-wording).
For a bounded direct request return the evidence with the work.

## Failure routing

Use this order.

1. If the diff caused the failure, fix it and rerun.
2. Fix defects in touched code when required by the approved scope.
3. If the command or filter is defective, establish equivalent proof and
   rerun.
4. If private plumbing or test support is missing, add the smallest in-owner
   support and continue.
5. If local repository setup is missing, provision it and rerun.
6. Diagnose required failures at their owner even outside the diff. If fixing
   one requires unrelated work outside authorized scope, report the blocked
   gate and the needed correction. Report unrelated optional failures
   separately. Never reclassify a required check after it fails.
7. If approved behavior needs clarification or a material change is required,
   finish unaffected work and return `SPEC_REVISION_REQUIRED`.
8. If necessary access or external authority is unavailable, or contradictory
   task mechanics prevent an in-scope solution under settled approved behavior,
   finish unaffected work and return `BLOCKED` with the precise impediment.
9. Otherwise continue localization and diagnosis.

Compiler, test, formatter, Clippy, rustdoc, process, or tool failures are
diagnostic results. They do not terminate execution by category.

Do not return partial work, create a remediation plan, or wait for another
prompt while an in-scope recovery path remains.

## Repository-managed environments

Missing local services and local test variables are reversible mechanics when
the repository defines them.

Inspect:

- the relevant `mise.toml` task body;
- its `depends` setup and migration tasks;
- its checked-in `env` values;
- invoked scripts and documented local emulators.

Then start the service, run migrations, invoke the owning task, or supply the
same checked-in local-only values to an equivalent focused command.

For example, a focused Postgres test must not stop merely because
`WYRD_DATABASE_URL` is absent from the current shell when its canonical `mise`
task defines the value and depends on Postgres setup.

Never invent or expose production secrets. An external credential, protected
service, or user-only permission is unavailable authority only when the
repository provides no local substitute and required proof cannot be
established otherwise.

## Equivalent verification

A corrected command is equivalent only when it:

- proves the same acceptance criterion;
- exercises the same relevant code, feature, and target;
- preserves required negative, integration, and environment behavior;
- is no weaker in assertions or dependency coverage;
- records why the original recipe was defective.

Examples:

- add `--lib` when an unrelated explicit integration target is invalid under
  the intended default-feature proof;
- correct a stale test filter to the current test name;
- invoke the canonical `mise` task that supplies Postgres setup instead of a
  raw Cargo command missing its environment.

Do not call a unit test equivalent to a required integration or user-journey
test. Do not silently drop features, assertions, negative flows, or consumers.

## Implementation and test integrity

Follow the root and nested `AGENTS.md` files for the touched code. In
particular:

- preserve operation order, validation, transactions, concurrency,
  cancellation, side effects, errors, and invariants;
- avoid speculative abstractions, dependencies, features, and cleanup;
- choose cohesive increments and batch related scenarios under
  [implementation and verification](spec-driven-development.md#implementation-and-verification);
- map every test to an acceptance criterion.

Keep required tests and assertions intact. Never hide failures with skips,
weakened checks, blanket lint allowances, swallowed errors or mocks that
bypass the required boundary. Synchronize deterministically and regenerate
artifacts at their source.

An actual conflict between a required test and an approved material contract
is a material blocker.

## Focused verification

Use [verification scope](../TESTING.md#which-lane-do-i-run) for selection,
reuse and escalation and [test design](../TESTING.md#writing-a-test) for new
coverage. Finish with `mise exec -- git diff --check` and the final diff audit. Prepare
required native artifacts once and rebuild only when inputs or settings change.

A failed required local check blocks implementation handoff. Resolve it in scope or follow
[failure routing](#failure-routing). Preserve the approved boundary and evidence.

## Final diff audit

Inspect tracked and untracked changes. For every changed file, confirm:

- the requirement or verification need that requires it;
- it is inside the established owner or explicitly approved scope;
- no unrelated formatting or cleanup entered the diff;
- public-contract, dependency, feature, migration, and security effects are
  unchanged unless explicitly approved;
- generated outputs came from their source;
- tests prove behavior without weakened integrity;
- no debug artifacts, real secrets, or machine-specific values remain.

Durable execution notes must follow [Execution record](#execution-record).

## Completion standard

Return `IMPLEMENTED` when the assigned local behavior and proof pass,
non-goals remain excluded and the diff audit is clean. State any pending
PR checks and post-merge observations separately. Only the caller can
advance the verified candidate through independent review and the
[delivery sequence](spec-driven-development.md#delivery-sequence).

`SPEC_REVISION_REQUIRED` means approved behavior needs clarification or
correctness requires a new material decision. Name the contract or boundary
affected and the exact decision needed.

`BLOCKED` requires evidence that no in-scope solution remains because necessary
access or external authority is unavailable, or contradictory task mechanics
need correction under settled approved behavior. A required decision at
the [repair limit](spec-driven-development.md#review-and-remediation) counts
as unavailable authority. Difficulty, elapsed time, partial progress,
context compaction, a recoverable command failure,
missing repository-managed setup, or a convenient handoff point do not qualify.

Return the status, task path, implemented outcome, behavioral verification,
material risk or blocker, and diff or commit reference. Link to the task's
acceptance evidence rather than reproducing it. Omit empty sections.
