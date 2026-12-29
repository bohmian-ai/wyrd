---
id: TASK-002
kind: implementation
status: complete
spec: SPEC-verification-retirement
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-004, REQ-005, REQ-009, REQ-012, REQ-013]
depends_on: [TASK-001]
---

# Submit one scheduled job and replay its original window

Follow the [design](../design/notes.md) and [shared proof](TASK-001-independent-delivery.md#shared-proof).
001 supplies the isolated dispatch path. Today [schedule admission](../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs)
uses queue uniqueness and binding inspection searches completed jobs.
Use the [scheduler](../../../../crates/wyrd/wyrd-server-verification/src/scheduler.rs)
as the first consumer of the typed job and shared enqueue operation.
Other producers convert in 003–005. Keep general deletion off.

## Architecture

The scheduler chooses the window and guards the binding's due time.
The binding owns the next due time and latest admitted ID, creation time
and exact subject. Replace queue occurrence uniqueness and the search
through old jobs. The server attaches the acknowledged input once to a
typed job with tenant, ID, target, subject, authority, limits and provenance.
Reserve bounded queue and recording capacity before staging any input.
Commit the cursor, latest admission and job together. Keep one commit per
tenant batch, the existing Vala interfaces and direct verification path.
Fresh admission needs no Bifrost lookup.

## Acceptance

1. **REQ-001, REQ-002, REQ-005, REQ-009, REQ-012.** **Inspection and PostgreSQL integration.**
   Check [input handoff](../../../../crates/wyrd/wyrd-server-verification/src/history.rs)
   and [tenant writer](../../../../crates/wyrd/wyrd-server-verification/src/submissions.rs)
   for one shared enqueue path. Credit [the engine reservation unit case](../../../../crates/vala/vala-verify/src/engine/tests/admission.rs#L934)
   for both full sides. Verify the new handoff still uses that reservation
   before staging. If the adapter changes that ordering, exercise it at
   capacity and check zero staged input and no leaked slot. Extend
   prospective binding SQL and
   [concurrent scheduling](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L1462)
   without the old unique index. Race two claimants for 09:00, leaving
   another binding independently due. Count one committed job and one
   cursor advance. Rollback leaves neither. Check the latest ID in
   [binding status](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L2487)
   for tied database times and out-of-order completion. Measure one
   PostgreSQL read. A final cursor alone would hide duplicate jobs.

   **Evidence** at `28dfdb022`: 237 selected, 237 passed. The engine case ran
   alone: 1 passed. Later code commits change neither `wyrd-sql` nor
   `vala-verify`, so these runs still hold.

   ```bash
   scripts/postgres/with-test-postgres.sh -- mise exec -- \
     cargo nextest run --locked --no-fail-fast -p wyrd-sql --lib --test integration --no-tests=fail \
     -E 'test(pg_verif) or test(pg_tests::) or test(pg_card_declaration)'
   mise exec -- cargo nextest run --locked -p vala-verify a_refused_submission_holds_nothing
   ```

   Inspection: the scheduler reserves queue and Scribe capacity with
   `reserve_submission` before it claims a due binding, then stages the input
   with its candidate through `submit_history`. The tenant writer queues it with
   `accept_scheduled`, whose insert is the one `enqueue` statement in `jobs.rs`.
   The reservation order is unchanged, so `a_refused_submission_holds_nothing`
   is credited for both full sides.

   Each case below passed on the installed schema and, as `*_after_retirement`,
   on the prospective one, which has no unique occurrence index:
   - `concurrent_schedulers_create_one_run_per_occurrence`: two claimants of one
     window and an independently due binding commit one job and one cursor
     advance per binding.
   - `acknowledged_admission_preserves_scheduling_state`: rollback leaves no job,
     the due cursor and no latest ID. A racing candidate answers the accepted
     ID. With the job removed, a retry is unresolved and changes nothing.
   - `a_binding_names_what_it_admitted_last_whatever_ends_last`: the latest ID is
     right for tied database times, a lagging clock and out-of-order completion.

   Cost of PostgreSQL reads:
   - `decided_occurrences_are_answered_in_one_read_after_retirement`: one
     statement answers 1 or 50 decided occurrences. One statement names the
     latest ID after 1 or 50 executions, without reading the queue.
   - `decided_occurrences_seek_their_binding_from_the_window_end` and
     `binding_status_seeks_its_binding_and_newest_execution` are credited for the
     plans: index seeks without a sort over 100,000 seeded executions.

   Limit: group and pull-request producers convert in 004 and 005.
2. **REQ-002, REQ-004, REQ-005, REQ-012, REQ-013.** **Scheduler journey.**
   After 001, extend the [frozen-window case](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/admission.rs#L286).
   Use competing scheduler replicas for one due window. Preserve the
   exact population and no claim before Scribe acknowledgement
   and revision-zero commit. Lose the admission reply, advance to a later
   window, remove the first published job and retry 09:00. Recover the
   original ID from matching proof. Delay proof and check no insert,
   cursor movement or latest-ID change. Measure only the prior-window
   fallback at one PostgreSQL and one Bifrost statement. Reuse existing
   skipped-occurrence and 001 delivery proof.

   **Evidence** at `a9bd33407`. This run also covers entry 3: 19 selected,
   19 passed.

   ```bash
   mise run dev:journey -- server_verification 'test(a_replayed_occurrence_opens) or test(selected_progress::admission) or test(schedul) or test(binding_status)'
   ```

   `a_window_replayed_after_its_job_is_removed_recovers_its_first_execution`:
   - Two replicas prepare one window. Nothing is queued until Scribe
     acknowledges. The commit holds revision zero and the exact population.
   - The reply is lost, a later window is admitted and the first job is removed.
     While publication is withheld, the retry reports no original. Once it is
     published, the other replica's candidate reports the first execution ID.
     Neither inserts a job, moves the cursor or changes the latest ID.
   - The writer hands the replayed candidate back through its in-flight claim.
     The scheduler that prepared it reports `ScheduleOutcome::Replayed` from a
     later replay pass.
   - Fresh admission issues no Bifrost statement. The capture covers every span
     of the writer and scheduler, and counts each pass's population selection as
     its positive control.
   - A replay issues one Bifrost statement and three statements that touch the
     queue. One is the prior-window lookup. The others are the candidate check
     and reservation fence, which every write already issued.

   `replays_are_read_once_for_each_accountable_authority`:
   - One occurrence of an owner costs one Bifrost statement and so do fifty of
     50 bindings. Each reports its own original ID. The matching PostgreSQL
     bound, one statement for 1 or 50, is entry 1's
     `decided_occurrences_are_answered_in_one_read_after_retirement`.
   - Four occurrences under three authorities (one owner directly, twice, the
     same owner through a delegate, and another owner) cost three statements in
     all, counted once after the last pass. Each reports its own original. The
     audit holds two reads for the first owner and one for the other, all with
     SYSTEM as actor, and one of the first owner's names the delegate.
   - While a lookup is stalled inside Oracle, a manual submission on the same
     server is accepted and queued. Stopping then reports the stalled
     occurrence unresolved instead of losing it.

   `a_full_scheduler_leaves_occurrences_due_and_loses_no_replay`, a scheduler
   with three places and four due schedules that another replica admits first:
   - It stages three. The fourth is not selected or staged and stays due.
   - Publication is held, two of the three original jobs are removed and the
     three candidates come back replayed. With every outbox empty, they still
     hold their places: the fourth schedule, due again, is neither selected nor
     moved.
   - Once publication is released, each of the three is reported once with its
     first execution ID. The two removed ones cost one statement each, since
     their owners differ. The one still queued costs none.
   - The next pass stages three again, so every place was returned.

   `a_replayed_occurrence_opens_only_files_that_may_hold_it` publishes 8,000
   executions in at least eight files over five days. The lookup scans the table
   once, without a sort, and opens one file. Asking for a binding of every file
   opens only those of the admission day.

   The skipped-occurrence cases and 001's delivery proof passed in the same run.

   **Read ceiling** (specification revision 2). The bound applies to each
   accepted authority: one Bifrost statement for 1 or 50 occurrences of one
   subject and delegation chain, after the writer's one PostgreSQL read. A pass
   makes one lookup and names at most 64 occurrences, because one statement
   naming 1,024 exceeded Oracle's SQL size limit.

   **Capacity.** A scheduler takes one of 1,024 places before it reads or stages
   a scheduled candidate, apart from the queue and Scribe slots. The candidate's
   in-flight claim holds the place until its admission is written, its input is
   lost or its replay is reported. With no place free, later occurrences stay
   due. No replay is discarded. The writer moves the outcome to the scheduler
   without waiting and releases its own slots as before.

   **Wait accounting.** The queue writer holds no Bifrost reader, so no lookup can
   occupy one of its four shared slots or delay a submission lane. The scheduler
   runs lookups in their own loop, beside the cron and group loops.

   | Path | Added wait |
   |---|---|
   | Manual, group and pull-request admission | None on Bifrost. One that shares lane 0 with a replayed admission waits for that admission's PostgreSQL read. |
   | Fresh scheduled admission | None while a place is free. Otherwise the occurrence stays due until a later pass finds one. |
   | Replayed admission | One PostgreSQL read in the writer's transaction, shared by its batch. |
   | Cron and group passes | None. A full scheduler ends the tenant's cron pass without waiting. |
   | Replay pass | SYSTEM authority resolution, then one Bifrost statement with a 5-second query deadline, only when the queue no longer holds the original. Later replays in the same process wait behind it. |
   | Direct verification and other hot paths | None. |

   Limits:
   - Each replay is looked up once. If its proof is not yet published or cannot
     be read by then, it is reported unresolved and its place is released. It is
     never admitted again.
   - A scheduler that stops counts and logs its unreported replays as they stand.
     A killed process loses those reports, not the executions.
   - While lookups are slow and every place holds a replay, this process
     schedules nothing new. Other replicas still can.
   - If one lookup asks for the same binding and window twice, `prior.rs` names
     only the first position. A scheduler holds one candidate per occurrence.
3. **REQ-005, REQ-012.** **Binding API journey.** Extend [scope checks](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L1926)
   with the latest job absent. An authorized reader gets that ID.
   A reader lacking the execution grant sees no ID. A caller lacking
   owner access is denied. This catches a leaked or lost ID without
   rerunning scheduler races through HTTP.

   **Evidence**: the entry 2 run.
   - `binding_status_follows_the_same_scopes_after_its_last_job_is_removed`,
     prospective schema: with the job removed, the authorized reader gets the ID,
     a reader without the execution grant sees none and a caller without owner
     access is denied. `binding_status_follows_owner_and_execution_scopes` holds
     the same on the installed schema.
   - `naming_a_removed_last_execution_costs_one_read`: with 1 and 50 such
     bindings, the request issues three statements: the activity read, the status
     read and the commit. Only the status read names the latest ID. None reads
     the queue.

   Limit: tests delete the queue row directly. No deletion worker exists yet.

## Repository checks

At `a9bd33407` these passed: `mise run check:tenant-isolation`,
`mise run check:deps`, `mise run fmt:check`, `git diff --check` and focused
Clippy:

```bash
mise exec -- cargo clippy --locked -p wyrd-server-verification -p wyrd-server \
  -p wyrd-testing --test server_verification -- -D warnings
```

Clippy for `wyrd-sql` and its integration tests passed at `28dfdb022`.

Clippy for `wyrd-server-verification` alone, without test support, also passed.

No broad `server_verification` sweep or benchmark ran.
