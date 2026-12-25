# CI recovery review

## Task readiness

**READY** for all nine [proposed tasks](tasks/) against [SPEC-ci-recovery revision 2](spec.md)
on base `2ac4f085e099f3456d08d1164362aa9f3c0034ae`. No open findings.

[TASK-010](tasks/TASK-010-case-evidence.md#L31) covers standalone UI Vitest
cases separately from Chromium journeys. [TASK-009](tasks/TASK-009-nightly-and-recovery-exit.md#L26)
checks the full PR comparison before nightly activation, which still requires
maintainer authorization. The independent reviewer verified both revisions.

The reviewed task digest was `9cfae1a2ac74afc8a2c7552f96953ec2a1f94098b5057bc1815c6c6068abd517`
using `sha256sum changes/active/ci-recovery/tasks/* | sha256sum` from the repository root.
This review covered planning only. No CI execution or implementation was assessed.

## TASK-001 — Restore locked startup from a clean checkout

- **Candidate:** Working tree on `change/test-gate-runtime` (`HEAD` `b31ba8827b8a166e724b34a914cde5ee7b3023c0`, base `origin/main` `2ac4f085e099f3456d08d1164362aa9f3c0034ae`)
- **Reviewer:** Independent read-only review (`gpt-6.3-astra`, high)
- **Local verdict:** **PASS** (F1 closed on Round 2 re-review; no open local findings)
- **CI / human approval:** Pending PR publication, full PR GitHub Actions run, and maintainer merge approval (separate from local PASS)
- **Verified scope:** Single pinned mise setup (`.github/actions/setup-mise/action.yml`, `jdx/mise-action@v5.6.2`, mise `2026.12.15`) across all eight workflows, offline `mise lock --check` before selection in `lints-test.yml`, regenerated CMake checksums in `mise.lock`, checked-in `.mise/locks/npm-pnpm/11.4.0/*` matching the lock digest, and clean locked startup proof including `mise run gate:checks` (reaching base Clippy errors in `pg_verify_search.rs:820,1963`), UI (`mise run ui:check`, reaching base `boundaries.test.ts:441`), Rocky 9 bundle build, and release/docs callers (including `protoc` alone).
- **Closed findings:**
  - **F1 (closed):** Added clean locked `2026.12.15` `mise run gate:checks` startup proof and base reproduction of the two `pg_verify_search.rs` Clippy errors in [TASK-001](tasks/TASK-001-locked-startup.md); lockfile hashes remained unchanged.
  - **CI Rocky PATH repair (PASS, `gpt-6.3-astra` high):** PR #253 run `51507344942` job `159180378161` (`rocky bundle (amd64)`) installed all five mise tools cleanly and then failed before `scripts/build.sh bundle` started (`exec: "sh": executable file not found in $PATH`) because `rockylinux:9` omits `PATH` from `Config.Env`. Seeding system directories into `GITHUB_PATH` at the end of `Install Rocky build packages` in `.github/workflows/lints-test.yml` and `.github/workflows/release.yml` passed independent review (`PASS`, verified against `actions/runner` v2.339.1 prepend ordering); hosted Rocky bundle start confirmation follows on the updated PR run.

## TASK-002 — Show where CI time and runner minutes go

- **Candidate:** Working tree on `task/ci-recovery/TASK-002-runtime-and-cost` (base `origin/main` `dc99bf229a6952bd959072d6c7dd22d461656811`)
- **Reviewer:** Independent read-only review (`gpt-6.3-astra`, high)
- **Local verdict:** **PASS** (F1–F5 closed; typed domain records verified; no open local findings)
- **CI / human approval:** Pending PR publication, Actions summary observation, and merge approval (separate from local PASS)
- **Verified scope:** Shared typed `.github/scripts/ci_report.py` (`StepRecord`, `JobRecord`, `RunRecord`, `LaneOutcome`) lane runner and timing/cost analyzer wired into `.github/workflows/lints-test.yml` (`ci` + `ci complete` with job-level `actions: read`), `.github/workflows/nightly.yml` (`gate` + `postgres`), `mise.toml`, `TESTING.md`, and 14 unit tests in `.github/scripts/tests/test_ci_report.py` (all passing under `mise run check:ci-selection`, `ruff`, `ty`), plus verified live run breakdowns for `51511789208` (116m25s elapsed, 636.7 occupied runner-minutes), retry `40353367016`, queue-cancelled `40930496165`, and scoped PR `40759184466`.
- **Closed findings:**
  - **F1 (closed):** `ci-complete` grants `contents: read` and `actions: read` alone.
  - **F2 (closed):** Restricted zero occupancy to skipped or queue-cancelled jobs, preserved measured durations with omitted/null metadata, normalized explicit `None` step names, and added exhaustive omitted/null field regression tests.
  - **F3 (closed):** Required explicit successful `detect changes` for `scoped PR`, preserved `PR (scope unknown)` and partial subtotals on early runs, and narrowed the local wrapper-kill claim.
  - **F4 (closed):** Rejected malformed/falsy non-list `steps` and boolean IDs/attempts with `ValueError`.
  - **F5 (closed):** Kept omitted/null job names empty internally so distinct unnamed jobs with identical timestamps are never collapsed while named rerun deduplication stays intact.

## TASK-003 — Restore ordinary Oracle integration coverage

- **Candidate:** Working tree on `task/ci-recovery/TASK-003-oracle-coverage` (base `origin/main` `dc99bf229a6952bd959072d6c7dd22d461656811`)
- **Reviewer:** Independent read-only review (`gpt-6.3-astra`, high)
- **Local verdict:** **PASS** (Round 2: F1–F2 closed; no open local findings)
- **CI / human approval:** Pending PR publication, CI verification, and merge approval (separate from local PASS)
- **Verified scope:** `scripts/run-family-tests.sh` enables `--features bifrost-oracle/test-support` only when `bifrost-oracle` is selected in `vala`, 10-case `scripts/test-family-runner.sh` wired into `mise run check:ci-selection` (109 total checks passing), `TESTING.md` updated, `mise run test:postgres:inventory` passing, and all 88 `bifrost-oracle` integration cases reconciled by exact identity (57 ordinary passed in `test:vala`, 31 ignored passed in `test:bifrost:gate`, all 88 passed in `test:bifrost:integration:oracle`).
- **Closed findings:**
  - **F1 (closed):** Added scoped `wyrd`, `skald`, and `shared` test cases with `bifrost-oracle` present in `WYRD_TEST_PACKAGES` to reject feature/package leakage.
  - **F2 (closed):** Recorded one argv entry per line in `scripts/test-family-runner.sh` and asserted adjacent `-p`/package and `--features`/value boundaries.

## TASK-004 — Fail selected SQL tests when Postgres is unavailable

- **Candidate:** Working tree on `task/ci-recovery/TASK-004-database-prerequisites` (base `origin/main` `dc99bf229a6952bd959072d6c7dd22d461656811`)
- **Reviewer:** Independent read-only review (`gpt-6.3-astra`, high)
- **Local verdict:** **PASS** (Round 2: F1–F3 closed; no open local findings)
- **CI / human approval:** Pending PR publication, CI verification, and merge approval (separate from local PASS)
- **Verified scope:** Removed 40 early returns and 6 redundant URL helpers across `wyrd-sql` and `vala-sql` tests (reusing `ResolvedDsns::from_env()` and `PgFixture::start` / `UnmigratedDatabase::create`), moved the 3 live pool tests into `mod pg_tests` (recording the 4 identity changes for `TASK-009`), proved 283/283 `pg_` cases fail with DB env unset, 43/43 fail with `WYRD_DATABASE_URL` unset, 110/110 credential-free unit tests pass, zero credential disclosure on malformed/non-UTF-8 DSNs, and 289+7+104+3 live SQL cases pass under `mise run test:sql` alongside `fmt:check`, Clippy `--all-targets -D warnings`, and `check:tenant-isolation`.
- **Closed findings:**
  - **F1 (closed):** Switched `crates/wyrd/wyrd-sql/src/tenant_conn.rs` test DSN read to `ResolvedDsns::from_env()` so non-UTF-8 DSNs cannot disclose credentials.
  - **F2 (closed):** Added rustdoc and `# Panics` to all modified migration/sibling/pool/tenant-conn tests and the new `tests` module in `postgres.rs`.
  - **F3 (closed):** Corrected the execution record split to 39 `PgFixture::start` + 1 `UnmigratedDatabase::create` and documented the `tenant_conn.rs` fix.
  - **CI governance repair (PASS, `gpt-6.3-astra` high):** Extracted migration login helpers into `crates/wyrd/wyrd-sql/tests/integration/logins.rs` to keep `pg_migration.rs` at 2,634 lines (`<= 2,643` base); `lint:workspace:governance` passed across all 15 changed `.rs` files with all 403 `test:sql` identities and rustdoc intact.

## TASK-006 — Reconcile PR, push and nightly verification routes

- **Candidate:** Working tree on `task/ci-recovery/TASK-006-verification-routes` (base `origin/main` `4052bd52c0`)
- **Reviewer:** Independent read-only review (`gpt-6.3-astra`, high)
- **Local verdict:** **PASS** (Round 3: F1–F5 closed; no open local findings)
- **CI / human approval:** Pending PR publication, CI verification, and merge approval (separate from local PASS)
- **Verified scope:** `.github/scripts/select-ci.py`, `.github/scripts/tests/test-detect-changes.sh`, `.github/workflows/lints-test.yml`, `TESTING.md`, `mise.toml`, `scripts/postgres/test-contract.sh`, `scripts/run-family-tests.sh`, `scripts/test-family-runner.sh`, `sdks/wyrd-sdk-python/tests/integration/test_local_development.py`, and `changes/active/ci-recovery/tasks/TASK-006-verification-routes.md`. Fixed seven CI route/lane defects (Bifrost SDK/spec codegen & static checks while preserving `verify:bifrost` and mixed-change full-gate fallback, Cargo-resolved `lint:bifrost:file-lines`, nextest fail-closed gateway CLI journey, all 61 `wyrd-client` Bifrost unit tests, `test:wyrd` emulator-only storage exclusion preserving library/local/sweeper tests via real nextest fixture test, `test:postgres:contract` Mailpit port stub, and fail-closed Python/TypeScript local-dev callers), verified all 18 completed image jobs and 6 Rocky artifact digests, and documented `TASK-008` workspace-build gap.
- **Closed findings:**
  - **F1 (closed):** Preserved `verify:bifrost` on SDK/spec Bifrost changes and full-gate fallback on mixed changes while adding missing codegen/contract/SDK checks, with regression tests in `test-detect-changes.sh`.
  - **F2 (closed):** Hardened Python saved-config local-dev caller to fail closed on skipped/missing tests with regression coverage.
  - **F3 (closed):** Recorded both PR head SHAs and tested merge commit SHAs (`2a701ec277`, `8a0c2a7ad3`, `e66229cb64`, `ca1f17e69c`).
  - **F4 (closed):** Corrected shared-job execution counts, owner attribution, and line 205 `hosted_agent_tools::agent_writes_private_workspace_files` failure description (`k-list`/`k-write` same step/turn).
  - **F5 (closed):** Narrowed `TASK-008` build handoff to the 53 Wyrd family test binaries and retained the workspace-build gap.

## TASK-007 — Verify Wyrd release, docs, cloud and performance workflows

- **Candidate:** Working tree on `task/ci-recovery/TASK-007-workflow-boundaries` (base `origin/main` `4052bd52c0`)
- **Reviewer:** Independent read-only review (`gpt-6.3-astra`, high)
- **Local verdict:** **PASS** (Round 3: F1–F5 closed; no open local findings)
- **CI / human approval:** Pending PR publication, CI verification, and merge approval (separate from local PASS)
- **Verified scope:** `.github/scripts/tests/check-workflow-contracts.py` (typed frozen-dataclass contract checker with 250 independent publisher assertions and parsed-YAML mutation self-tests wired into `mise run check:ci-selection`), `.github/scripts/tests/test-detect-changes.sh`, `.github/workflows/publish-docs.yml` (adds `fixtures/cards/**` covering all 14 card fixtures), `.github/workflows/release.yml`, `TESTING.md`, `mise.toml`, `changes/active/ci-recovery/tasks/TASK-007-workflow-boundaries.md`, and live GitHub environment branch restrictions on `storage-integration` (policy `72451153`, `main` only) and `kms-integration` (policy `72451154`, `main` only).
- **Closed findings:**
  - **F1 (closed):** Applied and verified `main`-only custom branch policies on GitHub environments `storage-integration` and `kms-integration` with maintainer authorization.
  - **F2 (closed):** Hardened `.github/scripts/tests/check-workflow-contracts.py` against commented-out/`|| true` verification commands, conditional `if`, explicit `shell`, and inherited workflow/job `defaults.run.shell` (rejecting unsafe overrides and malformed `defaults` shapes), with full mutation self-tests across all five publishers.
  - **F3 (closed):** Verified release artifact and checksum/digest verification contracts across all five publishers.
  - **F4 (closed):** Recorded both `storage-integration-cloud.yml` runs (`51529230746` and `51552487025`), the cold S3 success in 18m38s, and the intermittent three-provider 20-minute cold-compile timeout diagnosis.
  - **F5 (closed):** Switched self-test mutations from literal text substitution to parsed YAML dict mutation so inline and block-style branch lists both pass cleanly.

## TASK-010 — Make collected cases and outcomes visible before recovery sign-off

- **Candidate:** Working tree on `task/ci-recovery/TASK-010-case-evidence` (base `origin/main` `fdeb11ce41`)
- **Reviewer:** Independent read-only review (`gpt-6.3-astra`, high)
- **Local verdict:** **PASS** (Round 3: F1–F6 closed; no open local findings)
- **CI / human approval:** Pending PR publication, hosted artifact observation, and merge approval (separate from local PASS)
- **Verified scope:** `.github/scripts/ci_cases.py`, `.github/scripts/case_reporters/{ci_pytest_cases.py,ci-vitest-cases.mjs,ci-vitest-cases.d.mts}`, `.github/actions/upload-cases/action.yml`, wired into `ci_report.py`, `lints-test.yml`, `nightly.yml`, `mise.toml`, UI/SDK/docs Vitest configs, `TESTING.md`, `changes/active/ci-recovery/results/expected-cases.json` (991,596 bytes <= 1 MiB), and 15 case tests + 15 report tests passing under `mise run check:ci-selection` (92 + 7 + 15 + 15), `ty`, UI/docs typechecks, and docs production build.
- **Closed findings:**
  - **F1 (closed):** All 38 omitted cases added to `expected-cases.json` (991,596 bytes <= 1 MiB) with unresolved evidence retained in `unverified`.
  - **F2 (closed):** `latest()` validates single run, single SHA, and numeric `job_id` (rejecting `""`, `"unknown"`, and non-numeric IDs) before deduplicating attempts.
  - **F3 (closed):** Failed, interrupted, and missing required lanes invalidate `complete`.
  - **F4 (closed):** Native collection wired across all three Vitest configs (`ciCases()`) and nextest (including redirected journeys) with interruption regressions for both.
  - **F5 (closed):** Strict record ordering, single exit, required fields, and raw-byte trailing truncation validated.
  - **F6 (closed):** `ci_report.py:publish()` guards summary I/O and preserves lane exit status.

## TASK-008 — Retire the temporary build recorder

- **Candidate:** Working tree on `feat/ci-recovery-task-008` (base `origin/main` `f671ec7e72`; diff SHA-256 `f6299d1aedecb3da5d6faba292e5f0c33ecb31159d6614859d76828af3dc38e1`)
- **Reviewer:** Independent read-only review (`gpt-6.3-astra`, medium)
- **Local verdict:** **PASS** (Round 1: zero material findings)
- **CI / human approval:** Pending PR publication, selected PR CI verification, and merge (separate from local PASS)
- **Verified scope:** Removed `.github/workflows/ci-debug.yml`, `scripts/ci/diagnose-build.sh`, and `[tasks."ci:diagnose-build"]` in `mise.toml` together; recorded replacement proof in `changes/active/ci-recovery/tasks/TASK-008-retire-build-diagnostics.md` matching all 68 workspace packages and 106 non-`bench` test binaries to green PR #260 run `51716181998` (19/19 passed; tree `d07d3f16b` identical to `main` `f671ec7e72`). Confirmed zero remaining live callers, intact historical records, `mise run check:ci-selection`, `mise run lint:workspace:governance`, and unchanged seven-job full-gate selection.
- **Residual note:** Remote branch `origin/ci-debug` still holds its historical copy of the workflow; deleting it requires separate maintainer approval.

## TASK-009 — Recommission nightly and demonstrate recovery on main

- **Candidate:** Working tree on `feat/ci-recovery-task-009` (base `origin/main` `420ed78068`)
- **Reviewer:** Independent read-only review (`gpt-6.3-astra`, medium)
- **Local verdict:** **PASS** (Round 2: F1–F2 closed; no open findings)
- **CI / human approval:** Maintainer authorized re-enabling `.github/workflows/nightly.yml` (verified `active`), authorized triggering `workflow_dispatch` run `51793275345` on `main` (`b78fdb0316`), and explicitly waived waiting for `nightly gate:rust:families` (accepting PR #276's identical passing `ci (gate:rust:families)` job `160079595317` on the identical tree alongside nightly's 8/9 passing shards including `isolated Postgres checks`, with the 6 single-occurrence `main` family flakes recorded openly for owner follow-up and Stage 4 `REQ-18`).
- **Verified scope:** `changes/active/ci-recovery/tasks/TASK-009-nightly-and-recovery-exit.md`, `changes/initiatives/test-gate-runtime/roadmap.md#1-recovery`, and `changes/initiatives/test-gate-runtime/design.md` (closing the temporary CI recovery exception while keeping `changes/active/ci-recovery/results/expected-cases.json` untouched as the immutable `2ac4f085e` baseline). Reconciled all 12,731 expected + 27 additional = 12,758 PR cases (`51780746690`, 19/19 passed, 102m03s, 720.9 runner-minutes), all 45 uncollected baseline deltas, all 57 ordinary + 31 ignored Oracle cases, all 7 formerly unverified entries, 1 external-examples skip, and nightly run `51793275345` (8/9 passed + explicit waiver).
- **Closed findings:**
  - **F1 (closed):** Qualified `TASK-009:215` to distinguish 2,741 shared non-family Linux gate cases from 1,999 PR-only macOS/py3.14/UI/image cases.
  - **F2 (closed):** Recorded both `ci complete` aggregator failures (`160123642348` and `160167467321`) as direct consequences of the family failures on `main` push runs `51779539471` and `51793213857`.
