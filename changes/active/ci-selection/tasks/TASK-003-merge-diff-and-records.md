---
id: TASK-003
kind: implementation
status: review
spec: SPEC-ci-selection
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-003, REQ-005]
depends_on: [TASK-002]
---

# Activate merge-diff selection and positive-first neutral records

[Design](../design/notes.md#select-the-tree-that-runs) · [Spec](../spec.md)

Activate verified PR `base..merge` diffing in
[detect-changes.sh](../../../../.github/scripts/detect-changes.sh) and
positive-ownership-first neutral record/prose exclusion in
[select-ci.py](../../../../.github/scripts/select-ci.py) once
[TASK-002](TASK-002-consumer-selection.md) has landed and verified all
downstream consumer routes on `main`.

This slice makes two narrow behavioral changes on top of TASK-002:
1. Switch PR diffing from `"$resolved_base" "$resolved_head"` to
   `"$resolved_base" "$checkout_head"` (`--no-renames`), excluding unrelated
   trunk edits while preserving merge-only edits and both paths of renames.
2. Apply positive ownership before neutral exclusion so delivery records and
   unconsumed prose add no product jobs and never perturb product routes,
   without letting directory prefixes exempt unknown files or drop positively
   owned inputs.

Preserve TASK-001's ordered-parent verification, summary SHAs/reasons/plan,
push `before..head`, zero-base inventory, same-PR cancellation, independent PR
concurrency and nightly `--gate`. Confirm TASK-002 has landed on `main` and
satisfy TASK-001's open live verification gates in [review.md](../review.md)
(or record an explicit maintainer decision) before activating narrower PR
selection.

## Explicit non-goals and guardrails

- Same structural guardrails as [TASK-002](TASK-002-consumer-selection.md#explicit-non-goals-and-guardrails):
  no Rust source parsing, no nextest/Cargo/mise re-implementation, no
  repository-wide source scans during detection or self-tests, no new plan
  model or workflow permissions.
- Live integrated workflow acceptance (`REQ-001`–`REQ-005` scoped + full run
  comparison from detection through `ci complete`, qualifying scoped product PR
  proof and `ci_cases.py compare` / `ci_report.py run` reconciliation against
  [recovery evidence](../../../completed/2026/ci-recovery.md#case-reconciliation)
  at `17a1551a57` and run `51780746690` covering the retired dispatch, all 57
  ordinary Oracle cases with test support, ignored journeys and the
  [six unresolved family tests](../../../completed/2026/ci-recovery.md#open-at-completion))
  belongs to integrated change acceptance (`$wyrd-change-review`) once all
  three slices have landed on `main`, not inside selector self-tests.

## Acceptance

1. **REQ-003, REQ-005 — Positive ownership before neutral exclusion (`#290` and `#291`).**
   Apply positive ownership before excluding neutral inputs. Preserve docs-site,
   generated, shipped inputs, `architecture/bifrost-design.md` and all five
   owned Bifrost advice references (pinned independently in tests rather than
   iterated from production constants), including when combined with docs or
   other product inputs (e.g. `architecture/bifrost-design.md` + `docs/src/index.mdx`
   retains `verify:bifrost` alongside `docs`). Exclude delivery records under
   `changes/` limited explicitly to `.md`, `.csv`, `.json`, `.jsonl`, `.txt`,
   `.yaml` and `.yml` (never arbitrary scripts like `changes/unknown.sh`),
   ordinary root prose, ordinary architecture notes, skill `SKILL.md`
   instructions, unowned reference prose and skill `agents/openai.yaml`
   metadata without a consumer.
   Verify the actual first-parent file sets of `#290` (`78cce543a` →
   `verify:bifrost`, no full gate) and `#291` (`17a1551a5` → explicit
   `accounted_empty=true` product plan) using pinned path fixtures
   cross-checked against Git when those commits exist locally, so shallow
   single-commit nightly checkouts stay green. Keep all changed paths visible
   in `$GITHUB_STEP_SUMMARY`.
   - *Evidence (`29ff968a1b` + working tree):* Replaced `UNVERIFIED` in
     `.github/scripts/select-ci.py` with positive-ownership-first classification
     (`_has_positive_non_package_owner()` + workspace/explicit rules checked
     first) followed by explicit `NEUTRAL` (`changes/.+\.(md|csv|json|jsonl|txt|ya?ml)$`,
     `[^/]+\.md$`, `architecture/.+\.md$`, `\.agents/skills/[^/]+/SKILL\.md$`,
     `\.agents/skills/[^/]+/references/.+\.md$`,
     `\.agents/skills/[^/]+/agents/openai\.yaml$`), anchored exact file patterns
     in `BIFROST_ONLY`, and validated `BIFROST_DOC_INPUTS` in
     `validate_declarations()`. Verified in
     `test_select_ci.py::test_positive_ownership_before_neutral_exclusion_and_historical_prs`:
     all 5 independently pinned Bifrost advice references plus
     `architecture/bifrost-design.md` select `verify:bifrost` alone and with
     neutral records (`bifrost_only=true`, `ci (bifrost)`), retain both
     `ci (verify:bifrost)` and `docs` alongside `docs/src/index.mdx`, fail closed
     when mixed with unrelated Rust, and fail validation + routing on mutation
     removal from `BIFROST_ONLY`; pinned `#290` (`78cce543a`, 8 files →
     `ci (bifrost)`) and `#291` (`17a1551a5`, 4 files → `accounted_empty=true`,
     0 jobs) cross-check against `git diff --no-renames --name-only <sha>^1 <sha>`
     when history exists locally and pass in a genuine shallow single-commit
     clone; CLI summary check confirms all changed paths (including neutral
     paths) appear in `$GITHUB_STEP_SUMMARY`.
2. **REQ-003, REQ-005 — Parameterized neutral-record invariance.**
   Run one parameterized invariance test over every named REQ-003 route and
   declared shared fixture from [TASK-002](TASK-002-consumer-selection.md)
   (`wyrd-server-outbox/src/lib.rs`, `scribe/write_read.rs`, `pg_analytics.rs`,
   `identity_ui_e2e.rs`, `storage_e2e.rs`, `startup_image_journey.rs`, moved
   `server_transport` smoke modules, `tests/fixtures/identity/keycloak-realm.json`,
   `docs/src/content/docs/operate/connect-github.mdx` and
   `pre_tenant_mount_operations.txt`) alone versus combined with neutral
   review, task and completion record additions, deletions and renames. Assert
   identical effective obligations (planned jobs, lanes, packages, targets,
   features, filters and environments) independently of SHA and report text.
   Confirm unknown files under `.agents/skills/`, `skills/`, `architecture/`
   or `changes/` fail closed to the full gate with all SDKs and images.
   - *Evidence (`29ff968a1b` + working tree):* Verified in
     `test_select_ci.py::test_parameterized_neutral_record_invariance_and_unknown_directory_fail_closed`:
     all 15 parameterized route entries (covering every named REQ-003 route, all
     6 moved `server_transport` smoke files, and all 3 declared shared fixtures)
     produce byte-identical effective obligations (`jobs` full `effective_spec()`,
     `full_gate`, `bifrost_only`, `accounted_empty`, `changed_packages`,
     `rust_packages`, `lanes`, `targets`, `features`, `filters`, and workflow
     `matrices`) across distinct candidate SHAs when perturbed with 20 neutral
     additions, non-existent deleted paths, rename pairs, prose, skill
     instructions, unowned references, and agent metadata; all 12 unknown files
     under `changes/`, `architecture/`, `.agents/skills/`, and `skills/`
     (including `changes/unknown.sh`, `architecture/unknown.sh`,
     `architecture/bifrost-design.md.sh`, `.agents/skills/wyrd-advise/unknown.sh`,
     `.agents/skills/wyrd-advise/references/unknown.py`, and `skills/unknown.md`)
     fail closed to the full 17-job PR gate with all SDKs and images.
3. **REQ-001, REQ-002, REQ-003, REQ-005 — Verified `base..merge` PR diff activation.**
   Switch [detect-changes.sh](../../../../.github/scripts/detect-changes.sh)
   from `"$resolved_base" "$resolved_head"` to `"$resolved_base" "$checkout_head"`
   (`--no-renames`). Extend TASK-001's real Git history sandbox test in
   [test-detect-changes.sh](../../../../.github/scripts/tests/test-detect-changes.sh)
   with an `identity_ui_e2e.rs` edit and a delivery record on a branch
   predating a trunk-only global change (`Cargo.lock`). Compare reported paths,
   reasons and dispatched plan to the actual merge delta: exclude the
   trunk-only global change while retaining both board suites and all Debian
   and Rocky container jobs. Verify merge-only edits are retained, both old and
   new paths on moves into or out of `changes/` are retained, a later
   evidence-only push still checks the cumulative product diff, and push
   `before..head`, zero-base inventory, independent PR concurrency, nightly
   `--gate` and shallow single-commit checkouts remain intact.
   - *Evidence (`29ff968a1b` + working tree):* Switched `.github/scripts/detect-changes.sh`
     PR diff to `git diff --no-renames --name-only "$resolved_base" "$checkout_head"`.
     Extended Scenario 5 in `.github/scripts/tests/test-detect-changes.sh`
     (105/105 passed) with real Git history proving: (1) `identity_ui_e2e.rs` +
     `changes/active/example/review.md` merged onto trunk with an unrelated
     `Cargo.lock` edit excludes `Cargo.lock` (`full_gate=false`) while retaining
     `ci (checks)`, `ci (rust:families)`, `ci (rust:journeys)` (both
     `test:board:ui` and `test:identity:ui` with `WYRD_UI_BOARD_SUITE=providers`),
     Debian amd64/arm64, and Rocky bundle + image; (2) a merge-only edit to
     `docs/src/index.mdx` is retained without pulling in trunk-only `Cargo.lock`;
     (3) pure `git mv` into `changes/` and out of `changes/` report both old and
     new paths (`--no-renames`) and retain `docs` obligations; (4) a later
     evidence-only push (`changes/active/example/evidence.md`) merged onto newer
     trunk preserves the exact cumulative `identity_ui_e2e.rs` plan; and
     (5) push `before..head`, zero-base inventory, PR concurrency, nightly
     `--gate`, `verify-checkout.sh` ownership checks, and all 8 ordered-parent
     candidate mismatch rejections remain intact.
4. **REQ-005 — Verification and documentation handoff.**
   Pass `mise run check:ci-selection` in normal, simulated PR CI and shallow
   single-commit checkout environments. Update
   [What CI selects](../../../../TESTING.md#what-ci-selects) for `base..merge`
   and positive-first neutral exclusion. Record PR CI results cleanly for
   handoff to integrated change acceptance (`$wyrd-change-review`).
   - *Evidence (`29ff968a1b` + working tree):* Updated `TESTING.md`
     `#what-ci-selects` for verified `base..merge` PR diffing and
     positive-ownership-first neutral exclusion. Verified on final tree:
     - `mise exec -- git diff --check`: exit 0
     - `mise run check:ci-selection` (normal shell): exit 0, 56.6s
       (`test_select_ci.py` 6/6, `test-detect-changes.sh` 105/105,
       `test-family-runner.sh` 14/14, `test-rust-disk.py` PASS,
       `test-verify-required-jobs.sh` 18/18, `test_ci_report.py` 18/18,
       `test_ci_cases.py` 15/15)
     - `GITHUB_EVENT_NAME=pull_request GITHUB_SHA="$(git rev-parse HEAD)" GITHUB_RUN_ID=99999 GITHUB_RUN_ATTEMPT=1 mise run check:ci-selection`: exit 0, 46.0s
     - Genuine shallow single-commit checkout (`git clone --depth 1 --no-local`,
       verified `git rev-list --count HEAD == 1` and absent `78cce543a^1` /
       `17a1551a5^1`): `mise run check:ci-selection` exit 0, 51.4s
     - **Open pre-merge / live CI gate:** Live PR CI execution on the published
       PR and integrated change acceptance (`$wyrd-change-review` including
       scoped/full workflow comparison and recovery `ci_cases.py` reconciliation).
