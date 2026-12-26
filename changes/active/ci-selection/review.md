# CI selection review

## TASK-001 — Verify the candidate and enforce the dispatch plan

- **Status:** `PASS` (Local — Codex `gpt-6.3-astra` medium, Round 8)
- **Reviewed revision:** `3cc1b11a9c..cf00406fb3` (branch `feat/ci-selection-task-001`, PR #294)

### Covered obligations

`REQ-001` (PR merge candidate verification, checkout binding, summary SHAs/plan),
`REQ-002` (single effective plan, direct dispatch, owner-derived targets/features/filters,
paginated reconciliation, future `partition` support, partial-rerun continuity),
`REQ-004` (direct SDK matrices and `matrix-plan` retirement), and local `REQ-005`
checks.

### Verification evidence (`cf00406fb3`)

- `mise exec -- git diff --check`: exit 0
- `mise run check:ci-selection` (both normal shell and simulated PR CI environment `GITHUB_EVENT_NAME=pull_request GITHUB_SHA=... GITHUB_RUN_ID=99999 GITHUB_RUN_ATTEMPT=1`): exit 0
  - `.github/scripts/tests/test-detect-changes.sh`: 102 passed, 0 failed
  - `scripts/test-family-runner.sh`: 14/14 passed
  - `scripts/test-rust-disk.py`: PASS
  - `.github/scripts/tests/test-verify-required-jobs.sh` (`test_verify_required_jobs.py`): CLI usage + 18 passed, 0 failed
  - `.github/scripts/tests/test_ci_report.py`: 18 passed
  - `.github/scripts/tests/test_ci_cases.py`: 15 passed

### Resolved findings (Codex `gpt-6.3-astra` medium Rounds 1 → 8)

1. **PR CI env isolation (`test-detect-changes.sh`):** isolated all `detect-changes.sh` invocations from ambient `GITHUB_*`/`WYRD_*` env vars, fixed zero-base push test (`WYRD_EVENT_NAME=push`), moved real-Git acceptance subshell outside `&&` (`errexit` intact + `GIT_TEST_ASSUME_DIFFERENT_OWNER=1`).
2. **Explicit attempt evidence & canonical execution origins (`ci_report.py`, `verify_required_jobs.py`):** stored raw `run_attempt: int | None`, consolidated `execution_identity` / `resolve_execution_origins` in `ci_report.py`, required explicit positive `run_attempt` and current-attempt presence, and rejected carried results superseded by newer intervening executions.
3. **Canonical plan schema & owner-derived selections (`ci_plan.py`, `select-ci.py`, `verify_required_jobs.py`):** introduced frozen `CiPlan` / `PlannedJob` (`MappingProxyType` matrix, shared `__post_init__` invariants rejecting contradictory empty plans), delegated checkout verification to `verify-checkout.sh`, and extracted concrete owner-derived targets/features/filters via a single quote- and escape-aware POSIX shell tokenizer + command-head dispatcher (covering `mise.toml`, `run-family-tests.sh`, `run-bifrost-*.sh`, `lints-test.yml`, `deps.sh` loops, `test-startup-*.sh` functions, `run_unit_tests.py`, and `install_dev_extension.py` features).
4. **Nonempty producer→consumer proof (`test_verify_required_jobs.py`):** real `select-ci.py` → `verify-required-jobs.sh` CLI round-trips across scoped and full routes on PR and push plus mutation-verified digest sensitivity.

### Open pre-merge / live CI gates (distinct from local `PASS`)

1. **AC 1 (`REQ-005`, `REQ-002`):** Live fork-PR `GITHUB_TOKEN` (`actions: read`) lookup proof via an authorized normal fork PR workflow before relying on lookup enforcement (repository history has 0 fork PRs across 169 PRs).
2. **AC 6 (`REQ-002`, `REQ-005`):** Live PR #294 CI run on the final revision comparing expanded job identities, candidate metadata, retained `ci-plan-attempt-*` artifacts, and final `ci complete` verdict to GitHub Actions records before merge and before starting `TASK-002`.
3. **Merge requirements:** Green required checks and human approval on the final committed PR revision.

## TASK-002 — Correct downstream consumer selection and explicit test routing

- **Status:** `PASS` (Local — Codex `gpt-6.3-astra` medium, Round 4)
- **Reviewed revision:** `1ef48b4047..651b78328c` (implementation `ac4ee178d0..651b78328c`, branch `feat/ci-selection-task-002`)

### Covered obligations

`REQ-003` (resolve shipped downstream consumers via `Workspace.closure()` before Bifrost shortcuts, isolate CLI dev-edge packaging to `shipped`, explicit reviewed ownership for named test-only and shared-fixture routes, combinations, fail-closed fallback on unclassified/ambiguous/deleted/unreadable inputs) and local `REQ-005` (bounded selector declaration validation against locked `cargo metadata`, `mise.toml`, and workflows; retired `wyrd-auth-check` removed from both identity sets; fast single-load in-process tests; `TESTING.md` updated; PR `base..head` diff preserved for `TASK-003`).

### Verification evidence (`651b78328c`)

- `mise exec -- git diff --check`: exit 0
- `mise run check:ci-selection` (both normal shell and simulated PR CI environment `GITHUB_EVENT_NAME=pull_request`, 1m12s combined / ~36s each): exit 0
  - `.github/scripts/tests/test_select_ci.py`: 4/4 passed (~3.1s)
  - `.github/scripts/tests/test-detect-changes.sh`: 105 passed, 0 failed
  - `scripts/test-family-runner.sh`: 14/14 passed
  - `scripts/test-rust-disk.py`: PASS
  - `.github/scripts/tests/test-verify-required-jobs.sh`: CLI usage + 18 passed
  - `.github/scripts/tests/test_ci_report.py`: 18 passed
  - `.github/scripts/tests/test_ci_cases.py`: 15 passed
- `mise exec -- cargo nextest run --locked -p wyrd-testing --test server_platform -E 'test(/^identity_ui_e2e::launcher_tests::/)'`: PASS

### Resolved findings (Codex `gpt-6.3-astra` medium Rounds 1 → 4)

1. **Workspace ownership order (`select-ci.py`):** resolved `Workspace.owner_with_dir()` and checked unowned `PACKAGE_TREES` paths before `EXPLICIT_ROUTE_RULES` and `BIFROST_ONLY`, with regressions for overlapping package ownership on `pg_analytics.rs` and missing `wyrd-server-outbox` metadata.
2. **Exact reviewed `server_transport` smoke paths (`select-ci.py`):** replaced recursive `path_pattern` regex with the six exact reviewed files verified on disk, with regression proving an unreviewed `pg_router_smoke/new_helper.rs` fails closed to full gate.
3. **Declaration validation completeness (`select-ci.py`, `test_select_ci.py`):** validated Cargo target `required-features`, declared crate features (`bifrost-oracle/test-support`, etc.), gate shard member lanes (`py:test:testing`, etc.), and `lints-test.yml` `steps.filter.outputs.*` bindings with negative mutation proofs.
4. **Independent default vs provider board suite assertions (`test_select_ci.py`):** verified `test:board:ui` (default suite, rejecting provider exports anywhere in the command body) and `test:identity:ui:suite` (`WYRD_UI_BOARD_SUITE=providers` bound directly to `board_ui_journey`), using `try/except/else` mutation proofs verified against bypassed assertions.

### Open pre-merge / live CI gates (distinct from local `PASS`)

1. Live PR CI run and platform execution evidence (Postgres, browser, storage emulator, Debian amd64/arm64 and Rocky bundle/image) on the published PR.
2. Integrated scoped/full workflow comparison and recovery `ci_cases.py` reconciliation occur in `$wyrd-change-review` after `TASK-003` lands.

## TASK-003 — Activate merge-diff selection and positive-first neutral records

- **Status:** `PASS` (Local — Codex `gpt-6.3-astra` medium, Round 2)
- **Reviewed revision:** `29ff968a1b..a1c5856553` (branch `feat/ci-selection-task-003`)

### Covered obligations

`REQ-001` (verified `base..merge` PR diffing via `"$resolved_base" "$checkout_head"` with `--no-renames`, excluding trunk-only global edits while preserving merge-only edits, moves into/out of `changes/`, and cumulative evidence-only pushes), `REQ-002`/`REQ-003` (positive ownership before explicit `NEUTRAL` exclusion, preserving `architecture/bifrost-design.md` and all five owned Bifrost advice references even alongside `docs/`, explicit allowed `changes/` extensions, fail-closed unknown directory paths, full-plan parameterized neutral-record invariance across all 18 named routes and fixtures, `#290`/`#291` verified fixtures with shallow-checkout safety), and local `REQ-005` (`TESTING.md` updated, zero Rust source parsing or repo scans).

### Verification evidence (`a1c5856553`)

- `mise exec -- git diff --check`: exit 0
- `GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null mise run check:ci-selection` (normal shell and simulated PR CI env `GITHUB_EVENT_NAME=pull_request`, 1m21s combined / ~40s each): exit 0
  - `.github/scripts/tests/test_select_ci.py`: 6/6 passed
  - `.github/scripts/tests/test-detect-changes.sh`: 105 passed, 0 failed
  - `scripts/test-family-runner.sh`: 14/14 passed
  - `scripts/test-rust-disk.py`: PASS
  - `.github/scripts/tests/test-verify-required-jobs.sh`: CLI usage + 18 passed
  - `.github/scripts/tests/test_ci_report.py`: 18 passed
  - `.github/scripts/tests/test_ci_cases.py`: 15 passed
- Genuine shallow single-commit clone (`git clone --depth 1`, `git rev-list --count HEAD == 1`) on `a2465b8a97` (identical production files): `mise run check:ci-selection` exit 0 (51.4s).

### Resolved findings (Codex `gpt-6.3-astra` medium Round 1 → Round 2)

1. **Clean-runner Git identity (`test-detect-changes.sh:883`):** bound command-local `-c user.name=Test -c user.email=test@example.com` on `git merge --no-commit` and verified with `GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null`.
2. **Explicit `errexit`-safe negative `grep` & reason assertions (`test-detect-changes.sh`):** replaced `! grep -q "Cargo.lock"` with explicit `if grep ...; then exit 1; fi` and added summary selection-reason assertions (`lane test:board:ui:`, `lane test:identity:ui:`, `neutral: ...`, `docs: docs input ...`).
3. **Complete fixture invariance (`test_select_ci.py`):** added `keycloak-realm-2.json`, `dex-config.yaml`, and `scripts/identity/with-identity-providers.sh` to the AC 2 parameterized invariance suite (18/18 named routes and declared fixtures).

### Open pre-merge / integrated acceptance gates (distinct from local `PASS`)

1. Live PR CI run on the published TASK-003 PR.
2. Integrated change acceptance (`$wyrd-change-review`) after TASK-003 merges to `main` (live scoped + full workflow comparison, recovery `ci_cases.py` reconciliation against `17a1551a57` / run `51780746690`, and outstanding TASK-001 live verification notes).

## Integrated Change Review (`$wyrd-change-review`)

- **Code & local contract status:** `PASS` (Codex `gpt-6.3-astra` medium on `3cc1b11a9c..df2ff80ae4` + follow-up NUL-path fix `df2ff80ae4..e58fe4aaf8`)
- **Live acceptance status:** `DEFERRED` (packet kept active until Stages 3–4 stabilize hosted `ubuntu-24.04` runners so full-gate and scoped runs complete reliably without hosted-runner drops/flakes)
- **Landed PRs:**
  - PR #294 (`d47ab93b5b`) — `TASK-001`: PR merge candidate verification, canonical `CiPlan`, `ci complete` job reconciliation, direct SDK matrices.
  - PR #299 (`1ef48b4047`) — intervening `main` change moving `lints-test.yml` and `nightly.yml` shards off AWS RunsOn onto free `ubuntu-24.04`.
  - PR #302 (`29ff968a1b`) — `TASK-002`: downstream consumer closure before Bifrost shortcuts, CLI dev-edge packaging isolation, explicit reviewed test/fixture routes, fast single-load declaration checks.
  - PR #303 (`df2ff80ae4`) — `TASK-003`: verified `base..merge` PR diffing, positive-ownership-first neutral exclusion, parameterized invariance across all 18 named routes/fixtures.
  - Follow-up fix (`e58fe4aaf8`) — NUL-delimited (`-z`) Git path collection across PR, push, and zero-base paths, fail-closed control-char/non-UTF-8 handling, and single-line `$GITHUB_OUTPUT` sanitization.

### Remaining live acceptance gates before `$wyrd-complete`

1. **REQ-002 / REQ-005:** Full-green live `ci complete` reconciliation run (including retained-plan continuity across partial reruns) once Stages 3–4 stabilize hosted `ubuntu-24.04` runners (`families`, `journeys`, `bifrost`).
2. **REQ-003 / REQ-004 / REQ-005:** Post-land qualifying scoped product PR execution, live fork-PR `GITHUB_TOKEN` (`actions: read`) lookup proof, and `ci_cases.py compare` / `ci_report.py run` reconciliation against `17a1551a57:changes/active/ci-recovery/results/expected-cases.json` and run `51780746690`.
