---
id: TASK-001
kind: implementation
status: review
spec: SPEC-ci-selection
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-004, REQ-005]
depends_on: []
---

# Verify the candidate and enforce the dispatch plan

[Design](../design/notes.md#make-the-required-result-trustworthy-first) · [Spec](../spec.md)

Today the final check accepts every skip and sees only group results.
Bind work to the verified candidate and enforce the existing routes first.
Move SDK expansion with reconciliation so the final check never needs a
second description of the matrix. Keep current path selection until TASK-002.
Do not introduce partitions, new permissions or a second workflow.

## Delivery order and shared proof

The critical path is **001 → 002 → 003 → integrated change acceptance**.
Land the packet with TASK-001 first (enforced plan on `main`), fix downstream
consumer selection and explicit reviewed test-only routing in TASK-002 before
narrowing diff inputs, then activate verified `base..merge` diffing and
positive-ownership-first neutral record exclusion in TASK-003. Perform live
scoped/full workflow comparison and historical recovery case reconciliation in
integrated change acceptance (`$wyrd-change-review`) after all three slices
land. All three tasks edit the selector and detection tests; keep those writes
serial. Reuse each PR's CI results where equivalent.

Stage 3 design can proceed while either PR runs. Plan Stage 3 once its own
spec is approved. Recheck assumptions about selectors and commands against
landed Stage 2 behavior before dependent implementation.

For every slice use medium reviews, worktrees under
`/home/thorrester/Documents/GitHub/wyrd-worktrees/` and green CI before
merge. Run `mise run check:ci-selection` for local selector, workflow,
family, aggregation and reporter checks. Apply [verification scope](../../../../TESTING.md#which-lane-do-i-run)
to changed owners. Keep [What CI selects](../../../../TESTING.md#what-ci-selects)
accurate as behavior lands. No Stage 1 waiver applies.

For each changed route **before merge**, derive expected obligations from the
approved spec, locked Cargo targets and edges, module and fixture consumers,
mise commands and reviewed case inventory independently of selector output.
Compare with actual dispatch, command arguments, features, collected and run
cases by surface, package, target, test and environment. Use [case reports](../../../../TESTING.md#what-ci-selects)
and job logs. Missing cases block rollout even for nonempty green lanes.
CI script edits themselves select full coverage. Exercise scoped inputs
through the real selector and run the resulting owner commands with their
selected filters and services. Reuse equivalent evidence, including real
platform jobs, only where command, candidate inputs and environment match.
For every affected lane, reuse negative checks or close gaps at its owner
so empty required selections, wrong targets and missing services or fixtures
fail explicitly. Keep the independent case comparison in review. Restore the last complete route on lost proof.

## Acceptance

1. **REQ-005, REQ-002.** Before relying on the lookup, inspect real fork PR,
   skipped group and partial rerun evidence from the existing final job's
   [read-only listing](../../../../.github/scripts/ci_report.py). Match expanded
   names, attempts and carried jobs to Actions. Recovery runs 51823364912 and
   51716181998 are leads for skips and retries. Confirm the actual rerun type.
   If live proof is missing, obtain it through authorized normal workflows
   before enforcement. Local fixtures alone cannot establish access.
   - *Evidence (`3cc1b11a9c` + working tree):* Inspected live Actions records for
     skipped-group run `51823364912` (`pull_request`, attempt 1, `total_count=12`:
     `detect changes` success, `matrix plan` success, unexpanded `${{ ... }}`
     product jobs skipped, `ci complete` success with `GITHUB_TOKEN` timing report)
     and partial-rerun run `51716181998` (`pull_request`, "Re-run failed jobs",
     attempts 1 & 2, `total_count=40`: attempt 2 re-ran `ci (gate:rust:bifrost)`
     and `ci complete` fresh while 18 untouched jobs—including `detect changes`,
     17 passing jobs, and skipped `docs`—reappeared under `run_attempt: 2` with
     new `id`s and original `started_at`/`completed_at`; `run.head_sha` and
     `job.head_sha` hold PR `head.sha`, while checkout `HEAD`/`GITHUB_SHA` holds
     the merge commit). **Open pre-enforcement/pre-merge gate:** `bohmian-ai/wyrd`
     has 0 fork PRs across 169 historical PRs, so live fork-PR `GITHUB_TOKEN`
     (`actions: read`) lookup proof must be captured via an authorized normal
     fork PR workflow before relying on lookup enforcement.
2. **REQ-001.** Extend [detection tests](../../../../.github/scripts/tests/test-detect-changes.sh)
   beyond prepared file lists. In a real Git history verify event merge SHA,
   ordered base and reviewed head against checkout HEAD. A missing commit,
   wrong checkout or wrong parent count, order or value stops detection with
   a diagnostic. Check summary SHAs, candidate metadata and job checkouts.
   Preserve the offline lock check and existing push and nightly entry points.
   - *Evidence (`f0bc307c28` + working tree):* Verified via `mise run check:ci-selection`
     (both normal shell and with `GITHUB_EVENT_NAME=pull_request`, `GITHUB_SHA`,
     `GITHUB_RUN_ID`, `GITHUB_RUN_ATTEMPT` exported: `test-detect-changes.sh`:
     102 passed, 0 failed). Real Git sandbox tests in Scenario 5 verify valid PR
     2-parent merge `[base, head]`, candidate outputs (`change_base`, `change_head`,
     `tested_sha`, `event_name`), `$GITHUB_STEP_SUMMARY` SHAs/paths/reasons/planned
     jobs, `verify-checkout.sh` (including `GIT_TEST_ASSUME_DIFFERENT_OWNER=1`
     dubious-ownership safe-directory handling), non-zero push `before..head`,
     zero-base `ls-tree` isolated from ambient `GITHUB_EVENT_NAME=pull_request`,
     nightly `--gate`, offline `setup-mise` + `mise lock --check`, and rejection
     with diagnostics for missing base/head/merge commits, wrong checkout `HEAD`,
     1-parent non-merge, 3-parent octopus merge, swapped parent order `[head, base]`,
     and wrong parent value. Parsed YAML workflow checks confirm every job checkout
     uses the default verified candidate (no `ref:` override) and checks
     `WYRD_TESTED_SHA` / `WYRD_VERIFY_CHECKOUT`.
3. **REQ-002, REQ-004.** Drive [selection](../../../../.github/scripts/select-ci.py)
   for scoped SDKs individually and together, full and empty routes on PR
   and push. Compare [workflow](../../../../.github/workflows/lints-test.yml)
   expansion with the four-row spec inventory, including PR-only Ubuntu 3.14
   and full Linux shard coverage. Inspect all three SDK consumers and final
   dependencies for direct detection outputs and no `matrix-plan` references.
   Check Linux groups, docs standalone versus shard, UI, both Debian workers
   and Rocky bundle → image against effective selections. Keep nightly
   `--gate` equivalent to full PR Linux groups plus its separate Postgres work.
   - *Evidence (`f0bc307c28` + working tree):* Verified via `mise run check:ci-selection`
     (`test-detect-changes.sh` Scenario 4 + YAML checks + `test_verify_required_jobs.py`
     real selector round-trips). `matrix-plan` and all references are removed from
     `.github/workflows/lints-test.yml`; `rust-client`, `typescript`, `python`,
     and `image` consume direct `needs.changes.outputs.*_matrix` from `select-ci.py`,
     which builds the canonical `ci_plan.py` model with owner-derived targets,
     features, and filters from `mise.toml` and `scripts/run-family-tests.sh` /
     `scripts/run-bifrost-tests.sh`. Tested scoped Rust client, TypeScript, Python,
     Bifrost/Vala, Wyrd storage/server, all three SDKs together, full gate, empty
     route, standalone `docs` vs full `gate:checks`, `ui`, both Debian workers,
     and Rocky bundle → `image-rocky` on both `pull_request` and `push`, matching
     the four-row REQ-004 inventory and valid `ci_plan` schema/digest. Nightly
     `--gate` matches full PR Linux shards plus `isolated Postgres checks`.
4. **REQ-002.** Extend [required job checks](../../../../.github/scripts/tests/test-verify-required-jobs.sh)
   and the workflow assertions that currently accept undifferentiated skips.
   Successful detection with an explicit accounted empty plan passes.
   Failed detection, absent or malformed plans and missing, failed, skipped,
   cancelled or unfinished required results fail with the offending identity
   or cause. Exercise a failed bundle with skipped image and the unselected
   pair. Verify `ci complete` still evaluates after dependency failure and a
   superseded run cannot pass or hold up its replacement.
   - *Evidence (`f0bc307c28` + working tree):* Verified via `mise run check:ci-selection`
     (`test-verify-required-jobs.sh` → `test_verify_required_jobs.py`: 18 passed
     plus CLI usage check; `test-detect-changes.sh` YAML checks). Passing
     accounted empty plan and real nonempty plans from `select-ci.py` succeed
     through `verify-required-jobs.sh`; failed detection, missing/malformed/tampered/
     unaccounted/contradictory empty plans, missing/invalid `run_attempt`,
     missing/failed/skipped/cancelled/unfinished required roles and children,
     failed Rocky bundle with skipped image, and cancelled runs all fail naming
     the offending identity or cause; unselected Rocky pair passes. Checkout
     verification delegates directly to `.github/scripts/verify-checkout.sh`.
     Parsed YAML confirms `ci-complete` retains `if: ${{ !cancelled() }}` and PR
     `cancel-in-progress: ${{ github.event_name == 'pull_request' }}`.
5. **REQ-002.** Use paginated job records including a required child on a
   later page. Despite green group status, missing, duplicate or ambiguous
   children and a missing or unsuccessful future partition block success.
   Distinguish incomplete or unavailable listings from optional timing
   failures. Verify only the final job has Actions read access.
   - *Evidence (`f0bc307c28` + working tree):* Verified via `mise run check:ci-selection`
     (`test_verify_required_jobs.py`: 18 passed + `test_ci_report.py`: 18 passed +
     `test-detect-changes.sh` parsed YAML check). Exercised 2-page `gh api
     --paginate --slurp` responses via `ci_report.fetch_run_and_jobs` with a
     required child on page 2; truncated pages, duplicate-id-truncated pages,
     and API failures fail explicitly as Actions lookup infrastructure failures
     while `Report run timing` stays separate and best-effort. Green matrix
     status fails closed on missing children (including across real selector
     plans), duplicate same-attempt records, and missing/failed future `partition`
     identities. Parsed YAML confirms `actions: read` is granted only to `ci-complete`.
6. **REQ-002, REQ-005.** Exercise a partial retry through the actual verifier.
   Accept the latest successful repair plus proven untouched successes once.
   A newer failure beats an older pass. Cross-run, changed SHA, same-name
   changed filters or missing attempt and plan evidence cannot carry success.
   Require a complete rerun when continuity is unknown. Preserve
   [timing](../../../../.github/scripts/tests/test_ci_report.py) and
   [case](../../../../.github/scripts/tests/test_ci_cases.py) accounting.
   On real CI compare required identities and final verdict to jobs and
   candidate evidence before permitting narrower routes.
   - *Evidence (`f0bc307c28` + working tree):* Verified via `mise run check:ci-selection`
     (`test_verify_required_jobs.py` 18/18 passed, `test_ci_report.py` 18/18 passed,
     `test_ci_cases.py` 15/15 passed). Both `ci_report.executions()` and
     `verify_required_jobs.py` share `ci_report.resolve_execution_origins()`.
     Partial-rerun tests modeled on real run `51716181998` and real selector
     plans verify carried successes count once with retained `ci-plan-attempt-1`
     evidence, latest repair succeeds, complete reruns after untimed failed/cancelled
     attempt-1 detection succeed, and newer failures, foreign `run_id`, missing/null/
     non-positive `run_attempt`, jobs or `detect changes` absent from `current_attempt`,
     changed `head_sha`/`tested_sha`, changed effective selection (packages/targets/
     features/filters) under the same job name, missing attempt-1 records, missing
     timestamps, and missing retained plans are rejected requiring a complete
     rerun. **Open pre-merge gate:** live PR CI run comparing real required
     identities and final `ci complete` verdict to Actions jobs and candidate
     evidence on the TASK-001 PR before permitting TASK-002's narrower routes.
