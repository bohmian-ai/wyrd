# CI recovery

**PASS** on 2026-12-25 for `SPEC-ci-recovery` revision 2 at `main`
`17a1551a57022faf08821c49e16a4df761bbee25`. The final change review found no
blockers, required repairs or spec revisions. PASS relies on an explicit
maintainer waiver for `nightly gate:rust:families` in run
[51793275345](https://github.com/bohmian-ai/wyrd/actions/runs/51793275345).
That job has not passed, and REQ-005 otherwise keeps recovery open.

Contributors can again see which checks ran on a revision, what failed and
where the time went. This was the [recovery stage](../../initiatives/test-gate-runtime/roadmap.md#1-recovery)
of the CI initiative, whose [requirements](../../initiatives/test-gate-runtime/requirements.md)
and [design](../../initiatives/test-gate-runtime/design.md) govern later work.

## Decisions and lasting constraints

- **Locked startup (REQ-001).** [setup-mise](../../../.github/actions/setup-mise/action.yml)
  pins mise `2026.12.15` for every CI install. Regenerate `mise.lock` and
  `.mise/locks` with that release. Detection checks the lock offline before
  dispatching builds, and CI never rewrites it.
- **One gate plan (REQ-002).** [select-ci.py](../../../.github/scripts/select-ci.py)
  plans the same seven full-gate jobs for [PRs](../../../.github/workflows/lints-test.yml)
  and [nightly](../../../.github/workflows/nightly.yml). Nightly adds the isolated
  Postgres checks. [TESTING.md](../../../TESTING.md#what-ci-selects) states what a
  green PR proves and which event owns each other check.
- **Trusted cloud checks (REQ-002).** The `storage-integration` and
  `kms-integration` environments admit only `main`, so PRs never receive their
  credentials. [check-workflow-contracts.py](../../../.github/scripts/tests/check-workflow-contracts.py)
  pins the cloud triggers, publisher artifact checks and docs deploy paths.
- **Diagnostics retired (REQ-002).** `ci-debug.yml`, `diagnose-build.sh` and
  `ci:diagnose-build` were removed together after normal CI built and ran the
  same 68 packages and 106 test binaries. Seven workflows remain.
- **Coverage by identity (REQ-003).** Lanes record each collected case and
  outcome. Compare names with [ci_cases.py](../../../.github/scripts/ci_cases.py),
  because equal totals can hide a missing case. The Vala family enables
  `bifrost-oracle/test-support`, restoring 57 ordinary Oracle cases. The 31
  ignored cases stay in the Bifrost gate. Selected SQL tests fail when their
  database is missing.
- **Time and cost (REQ-004).** [ci_report.py](../../../.github/scripts/ci_report.py)
  reports elapsed time, phases and runner-minutes, and marks unavailable figures
  unknown.
- **Disk limits unchanged.** [rust-disk.py](../../../scripts/rust-disk.py) removes
  finished test binaries on CI after each Rust family and before the
  local-development server builds. The RunsOn job stays within `volume=100gb`.
- **Exception closed (REQ-005).** The [temporary recovery policy](../../initiatives/test-gate-runtime/design.md#temporary-ci-recovery-policy)
  ended on 2026-12-25. The [green CI merge rule](../../spec-driven-development.md#delivery-sequence)
  applies again, including to a red family shard.

## Landed work

| Work | PR | `main` commit |
|---|---|---|
| TASK-001 Locked startup | [#253](https://github.com/bohmian-ai/wyrd/pull/253) | `dc99bf229a` |
| TASK-002 Runtime and cost | [#254](https://github.com/bohmian-ai/wyrd/pull/254) | `fdeb11ce41` |
| TASK-003 Oracle coverage | [#256](https://github.com/bohmian-ai/wyrd/pull/256) | `6fbd01873d` |
| TASK-004 Database prerequisites | [#255](https://github.com/bohmian-ai/wyrd/pull/255) | `4052bd52c0` |
| TASK-007 Workflow boundaries | [#258](https://github.com/bohmian-ai/wyrd/pull/258) | `7af9d67ad9` |
| TASK-010 Case evidence | [#257](https://github.com/bohmian-ai/wyrd/pull/257) | `39581d9108` |
| TASK-006 Verification routes | [#259](https://github.com/bohmian-ai/wyrd/pull/259) | `e5cb615e0e` |
| Supporting CI-green repairs | [#260](https://github.com/bohmian-ai/wyrd/pull/260) | `f671ec7e72` |
| TASK-008 Retire build diagnostics | [#276](https://github.com/bohmian-ai/wyrd/pull/276) | `b78fdb0316` |
| TASK-009 Nightly and recovery exit | [#291](https://github.com/bohmian-ai/wyrd/pull/291) | `17a1551a57` |

The repository maintainer personally merged each PR, providing
[human approval](../../spec-driven-development.md#merge-approval).

## Acceptance evidence

### Pull requests

| PR | Run | Result | Elapsed | Runner-minutes |
|---|---|---|---|---|
| #260 | [51716181998](https://github.com/bohmian-ai/wyrd/actions/runs/51716181998) | 19 of 19 jobs passed over 2 attempts | 234m40s, including the wait between attempts | 849.7 |
| #276 | [51780746690](https://github.com/bohmian-ai/wyrd/actions/runs/51780746690) | 19 of 19 jobs passed on attempt 1 | 102m03s | 720.9 |
| #291 | [51823364912](https://github.com/bohmian-ai/wyrd/actions/runs/51823364912) | Passed; planning-only (`detect changes`, `matrix plan`, `ci complete`; `docs` skipped) | 1m28s | 0.9 |

Both full runs cover SDK platforms and image journeys. Run 51780746690 tested
tree `941549d7bb`, the same tree as `b78fdb0316` on `main`.

### Case reconciliation

Run 51780746690 against the immutable `2ac4f085e` baseline:

| Baseline cases | Count |
|---|---|
| Passed | 12,731 |
| Renamed in TASK-004; each new name passed | 4 |
| Moved to trusted cloud CI: `gcs_create_only` needs real GCS and passed in [job 160127995700](https://github.com/bohmian-ai/wyrd/actions/runs/51795977310/job/160127995700) | 1 |
| Removed in #260 with maintainer approval; tests of unimplemented behavior | 40 |
| Skipped: `test_standalone_examples_use_saved_local_setup` needs external example repositories | 1 |
| **Expected** | **12,777** |

Another 27 cases passed, for 12,758 passing PR cases with none failed or
unreached. All 57 ordinary and 31 ignored Oracle cases passed. The baseline
`results/expected-cases.json` and the names of every removed case remain in the
retired packet in Git at `17a1551a57`.

### Nightly

The maintainer authorized re-enabling nightly (workflow `365271598`, now active)
and a `workflow_dispatch` run on `b78fdb0316`. In run 51793275345, 8 of 9 jobs
passed, including `isolated Postgres checks` in 4m30s. The ninth,
`gate:rust:families`, has no pass:

- Attempt 1 failed one test. Attempt 2 lost its runner.
- Attempt 3, job `160196855996`, was still running at completion and is waived.
- The maintainer accepted `ci (gate:rust:families)` from #276 instead,
  [job 160079595317](https://github.com/bohmian-ai/wyrd/actions/runs/51780746690/job/160079595317),
  which passed on the identical tree.

The waiver covers this run only. Nightly totals stay partial, with 576.4
runner-minutes recorded before attempt 3.

## Open at completion

**`gate:rust:families` has not passed in any `main` run.** Six tests failed once
each and passed on identical trees in the PR runs. The owning crates must fix
them. [Execution](../../initiatives/test-gate-runtime/roadmap.md#4-execution)
owns balancing the shard.

| Owner | Test | Failed in |
|---|---|---|
| `wyrd-server-gateway` | `pg_invocation_tests::gateway_budget_reservations_cover_attempts_in_exact_periods` | Nightly 51793275345, attempt 1, job `160119885128` |
| `wyrd-testing` | `pg_verification_runtime::baseline_fit_drains_within_grace_then_releases` | Push [51793213857](https://github.com/bohmian-ai/wyrd/actions/runs/51793213857), job `160119367774` |
| `bifrost-execution` | `fused::distinct_exec::tests::bounded_owner_recovers_from_underestimated_groups` | Push [51779539471](https://github.com/bohmian-ai/wyrd/actions/runs/51779539471), job `160075742122` |
| `bifrost-execution` | `fused::distinct_exec::tests::compact_identity::q11_q13_q08_merge_shapes_match_unfused_under_owner_recovery` | Same job |
| `bifrost-execution` | `vortex_engine::ingest::tests::fixed_plus_str_compact_scatter_zero_payload_count_only_and_exact_merge` | Same job |
| `bifrost-oracle` | `oracle::preparation_cancel_tests::r3_query_attempt_cancel_reaches_preparation_waiters` | Same job |

Recovery also routed these gaps to their workflow owners:

- [Release](../../../.github/workflows/release.yml): `rust crate package` fails, and
  no software bill of materials or vulnerability-policy result is produced for
  the [release evidence](../../../architecture/operations/deployment-and-release.md#release-evidence).
  No published-release event has been observed.
- [KMS](../../../.github/workflows/kms-integration-cloud.yml): the live checks fail at credential setup.
- [Cloud storage](../../../.github/workflows/storage-integration-cloud.yml): cold
  builds intermittently exceed the 20-minute job limit.
- [Performance](../../../.github/workflows/performance.yml): Forge failed in both
  recorded runs, the latest on 2026-10-26. Current code has no observed run.
