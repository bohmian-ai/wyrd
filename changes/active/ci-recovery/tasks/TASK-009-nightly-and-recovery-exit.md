---
id: TASK-009
kind: implementation
status: review
spec: SPEC-ci-recovery
spec_revision: 2
requirements: [REQ-002, REQ-003, REQ-004, REQ-005]
depends_on: [TASK-002, TASK-003, TASK-004, TASK-006, TASK-007, TASK-008, TASK-010]
---

# Recommission nightly and demonstrate recovery on main

Use the merged timing and [case reporting](TASK-010-case-evidence.md)
from TASK-002 and TASK-010, the Oracle and SQL repairs from TASK-003 and
TASK-004, workflow evidence from TASK-006 and TASK-007, and the confirmed
retirement from TASK-008.

This final slice records [integrated recovery](../design/notes.md#recommission-nightly-and-close-recovery)
in the existing [roadmap](../../../initiatives/test-gate-runtime/roadmap.md#1-recovery).
The operational action requires separate authorization. Estimate under
100 handwritten lines. Keep later throughput targets and branch settings
out of this decision.

## Acceptance

1. **Confirm normal PR CI (REQ-002, REQ-003, REQ-005).** Match passing PR evidence
   to the landed repairs and tested revisions. Use the full run selected
   by recovery edits for successful full dispatch, SDK platforms and
   image journeys. Before activation, compare collected and executed PR
   cases with TASK-010's expected identities in each environment, including
   the standalone UI suite. Missing, skipped or substituted required cases
   block activation. A scoped pass cannot substitute. Reuse equivalent
   evidence and recheck only invalidated inputs. Never rely on the
   temporary exception to count a red result as passing.
2. **Activate only when authorized (REQ-005).** After normal PR success,
   check [nightly](../../../../.github/workflows/nightly.yml) state.
   Obtain explicit maintainer authorization before re-enabling it.
   Observe a scheduled or authorized manual run on identified `main`.
   Verify every full gate shard and the separate Postgres contract,
   concurrency and inventory checks actually pass. No authority means
   activation waits. Failure, cancellation or incomplete work leaves
   recovery open.
3. **Reconcile outcomes (REQ-003, REQ-004, REQ-005).** Reuse the PR
   comparison from step 1. Compare nightly collection and execution with
   TASK-010's expectations for the nightly lanes. Check both comparisons
   by surface, package, target, case and environment against required
   journeys and lane ownership. Account for reviewed changes, Oracle and
   prerequisite evidence. Unresolved identities, required skips or omissions
   invalidate acceptance even under a green summary.
   Match each case report to its timing record by run, tested SHA, job
   and attempt. Check final elapsed time and runner minutes against
   completed job timestamps, including cleanup and every attempt. Keep
   scoped results separate. A complete run over an hour can prove recovery.
   Link passing runs, tested SHAs, coverage comparison and cost evidence
   in the roadmap. Confirm the integrated result on `main` and end the
   recovery exception. Leave packet retirement to final change review.

## Execution record

Working tree on `main` `420ed7806`. Documentation only. Normal PR CI passed with
every baseline case accounted for. Nightly is active and eight of its nine jobs
passed. The ninth, `nightly gate:rust:families`, has **not passed**. The maintainer
waived it, and recovery closes under that waiver. The same shard has also not
passed in any `main` run, which needs maintainer attention at merge (see
[Results on `main`](#results-on-main)).

### 1. Normal PR CI: passed

| | [Run 51780746690](https://github.com/bohmian-ai/wyrd/actions/runs/51780746690), PR #276 | [Run 51716181998](https://github.com/bohmian-ai/wyrd/actions/runs/51716181998), PR #260 |
|---|---|---|
| Head | `2f2fa560bd` | `e53184e12d` |
| Tested merge | `4eca6d8011` | `28703aa97e` |
| Merged to `main` as | `b78fdb0316`, same tree `941549d7bb` | `f671ec7e72`, same tree `d07d3f16b0` |
| Attempts | 1 | 2; the second reran `gate:rust:bifrost` after attempt 1 failed |
| Jobs | 19 of 19 passed, `docs` skipped | 19 of 19 passed, `docs` skipped |

`docs` is skipped by design in a full gate because `gate:checks` runs `docs:check`.
The 19 jobs include all seven gate jobs, macOS Rust, Python and TypeScript, Python
3.14, `ui`, the Rocky bundle and the three image journeys. No red result was
counted as a pass.

Both runs contain every repair: PRs #253 (TASK-001), #254 (TASK-002), #255
(TASK-004), #256 (TASK-003), #257 (TASK-010), #258 (TASK-007), #259 (TASK-006) and
#260 (gate failures). Run 51780746690 adds #276 (TASK-008).

`ci_cases.py compare` against the unchanged [baseline](../results/expected-cases.json)
at `2ac4f085e`, run 51780746690:

| Environment | Expected | Passed | Skipped | Not collected | Additional passed |
|---|---|---|---|---|---|
| Linux-X64 | 9,543 | 9,508 | 0 | 35 | 22 |
| Linux-X64-py3.13 | 1,236 | 1,225 | 1 | 10 | 4 |
| Linux-X64-py3.14 | 729 | 729 | 0 | 0 | 0 |
| macOS-ARM64 | 484 | 484 | 0 | 0 | 0 |
| macOS-ARM64-py3.13 | 733 | 733 | 0 | 0 | 0 |
| ui | 43 | 43 | 0 | 0 | 1 |
| three image environments | 9 | 9 | 0 | 0 | 0 |
| **Total** | **12,777** | **12,731** | **1** | **45** | **27** |

None failed or was unreached, and every required lane exited 0. In all, 12,758
cases passed. Run 51716181998 has the same identities and outcomes. The tool still
prints `INCOMPLETE` because the baseline is kept as recorded. The next section
accounts for each difference.

### 2. Case reconciliation: complete

**45 not collected.**

| Cases | Reason |
|---|---|
| 4 Rust | Renamed by TASK-004 (`4052bd52c0`). Each new name passed; see the renames below. |
| 1 Rust | `wyrd-storage` `handle_crud::gcs_create_only` needs real GCS. TASK-006 (`e5cb615e0e`) stopped the family run from selecting it. It passed on `main` `420ed78068` in job `160127995700` of `storage-integration-cloud` run 51795977310. |
| 23 Rust, 10 Python | Tests for unimplemented citation and policy behavior, first added in `5df7fb1c05`. |
| 7 Rust | Tests for unimplemented console behavior, first added in `8b9714377d`. |

PR #260 (`f671ec7e72`) removed the last 40 with maintainer approval. Each name exists
at the baseline and is absent both before the commit that added it and on `main` now:

- `5df7fb1c05`, `vala-verify` (9): `blocks_agent::precision_{abstention_respects_the_stored_format,
  direct_citations_repair_and_settle, guidance_is_invocation_local,
  pull_request_waits_for_settlement, reference_scope_survives_repair_and_exhaustion,
  review_keeps_operational_failures}` and `blocks::engine::tests::{abstention_never_masks_operational_failures,
  authored_abstention_is_applicable_and_server_owned,
  pull_request_passages_are_checked_against_the_settled_extraction}`
- `5df7fb1c05`, `wyrd-server-verification` (5): `hosted::tools::pg_tests::workspace_free_open_{reserves_before_retaining_passage_bytes,
  rolls_back_a_partly_admitted_reply}` and `hosted::workspace::pg_tests::{cancelled_passage_read_stays_charged_until_last_reader,
  passage_read_charges_displayed_utf8_once, workspace_reserves_displayed_bytes_before_copying_or_issuing}`
- `5df7fb1c05`, `wyrd-spec` (3): `card::verifier::tests::{agent_precision_needs_required_citations,
  agent_precision_refuses_unknown_levels_at_the_check, policy_binds_a_whole_typed_slot}`
- `5df7fb1c05`, `wyrd-testing` (6): `pg_card_declaration_route::{guarded_policy_can_be_registered,
  policy_registration_checks_the_declared_schema_before_writing}` and
  `pg_citation_index::{automatic_highlights_reuse_explicit_validation_work,
  passage_selection_is_confined_to_its_displayed_csv_window,
  repeated_passage_selections_respect_remaining_attempt_memory,
  workspace_free_passage_owns_the_opened_text_until_settlement}`
- `5df7fb1c05`, Python `test_verifier_building_blocks.py` (10): `test_combined_policy_preserves_each_decision`,
  `test_each_requirement_applies_its_own_minimum_precision`,
  `test_passage_open_requires_exact_displayed_text_without_a_workspace`,
  `test_transaction_policy_binds_the_submitted_slot`, and the `[False]` and `[True]` variants of
  `test_passage_correction_uses_only_current_references`,
  `test_passage_errors_cannot_author_an_abstention` and
  `test_passage_judge_returns_displayed_text_and_distinguishes_abstention`
- `8b9714377d` (7): `wyrd-server-gateway` `pg_invocation_tests::console_capture_pressure_preserves_dispatch_and_spend`;
  `wyrd-spec` `card::verifier::tests::console_binding_activation` and
  `foundation_contracts_tests::console_card_inventory`; `wyrd-testing`
  `usage::{console_capacity_is_not_history, console_storage_lifetime}`,
  `pg_principal_roles::console_delivery_permissions` and
  `pg_card_declaration_route::console_retired_declarations`

**27 additional, all passed.**

- **TASK-004 renames (4).** `vala_pool_acquire_owner_reconciles_all_terminals` (`vala-sql`) and
  `wyrd_pool_acquire_owner_reconciles_all_terminals` (`wyrd-sql`) moved from
  `postgres::telemetry_tests` to `postgres::pg_tests`.
  `resolve_tenant_slug_without_operator_pool_fails_closed` moved to `postgres::tests`, and
  `idle_dead_connection_is_replaced_before_acquire` from `pool::tests` to `pool::pg_tests`.
- **TASK-006 (5).** Four guards fail when a nested journey runs nothing: two variants each of
  `test_python_caller_must_run` and `test_typescript_caller_must_run`. `pg_sweeper::sweeps` is a stub
  in the temporary crate that `scripts/test-family-runner.sh` builds. It is named `wyrd-storage`, but
  the case proves runner selection only, not storage behavior.
- **Missing from the baseline (1).** `wyrd-spec` `inline_source_rejected_when_test_utils_off`
  already ran at `2ac4f085e` through `check:deps`. The baseline lists only its `test-utils` counterpart.
- **PR #260 (17).** New or restored coverage in `bifrost-forge` (2), `bifrost-ingest` (1),
  `bifrost-storage` (1), `vala-verify` (5), `wyrd-server-gateway` (1), `wyrd-sql` (3),
  `wyrd-testing` (3) and `ui` (1). `capturing_call_waits_for_a_capture_slot_and_refuses_at_its_deadline`
  existed before `8b9714377d` and was restored. The other 16 are new names.

**1 skipped.** `test_standalone_examples_use_saved_local_setup` needs the separate
repositories `wyrd-example-py`, `-ts` and `-rs` beside the checkout or under
`WYRD_EXAMPLES_DIR`. No CI job checks them out, so this journey stays **unproven in
CI**. It is not one of the in-repository fixtures that REQ-003 requires to fail.

Five more cases skip in `gate:python` or `gate:typescript` and pass in
`gate:rust:journeys`, which runs them inside the installed-CLI journeys.

**All 7 `unverified` baseline entries now have named results** in run 51780746690:

- Python names under 3.13, 3.14 and macOS, and the 140 macOS TypeScript names, passed
  by identity. The only exceptions are the ten removals and one skip above.
- All 34 `board.integration.test.ts` browser cases passed (job `160079595191`).
- `cli_bootstrap_saved_config_connects`, `cli_bootstrap_saved_config`, `cli_gateway_setup`
  and `cli_gateway_revoked` passed in the same job.

**Oracle and SQL.** The 57 ordinary Oracle cases that ran in `test:vala` equal
[TASK-003's list](TASK-003-oracle-coverage.md#oracle-case-identities) by name, and all
passed. The 31 ignored cases passed in `gate:rust:bifrost`. No Oracle case ran in both.
TASK-004 proved that SQL cases fail without a database. Its four renamed cases passed here.

### 3. Nightly: 8 of 9 jobs passed, 1 waived

[`nightly.yml`](../../../../.github/workflows/nightly.yml) (workflow `365271598`) was
`disabled_manually`. After run 51780746690 passed, the maintainer authorized
re-enabling it and a manual run. It is now `active`.
[Run 51793275345](https://github.com/bohmian-ai/wyrd/actions/runs/51793275345),
`workflow_dispatch`, tested `main` `b78fdb0316`. State at 2026-12-25 17:25 UTC:

| Job | Attempt | Job id | Time | Result |
|---|---|---|---|---|
| gate shards | 1 | `160119356990` | 0m15s | success |
| isolated Postgres checks | 1 | `160119356888` | 4m30s | success |
| `gate:storage` | 1 | `160119885143` | 21m49s | success |
| `gate:checks` | 1 | `160119885202` | 41m51s | success |
| `gate:rust:bifrost` | 1 | `160119885172` | 84m38s | success |
| `gate:python` | 1 | `160119885190` | 83m00s | success |
| `gate:typescript+gate:rust:journeys` | 1 | `160119885209` | 129m31s | success |
| `gate:rust:gateway` | 1 | `160119885110` | 67m03s | failure: runner lost communication |
| | 2 | `160171009988` | 22m29s | success |
| `gate:rust:families` | 1 | `160119885128` | 56m18s | **failure**: 1 of 3,685 `test:wyrd` cases |
| | 2 | `160171009684` | 65m02s | **failure**: runner lost communication |
| | 3 | `160196855996` | unknown | **in progress**, no result |

The isolated job runs the Postgres contract, concurrency and inventory lanes in
order and stops at the first failure, so its success covers all three.

In the Linux gate lanes that nightly shares with PR run 51780746690, all 2,741 cases
outside the family shard also ran here, with the same outcome and no other names. The
PR's other 1,999 cases belong to the macOS, Python 3.14, standalone `ui` and image
jobs, which nightly does not run. The 2,741 include the 34
browser cases, the nested installed-CLI cases and the 31 ignored Oracle cases.
The family shard ran 3,683 of its 8,019 own cases. The other 4,336 have **no nightly
result**, including the 57 ordinary Oracle cases, because attempt 1 stopped after
`test:wyrd`.

**Maintainer waiver.** REQ-005 says a failed or incomplete nightly leaves recovery
open. The maintainer explicitly waived waiting for `nightly gate:rust:families` on
this run. In its place they accepted job `160079595317` of PR run 51780746690, which
passed the same shard on the same tree in 74m29s: `test:wyrd` 3,685 plus
`console_configured_origin`, `test:skald` 435, `test:vala` 2,979 and `test:shared` 930.
The stated reason is that four Rust families on one 4-vCPU `ubuntu-24.04` runner
cause repeated runner starvation and disconnects, which
[Stage 4](../../../initiatives/test-gate-runtime/roadmap.md#4-execution) (REQ-18)
owns. The waiver covers this run only and does not make the job a pass.

### Results on `main`

The tree is verified, but `gate:rust:families` has not passed in any `main` run:

| Run | Revision | Family shard |
|---|---|---|
| [51779539471](https://github.com/bohmian-ai/wyrd/actions/runs/51779539471), push | `f671ec7e72` | **failure**, job `160075742122`: 4 of 2,979 `test:vala` cases |
| [51793213857](https://github.com/bohmian-ai/wyrd/actions/runs/51793213857), push | `b78fdb0316` | **failure**, job `160119367774`: 1 of 3,685 `test:wyrd` cases |
| 51793275345, nightly | `b78fdb0316` | **failure**, as above |

Every other job that ran in both push runs passed, except the `ci complete` aggregators
(`160123642348` and `160167467321`). Both failed at `Verify required jobs` because the
family shard had failed. The later push run 51795977367 on
`420ed78068` was green but scoped to a documentation change, so it proves nothing here.

Three completed attempts failed on six different tests, and none failed twice. All
six passed on identical trees in the PR runs, so they are intermittent. These are
test failures, not runner disconnects, so runner starvation is only a possible cause:

| Test | Failure |
|---|---|
| `wyrd-server-gateway` `gateway_budget_reservations_cover_attempts_in_exact_periods` | charged cost was 0, expected 0.012 |
| `wyrd-testing` `pg_verification_runtime::baseline_fit_drains_within_grace_then_releases` | baseline was `failed`, expected `ready` |
| `bifrost-execution` `bounded_owner_recovers_from_underestimated_groups` | owner table did not subdivide |
| `bifrost-execution` `q11_q13_q08_merge_shapes_match_unfused_under_owner_recovery` | capped owner did not recover |
| `bifrost-execution` `fixed_plus_str_compact_scatter_zero_payload_count_only_and_exact_merge` | 759,261 did not equal 756,396 |
| `bifrost-oracle` `r3_query_attempt_cancel_reaches_preparation_waiters` | cancelled waiter did not exit in time |

**For the maintainer:** the waiver as recorded names nightly only. Merging this
record also accepts these push failures as open work for the test owners. After
recovery closes, a red family shard can no longer use the temporary exception.

Failures in other workflows on `420ed78068` stay with the owners in
[TASK-007](TASK-007-workflow-boundaries.md): KMS (AWS stops at a missing
`aws-region`), the 20-minute Azure storage timeout, and `rust crate package` in
release. S3 and GCS storage passed.

### 4. Time and cost

`ci_report.py run`, with elapsed time and runner-minutes recomputed from the job
timestamps. Copies of untouched jobs in a rerun are counted once. The `run_id`, SHA,
job id and attempt in every case report match its job record.

| Class | Run | Elapsed | Runner-minutes |
|---|---|---|---|
| Full PR | 51780746690 | 102m03s | 720.9 |
| Full PR, 2 attempts | 51716181998 | 234m40s, including the wait between attempts | 849.7 |
| Nightly, partial | 51793275345 | unknown; 197m02s to the latest finish | unknown; 576.4 so far, excluding attempt 3 |
| Scoped PR, documentation only | [51795811149](https://github.com/bohmian-ai/wyrd/actions/runs/51795811149), PR #286 | 0m51s | 0.7 |

Phases of run 51780746690, summed over jobs: queue 67m27s (66m21s of it for three
macOS jobs), checkout 3m20s, tools 38m18s, cleanup 10m00s, reporting 0m40s, other
0m23s and unattributed 1m04s. The Rocky bundle spent 0m04s on service setup and
35m15s compiling, and `ui` tested for 0m30s. The remaining 630m37s is service startup, compilation and tests inside
single steps, and their split is unknown. Cache outcomes are in each lane summary.
The longest job was `gate:typescript+gate:rust:journeys` at 100m55s. No scoped
product PR has been measured yet.

### Checks

| Command | Result |
|---|---|
| `mise run check:ci-selection` | Pass |
| `mise exec -- git diff --check` | Pass |
| Links in the three changed files | Pass: every relative path and anchor, and every added GitHub link, resolves |

### Remaining

- Attempt 3 of nightly. Its result does not change this record's waiver. For final
  figures run `python3 .github/scripts/ci_report.py run 51793275345`.
- The six intermittent tests above.
- Independent review, then packet retirement through `wyrd-change-review` and
  `wyrd-complete`.
