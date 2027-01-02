---
id: SPEC-ci-compilation
revision: 2
status: draft
---

# Compile and lint only affected Rust targets

A contributor can inspect what a change requires, run the supported checks
locally and see the same selection in PR CI. Today a single registry test
edit can select the right job yet still lint the workspace and link unrelated
test executables. Stage 3 carries selection through preparation, compilation
and execution. Narrowing can delay discovery of unrelated lint failures
until a full run.

The [finalized design](design/notes.md) applies the
[initiative requirements](../../initiatives/test-gate-runtime/requirements.md)
and [compilation decisions](../../initiatives/test-gate-runtime/compiled-builds.md).
Keep mise, Cargo, Clippy and nextest. Preserve product behavior, supported
platforms and existing verification obligations.

## Required behavior

### REQ-001 — One selection locally and in CI

For a supplied base and candidate, one local interface must let a contributor
inspect the comparison, selected work and reasons before running it. Use the
[same selection as CI](../../../TESTING.md#what-ci-selects). Identify the
actual candidate tree and disclose working changes outside the comparison.
Run supported checks against the identified inputs, propagate failures and
distinguish outstanding platform or hosted work from successful local work.
Missing required local prerequisites must fail the affected check.

Compare local and CI plans for identical base and candidate revisions,
including the verified PR merge. Match required targets, features,
environments and jobs. Verify what the local command actually runs.
Keep [focused standalone commands](../../../TESTING.md#which-lane-do-i-run)
usable independently and document which commands to use by change class.

### REQ-002 — Affected compilation and linting

For every existing scoped Rust route, carry the [selector's](../../../.github/scripts/select-ci.py)
affected work through the [CI plan](../../../.github/scripts/ci_plan.py) into
actual Clippy, build and test invocations. Keep each target associated with
its package, required features, environment, prerequisites and test selection.

- For reviewed test edits, select the owning Cargo targets before compilation.
  An isolated [analytics edit](../../../crates/wyrd/wyrd-testing/tests/server_registry/pg_analytics.rs)
  must lint only the owning test target and run the complete ordinary
  `server_registry` suite once with the real worker, repository Postgres and
  migrations. Exclude unrelated harness executables, SDK matrices and images.
- For production edits, cover potentially affected targets in changed packages
  and transitive normal and build consumers. Include direct dev consumers for
  tests and required generated, SDK, platform and image consumers. Compile
  dependencies as needed. A dev-only edge alone cannot select packaging.
  Preserve applicable all-feature, all-target lint coverage and the separate
  [shipped server check](../../../mise.toml#L57) when the shipped server can
  change. Verify resolved features because narrowing packages can change
  Cargo's feature union. Keep ordinary test configurations independent of
  all-feature lint flags.
- Combine changed inputs, including both sides of renames. Retain distinct
  environment obligations and avoid duplicate execution of the same selected
  work. Preserve [reviewed routes and conservative fallbacks](../../../TESTING.md#what-ci-selects),
  common formatting, governance, workspace consistency and dependency checks.
  Explain fallbacks. Keep workspace Clippy on full runs and when feature
  coverage is uncertain. An unresolved scoped route cannot count as narrowed.

Contrast a Rust leaf with a shared outbox edit that must retain Bifrost,
downstream server and gateway checks, docs and both image families. Verify an
unchanged consumer catches an incompatible change. Cover shared fixtures,
storage emulators, transport, startup images, self-contained Bifrost work,
mixed changes and neutral records against the [existing route expectations](../../../.github/scripts/tests/test-detect-changes.sh).

### REQ-003 — Prepare compatible inputs once

Within one invocation on a checkout, prepare only required inputs, once per
compatible configuration across selected lanes, even when a job starts
those lanes separately. This includes locked tool
setup, server builds and first launch, UI dependencies, SPA and browser
preparation. Preserve standalone setup, migrations, service isolation,
cleanup, resource limits and lane failure reporting. A failed prerequisite
must stop its consumers. Retries must use current inputs.

Prove a pure library selection avoids unnecessary server, browser and
database setup. Run [identity and board](../../../mise.toml#L1412) separately
and together. Count preparation starts and verify core and provider board
cases, required provider services and container coverage in their intended
environments. Preserve distinct case results even when setup is shared.
Compare fixture counts and peak connections to detect repeated or leaked
setup under initiative REQ-13.

### REQ-004 — Safe build reuse

Serialize Cargo work sharing a checkout or target directory and prevent
conflicting writes while outputs are in use. Reuse outputs only when the
toolchain, platform, profile, features, flags, source and generated inputs
are compatible. Keep embedded and unembedded
server builds distinct. Preserve the existing target directory, disk cleanup
and [cache ownership](../../../.github/actions/setup-rust-ci/action.yml)
with one successful writer per compatible key and backend and PR writes
confined to their scope. A miss must build correctly. A hit must still run
required journeys.

Verify actual server behavior across embedded, unembedded and embedded
consumers in sequence, including changed SPA content. Check fresh builds,
cache hits and a failed setup followed by retry. Stale assets, incompatible
binaries, overlapping writes or a skipped journey fail acceptance.

### REQ-005 — Bound focused build costs across the workspace

For every member reported by locked Cargo workspace metadata, trace the
dependencies of its focused targets and the additional work from
`workspace-hack`. Reconcile the inventory with the candidate revision.
Record each member’s disposition and explain retained heavyweight edges
by required consumers or demonstrated aggregate reuse. Include members
without a managed edge and those without library tests. Group common reasons.

Start with [wyrd-semver](../../../crates/shared/wyrd-semver/Cargo.toml).
Its focused tests must pass without Arrow or DataFusion. Apply a Hakari
final exclusion to **every qualifying member** where isolation removes
unnecessary focused compilation while preserving required features, test
coverage and compatible aggregate reuse. Preserve existing
[exclusions and dependency analysis](../../../.config/hakari.toml).
An unexamined member or an unresolved candidate prevents acceptance.

For each changed member compare the actual focused compiler outputs and
applicable case identities and results against equivalent pinned evidence.
Include a repeated ordinary semver edit. Verify generated workspace state
and locked resolution. Check the combined change against compatible family
and server builds for duplicate heavy compilations or new feature variants
that defeat reuse. A smaller graph alone cannot prove the improvement.
Production changes still require downstream verification.

Review remaining dependency, compilation and linking costs and identify
what determines the last required finish. Require measured benefit before
further splits or cross-worker reuse. Changes to ownership or infrastructure
need a separate decision. If pursued, evaluate compiler caching and linked
archives separately. Archives require [relocation proof](../../initiatives/test-gate-runtime/compiled-builds.md#running-from-a-different-checkout)
including worker execution, real fixture reads and missing-input failures.

## Integration and acceptance

### REQ-006 — Preserve coverage between merges

Switch each route's dispatch, commands, expected evidence and guidance
together once its coverage is proven. Keep the last complete route available
for rollback. Restore it if a consumer is missed. Reject an empty focused
package list before a family runner can interpret it as all packages. Preserve [candidate and rerun reconciliation](../../completed/2026/ci-selection.md)
by retaining successes only for the same run, candidate and effective plan.
Keep full, nightly and push obligations intact. A missing, stale or
malformed execution plan, empty required selection, failed or cancelled
required job or missing required proof cannot establish success. A valid
record-only change may select no product work.

Keep verification on standard GitHub-hosted runners. Reserve RunsOn for
release distribution LTO builds under REQ-14. Preserve
[merge requirements](../../spec-driven-development.md#delivery-sequence).
This change grants no waiver, release, publication or Merge Queue activation.

### REQ-007 — Demonstrate scoped results

Show the registry route on a live scoped test PR after integration and
show a live scoped production PR. Trace both from detection through successful `ci complete`.
For each, compare expected consumers derived independently from manifests,
module membership, fixtures and lane contracts with actual Cargo arguments,
features, linked outputs, setup starts and [case records](../../../.github/scripts/ci_cases.py)
by target and environment. Check every required case was collected and passed.
Inspect individual invocations for duplicates, distinguishing retries.
Case comparison is acceptance evidence. The existing `ci complete` check
reconciles jobs and cannot by itself prove case coverage.

Demonstrate reduced work against comparable prior behavior. Separate counts
from elapsed time. In [existing reports](../../../.github/scripts/ci_report.py),
identify revision, change class, runner and cache state. Account for queue,
setup, compilation, linking, transfer, execution, cleanup, retries, skips,
failures and total occupied runner-minutes across attempts. Mark unavailable
phases unknown. Claim a CI speedup only with equivalent coverage and fewer
seconds from workflow creation to the last required finish on comparable
successful runs. No new benchmark or pre-change full timing run is required.

[Stage 4](../../initiatives/test-gate-runtime/roadmap.md#4-execution) owns
test consolidation, fixture sharing, worker balancing, full-run qualification
and remaining [deferred hosted evidence](../../completed/2026/ci-selection.md#deferred-at-completion-maintainer-exception).
Record outstanding fork proof if no authorized fork PR exists. Track the
ten-minute scoped feedback objective separately from acceptance.
