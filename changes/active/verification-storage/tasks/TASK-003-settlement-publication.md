---
id: TASK-003
kind: implementation
status: complete
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-008, REQ-009, REQ-010, REQ-015]
depends_on: [TASK-001]
---

# Publish the disposition that wins settlement

Use 001's real claim and terminal history to close the [settlement gap](../design/notes.md#one-execution-through-storage).
Extend Vala's existing claim and publication decisions through runner,
the SQL queue and Scribe outbox. Keep the candidate isolated under
[shared checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence).
Use 001's submitted origin for races. 005 covers groups and 006 covers GitHub delivery.

## Local verification for settlement and publication

Use existing results first. For missing coverage select only the affected
cases in `selected_progress::settlement` and `selected_progress::publication`.
For example, if both modules need proof, use one invocation.

```sh
mise run dev:journey -- server_verification 'test(selected_progress::settlement::) or test(selected_progress::publication::)'
```

For a single repair select just the affected case and any siblings whose
assumptions changed. Check `unreadable_history_is_named_and_costs_nothing`
only when the publisher interacts with the claim fault. At the SQL boundary
target repeated completion, committed lifecycle changes and pending page
costs in pg_verification_activation and pg_verification_progress. Use
filtered library tests for version selection. No full claim, Operator,
runtime or restart suites. The execution records in earlier tasks describe
past runs, not prerequisites for this one.

For local handoff, stop when the changed assertions and acceptance
entries have focused evidence and required checks pass. Use exact test
filters, combining related cases once. No `all()`, unfiltered journey
targets or family sweeps for routine task proof. If a mandatory gate or
a specific uncovered regression requires more, name it and use the
narrowest covering check. Reuse valid results on repair and review.
Keep cross-surface integration in 008.

## Execution record

Tested tree: the commit that adds this record, on `task/verification-storage/TASK-003`
from `90c2037f8`. Journeys on the isolated path start a fresh server on the
renamed queue and assert `selects_progress()` first, so an ordinary store
fails them.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_verification 'test(selected_progress::settlement::) or test(selected_progress::publication::) or test(=pg_durable_verifier_work::selected_progress::faults::unreadable_history_is_named_and_costs_nothing)'` | 9 passed |
| `mise run dev:journey -- server_verification 'test(pg_claim_delivery) or test(=pg_operator_delivery::failed_verdict_fans_out_to_every_provider_independently)'` | 4 passed, on the ordinary path; nextest marked `a_lost_lease_keeps_its_slot_until_started_host_work_ends` leaky |
| `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-sql --test integration --no-tests=fail -E 'test(pg_verification_progress) or test(pg_verification_activation)'` | 13 passed |
| `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-sql --lib --no-tests=fail -E 'test(publication_reads_only_pending_rows)'` | 1 passed |
| `mise run dev:test -- vala-verify-history 'test(lifecycle) or test(an_end_is_read_from_its_selected_revision_alone)'` | 3 passed |
| `mise run dev:test -- vala-verify 'test(engine::tests::worker::recovery::)'` | 15 passed |
| `mise run fmt:check`, `mise run lints`, `mise run check:tenant-isolation`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check` | passed |

The ordinary-path, SQL and `vala-verify` runs came just before a last edit that
moves records in `vala_verify_history::latest` instead of cloning them. None
of them calls it; every other check ran after it.

Failures corrected during the work:

- The publisher reads Bifrost too, so it could use up the one-shot query fault
  that `unreadable_history_is_named_and_costs_nothing` armed for the claim.
  The fault now lasts until it is lifted, and both reads meet it.
- The check that nothing holds the queue across storage first saw a poll's own
  short transaction. It now counts only transactions older than a recorded
  instant, with one held deliberately as its control.
- The page cost check first expected each clear's transaction in its count. A
  clear begins it in the flush task, outside the captured spans, so the check
  now matches page reads with their own transactions.

### Repair of review round 1

Tested tree: the commit that adds this section, repairing `c5c7fce32`.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_verification` with exactly `publication::more_pending_versions_than_the_outbox_reserves_all_publish`, `settlement::a_completion_whose_reply_is_lost_settles_once`, `publication::a_page_costs_two_statements_at_any_size`, `a_lost_worker_resumes_only_from_its_selected_history` and `admission::a_scheduled_window_is_consumed_once_with_its_pinned_population` | 5 passed |
| the first of those with the page-wide reservation of `c5c7fce32` restored | failed as it must: "part of a page never takes the share" |
| `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-sql --test integration --no-tests=fail -E 'test(=pg_verification_progress::pending_pages_and_clears_cost_one_statement_at_any_size)'` | 1 passed |
| `mise run dev:test -- wyrd-runtime 'test(=outbox::tests::a_later_caller_never_takes_capacity_freed_for_the_head)'` | 1 passed |
| `mise run fmt:check`, `mise run lints`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check` | passed |

- **F1.** The publisher reserves one slot for each version, so a page is staged
  as acknowledgements free slots. The regression then exposed a second stall: a
  claim holds one slot and asked `reserve_until` for its zero extra frames,
  queueing behind the publisher that was waiting for that slot. Nothing moved
  until the one-minute deadline. `Outbox::reserve_until` now answers a request
  for no slots at once.
- **F2.** The write log marks clears, so only completions are counted. The test
  also requires the armed reply loss to have been spent.
- **F3.** Both probes first count a known lookup made inside the measured span.
  The journey's worker sweeps once, so each page costs exactly one PostgreSQL
  read, one transaction and one Bifrost read, at 1, 50 and 130 versions.
- The bound on grouped clears depended on when acknowledgements arrived: eight
  130-version rounds took 62 to 83 clears with the reviewed code and 63 to 85
  with the repair, against a bound of 65. The contract asks for background
  groups and names no number, so each size now runs under ordinary timing and
  must take fewer clears than versions. A further round of 130 holds the rows
  until every version is acknowledged and keeps the bound of 65.

Limits:

- A claim whose revision spans several frames still holds its first slot while
  it waits for the rest, so on a very small outbox it can wait out the
  one-minute deadline and try again.
- Compute has no fixed cap, so "available to another execution" is observed as
  a second execution running to its own outcome on the same worker while the
  first is stalled.
- Every replica sweeps every tenant, and Scribe absorbs the repeated batches.
- A queue row that does not decode makes its tenant's page unreadable, which
  is logged, as it already does for claims. No writer produces one.
- Nothing retires a settled row.

## Acceptance

1. **REQ-008–009.** Extend pg_claim_delivery's held settlement and
   pg_operator_delivery races with focused queue cases only.
   Stall persistence at graph exit. Observe
   compute available to another execution with renewal and claim slot
   retained. Race takeover, cancellation and principal revocation against
   success during Scribe outage. Check prompt SQL disposition, notification,
   frozen pair, eventual drain and zero losing Operator dispatch. Drop a
   successful settlement reply and verify one logical disposition and
   stable dispatch identity under single and batched completion.

   **Evidence.** `a_stalled_outcome_keeps_its_lease_and_slot_but_no_compute`
   holds two outcomes at Scribe on a worker with two claim slots. It fails if
   the second cannot run while the first is stalled, a lease lapses or changes
   token, or a third execution is claimed.
   `a_late_success_loses_to_whatever_ended_its_execution` stops a completion
   just before it commits, interrupts Scribe, then cancels, revokes or takes
   over. It fails if the winner waits, a cancellation is not announced, the
   selected pair changes, the end is not published once Scribe returns, or a
   cancelled or revoked execution dispatches at all.
   `a_completion_whose_reply_is_lost_settles_once` loses the reply of a
   committed batch, requires the repeat to have run, and fails on a second
   version, result or dispatch. Clears are not counted as completions. In SQL,
   `a_repeated_completion_keeps_its_dispatches_and_version` repeats single and
   batched completions both ways and compares dispatch IDs.
2. **REQ-003, REQ-009–010.** Capture committed state and actual executions
   rows from admission through terminal publication. Roll back a transition.
   Only committed admission and status changes increment and mark pending.
   Verify permitted coalescing, no progress or renewal summaries, trusted
   correlations, original sanitized failures and winning-only result fields.
   Compare full terminal detail including null versus omission without a
   second result retry. Keep the existing hosted path working separately.

   **Evidence.** `exactly_the_committed_lifecycle_is_published` logs every
   committed write of the row and compares it with the stored rows. It fails if
   a rolled-back change leaves a version, a version is not a change of status, a
   row was never committed, a correlation differs, or an unfinished or losing
   row carries a result field. A failed, a refused and a cancelled execution
   keep their original errors. The settled detail keeps a `null` output apart
   from an absent one, and `results`, `execution_outputs` and
   `execution_events` stay empty, so no second result is written.
   `pg_verification_progress` pins the trigger: `admission_at` is immutable and
   only a change of status advances `lifecycle_version`. The ordinary path runs
   its unchanged `pg_claim_delivery` journeys and the Operator fan-out one.
3. **REQ-001, REQ-010, REQ-015.** Lose the terminal ACK and restart the publisher.
   Hold the terminal retry ACK. Deliver the older admission ACK while
   terminal publication is pending and prove it stays pending. Release
   the matching ACK and check the clear after drain. Count zero graph retries.
   Replay out of order
   and check one highest version resolving to the exact private chain.
   Reject conflicting terminal identities. Exercise multiple pending pages,
   indexed tenant separation and no publication locks across
   storage IO. Check the
   [agreed background grouping](../../../inactive/verification-engine/spec.md#ve-20--read-and-wait-budgets)
   of publication clears. 001 covers grouped selection.
   Retain settled rows.

   **Evidence.** `a_lost_terminal_acknowledgement_is_offered_again` stores the
   end, kills its publisher and starts another. It fails if the end is
   forgotten, the batch differs, it is stored twice, a transaction stays open on
   the queue while Scribe holds the answer, the settled row changes, or the model
   is called again. `a_late_admission_acknowledgement_does_not_hide_the_end`
   delivers the held admission acknowledgement while the end's is held, waits
   until its clear ran, and fails if the end is no longer pending.
   `one_highest_version_is_read_whatever_order_they_arrive_in` stores older
   versions after the end and reads them reversed and repeated. It fails unless
   the highest version resolves to the exact history, a row that disagrees with
   its history stays unpublished, and two ends are an integrity failure.
   `a_page_costs_two_statements_at_any_size` counts statements at 1, 50 and 130
   versions (1, 1 and 3 pages), and fails if a page costs other than one
   PostgreSQL and one Bifrost statement, clears are not grouped, or the scan is
   not restricted. `more_pending_versions_than_the_outbox_reserves_all_publish` starts the
   publisher on the smallest supported outbox with 50 versions pending and
   Scribe away. It fails if a page never uses the share, or, once Scribe
   returns, a version is not stored exactly once or an execution takes a second
   attempt. The seeded plan test
   `publication_reads_only_pending_rows` requires
   `verification_queue_publication_pending` without a sequential scan or sort.
