---
id: TASK-007
kind: implementation
status: complete
spec: SPEC-verification-retirement
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-011, REQ-012, REQ-013]
depends_on: [TASK-003, TASK-004, TASK-005, TASK-006]
---

# Install the producer-owned layout and serve mixed batches

Follow the [design](../design/notes.md) and [shared proof](TASK-001-independent-delivery.md#shared-proof).
003–005 supply the three producer stores and working consumers. 006
supplies retained access. The ordinary [completion function](../../../../crates/wyrd/wyrd-sql/migrations/20261220100000_verification_progress.sql#L98)
still handles PR state and excludes groups. Its callers, queue columns and
new owners have to switch together. This task owns the combined behavior
and removal of superseded paths. No general cleanup until 008.

## Architecture

The server composes four producers around one typed job. Producers own
their decisions, the queue owns coordination, Vala owns execution and
Bifrost owns evidence. Replace the old SQL signature, producer-specific
queue columns, branches and repeated input attachment in one switch.
Use the same implementations as the isolated proofs. Preserve the Vala
interfaces, one commit per tenant batch, grouped completion and the
queue-free direct path. No dual writes or populated pre-release upgrade.

## Acceptance

1. **REQ-001, REQ-002, REQ-009, REQ-013.** **Inspection.** Require old
   writers stopped before activation. Trace all four producers through
   [submission](../../../../crates/wyrd/wyrd-server-verification/src/submissions.rs),
   claim, [completion](../../../../crates/wyrd/wyrd-server-verification/src/group_commit.rs)
   and publication. Check 004 and 005 consume 001's winner decision.
   An existing input must admit another producer with only its own
   implementation and server wiring. Remove isolated wiring and obsolete
   paths. An old branch can survive a happy-path journey, so check the
   actual SQL, handlers and worker composition directly.

   **Evidence** at `9e35f5e09`, by source inspection. The runs in this record tested
   this tree before it was committed. It includes the Round 1 repairs.
   Only lines in other test files changed between the runs.

   | Step | One path for all four producers |
   |---|---|
   | Submission | `SubmissionSink::write` opens one `TenantConn` per tenant batch and commits once. Each producer settles its own identity there: `accept_submissions` (keys), `accept_scheduled` (binding due time), `accept_grouped` (selections), `activate_pull_requests` (members). |
   | Enqueue | Every producer calls the shared `enqueue` in `jobs.rs`. Pull request executions are enqueued at reservation. |
   | Claim | One `CLAIM_SQL`. It reads no producer table. The claim takes its input from the columns that hold it, a recorded Run or a drift window, and never reads `origin`. |
   | Completion | `complete_leased` is only the fence: it settles leases and names the winners. |
   | Settlement | `Completion::settle_many` composes the owners in the caller's transaction. The group owner locks its bindings before the fence and records verdicts after it, the Operator owner creates due dispatches, and the pull request owner marks extraction. Only `Settlement::Applied` has effects, 001's winner decision. |
   | Publication | One `Publisher` over the pending versions, with no producer branch. |

   - Another producer over existing inputs needs only its implementation and server
     wiring: an `Admission` arm, and a call in `settle_many` if it keeps a
     decision. `ExecutionOrigin` and `InputOrigin` are open names that each
     producer declares. The two `an_unknown_producers_*` tests under entries 2
     and 4 prove it for origin `import`.
   - One production statement compares `origin`: `LIVE_OCCURRENCES_SQL`, which the
     schedule owner uses to find its own replayed occurrence. The server also
     attaches the GitHub delivery owner to pull request executions by name.
   - An Operator dispatch is authorized from the authority frozen in it, no longer
     from its origin.
   - Removed: `verification_statements.rs` with its installed and prospective SQL
     pairs, the `prospective/` directory, both fixture switches, and every
     duplicated `*_after_retirement` test. No `TenantConn` query in this area has a
     manual `data_tenant_id` predicate.
   - Nothing in production deletes completed jobs.
   - Operators must stop every earlier writer before migrating. A row in the queue
     or the dispatch table refuses the migration.
2. **REQ-002, REQ-009, REQ-013.** **Migration integration.** Promote the
   prospective migration with all callers and fixtures into [ordinary
   installation](../../../../architecture/operations/deployment-and-release.md#verification-queue-installation).
   Use [the existing leased sequence](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_migration.rs#L1280)
   on an empty store and rerun it unchanged. Check one application,
   checksums, REQ-009 columns, indexes, signatures, grants, tenant-first
   keys, forced RLS, cross-tenant denial and invalid shapes. Preserve lease
   renewal and cancellation notification. Verify startup rejects incorrect
   schema or RLS. A cloned fixture misses registration errors. Credit
   selected CI's `mise run test:sql` when it covers these cases.

   **Evidence** at `9e35f5e09`: 113 selected, 113 passed. The upgrade journey selected
   1 and passed 1. `mise run test:sql` was not run whole.

   ```bash
   scripts/postgres/with-test-postgres.sh -- mise exec -- cargo nextest run \
     --locked -p wyrd-sql --no-fail-fast -E 'test(pg_migration) |
     test(verifier_executions) | test(pg_verification_activation) |
     test(pg_verification_progress)'
   mise run dev:journey -- server_platform \
     'test(an_upgrade_refuses_retired_state_before_serving_and_keeps_the_rest)'
   ```

   - Every statement in the migration was compared with the
     [REQ-009](../spec.md) table, and each is named there. The generic cause and
     input checks replace origin-based ones.
   - `verification_retirement_installs_producer_owned_state_once`: the leased
     sequence applies the migration once and a rerun leaves the ledger and
     checksums unchanged. It checks removed columns and rules, function signatures,
     queue triggers, the exact indexes, grants and forced RLS. Startup refuses the
     previous schema and a table without forced RLS.
   - `verification_retirement_refuses_a_populated_queue_without_dispatches` starts at
     `verification_progress` with one keyed submission and no dispatch. The
     migration is refused, naming the tenant, the table and the repair. The job,
     its key and the ledger are unchanged. After the queue is emptied the same
     store migrates. The preflight is in the migration, which has not merged.
   - `an_unknown_producers_execution_is_claimed_completed_and_delivered` admits an
     `import` execution through the shared `enqueue`. It is claimed with its
     input, completed and dispatched with its origin as provenance.
   - `a_completion_batch_costs_the_same_statements_at_any_size` pins the fence and
     lock at two statements for any batch, and at four when one group is judged.
     Its plan checks run over 20,000 seeded selections.
   - `producer_rows_are_tenant_bound_and_well_formed`: another tenant can neither
     read nor insert producer rows. Seven malformed shapes are refused by their
     named checks. Removing a job removes only its key.
   - The upgrade journey runs the shipped binary. It first failed because its
     snapshot of kept state included the three binding columns this migration
     adds. The snapshot now excludes exactly those columns, as it does by contract,
     and every earlier column must still match.
   - Removed tests: `only_pull_request_executions_record_extracted_source` and one
     admission loop. Each covered a state the new layout cannot store or that
     another case already covers.
   - The selection includes the in-source cases with the seeded plans.
3. **REQ-001–007, REQ-009.** **Writer integration with PostgreSQL.**
   Mix producers in one tenant batch and commit another tenant independently.
   Count one admission commit per tenant batch. Lose a commit reply.
   Compare each item's outcome, durable identity and job count for replay,
   refusal, conflict and unresolved admission. No repeated activity.
   Verify rollback retry at both boundaries. In that same fixture, roll
   back a mixed completion after a producer effect. No new winner,
   baseline, extraction marker or dispatch may survive before retry.
   With stale and healthy completions together, compare individual and
   batch winner effects, dispatch IDs and baseline
   order after lost replies. Check external IO stays outside settlement
   locks. Exercise only mixed behavior missing from 001–005.

   **Evidence** at `9e35f5e09`: 1 selected, 1 passed.

   ```bash
   scripts/postgres/with-test-postgres.sh -- mise run dev:test -- \
     wyrd-server-verification \
     'test(one_tenant_batch_admits_and_completes_every_producer_together)'
   ```

   `one_tenant_batch_admits_and_completes_every_producer_together` writes nine
   items for one tenant: a keyed submission, its replay, a conflict, a refusal, a
   review member, a due and an already decided occurrence, and two group
   selections.

   - A refused commit leaves nothing behind while another tenant commits.
   - After a lost commit reply, a retry finds every row written by one
     transaction. A third write changes nothing.
   - A mixed completion rolled back after its producer effects leaves no winner,
     baseline, extraction marker or dispatch.
   - Individual, batched and retried completions have equal winners, baseline order
     and effects. A stale lease beside healthy ones changes nothing. Repeats keep
     their dispatch IDs.

   By inspection, `Completion::settle_many` runs only SQL on the caller's
   transaction, so no external IO happens under its locks. Judged groups' bindings
   lock before queue rows, as before.
4. **REQ-002–004, REQ-006, REQ-008, REQ-011–013.** **Ordinary server
   journeys.** Connect 003's confirmed input to 004's real group selection.
   Check the ordinary server still retains completed jobs. Verify the
   [held direct reply](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_direct_execution.rs#L612)
   with a positive capture control and zero SQL, queue operations or
   Bifrost queries. Release retry descriptions and examples with the
   behavior. Verify changed HTTP, MCP and SDK projections, including
   refusals. Reuse the earlier assertions and equivalent selected CI for
   unchanged surfaces, approval and dispatch access, deadlines, takeover,
   cancellation, revocation and publication after restart. Recheck only
   the paths and read budgets affected by ordinary wiring.

   **Evidence** at `9e35f5e09`: `server_verification` 16 selected, 16 passed
   in two runs. `server_registry` 10 selected, 10 passed. The Python SDK journey selected
   1 and passed 1.
   OpenAPI selected 30 and passed 30 at `963d6ca1d`. The repair changes no route,
   schema or description.

   ```bash
   mise run dev:journey -- server_verification \
     'test(selected_work_survives_a_racing_approval_and_takeover) |
     test(a_lost_terminal_acknowledgement_is_offered_again) |
     test(an_unknown_producers_execution_runs_publishes_and_reads) |
     test(a_decision_outlives_its_retry_receipt) |
     test(a_removed_job_still_bounds_its_dispatch_authority) |
     test(crashed_runner_restarts_and_reclaims_without_duplicates) |
     test(a_held_history_never_delays_the_reply) |
     test(a_keyed_input_schedules_its_group_once_its_execution_is_published) |
     test(a_lost_reply_schedules_an_input_whose_execution_moved_on) |
     test(enqueued_executions_replay_conflict_and_read_back) |
     test(details_preserve_retained_execution_evidence) |
     test(an_incomplete_selection_is_refused_five_minutes_past_due) |
     test(exhausted_ingress_budget_refuses_due_groups) |
     test(missing_trace_retries_same_execution) |
     test(a_scheduled_failure_is_delivered_after_its_job_is_removed) |
     test(revoked_owner_stops_the_retry_before_the_provider)'
   mise run dev:journey -- server_registry \
     'test(unreadable_execution_history_is_retried_and_never_a_first_review) |
     test(recovery_reuses_the_accepted_extraction_after_library_contexts_expire) |
     test(a_member_refused_before_its_acknowledgement_stays_refused) |
     test(a_review_replays_by_delivery_and_key_after_its_jobs_are_removed) |
     test(pull_request_lifecycle_admits_supersedes_and_ends_through_the_webhook) |
     test(a_restarted_owner_sends_only_the_missing_github_delivery_without_its_jobs) |
     test(a_new_head_supersedes_work_when_the_policy_binds_nothing) |
     test(close_fences_running_work_and_failed_reads_stay_retryable) |
     test(completed_baseline_survives_when_a_new_head_supersedes_running_work) |
     test(every_admitted_member_is_retained_with_its_status)'
   mise run dev:journey -- server_transport 'test(/^pg_openapi_contract::/)'
   mise run py:build:testing
   scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner &&
     cd sdks/wyrd-sdk-python && mise exec -- uv run python -m pytest -q \
     tests/integration/test_verifier_building_blocks.py::test_submitted_review_is_judged_in_the_background'
   ```

   Every recovery path ran on this tree with the ordinary installation. None is
   credited from an earlier task:

   | Recovery | Case, all passed at `9e35f5e09` |
   |---|---|
   | Takeover, racing an approval | `selected_work_survives_a_racing_approval_and_takeover` |
   | Runner crash and reclaim | `crashed_runner_restarts_and_reclaims_without_duplicates` |
   | Approval replay | `a_decision_outlives_its_retry_receipt` |
   | Publication after a restart | `a_lost_terminal_acknowledgement_is_offered_again` |
   | Revocation of a dispatch's owner | `revoked_owner_stops_the_retry_before_the_provider` |
   | Dispatch authority without its job | `a_removed_job_still_bounds_its_dispatch_authority` |
   | GitHub delivery after a restart | `a_restarted_owner_sends_only_the_missing_github_delivery_without_its_jobs` |
   | Extraction recovery | `recovery_reuses_the_accepted_extraction_after_library_contexts_expire` |
   | Submit, reconnect and read through the Python SDK | `test_submitted_review_is_judged_in_the_background` |

   - Another producer: `an_unknown_producers_execution_runs_publishes_and_reads` runs
     an `import` execution through the real worker, publication and HTTP read.
   - Confirmed input to group: `a_keyed_input_schedules_its_group_once_its_execution_is_published`,
     and `a_lost_reply_schedules_an_input_whose_execution_moved_on` for a lost reply.
   - Held direct reply: `a_held_history_never_delays_the_reply` sees zero SQL, queue
     and Bifrost statements while recording is held. Its cold request and closing
     detail read show the capture observes both stores.
   - Retry contract: `enqueued_executions_replay_conflict_and_read_back` covers
     replay and the 409 over HTTP and MCP. The expiry text is in the HTTP
     header, the MCP argument and `mcp-tools.md`.
   - The other cases exercise the switched claim, group and completion paths. They
     also show the ordinary server keeps a completed job until a test removes it.

   Not run: the TypeScript SDK journeys and the other Python ones. No SDK source
   or wire contract changed in this task's repair.

   Clippy with `-D warnings` on `wyrd-sql`, `wyrd-server-mcp`,
   `wyrd-server-verification` and the affected `wyrd-testing` targets, `fmt:check`,
   `check:deps`, `check:tenant-isolation`, `check:docs`, `codegen:check` and
   `git diff --check` passed.

   Architecture check: no rule is contradicted.

   - [Bifrost design](../../../../architecture/bifrost-design.md) requires the
     extraction marker to be a coordination column written with the lease-fenced
     completion. It is: the pull request owner writes `source_extracted` to the
     review member in the winning completion's transaction.
   - [Queue installation](../../../../architecture/operations/deployment-and-release.md#verification-queue-installation)
     now names both migrations and the writer-stop boundary, as the Round 1
     advisory asked. No other architecture text changed.
