---
id: TASK-002
kind: implementation
status: review
spec: SPEC-verification-retirement
spec_revision: 1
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

   **Evidence** at `e08e1b93f`. This run also covers entry 3: 17 selected,
   17 passed.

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
     and reservation fence, which every write already issued. Fifty occurrences
     of one owner also cost one Bifrost statement.
   - Occurrences of two owners handed back together take two passes of one
     Bifrost statement each. Each read decision is audited with that owner as
     subject and SYSTEM as actor.
   - Of 1,100 occurrences handed back at once, 1,024 are reported, by passes of
     one Bifrost statement each. The rest are logged and counted when dropped.
     An earlier run of this case failed: one statement naming 1,024 occurrences
     exceeded Oracle's SQL size limit, so a pass now names at most 64.

   `a_replayed_occurrence_opens_only_files_that_may_hold_it` publishes 8,000
   executions in at least eight files over five days. The lookup scans the table
   once, without a sort, and opens one file. Asking for a binding of every file
   opens only those of the admission day.

   The skipped-occurrence cases and 001's delivery proof passed in the same run.

   **Read ceiling.** A lookup is one replay pass, for one accepted authority. It
   costs one Bifrost statement for 1 or 50 occurrences, after the writer's one
   PostgreSQL read: two waves. Oracle records one served subject per statement,
   so owners never share one. Replays of N owners are therefore N lookups, run
   one after another, as population selection already runs per occurrence.

   **Wait accounting.** The queue writer holds no Bifrost reader, so no lookup can
   occupy one of its four shared slots or delay a submission lane. The scheduler
   runs lookups in their own loop, beside the cron and group loops.

   | Path | Added wait |
   |---|---|
   | Manual, group and pull-request admission | None on Bifrost. One that shares lane 0 with a replayed admission waits for that admission's PostgreSQL read. |
   | Fresh scheduled admission | None. |
   | Replayed admission | One PostgreSQL read in the writer's transaction, shared by its batch. |
   | Cron and group passes | None. |
   | Replay pass | SYSTEM authority resolution, then one Bifrost statement with a 5-second query deadline, only when the queue no longer holds the original. Later replays in the same process wait behind it. |
   | Direct verification and other hot paths | None. |

   Limits:
   - A replay whose proof is not yet published is reported unresolved. It is
     never admitted again.
   - Replayed candidates wait in memory for a replay pass. A process that stops
     first loses the report, not the execution.
   - At most 1,024 replayed candidates wait. One beyond that is logged and
     counted without a lookup.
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

At `e08e1b93f` these passed: `mise run check:tenant-isolation`,
`mise run check:deps`, `mise run fmt:check`, `git diff --check` and focused
Clippy:

```bash
mise exec -- cargo clippy --locked -p wyrd-server-verification -p wyrd-server \
  -p wyrd-testing --test server_verification -- -D warnings
```

Clippy for `wyrd-sql` and its integration tests passed at `28dfdb022`.

No broad `server_verification` sweep or benchmark ran.
