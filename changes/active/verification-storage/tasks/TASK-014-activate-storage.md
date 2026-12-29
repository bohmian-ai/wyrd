---
id: TASK-014
kind: implementation
status: review
spec: SPEC-verification-storage
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-012, REQ-013, REQ-014, REQ-015]
depends_on: [TASK-009, TASK-010, TASK-011, TASK-012, TASK-013]
---

# Install one verification format on a fresh server

All five [consumer PRs](TASK-001-hosted-restart.md#after-007) must be on
main. Follow [activation and acceptance](../design/notes.md#activation-and-acceptance)
and [shared proof](TASK-001-hosted-restart.md#shared-proof). The rename
breaks unswitched SQL callers and the writers change what readers decode.
Land the install, switch and removal together. Before implementation,
trace the [serving inventory](TASK-007-discovery.md#serving-only-uses-left-for-008)
against landed consumers. Return any missing behavior to its own slice.
No new owner, optimizer redesign, retirement, release or compatibility path.

## Execution record

Tested tree: the commit that adds this record, from `29fd06b93c`. A fresh
install now has one queue, `wyrd.verification_queue`, and two execution
tables, `executions` and `execution_history`. The isolated switches, the four
older tables, cumulative recovery and the separate result retry are gone.

Focused cases ran on this branch as it changed. The last production change
was the shared cut read (change 8 below). Rows marked "after" ran on it. The
others ran before it and were not repeated, by maintainer instruction. It
changes only how concurrent cache misses reach PostgreSQL, so those results
stand for everything but that. CI repeats them on the committed tree.

| Command | Result |
|---|---|
| `mise run test:sql` | 342, 7, 107 and 3 passed. No `wyrd-sql` source changed afterwards |
| `server_verification`, every changed module plus `pg_hosted_artifacts`, journey profile | 221 run in the 12 changed modules, 217 passed. Three of the 4 failures were test defects, and passed in a 17-case rerun once fixed. The fourth is the next row. The 23 `pg_hosted_artifacts` cases passed in a separate run |
| `two_hundred_released_runs_complete_on_their_first_attempt`, which stalled at 122 to 197 of 200 before change 8 | 3 of 3 passed (after). Only the catalog's test counters and pauses moved files afterwards |
| `wyrd-runtime` `flights` and `bifrost-storage` `catalog::` library tests with Postgres | 74 passed, including the 7 in `pg_shared_read_tests.rs` (after) |
| `server`, `server_registry` changed modules | 280 run. The 42 that failed were fixed, and each passed in a later run |
| `server_platform`, `server_transport` changed modules | 104 and 56 run. The 2 that failed in each were fixed and passed |
| `server` and `oracle`: `execution_grants`, `sorted_limit`, `profile`, `distributed`, `verification_runtime` | 68 passed |
| `mise run test:server:peer` | 17 passed |
| `bifrost-storage` and `bifrost-oracle` with Postgres, including the `integration` binary | 929 passed, with an earlier form of change 8 |
| Library tests of 17 affected crates | 2,853 of 2,854 passed; see the unrelated failure below |
| Rust SDK, selected cases | 25 journeys and 6 `deferred_evidence` and `verification_capacity` cases passed |
| Python SDK, selected cases | 24 journeys passed, and the cancellation and capacity cases. `test_deferred_evidence.py`: 2 passed and `test_a_person_approves_the_pending_signoff` failed on the test helper described below. It passed in the [round 1 repair](#round-1-repair) |
| TypeScript SDK, selected cases | 17 journeys passed. Deferred evidence, capacity and durable work were **not run** |
| MCP `discovery`, `query`, `verification` | 46 cases passed. `github`: 3 passed and `an_agent_approves_a_pending_signoff` failed on a retryable 503. The test now retries it, and passed in the [round 1 repair](#round-1-repair) |
| CLI `query_server_journey`, `github_journey`, `operator_journey` | 8 passed |
| `wyrd-rust-examples` | 10 passed |
| `mise exec -- cargo clippy --locked` over every changed package, `--all-targets --keep-going -- -D warnings` | exit 0, no warnings (after) |
| `fmt:check`, `check:deps`, `check:tenant-isolation`, `check:workspace-hack`, `codegen:check`, `lint:bifrost:file-lines`, `git diff --check` | passed (after) |
| `mise run docs:check` | passed (after) |
| `mise run ui:check` | 199 passed. No SPA source changed afterwards |

### Changes beyond the switch

Activation broke each of these on the ordinary server, and an existing
required journey failed until it was fixed. They stayed in this slice
because it cannot pass acceptance without them. No migration, wire type or
role changed.

1. An execution waiting for approval or evidence is published as `waiting`,
   which closes TASK-010's deferral. Its queue row stays `pending` or
   `retrying`. After a decision, a retry that fails before recording
   anything can briefly publish `waiting` again.
2. An input too large to record answers 413 even while staging is full.
3. The `verification.publication` span no longer names a tenant.
4. A result is attributed to the submitter with the tenant's `System`
   principal as actor. Other versions keep the submitted pair.
5. An ordered union over live rows no longer fails with
   `QUERY_INVALID_SQL` when a branch holds a typed constant. Such a union is
   read on the leader instead of being distributed.
6. A published execution with no recorded input keeps its owner Card.
7. Describing `executions` or `execution_history` lists the columns SQL
   accepts, not the stored ones.
8. Queries that miss the same catalog cut together now share one PostgreSQL
   read. Every claim now reads its history, so a burst over a cold cut took
   one connection each. Reads that timed out deferred their claims and
   paused claiming. This is the cut-read part of the `wyrd-vortex` fix
   `239d01fe0e` and the shared error it needs from `cd5ed255e4`. A caller
   never shares a read that began before its own freshness bound, or before
   an invalidation the node had heard. The part of that fix for table
   definitions was not brought over. The catalog's test counters and pauses
   moved to `bifrost_catalog/test_support.rs` to keep the file within its
   line limit.

### Test corrections

- Polling for a published status now happens before the runtime stops. A
  stopped runtime leaves its versions for the next publisher.
- Input rows are counted by first frame, since a 768 KiB input is stored in
  four.
- Removing a settled queue row in a test waits for its publication first.
  This is the helper behind the Python failure above. The Rust cases that
  use it passed after the fix.
- Approval decisions and MCP polls retry only the documented visibility 503.

### Removed assertions

| Removed case | Where its protection lives now |
|---|---|
| `failures_read_back_from_state_instead_of_the_queue_payload` | `details_preserve_retained_execution_evidence`, `exactly_the_committed_lifecycle_is_published` |
| `state_format_changes_preserve_existing_custody`, `only_the_current_format_decodes`, `exhausted_reconciliation_survives_source_and_capacity_outage` | `unreadable_history_is_named_and_costs_nothing` and the history reader's unit tests |
| `available_rows_form_expiring_group_snapshots`, `incomplete_snapshots_retry_then_error` | `a_snapshot_holds_what_was_ingested_before_it_was_due`, `an_incomplete_selection_is_refused_five_minutes_past_due` |
| `lost_result_ack_replays_the_identical_sealed_batch` family | `lost_replies_are_reconciled_with_what_was_stored`, `a_lost_terminal_acknowledgement_is_offered_again` |
| `result_redelivery_is_idempotent_after_restart` | `a_completion_whose_reply_is_lost_settles_once`, `a_late_success_loses_to_whatever_ended_its_execution` |
| `an_enqueue_abandoned_after_staging_is_recovered_by_its_key` | `an_enqueue_interrupted_anywhere_activates_one_selected_execution` |
| `verify_statements_bound_every_scan_and_sort` | `discovery_opens_only_the_days_its_window_needs`, `review_and_group_statements_read_only_their_selection` |
| `home_outcomes_count_each_execution_by_its_winning_result` | `home_counts_a_published_execution_on_the_day_it_finished` |
| `execution_recovery_requires_exact_accepted_state` | `execution_takeover_rejects_late_writes_after_replay`, `restart_recovers_an_acknowledged_unpublished_checkpoint` |
| `a_late_acknowledgement_never_revives_a_cancelled_reservation` | `a_late_history_selects_nothing_for_ended_reservations` |
| `revoked_accountable_principal_settles_a_durable_refusal` | `a_refused_reservation_invents_no_input_or_authority` |
| `unscored_drift_publishes_its_output_then_summary` | `completed_run_publishes_its_result_and_records_metrics` |
| Rejected-delivery half of `completion_waits_for_the_durable_result`, `status_rows_share_one_frame` family, SPA `plan-bounds.test.ts` | Nothing. The separate result retry, the shared status frame and the unused helper no longer exist |

### Limits

- CI is **pending**. This change is mixed, so CI selects every `gate:*`
  shard. Full journey families, browser journeys and the workspace `lints`
  were not run locally, by maintainer instruction. CI must supply the
  first pass of the TypeScript deferred evidence, capacity and durable work
  cases.
- `experiments::tests::resume_run_seeds_parameter_and_upload_caches_from_readback`
  in `wyrd-client` fails on a missing `run_sequence`. This change touches
  neither that file nor its contract. It was not run on the base.
- A status or invocation read whose execution advances under it answers a
  retryable 503, [as in 006](TASK-006-github-delivery.md). SDK `wait` retries. An
  MCP agent that polls must retry itself.
- A Card-scoped reader needs the execution-record grant to see executions in
  SQL, Verify and review pages. Without it, the review page loads and
  reports `executions_problem`.
- Validating a predicate checks the stored table's identity. A reader with
  only an execution-record grant is refused validation for the two execution
  tables, although Oracle would run its query. This belongs to 011 and 012.
- Each migration commits separately. Refusing a populated old queue leaves
  the earlier migrations applied.
- A union with a typed-constant branch is read on the leader.
- Hosted performance is unmeasured.
- Inactive packets and past records still name removed tests, such as
  `platform-console/acceptance.md` and TASK-005 and TASK-007 here.

### Round 1 repair

Tested on the diff over `ad11e871c2` that this commit holds. It adds only
rustdoc, so Clippy was not repeated.

- **F1.** Both repaired approval cases were rerun alone, each on a rebuilt
  extension or binary, and passed without further changes. The MCP case
  fails if an agent's approval stops resuming the waiting execution, or if a
  read fails with anything but the documented visibility 503. The Python
  case fails if the approved execution does not pass, or if its status, pull
  request, result or delivery changes once its queue row is gone.
- **F2.** Both `LIMITED` constants in `vala-verify/src/state.rs` and
  `intake_batch_key_is_deterministic_and_distinct` now have rustdoc.

| Command | Result |
|---|---|
| `cargo nextest run --locked --profile journey --run-ignored=all --no-tests=fail -p wyrd-mcp --test mcp -E 'test(=github::pg_tests::an_agent_approves_a_pending_signoff)'`, through `mise exec` and `with-test-postgres.sh` after `db:migrate:all:inner` | 1 passed |
| After `py:setup` and `build:server`, the same wrapper around `uv run python -m pytest -v -m "integration and not identity and not local_dev" tests/integration/test_deferred_evidence.py::test_a_person_approves_the_pending_signoff` | 1 passed |
| `mise run fmt:check`, `mise exec -- git diff --check` | passed |

## Acceptance

1. **REQ-001–003.** Promote the single prospective verification_progress
   migration into [normal installation](../../../../architecture/operations/deployment-and-release.md#verification-queue-installation).
   Switch all relation callers including approvals, PRs, Drift baselines,
   target, dispatch and workspace deletion. Use `mise run test:sql` once
   for the required empty-store leased sequence twice and affected SQL
   clients. Verify one application, stable checksums, startup rejection of
   incorrect schema or RLS, invalid pairs, isolation, grants, seeded index
   plans, renewal, wakeup, cancellation notification, release and single
   and batch completion across two tenants. A migrated dev fixture misses
   installation failures.

   **Evidence.** The migration moved unchanged from `prospective/` to
   `migrations/20261220100000_verification_progress.sql`. `test:sql` installs
   an empty store twice and covers checksums, schema and RLS rejection,
   invalid pairs, isolation, grants, index plans, lease, wakeup,
   cancellation, release and completion across two tenants. A repository
   search finds the old relation only in the migrations, their fixture and
   test, and `platform_admin_e2e/promotion.rs`, which empties a queue as it
   was before the upgrade.
2. **REQ-001, 003–005, 008–012.** Switch registrations, Gate, grants,
   outbox, scheduler, worker, publisher, Oracle and consumers. Remove
   isolated switches, superseded tables and grants, cumulative recovery
   and separate result retries. Inspect normal build dependencies,
   startup and actual writes, including admission-day routing across
   midnight. Preserve independent approvals, evidence, Files, PR membership
   and deliveries. Publish 011's example and saved-query guidance with
   callers, docs, fixtures, examples and generated surfaces. Only
   `executions` and `execution_history` resolve for execution SQL.
   Require `result_id IS NOT NULL` for judgment queries and no role widening.

   **Evidence.** The [serving inventory](TASK-007-discovery.md#serving-only-uses-left-for-008)
   has no remaining caller. `only_queued_verification_admits_a_queue_row`
   and `an_enqueue_interrupted_anywhere_activates_one_selected_execution`
   check actual writes. `windows_hold_each_execution_once_across_midnight`
   and `a_retry_the_next_day_keeps_the_accepted_execution` check
   admission-day routing. `retired_verification_contracts_are_refused` shows
   the older names do not resolve in Rust, Python, TypeScript and MCP. 011's
   grant example is in `operate/grant-and-inspect-permissions.md`, and
   "Execution records" in `understand/bifrost.mdx` tells judgment queries to
   require `result_id IS NOT NULL`. Role defaults are unchanged.
3. **REQ-004–011, 015.** On the ordinary server use 001's lost-worker
   trigger and [retained detail journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L3562).
   Check direct and worker-only targets, single and multi-step judgments,
   citations, ordered detail, actual effect counts, selected identity,
   delayed publication and retained queue rows. Verify no direct queue
   state or wait. Reconcile affected pg_hosted_compaction, pg_hosted_artifacts
   and pg_deferred_evidence cases for authority ceilings, lost access,
   missing SYSTEM, unavailable sources and exact File recovery without
   substitution or false judgment. Reuse 001–004's unchanged race, pressure,
   duplicate, failure and cost cases. Recheck invalidated paths only.

   **Evidence.** These cases run on the ordinary server:
   `a_lost_worker_resumes_only_from_its_selected_history`,
   `details_preserve_retained_execution_evidence`,
   `direct_target_runs_only_direct_work`,
   `worker_target_runs_only_queued_work`,
   `bifrost_targets_refuse_all_verifier_work`,
   `inspection_follows_the_queue_and_sql_the_publication` and
   `a_held_history_never_delays_the_reply`. The 3 `pg_hosted_compaction`, 23
   `pg_hosted_artifacts` and 13 `pg_deferred_evidence` cases cover authority
   ceilings, lost access, missing SYSTEM, unavailable sources and exact File
   recovery. 001–004's race, pressure, duplicate, failure and cost cases are
   unchanged and ran in `selected_progress`.
4. **REQ-005, 009–015.** Carry 009–013's assertions onto ordinary wiring.
   Confirm group retention and dispatch, PR signoff and review navigation,
   peer revocation, Verify budgets and CSV, schedule and Operator results.
   Keep 007's midnight admission/finish windows, Drift pruning and binding
   selection. Count a selected CI result once when it exercised the same
   installation and assertions. No second copy of an isolated journey.

   **Evidence.** Each isolated journey became the ordinary one, so none is
   duplicated.

   | Required behavior | Case |
   |---|---|
   | Group retention and dispatch | `an_interrupted_selection_admits_its_generation_once`, `a_selection_costs_one_statement_at_any_size` |
   | PR signoff | `a_pending_signoff_survives_a_restart_and_a_redelivered_webhook`, which now expects `waiting` in SQL |
   | Review navigation | `a_refused_execution_names_the_review_that_refused_it`, `every_admitted_member_is_retained_with_its_status`. The Chromium `BoardReviews` cases are **pending CI** |
   | Peer revocation | `execution_grants::output_grants_show_only_winners_across_pods` |
   | Verify budgets | `discovery_costs_the_same_at_one_and_at_fifty` |
   | Query and CSV | `open_in_query_reads_what_verify_shows`; the browser half is **pending CI** |
   | Schedule | `a_scheduled_window_is_consumed_once_with_its_pinned_population` |
   | Operator results | `failed_verdict_reaches_every_provider_before_it_is_published` |
   | 007's windows and pruning | `windows_hold_each_execution_once_across_midnight`, `discovery_opens_only_the_days_its_window_needs`, `window_lookup_preserves_population` |
5. **REQ-009–015.** Match HTTP, CLI, MCP, Rust, Python and TypeScript
   success, refusal and denial to actual selected cases on repository
   PostgreSQL. Include wait timeout, cancellation, pending detail and
   feedback where supported. Check durable work, orchestration, capacity
   and real-time coverage. In Rust and Python `grouped_refund_changes_verdict`,
   wait for the expected published result IDs before reading execution SQL.
   Require the four exact executions in order, passed, failed, failed,
   passed, and deliveries only on changes as in 009. Live completion alone
   cannot prove retention. In Python `test_docsite_scheduled_verification_example`
   require the real schedule to publish the passing then failing windows.
   Diagnose a catalog failure separately from a verdict. Confirm Rust
   `predicates_are_typed_bounded_and_tenant_scoped`
   (permission refusal, not a missing table) and
   `refinement_progresses_while_persistence_is_held` (no direct queue state).
   Run uncovered cases by exact selector. Check docs, generation, dependency
   and tenancy gates. Confirm integrated results on main in change review.

   **Evidence.** Every case below passed on repository PostgreSQL unless
   marked **pending CI**.

   | Surface | Success | Refusal or denial | Wait, cancellation, detail |
   |---|---|---|---|
   | HTTP | `enqueued_executions_replay_conflict_and_read_back` | `direct_execution_refusals_are_stable`, `verification_state_is_tenant_isolated` | `direct_execution_waits_end_at_the_arrival_deadline`, `cancelling_a_waiting_execution_ends_its_input_waits` |
   | CLI | `query_command_reads_seeded_table`, `ci_publishes_deferred_evidence_through_the_cli` | `query_command_denial_preserves_problem_without_read_decision` | `a_person_approves_a_pending_signoff_through_the_cli` reads the waiting execution. No local case ran `execution cancel` |
   | MCP | `an_agent_enqueues_a_verifier_and_reads_its_result` | `direct_execution_is_authorized_by_rbac_alone`, `retired_verification_contracts_are_refused` | `execution_waits_and_refusals_follow_hosted_capacity`, `an_agent_approves_a_pending_signoff` |
   | Rust | `grouped_refund_changes_verdict` | `predicates_are_typed_bounded_and_tenant_scoped` | `refinement_progresses_while_persistence_is_held`, `verify_waits_for_hosted_memory_then_passes`, `a_person_approves_the_pending_signoff` |
   | Python | `test_grouped_refund_changes_verdict`, `test_docsite_scheduled_verification_example` | `test_predicates_are_typed_bounded_and_tenant_scoped` | `test_held_execution_reads_and_downloads_its_publications_and_cancels`, `test_verify_waits_for_hosted_memory_then_passes` |
   | TypeScript | `grouped refund changes verdict`, `judges each scheduled window` | `predicates are typed bounded and tenant scoped` | `verify_waits_for_hosted_memory_then_passes` and `published evidence resumes the waiting execution` (both **pending CI**) |

   The grouped refund cases wait for the published result IDs, then require
   the four executions in order and deliveries only on changes. The predicate
   cases name `executions`, so they prove a permission refusal and not a
   missing table. `a_code_review_report_becomes_one_check_and_one_comment_review`
   covers feedback over HTTP and MCP. Integrated results on
   main are **pending**.

Local proof starts with items 1–3's changed boundaries. For 4–5 identify
the required case, existing evidence or selected CI lane, and remaining
gap in the same entry. Never count a pending run as a pass. The prior
worktree's logs guide reproduction only. Keep mandatory CI and integrated
journeys without running their full families locally for task handoff.
