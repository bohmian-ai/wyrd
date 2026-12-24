---
id: SPEC-ci-recovery
revision: 2
status: approved
---

# Restore trustworthy CI on the current codebase

Contributors need to see which checks ran on their revision, what failed and
where the time went. Maintainers need evidence that normal PR verification
and nightly exercise the required behavior. This change covers [Recovery](design/notes.md)
under [SPEC-test-gate-runtime revision 2](../../initiatives/test-gate-runtime/requirements.md).

## Required behavior and acceptance

### REQ-001 — Locked startup

Use one pinned mise release for lock generation, detection and installation.
Land the pin, lock, referenced files and offline check together. Preserve
[tool versions and platforms](../../../mise.toml#L19), caller-specific tool
sets and caches. Share only mise setup.

Before dispatching builds, PR and push detection runs the offline mise
check without installing project tools. It must identify a missing CMake
checksum or a missing or altered pnpm graph and stop. With valid inputs,
a clean checkout with empty tool and download caches must verify downloads
on supported platforms under `MISE_LOCKED=true` without changing lock inputs.
Prove the [three startup paths](design/notes.md#locked-startup) reach their
commands. Shared Rust starts a selected lane, UI starts `mise run ui:check`
and Rocky Linux 9 starts the bundle build in its container. Verify distinct
release and docs installs, including protoc alone, without publishing or
deploying. An installation failure, version mismatch or missing command
start blocks startup acceptance.

### REQ-002 — Workflow responsibilities

Reconcile [all eight workflows](../../initiatives/test-gate-runtime/design.md#workflow-ownership)
with the tested revision. GitHub Actions owns triggers and runners, the
selector chooses work and mise runs verification. Trace each event through
checkout to its commands, packages, targets, features, services and artifacts.

- Check PR and push routes with `mise run check:ci-selection` and compare
  actual jobs with expected lanes, SDK platforms and image journeys.
- Keep live storage and KMS checks on trusted pushes to `main`. Preserve
  local pre-merge checks and keep cloud credentials out of PRs. Retain
  weekly and manual performance checks.
- Align [testing guidance](../../../TESTING.md#what-ci-selects) with builds
  of all deliverables on pushes to `main`. Publishing requires a release
  event, approval and [matching artifacts](../../../architecture/operations/deployment-and-release.md#release-evidence).
  Check docs inputs against Pages filters and preserve deployment permissions
  and triggers.
- Retire `ci-debug`, `ci:diagnose-build` and its recorder together once
  normal CI proves the affected builds and no other caller needs the recorder.
- Nightly must use the full PR gate shards plus the isolated checks in REQ-005.

Record the event, tested SHA and observed result. Route independent failures
to their owners and identify unobserved paths as unverified.

### REQ-003 — Required coverage

Compare expected cases from [lane ownership](../../../TESTING.md#which-lane-do-i-run),
required journeys and prior case identities with collection and execution
by surface, package, target, case and environment. Derive expectations
independently of the selector. A missing or skipped required job or case
invalidates coverage even when the aggregate passes. Empty required selections
and missing required databases, services or fixtures must fail
the owning lane.

When the Vala family selects Oracle, enable `bifrost-oracle/test-support`.
Account for the [57 ordinary declarations](../../initiatives/test-gate-runtime/research/bifrost.md#establish-what-runs-first)
or reviewed replacements by identity. In the full gate, ordinary cases must
run in the family and ignored cases in the Bifrost gate, each once per
intended environment. Standalone Bifrost verification must retain both groups.

### REQ-004 — Elapsed time and runner cost

From the first recovered runs, use existing timestamps and summaries to
report scoped PRs, full PRs and nightly separately. Measure elapsed time
from workflow creation through the last required finish. Sum occupied
runner minutes across jobs and attempts. Separate queue time, checkout,
tool and service setup, cache outcomes, compilation and linking, tests,
cleanup and reporting. Include skips, retries and failures. Mark unavailable
measurements unknown.

### REQ-005 — Nightly activation and recovery exit

After normal PR verification passes, confirm [nightly](../../../.github/workflows/nightly.yml)
status and obtain maintainer authorization before re-enabling it. Verify
an actual run on an identified `main` revision completes every gate shard
and the isolated Postgres contract, concurrency and inventory checks.
A failed, cancelled or incomplete run leaves recovery open.

Confirm the integrated repairs on `main`. Link the passing normal PR and
complete passing nightly runs with coverage and timing evidence in the
[roadmap](../../initiatives/test-gate-runtime/roadmap.md#1-recovery).
Use the [full workflow selected for recovery edits](../../initiatives/test-gate-runtime/design.md#restore-ci-against-the-current-codebase)
to show that full PR dispatch, SDK platform checks and image journeys ran
successfully. A scoped PR or nightly alone cannot prove those paths. Reuse
valid run evidence across repairs. The temporary exception ends at recovery.

## Between merges and scope limits

Start implementation from the merged [delivery baseline](https://github.com/bohmian-ai/wyrd/pull/251).
State each repair's required proof before implementation. Run all selected
work. Under the [temporary recovery policy](../../initiatives/test-gate-runtime/design.md#temporary-ci-recovery-policy),
a downstream failure outside the repair may remain red only with evidence
of the same cause on the base. Preserve independent review, human approval and branch protection.
Regressions, unexplained failures, lost coverage or missing proof block merge.
Confirm each repair on `main` before dependent work.

Keep broad verification, runner capacity and resource limits unchanged.
Selection redesign, build reuse, test reduction, runtime qualification and
Merge Queue remain later work. Approval grants no authority to activate
nightly, publish artifacts or deploy.
