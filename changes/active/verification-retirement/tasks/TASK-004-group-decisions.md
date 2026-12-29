---
id: TASK-004
kind: implementation
status: complete
spec: SPEC-verification-retirement
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-004, REQ-005, REQ-006, REQ-009, REQ-012]
depends_on: [TASK-002]
---

# Recognize an earlier selection and deliver the next verdict change

Follow the [design](../design/notes.md) and [shared proof](TASK-001-independent-delivery.md#shared-proof).
Use 002's binding and job operations at the [group scheduler](../../../../crates/wyrd/wyrd-server-verification/src/groups.rs).
The pending row disappears on consumption. Today the [previous verdict](../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs#L385)
disappears with the job. Keep these decisions at the group owner.
Use existing eligible sources locally. 003 owns keyed source confirmation.
007 joins those paths.

## Architecture

The group producer owns selection identity and the previous verdict.
Replace the completed-job lookup with the approved selection mapping and
one current verdict and result per binding and group. The pending row only
schedules activity. Bifrost retains the actual inputs and results. Use 002's
common enqueue and 001's winner decision. Save verdict and resulting
dispatches atomically, keeping evaluation concurrent and delivery external.
Preserve existing cutoff rules and newer pending activity.

## Acceptance

1. **REQ-001, REQ-002, REQ-004–006, REQ-009, REQ-012.** **PostgreSQL
   integration.** Add the prospective mapping and partial unique baseline
   index. Extend [selection identity and ordering](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L3122)
   and [pending generation](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L4032)
   only for changed decisions. Rollback consumes nothing. Commit only
   the selected generation with the binding update and job. After removal,
   identical content returns the original ID in one lookup without
   consuming newer activity or changing the latest binding. Different
   content can proceed. Checking only the pending row misses duplicates.

   **Evidence** at `231edbb95`: 78 selected, 78 passed. This run also covers
   entry 2.

   ```bash
   scripts/postgres/with-test-postgres.sh -- mise exec -- \
     cargo nextest run --locked -p wyrd-sql --lib --test integration --no-tests=fail \
     -E 'test(/pg_verifier_executions::/) | test(/queries::verifier_executions::/)'
   ```

   - `admission_moves_only_the_state_it_was_prepared_from`: a rolled back group
     admission leaves the pending generation and the binding's latest execution
     as they were. The committed one moves both and queues the job.
   - `a_selection_is_recognized_after_its_job_is_removed`: 1 and 50 selections are
     admitted and their jobs removed. Preparing one again costs one statement,
     which never names the queue, and returns its original ID. Admitting 1 and 50
     again answers each with its exact original ID, queues nothing, and leaves
     newer activity pending and the latest binding unchanged. Changed content is
     admitted once, though two candidates in the batch hold it. Admitting and
     repeating each cost the same statements at 1 and 50.
   - `selections_and_baselines_probe_by_index_however_large_the_group` and
     `selections_probe_the_snapshot_index_however_large_the_tenant`: the `EXPLAIN`
     plans of both schemas probe by index over a large seeded group and tenant.
2. **REQ-002, REQ-006, REQ-009.** **Same SQL fixture.** Settle overlapping
   snapshots out of admission order, including ties in one batch. Remove
   the previous winner before the next comparison. Follow existing batch
   order. Verify the first and unchanged verdicts send nothing, then
   change through inconclusive. Compare exact execution, previous result,
   previous verdict and one dispatch ID per frozen Operator. Confirm
   only a new winner changes the baseline or dispatches on single and
   [batched completion](../../../../crates/wyrd/wyrd-server-verification/src/group_commit.rs).
   Include rollback, replay and stale attempts for those effects only.
   Reuse 001's lease and actual send checks.

   **Evidence** at `231edbb95`: the run under entry 1 covers this case.

   `a_group_verdict_is_compared_after_its_baselines_job_is_removed` settles six
   overlapping snapshots, with two Operators:
   - The third settles before the first in one batch, and the first is compared with
     it and becomes the baseline. The test then makes their stored settlement times
     equal, and the next verdict is still compared with the first, so the baseline
     follows batch order and not timestamps. The first verdict and an unchanged one
     send nothing.
   - After every settled job is removed, `inconclusive` is compared with the removed
     winner, and then `failed` with `inconclusive`.
   - Each dispatch names its exact execution, previous result and previous verdict,
     one distinct ID per Operator.
   - A rollback, a replay and a stale attempt change neither the baseline nor the
     dispatches, alone or batched with a new winner.
3. **REQ-004, REQ-006, REQ-012.** **Group journey.** Extend [interrupted selection](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_groups/selected.rs#L714)
   at the scheduler-to-history boundary. Lose the successful reply,
   remove the published job, restart and reselect the same Bifrost
   content. Verify the same execution and preservation of newer activity.
   This catches a different digest on reconstruction. Reuse [cutoff and cost](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_groups/selected.rs#L835)
   for cumulative inputs, repeated slots, late summaries, incomplete
   snapshots, expiry and one source query. Credit 003's capture when
   equivalent. No additional cutoff or notification matrix.

   **Evidence** at `231edbb95`: 12 selected, 12 passed, seven runs in a row, six of
   them in concurrent pairs.

   ```bash
   mise run dev:journey -- server_verification 'test(/^pg_verification_groups::/)'
   ```

   - `an_interrupted_selection_admits_its_generation_once` now runs on the
     prospective schema. Both admissions lose their reply after committing. Their
     published jobs are removed and the server restarts. Selecting the same stored
     turns from Bifrost again returns the second execution and queues nothing. A
     turn arriving while the lookup is held stays pending.
   - `a_snapshot_holds_what_was_ingested_before_it_was_due`,
     `an_incomplete_selection_is_refused_five_minutes_past_due` and
     `a_selection_costs_one_statement_at_any_size` keep the cutoff, repeated slot,
     late summary, incomplete, expiry and one source query cases, on the installed
     schema. 003's one-statement capture is credited for keyed inputs.

   Two test races failed intermittently during this work and are fixed:
   - Two lock waits read `pg_stat_activity` for the whole cluster, so a parallel
     test's blocked insert could satisfy them. They now read their own database.
   - An acknowledged input is offered for admission just after it leaves the outbox.
     `pending_groups_debounce_and_stop_after_handoff` checked in that gap once. It
     and three similar checks now wait for the group to be consumed.

## Checks

Clippy with `-D warnings` on the three changed crates, `fmt:check`,
`check:deps`, `check:tenant-isolation` and `git diff --check` passed. The
submission, scheduler and group unit tests of `wyrd-server-verification` passed,
15 of 15.

## Wait accounting

PostgreSQL statements, all in background writers. The tests pin equal counts at 1
and 50 and the single lookup, not the other totals.

| Work | Prospective schema | Installed schema |
|---|---|---|
| Recognize a selection while preparing | 1, never the queue | 1 |
| Admit a batch, any size | 6: lock bindings, look up, enqueue, hold, fence, consume | 5: no hold |
| Repeat a batch, any size | 3: lock, look up, consume | 3 |
| Compare and record one group verdict | 2, as before | 2 |

- Admission takes the binding's row lock first, so it waits for another admission or
  completion of that binding.
- A pending row someone else holds is skipped, not waited for. Its next selection is
  recognized and consumes it.
- Direct verification, gateway calls, Bifrost queries and appends are unchanged.

## Limits

- The installed schema still keeps the selection and verdict on the job until 007
  registers the prospective one, so general deletion stays disabled.
- A mapping row lives until its binding is deleted.

## Round 1 repair

Evidence at `fb1652045`, which holds the repair. It changes `wyrd-sql` only.

1. **Tenant filtering.** Neither group lookup names the tenant any more; row-level
   security supplies it. `selections_probe_the_snapshot_index_however_large_the_tenant`
   and `selections_and_baselines_probe_by_index_however_large_the_group` show each
   still probes the same single index, without a scan or sort.
2. **Stable dispatch IDs.**
   `a_group_verdict_is_compared_after_its_baselines_job_is_removed` keeps the
   dispatch rows of each change, IDs included. Replaying the winner alone leaves
   them identical. Replaying it beside a new winner and a stale attempt leaves them
   identical and adds only the new winner's.
3. **One lookup at each size.** `a_selection_is_recognized_after_its_job_is_removed`
   counts the statements in the lookup's own span: exactly one when admitting 1 and
   50 selections, and one when repeating 1 and 50 after removal, each with its exact
   original ID. Before, only the totals at the two sizes were compared.
4. **Wording.** The completion rustdoc now says which preceding verdict each schema
   compares with. Entry 2 now describes the settlement-time case as the test runs it.

The command under entry 1 selected 78 and passed 78. Clippy with `-D warnings` on
`wyrd-sql`, `fmt:check`, `check:tenant-isolation` and `git diff --check` passed. The
group journeys were not rerun: their evidence stays at `231edbb95`, before the
tenant predicates were removed.
