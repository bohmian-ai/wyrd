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
