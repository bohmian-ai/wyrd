# CI selection review

## TASK-001 — Verify the candidate and enforce the dispatch plan

- **Status:** `PASS` (Local, Round 3)
- **Base revision:** `main` at `3cc1b11a9c`
- **Branch:** `feat/ci-selection-task-001`

### Covered obligations

`REQ-001` (PR merge candidate verification, checkout binding, summary SHAs/plan),
`REQ-002` (single effective plan, direct dispatch, paginated reconciliation,
future `partition` support, partial-rerun continuity), `REQ-004` (direct SDK
matrices and `matrix-plan` retirement), and local `REQ-005` checks.

### Verification evidence

- `mise exec -- git diff --check`: exit 0
- `mise run check:ci-selection`: exit 0
  - `.github/scripts/tests/test-detect-changes.sh`: 101 passed, 0 failed
  - `scripts/test-family-runner.sh`: 14/14 passed
  - `scripts/test-rust-disk.py`: PASS
  - `.github/scripts/tests/test-verify-required-jobs.sh` (`test_verify_required_jobs.py`): CLI usage + 10 passed, 0 failed
  - `.github/scripts/tests/test_ci_report.py`: 17 passed
  - `.github/scripts/tests/test_ci_cases.py`: 15 passed

### Resolved findings (Round 1 → Round 3)

1. **Closed — Complete rerun wedge after untimed failed/cancelled attempt-1 `detect changes`** (`.github/scripts/verify_required_jobs.py`, `_detect_execution_attempts`): skips non-successful attempts before enforcing multi-attempt timestamp/carried-copy continuity checks; pinned by `test_complete_rerun_after_untimed_failed_or_cancelled_detect_passes` in `.github/scripts/tests/test_verify_required_jobs.py`.
2. **Closed — Task/requirement citations in production scripts** (`.github/scripts/detect-changes.sh`, `.github/scripts/select-ci.py`): removed `TASK-002` and `REQ-004` references; audited remaining production scripts/workflow clean.
3. **Hardening & DRY consolidation — `WYRD_TESTED_SHA` checkout verification** (`.github/scripts/ci_report.py`, `.github/scripts/verify-checkout.sh`): `run_lanes` delegates directly to `.github/scripts/verify-checkout.sh`; `verify-checkout.sh` passes `-c "safe.directory=${PWD}"` for container jobs (`rockylinux:9`) and surfaces git stderr on resolution failure. Covered in `.github/scripts/tests/test_ci_report.py` and `.github/scripts/tests/test_verify_required_jobs.py`.

### Open pre-merge / live CI gates (distinct from local `PASS`)

1. **AC 1 (`REQ-005`, `REQ-002`):** Live fork-PR `GITHUB_TOKEN` (`actions: read`) lookup proof via an authorized normal fork PR workflow before relying on lookup enforcement (repository history has 0 fork PRs across 169 PRs).
2. **AC 6 (`REQ-002`, `REQ-005`):** Live PR CI run on the `TASK-001` PR comparing expanded job identities, candidate metadata, retained `ci-plan-attempt-*` artifacts, and final `ci complete` verdict to GitHub Actions records before merge and before starting `TASK-002`.
3. **Merge requirements:** Green required checks and human approval on the final committed PR revision.
