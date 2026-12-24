# Recover trustworthy CI on the current codebase

Status: finalized

This is the recovery stage of the [initiative roadmap](../../../initiatives/test-gate-runtime/roadmap.md).
The outcome is a working CI baseline with trustworthy coverage and timings.
Performance qualification follows in later stages.

## Outcome

A contributor can see which checks ran on a revision, where a failure
occurred and what consumed the time. A maintainer can confirm that normal
PR verification and nightly exercise the required behavior on current
`main`. [Recovery](../../../initiatives/test-gate-runtime/roadmap.md#1-recovery)
is one change across several PRs. Preserve [revision 2](../../../initiatives/test-gate-runtime/requirements.md)
and establish coverage before reducing work.

Start from current `main` with the [delivery baseline](https://github.com/bohmian-ai/wyrd/pull/251) merged.
Keep branch protection, runner capacity and broad verification in place.
Improved selection, build reuse, test reduction, runtime qualification and
Merge Queue belong to later stages. No product rollout or release is needed.

## Locked startup

The first useful result is a clean checkout reaching its assigned command
with `MISE_LOCKED=true` and checksum verification intact. On [main at `2ac4f085e`](https://github.com/bohmian-ai/wyrd/actions/runs/51460394497),
[CMake](../../../../mise.lock#L38) lacks checksums on all three configured
platforms. The [pnpm graph](../../../../mise.lock#L74) at
`.mise/locks/npm-pnpm/11.4.0` is missing from that commit. UI needs the graph.
The [Rust family job](https://github.com/bohmian-ai/wyrd/actions/runs/51460394497/job/159024224694)
and [Rocky bundle](https://github.com/bohmian-ai/wyrd/actions/runs/51460394497/job/159024224721)
failed on both inputs. The [UI job](https://github.com/bohmian-ai/wyrd/actions/runs/51460394497/job/159024224525)
failed on pnpm. These results establish the startup failure only.

Keep the [configured tool versions and platforms](../../../../mise.toml#L19).
Pin one compatible mise release for lock generation, detection and installs.
Share only the [mise setup step](../../../../.github/actions/setup-rust-ci/action.yml#L72).
Keep tool selection and cache policy with each caller, and disk, swap and
Rust cache setup with the Rust action.

In [PR and push detection](../../../../.github/workflows/lints-test.yml#L20),
bootstrap mise without installing project tools. Run its
[offline lock check](https://mise.jdx.dev/dev-tools/mise-lock.html#checking-the-lockfile)
before dispatching builds. Land the pin, regenerated lock, referenced files
and check together so detection and installation agree on a fresh checkout.
CI never rewrites the lock. No separate parser or job is needed.

Select the exact pin by proving that a missing checksum and a missing or
modified pnpm graph each stop detection with the offending input identified.
Verify downloads on the supported platforms with empty tool and download
caches. The lock and referenced files must remain unchanged.

| Installation | Required observation |
|---|---|
| [Shared Rust](../../../../.github/actions/setup-rust-ci/action.yml#L72) | All configured tools install and a selected mise lane starts. |
| [UI](../../../../.github/workflows/lints-test.yml#L292) | Node and pnpm install and `mise run ui:check` starts. |
| [Rocky Linux 9](../../../../.github/workflows/lints-test.yml#L353) | Rust, protoc, CMake, Node and pnpm install and the bundle build starts in the container. |

Check distinct release and docs install paths, including protoc alone,
without publishing or deploying. Reuse equivalent shared setup evidence.

Run the full selected workflow. The [temporary recovery policy](../../../initiatives/test-gate-runtime/design.md#temporary-ci-recovery-policy)
allows only demonstrated downstream failures outside the repair. For example,
a started lane may reference a package already absent on the base. Link the
base command, workspace and failure in the PR. An install failure, wrong
version, missing startup proof, regression or unexplained failure blocks
the repair. Confirm startup on `main` before relying on downstream results.

## Reconcile the eight workflows

Follow the [event ownership table](../../../initiatives/test-gate-runtime/design.md#workflow-ownership)
from each trigger through checkout to the actual result. GitHub Actions owns
events and runners. The [selector](../../../../.github/scripts/select-ci.py)
chooses work. [mise](../../../../mise.toml) owns how verification runs.
Check package names, targets, features, services and artifacts against the
tested revision, including commands an earlier setup failure hid.

- **PR and push.** Check existing routes with [`check:ci-selection`](../../../../mise.toml#L1562)
  and compare real jobs with expected lanes, SDK platforms and image journeys.
  The [aggregator](../../../../.github/scripts/verify-required-jobs.sh) accepts
  skipped jobs. A green summary alone cannot establish coverage.
- **Storage and KMS.** Keep live cloud checks on trusted pushes to `main`.
  Preserve local pre-merge checks and keep credentials out of PRs.
- **Release and docs.** Correct [the testing guide](../../../../TESTING.md#what-ci-selects)
  to match [release builds](../../../../.github/workflows/release.yml). Pushes
  to `main` build all deliverables. Publishing requires the release event,
  approval and matching [artifacts](../../../../architecture/operations/deployment-and-release.md#release-evidence).
  Check docs inputs against the Pages filters and preserve deployment permissions.
- **Performance and diagnosis.** Preserve weekly and manual qualification.
  Retire [ci-debug](../../../../.github/workflows/ci-debug.yml), its mise task
  and recorder together once normal CI proves those builds and no caller remains.
- **Nightly.** Use the same [full gate plan](../../../../.github/scripts/select-ci.py#L232)
  as full PRs, plus the isolated Postgres checks below.

Record the event, tested SHA and observed result. Report independent workflow
failures to their owners. Leave unobserved paths explicitly unverified.

## Prove coverage and measure cost

Derive expected cases from [lane ownership](../../../../TESTING.md#which-lane-do-i-run),
required journeys and prior case identities independently of the selector.
Compare collection and execution by package, target, case, surface and
environment. Empty required selections and missing required databases,
services or in-repository fixtures must fail the owning lane.

The [Oracle integration target](../../../../crates/vala/bifrost-oracle/Cargo.toml#L17)
requires `test-support`. Enable it when the [Vala family](../../../../scripts/run-family-tests.sh)
selects Oracle. The [audit](../../../initiatives/test-gate-runtime/research/bifrost.md#establish-what-runs-first)
found 57 ordinary declarations missing from the gate. Verify their identities
or reviewed replacements at execution. Ordinary cases run in the family and
ignored cases in the [Bifrost gate](../../../../mise.toml#L582), each once per
intended environment. Preserve both groups in standalone Bifrost verification.

From the first recovered runs, use existing job timestamps and summaries.
Separate queue time, checkout, tool and service setup, cache outcomes,
compilation and linking, tests, cleanup and reporting. Include skips, retries
and failures. Measure elapsed time from workflow creation to the last required
finish. Sum occupied runner time across jobs and attempts for runner-minutes.
Report scoped PRs, full PRs and nightly separately. Leave unavailable timings
unknown. Keep existing resource limits.

## Recommission nightly and close recovery

GitHub reported [nightly](../../../../.github/workflows/nightly.yml) manually
disabled at design review. After normal PR CI passes, confirm its state and
obtain maintainer authorization before re-enabling it. Verify an actual run
on the identified `main` revision covers all gate shards plus Postgres
contract, concurrency and inventory checks. A failed, cancelled or incomplete
run leaves recovery open.

Link the green normal PR and complete green nightly runs, coverage comparison
and timing evidence in the [roadmap](../../../initiatives/test-gate-runtime/roadmap.md#1-recovery).
Confirm the integrated repairs on `main`. The temporary exception ends here.
The later [performance targets](../../../initiatives/test-gate-runtime/requirements.md#scope-and-elapsed-time)
remain separate from this recovery decision.
