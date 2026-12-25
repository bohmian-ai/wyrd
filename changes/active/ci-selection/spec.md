---
id: SPEC-ci-selection
revision: 1
status: approved
---

# CI selection

A contributor should be able to tell which merge CI tested, why it selected
each job and whether every required job succeeded. Today an unrelated trunk
edit can trigger a full gate, while a skipped required job can still leave
`ci complete` green. Keep broad coverage until the result is trustworthy.
If GitHub cannot supply the required job evidence, the merge waits.

This is [Stage 2](../../initiatives/test-gate-runtime/roadmap.md#2-selection)
of the CI roadmap. The [finalized design](design/notes.md) applies
[initiative requirements](../../initiatives/test-gate-runtime/requirements.md)
03, 12, 16, 17 and the result checks from 18.

## REQ-001 · Verify the candidate

On a PR, [detect changes](../../../.github/workflows/lints-test.yml) verifies
that checkout HEAD equals the event merge SHA and has exactly two parents,
the event base followed by the reviewed head. If that fails, stop and identify
the mismatch. Read locked workspace metadata and workflow inputs from that
candidate and run every selected job on it.

Compare the base with the verified merge. Include merge-specific changes and
both paths of renames, even moves into records. Exclude unrelated trunk edits.
A later evidence-only push to the PR still checks the cumulative change.
Show base, reviewed head, tested SHA, all paths, reasons and plan in the summary
so a reviewer can compare them with the actual Git trees and job checkouts.

Push to main still compares `before` with the landed SHA, listing the whole
tree for a zero base. Preserve independent PRs, cancellation of superseded
runs on the same PR and [nightly](../../../.github/workflows/nightly.yml)
execution of the full Linux shards plus isolated Postgres checks.

## REQ-002 · Dispatch and verify one plan

[The selector](../../../.github/scripts/select-ci.py) supplies detection with
one effective plan for the candidate and event. Dispatch and `ci complete`
consume it. Identify each job by role, matrix values and partition when
present. Retain the effective lanes, packages, targets, features, filters
and environments. Cover Linux groups, SDKs, UI, docs (inside the full gate
or separately when scoped), Debian amd64 and arm64, and the Rocky amd64
bundle before its image. Include each according to its consumers.

Keep the stable `ci complete` check. Evaluate it after dependency failures.
Require successful detection, a valid plan and successful results for every
selected dependency. An explicit empty product plan is valid only when every
input is accounted for and none requires product work. Missing or malformed
outputs fail. Only unselected jobs may skip.

Check non-matrix dependency results and reconcile every planned matrix child
by unique expanded name against all pages and attempts of the [run's jobs](https://docs.github.com/en/rest/actions/workflow-jobs#list-jobs-for-a-workflow-run).
Reuse the [reporter's](../../../.github/scripts/ci_report.py) read-only lookup.
Only the final job has `actions: read`. An unavailable or incomplete listing
blocks success as an infrastructure failure. Timing reporting stays best effort.

On a partial rerun the newest result per identity wins. Count a carried success
once, only for untouched work in the same run with the same verified candidate
and effective plan. The retained run evidence must associate the original
success with its attempt, tested SHA and effective selection so the final
check can compare them with the current plan. A matching name with changed
filters is insufficient.
Require a complete rerun if continuity cannot be established. Identify any
missing, ambiguous, duplicated, unfinished, skipped, cancelled or failed
required work and refuse success, even for one absent partition behind a
green matrix. A cancelled run, cache hit or local pass cannot supply CI proof.

## REQ-003 · Resolve all consumers before shortcuts

Combine obligations across all changed paths. On a verified tree, global
inputs, mixed Bifrost and other Rust, unknown or ambiguous inputs, unresolved
deletions and unusable workspace metadata select the full gate with all SDK
and image jobs. A familiar directory alone cannot establish an exemption.

Apply positive ownership first. Keep docs-site, generated and shipped inputs.
Delivery records, root prose, architecture notes, skill instructions, reference
prose and skill agent metadata with no consumer add no jobs. Adding, removing
or renaming review, task or completion records leaves each product route below
unchanged. The #290 input still selects `verify:bifrost` for
`architecture/bifrost-design.md`, as do the five Bifrost advice references
identified in the [selector at the design baseline](https://github.com/bohmian-ai/wyrd/blob/3cc1b11a9/.github/scripts/select-ci.py#L91-L93).
An instruction-only skill edit and the delivery-only #291 input need no product jobs.

For shipped inputs follow normal and build dependencies transitively and
include direct dev consumers for tests only. For proven test-only inputs use
target membership, build inputs and fixture readers to reach every consuming
environment. Preserve common checks. Select images for shipped dependencies
and explicit packaging or image-test inputs, respecting platform scope.
A CLI dev edge alone cannot require packaging.

Keep `verify:bifrost` for Bifrost-only inputs. Add any obligations it misses,
including ordinary contract and SDK checks. Reuse equivalent coverage only
in the same environment. The [routing evidence](../../initiatives/test-gate-runtime/research/monorepo.md#routing-after-the-crate-split)
must show these outcomes for the named inputs alone and with delivery records.

| Input | Required observation |
|---|---|
| `server_registry/pg_analytics.rs` | Owner checks and ordinary `wyrd-testing` / `server_registry` cases against repository Postgres. No SDK platform or image jobs. Broader family compilation remains permissible. |
| `server_platform/identity_ui_e2e.rs` | Identity journeys, distinct core and provider board executions, and container identity on both Debian architectures and Rocky. |
| `wyrd-server-outbox/src/lib.rs` | Bifrost verification, downstream server and other uncovered consumer checks, both image families and the Rocky bundle. |
| Self-contained Scribe `write_read.rs` | Focused Bifrost verification alone when sufficient. Adding the registry edit selects the full gate. |
| Moved transport smoke tests, `storage_e2e.rs`, `startup_image_journey.rs` | Respectively retain the [Bifrost server_transport filters](../../../mise.toml#L664-L665), storage emulator matrix and startup journeys on both image families. |

## REQ-004 · Produce SDK matrices in detection

Switch Rust client, TypeScript, Python and final aggregation together. Remove
`matrix-plan` and all its dependencies from the workflow. Compare expanded
jobs with the following inventory for each selected SDK. Full Linux shards
supply ordinary Linux coverage, including Python 3.13.

| Route | Rust client and TypeScript each | Python platform jobs |
|---|---|---|
| Scoped push | Ubuntu 24.04 and macOS 15 | 3.13 on both |
| Scoped PR | Ubuntu 24.04 and macOS 15 | 3.13 on both and 3.14 on Ubuntu |
| Full push | macOS 15 | 3.13 on macOS |
| Full PR | macOS 15 | 3.13 on macOS and 3.14 on Ubuntu |

## REQ-005 · Prove coverage before narrowing

Prove the job lookup on real fork PRs, skipped groups and partial reruns
before relying on it. Enforce reconciliation on broad routes before narrowing.
[Check CI selection](../../../mise.toml#L1575) must reject stale package
references such as `wyrd-auth-check`, missing targets, unavailable required
features and unresolved lanes against the locked workspace, task definitions
and workflow consumers.

Before merging each routing change, derive expected work independently from
[lane ownership](../../../TESTING.md#what-ci-selects), Cargo targets, fixture
consumers and prior case identities adjusted for reviewed changes. Compare
the plan, actual commands, collection and execution by surface, package,
target, feature, test and environment. Missing required cases block that
routing change even if every job succeeded and its filter ran some tests.

On every run, lane owners must fail empty required selections, incorrect
targets and missing fixtures or services. The final check reconciles job
results. The independent case comparison belongs to routing review and
full qualification. Use existing reports without a second repository-wide
discovery pass on each PR.

Reconcile real scoped and full workflow results against [recovery evidence](../../completed/2026/ci-recovery.md),
accounting for the retired dispatch, skips, retries, failures, elapsed time
and runner-minutes. Retain all 57 ordinary Oracle cases with test support,
ignored journeys in their own environments and the six open family cases
where required. No recovery waiver carries forward. Verify landed evidence
before dependent rollout and restore the last complete selection if coverage
is lost.

## Delivery limits

Use medium reviews, worktrees under
`/home/thorrester/Documents/GitHub/wyrd-worktrees/` and green CI for every
merge. Keep branch rules and release, cloud, docs publication and performance
workflows unchanged. This change excludes target-only compilation, actual
partitioning, RunsOn migration, aggregate deduplication, test retirement,
timing qualification, benchmarks, merge queue activation and production changes.
