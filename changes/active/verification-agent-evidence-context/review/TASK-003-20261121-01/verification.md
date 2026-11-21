# Independent execution evidence

Candidate: `c1119d57e2fa4e722e08f0fe4c9d801157722bba`; review date 2026-11-21. No production or test source changed. All commands below exited 0. Existing task C1–C9/gate results remain implementation-reported evidence; this report identifies what review actually reran.

## Shared writer

```sh
mise exec -- cargo nextest run --locked -p wyrd-client --lib -E 'test(=experiments::tests::drop_neither_waits_nor_ends_the_run) | test(=experiments::tests::refused_delivery_fails_the_next_call_and_the_end) | test(=experiments::tests::deferred_batch_is_resent_under_the_same_identity) | test(=experiments::tests::invalid_record_is_never_queued) | test(=experiments::tests::full_queue_refuses_the_call_and_keeps_what_it_held) | test(=experiments::tests::final_drain_failure_is_reported_and_the_run_stays_open)'
```

Six passed, 287 skipped; nextest `821a4bdd-9330-43e0-9182-7aaca3f35b9f`, 0.050s. An earlier module-selector run also passed all six (`abc93aae-60e7-40e6-821f-31bb3b09ace6`).

## Rust journey

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai -P journey --run-ignored=all -E 'test(=experiment_tracking::trial_records_and_reads_back) | test(=experiment_tracking::trials_are_independent_and_parents_are_explicit) | test(=experiment_tracking::running_trial_is_readable_before_it_ends) | test(=experiment_tracking::stopped_trial_resumes_and_ends_once) | test(=experiment_tracking::refused_records_leave_history_unchanged) | test(=experiment_tracking::runs_are_found_by_what_they_recorded)'"
```

Repository-managed ephemeral Postgres, both migration checks and six journeys passed. Journey nextest `f92f0088-4663-480b-a50d-7197811de754`, six passed, 220 skipped, 5.770s. Migration runs: wyrd-sql `6a60e4b8-861a-44af-a59a-8c318be0d568`, vala-sql `7daf8c7f-3e44-4b59-a608-1fed0720ff10`, one passed each.

## Server projection and ordering

```sh
mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=components::experiments::history::tests::latest_is_the_highest_step_then_newest_per_series) | test(=components::experiments::history::tests::history_pages_in_recording_order_within_a_context) | test(=components::experiments::service::tests::unfinished_runs_sort_after_finished_ones) | test(=components::experiments::service::tests::best_follows_the_direction_and_missing_metrics_are_last) | test(=components::experiments::service::tests::a_cursor_round_trips_and_a_forged_one_is_refused) | test(=components::experiments::service::tests::a_value_that_is_not_a_number_has_one_position)'
```

Six passed, 693 skipped; nextest `db4334dd-648e-4fa7-aeaa-55ab6f8c7593`, 0.169s. These are the existing assertions, not new reproductions of review findings.

## HTTP, MCP and CLI journeys

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all -E 'test(=experiment_tracking::a_plain_http_caller_records_and_reads_a_trial)' && cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(=experiments::pg_tests::an_agent_records_and_reads_a_trial)' && cargo test --locked -p wyrd-cli --test cli experiment_journey::experiment_commands_record_and_read_a_trial -- --exact --test-threads=1"
```

All passed: HTTP nextest `a98841b9-bf2a-4b4e-a7cd-5dfeada98e24` (one passed, 3.176s); MCP `d28930a6-48aa-44af-b131-8381730503e0` (one passed, 3.067s); CLI one passed, 61 filtered out, 3.71s. Both managed migration checks passed again. These real-path executions confirm the existing assertions; they do not add coverage for the counterexamples discovered in review.

## Verification limits

Review did not rerun broad aggregates, all gates, Python/TypeScript checks, the complete redux suite or benchmarks. Those recorded results are attributed to implementation. No mutation test was performed during review. Passing current tests does not establish missing negative cases. TDD order remains VIOLATED as recorded in the task; later executions do not change that history.
