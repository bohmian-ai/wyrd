# CI selection

**Closed under explicit maintainer deferral** on 2026-12-26 for
`SPEC-ci-selection` revision 1 at `main`
`d6f42cc0fc` (range `3cc1b11a9c..d6f42cc0fc`). All implementation slices and
intervening changes passed independent Codex `gpt-6.3-astra` medium code review
and full local `mise run check:ci-selection` verification with zero open code
defects. Retirement relies on an explicit maintainer decision to defer the
remaining live full-run, scoped-PR, fork-PR and recovery case-reconciliation
gates until Stages 3–4 stabilize standard GitHub-hosted `ubuntu-24.04` runners
(`gate:rust:families`, `gate:rust:journeys`, `gate:rust:bifrost`).

Contributors now get verified `base..merge` PR diffing, one canonical dispatch
and verification plan enforced by `ci complete`, direct SDK matrices without
`matrix-plan`, downstream consumer resolution before Bifrost shortcuts,
explicit reviewed test-only and shared-fixture routes, positive-ownership-first
neutral record exclusion, and exact NUL-delimited Git path handling. This was
the [selection stage](../../initiatives/test-gate-runtime/roadmap.md#2-selection)
of the CI initiative, whose [requirements](../../initiatives/test-gate-runtime/requirements.md)
and [design](../../initiatives/test-gate-runtime/design.md) govern later work.

## Decisions and lasting constraints

- **Verified candidate and `base..merge` diffing (REQ-001).**
  [detect-changes.sh](../../../.github/scripts/detect-changes.sh) verifies on
  `pull_request` that checkout `HEAD` matches the event merge SHA and has
  exactly two parents in order (`[base, head]`), then diffs
  `git diff -z --no-renames --name-only "$resolved_base" "$checkout_head"` so
  unrelated trunk edits are excluded while merge-specific edits and both paths
  of renames are preserved. Push (`before..head`) and zero-base (`ls-tree -r -z`)
  also emit exact unquoted NUL-delimited paths. Every job verifies its checkout
  through [verify-checkout.sh](../../../.github/scripts/verify-checkout.sh)
  (using `-c safe.directory=${PWD}` for container jobs).
- **Single plan and enforced `ci complete` (REQ-002).**
  [ci_plan.py](../../../.github/scripts/ci_plan.py) defines the canonical
  frozen `CiPlan` schema and digest emitted by
  [select-ci.py](../../../.github/scripts/select-ci.py) and uploaded as
  `ci-plan-attempt-<N>`. [verify_required_jobs.py](../../../.github/scripts/verify_required_jobs.py)
  and [verify-required-jobs.sh](../../../.github/scripts/verify-required-jobs.sh)
  enforce detection success, valid plan/digest, non-matrix roles, Rocky
  bundle-to-image coupling, paginated GitHub Actions child lookup via
  [ci_report.py](../../../.github/scripts/ci_report.py) (with `actions: read`
  scoped solely to `ci-complete`), explicit positive `run_attempt` presence,
  and partial-rerun continuity across attempts. Only an explicitly accounted
  empty plan may pass with zero product jobs.
- **Consumer-first resolution and explicit reviewed routes (REQ-003).**
  [select-ci.py](../../../.github/scripts/select-ci.py) runs
  `Workspace.closure()` before any Bifrost shortcut so shipped Bifrost
  libraries (such as `wyrd-server-outbox`) retain `verify:bifrost` plus
  uncovered downstream consumers and Debian/Rocky images, and gates `wyrd-cli`
  packaging on `shipped` rather than `affected`. Test-only and shared-fixture
  narrowing is encoded explicitly in `EXPLICIT_ROUTE_RULES` (exact reviewed
  paths — zero Rust source parsing, zero nextest re-implementation, zero
  repository-wide source scans). Positive ownership runs before explicit
  `NEUTRAL` exclusion (`changes/` limited to `.md`, `.csv`, `.json`, `.jsonl`,
  `.txt`, `.yaml`, `.yml`; root `.md`; ordinary `architecture/*.md`; skill
  `SKILL.md`, unowned `references/*.md`, and `agents/openai.yaml`), preserving
  `architecture/bifrost-design.md` and all five owned Bifrost advice references.
  Unclassified, ambiguous, deleted, control-character, non-UTF-8 or unreadable
  inputs fail closed to the full gate, and `GITHUB_OUTPUT` values are sanitized
  to single lines.
- **Direct SDK matrices (REQ-004).** `matrix-plan` and all its references are
  removed from [lints-test.yml](../../../.github/workflows/lints-test.yml).
  `select-ci.py` emits `rust_client_matrix`, `typescript_matrix`,
  `python_matrix` and `image_debian_matrix` directly according to the four-row
  PR/push scoped/full inventory.
- **Fast declaration validation (REQ-005).**
  [test_select_ci.py](../../../.github/scripts/tests/test_select_ci.py) runs
  in-process under `mise run check:ci-selection` against one loaded locked
  `cargo metadata` snapshot, `mise.toml`, `lints-test.yml` and `nightly.yml`,
  catching retired packages (`wyrd-auth-check` removed from both identity sets),
  missing targets/roots, unavailable or undeclared required features,
  unresolved lanes/gate shard members and bad workflow output mappings.
- **Free hosted runners restored (intervening PR #299).**
  `lints-test.yml` and [nightly.yml](../../../.github/workflows/nightly.yml)
  moved `gate:typescript` (`cache: napi`) and `gate:rust:journeys` (`cache: test`)
  off AWS RunsOn onto separate GitHub-hosted `ubuntu-24.04` runners (eight
  hosted Linux shards), removing recurring RunsOn spend ahead of Stage 4.
- **Documentation synced.**
  [TESTING.md](../../../TESTING.md#what-ci-selects) documents the landed
  candidate verification, `base..merge` diffing, consumer-first routing,
  explicit test/fixture rules, neutral exclusion, direct SDK matrices and
  eight hosted shards.

## Landed work

| Work | PR | `main` commit |
|---|---|---|
| TASK-001 Candidate verification, canonical plan, `ci complete` reconciliation, direct SDK matrices | [#294](https://github.com/bohmian-ai/wyrd/pull/294) | `d47ab93b5b` |
| Intervening: move `lints-test.yml` and `nightly.yml` shards off RunsOn onto `ubuntu-24.04` | [#299](https://github.com/bohmian-ai/wyrd/pull/299) | `1ef48b4047` |
| TASK-002 Downstream consumer closure, CLI dev-edge isolation, explicit test/fixture routes, declaration checks | [#302](https://github.com/bohmian-ai/wyrd/pull/302) | `29ff968a1b` |
| TASK-003 Verified `base..merge` diffing, positive-first neutral exclusion, parameterized invariance | [#303](https://github.com/bohmian-ai/wyrd/pull/303) | `df2ff80ae4` |
| Follow-up: exact NUL-delimited (`-z`) Git paths, control-char/non-UTF-8 fail-closed handling, output sanitization | [#305](https://github.com/bohmian-ai/wyrd/pull/305) | `d6f42cc0fc` |

The repository maintainer authorized and merged each PR, providing
[human approval](../../spec-driven-development.md#merge-approval).

## Acceptance evidence

### Local and independent review

- Every slice passed independent read-only review with Codex `gpt-6.3-astra`
  medium: TASK-001 (Round 8 `PASS`), TASK-002 (Round 4 `PASS`), TASK-003
  (Round 2 `PASS`), integrated `$wyrd-change-review` on `df2ff80ae4` (one P2
  code finding — NUL-delimited Git path handling), and follow-up fix PR #305
  (Round 1 `PASS` on `e58fe4aaf8`).
- `mise run check:ci-selection` passed on the final tree across normal shell,
  simulated PR CI (`GITHUB_EVENT_NAME=pull_request`), zero-ambient-Git-identity
  (`GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null`), and genuine shallow
  single-commit clone (`git clone --depth 1`) environments (~40–55s per run,
  all 7 suites green: `test_select_ci.py` 7/7, `test-detect-changes.sh`
  105/105, `test-family-runner.sh` 14/14, `test-rust-disk.py` PASS,
  `test-verify-required-jobs.sh` 18/18, `test_ci_report.py` 18/18,
  `test_ci_cases.py` 15/15).
- `mise exec -- cargo nextest run --locked -p wyrd-testing --test server_platform -E 'test(/^identity_ui_e2e::launcher_tests::/)'`
  passed locally.

### Live GitHub Actions observations

- **PR #294** ([51846468469](https://github.com/bohmian-ai/wyrd/actions/runs/51846468469)):
  16/17 product jobs passed across attempts 1–3 (`detect changes`,
  `ci (gate:checks)`, SDK platforms, UI, Debian amd64/arm64, Rocky bundle +
  image, gateway, storage, python, bifrost); `ci (gate:rust:families)` flaked
  3,684/3,685 on two different unrelated tests; `ci complete` failed closed.
- **PR #299 push** ([51883334286](https://github.com/bohmian-ai/wyrd/actions/runs/51883334286)):
  16/18 product jobs passed on free `ubuntu-24.04` runners (`families` and
  `journeys` failed on hosted runners); `ci complete` failed closed.
- **PR #302** ([51945193856](https://github.com/bohmian-ai/wyrd/actions/runs/51945193856)):
  15/18 product jobs passed including `detect changes`, `ci (gate:checks)`,
  `ci (gate:typescript)`, `ci (gate:python)`, `ci (gate:storage)`,
  `ci (gate:rust:gateway)`, `ui`, all 4 SDK platform jobs, Debian amd64/arm64
  and Rocky bundle + image; `families`, `journeys` and `bifrost` failed on
  hosted runners and `ci complete` failed closed.

## Deferred at completion (maintainer exception)

The maintainer elected to retire the active Stage 2 packet now and defer live
full-run and qualification proofs to
[Stages 3–4](../../initiatives/test-gate-runtime/roadmap.md#3-commands-and-compilation),
once smaller builds and partitioned Rust shards make standard `ubuntu-24.04`
full runs reliably green:

1. **REQ-002 / REQ-005 — Green live `ci complete` reconciliation:** Observe a
   full-green run (and partial-rerun retained-plan continuity) where
   [verify_required_jobs.py](../../../.github/scripts/verify_required_jobs.py)
   completes the Actions API listing after every role succeeds.
2. **REQ-003 / REQ-004 — Qualifying scoped product PR:** Verify a post-land
   scoped product PR (such as a registry test edit) end-to-end from `detect changes`
   through `ci complete`, confirming expanded scoped SDK and lane matrices.
3. **REQ-005 — Fork-PR lookup proof:** Exercise `GITHUB_TOKEN` (`actions: read`)
   reconciliation on an authorized normal fork PR (`bohmian-ai/wyrd` had 0
   historical fork PRs at retirement).
4. **REQ-005 — Integrated recovery case reconciliation:** Run
   `ci_cases.py compare` and `ci_report.py run` on a green integrated full run
   against `17a1551a57:changes/active/ci-recovery/results/expected-cases.json`
   and recovery run [51780746690](https://github.com/bohmian-ai/wyrd/actions/runs/51780746690),
   accounting for the retired `matrix-plan` dispatch, 57 ordinary Oracle cases,
   ignored journeys and the
   [six open family cases](ci-recovery.md#open-at-completion).
