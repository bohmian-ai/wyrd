---
id: TASK-003
kind: implementation
status: complete
spec: SPEC-verification-retirement
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-006, REQ-009, REQ-012]
depends_on: [TASK-002]
---

# Protect manual submissions without retaining execution identity forever

Follow the [design](../design/notes.md) and [shared proof](TASK-001-independent-delivery.md#shared-proof).
002 supplies the common job. Convert [manual admission](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L862)
and its [batch writer](../../../../crates/wyrd/wyrd-server-verification/src/submissions.rs).
Fresh execution IDs affect what [group readers](../../../../crates/wyrd/wyrd-server-verification/src/groups/history.rs)
can count, so input confirmation belongs here. Leave group admission and
verdict comparisons to 004. Keep the shared runtime outbox's other users
unchanged and verify the real sweep races in 008.

## Architecture

Manual submission owns the temporary tenant, subject, actor and key
mapping to request digest and execution ID. Replace permanent key-derived
execution identity and conflict executions. Use the shared job and tenant
commit. Active work stays protected. Protection ends five minutes after
settlement, independently of cleanup. A lost commit reply never authorizes
a blind insert. Groups count the confirmed keyed input from Bifrost, never
from that temporary mapping. Preserve opaque keys, fresh unkeyed requests,
bounded buffering and existing SDK retry policy.

## Acceptance

1. **REQ-001–003, REQ-009, REQ-012.** **PostgreSQL integration.** Add
   the approved mapping to prospective SQL. Extend the [key scope](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L895),
   [concurrent writer](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L1097)
   and [same-batch](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L3750)
   cases only where needed. Race duplicates and mismatches across
   connections. Verify the original ID, one execution, tenant, subject
   and actor separation and one batched lookup. Check just before,
   at and after expiry by PostgreSQL time. Neither response extends it.
   Delayed cleanup must allow a new ID and deleting the old job must
   preserve the replacement mapping. Keep these permutations out of SDK tests.

   **Evidence** at `60e9c8406`: 87 selected, 87 passed.

   ```bash
   scripts/postgres/with-test-postgres.sh -- mise exec -- \
     cargo nextest run --locked --no-fail-fast -p wyrd-sql --lib --test integration --no-tests=fail \
     -E 'test(verifier_executions) or test(verification_progress) or test(verification_activation)'
   ```

   - `keys_replay_conflict_and_scope` and `keyed_writers_serialize` pass on the
     installed schema and, as `*_after_retirement`, on the prospective one. They
     cover subject, actor and tenant scope, a batch with a duplicate and a
     mismatch, and two connections racing one key. Each leaves one execution.
     A replay or conflict writes nothing and names the original.
   - `a_key_is_held_until_five_minutes_after_settlement`: neither a replay nor a
     conflict moves the expiry. After it the key gets a new ID with the old job
     still queued, and deleting that job leaves the replacement mapping.
   - `a_key_is_free_from_exactly_five_minutes_after_settlement`: held one
     microsecond before the boundary and free at it, by PostgreSQL time.
   - `keyed_batches_cost_the_same_statements_at_any_size`: 1 and 50 keys cost the
     same statements, new or replayed, with one key lookup.
   - `temporary_key_lookup_probes_by_index_however_large_the_tenant`: the `EXPLAIN`
     plan probes the mapping and the queue by index, without a scan or sort.

   Deleting a job cascades only to its own mapping, as REQ-009 authorizes. The
   key's protection therefore relies on REQ-010 never deleting a job sooner than
   five minutes after settlement.
2. **REQ-002, REQ-004.** **Writer integration.** Exercise the actual
   [submission writer](../../../../crates/wyrd/wyrd-server-verification/src/submissions.rs)
   against PostgreSQL. Lose the commit reply and separately prove rollback.
   Only the latter permits automatic retry. Check one durable decision,
   no blind resubmission and no false success. Reuse [outbox](../../../../crates/shared/wyrd-runtime/src/outbox.rs)
   unit coverage for lane ordering, backoff, shutdown and loss accounting.
   A transport failure cannot prove commit uncertainty. 007 covers mixed
   producers and 008 resumes this writer after deletion.

   **Evidence** at `60e9c8406`: the run under entry 5 covers this case.

   `only_a_refused_commit_is_written_again` drives the server's own writer:
   - PostgreSQL refuses the first commit. The writer commits again, and the
     caller gets the one queued execution.
   - The commit succeeds and its reply is lost. The retry finds the execution
     and answers accepted. The queue gains one job.
   - The reply is lost and the job is gone when the writer looks. HTTP and MCP
     both answer 503 and the queue is unchanged. A caller retry under the same
     key is then accepted.

   A PostgreSQL error proves rollback, except classes `08` and `57`. Any other
   commit failure leaves the submission unresolved, and it is only looked up
   from then on. The lost reply is injected after a real commit. The refusal and
   the missing job come from deferred constraint triggers.
   `an_enqueue_interrupted_anywhere_activates_one_selected_execution` still
   covers a connection lost before the commit.

   Outbox unit coverage is credited: `cargo nextest run -p wyrd-runtime --lib
   -E 'test(outbox)'`, 23 passed. The outbox runtime is unchanged.
3. **REQ-006.** **Unit.** Extend the [group history cases](../../../../crates/wyrd/wyrd-server-verification/src/groups/history.rs#L843).
   Vary staged attempts and published identities. Count the confirmed
   input once at its original ingest, including a supplied genuine refusal.
   Exclude conflicts, abandoned or duplicate attempts and inputless
   refusals. Key reuse cannot erase the earlier input. Keep the existing
   pre-confirmation behavior for unkeyed sources.

   **Evidence** at `60e9c8406`: 7 selected, 7 passed.

   ```bash
   mise run dev:test -- wyrd-server-verification 'test(groups::history) or test(submissions)'
   ```

   `a_keyed_input_counts_only_once_its_execution_is_published` stages five
   attempts and lists none. Once published, the admitted input, a supplied
   refusal and the reused key's later input are each listed once, in order of
   first ingest. The repeated and conflicting attempts and an inputless refusal
   are not. It passes for the default and a declared order.
   `an_input_counts_before_any_lifecycle_names_it` keeps the unkeyed behavior.
4. **REQ-003, REQ-006, REQ-012.** **Scribe-to-group journey.** Extend the
   [acknowledgement case](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_groups/selected.rs#L1024).
   Hold confirmation of concurrent keyed attempts through a real group
   read. Observe no early activity. Release confirmation and check one
   selected input and no duplicate reschedule. Include a supplied refusal.
   Observe pending activity and visibility separately. Measure one Bifrost
   selection here. Leave the full eligibility matrix in entry 3.

   **Evidence** at `60e9c8406`: the run under entry 5 covers this case.

   `a_keyed_input_schedules_its_group_once_its_execution_is_published`:
   - Three concurrent attempts, one of them conflicting, have their inputs stored
     while admission is held. No group activity is pending.
   - Admission commits and its publication is held at Scribe. Still nothing is
     pending. Another source makes the group due, and that real group read
     selects no input.
   - Releasing the publication creates the pending activity. The lifecycle
     publisher's repeat of the same version does not move it.
   - The next read selects the one admitted input with one Bifrost statement.
   - A supplied input refused in the queue behaves the same.
5. **REQ-003, REQ-004, REQ-012.** **Caller journeys.** Extend [active retry](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/admission.rs#L191)
   through an approval wait over five minutes. Race matching and
   conflicting requests through independent server replicas, restart and
   repeat across expiry with cleanup delayed. Two SQL connections alone
   miss independent writers. Check one execution per window, one original
   then one replacement ID, matching replies and every 409 naming that
   window's winner. Read both results independently. Reuse [caller cases](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L545)
   for optional opaque keys, fresh unkeyed IDs and the exact conflict
   code and details. Check [HTTP](../../../../crates/wyrd/wyrd-server-verification/src/control/routes.rs#L291)
   and [MCP](../../../../crates/wyrd/wyrd-server-mcp/src/verification.rs#L115)
   projections including truthful 503 for unresolved admission. Reuse
   entry 2's fault where possible. Prepare matching contract descriptions
   and examples for 007. Keep surface assertions to caller-visible behavior.

   **Evidence** at `60e9c8406`: 52 selected, 52 passed. This run also covers
   entries 2 and 4.

   ```bash
   mise run dev:journey -- server_verification 'test(selected_progress::admission) or test(selected_progress::settlement) or test(pg_verification_groups::selected) or test(pg_queued_admission) or test(pg_verification_routes)'
   ```

   The final run used that task's inner `cargo nextest` command, against the
   binaries already built.

   `a_key_names_one_execution_per_window_across_servers` races four matching and
   two conflicting requests through two servers. It races again during an
   approval wait after replacing one server, and again after completion:
   - Every accepted reply and every 409 names the window's one execution.
   - Past expiry, with the first job still queued, the next race admits one
     replacement, which passes the same checks.
   - Both executions are read back by ID with different result IDs.

   The approval wait is simulated by moving the job's times back six minutes.
   The servers run with a one-hour `execution_timeout_ms`, because the default
   closes an approval five minutes after admission.

   `enqueued_executions_replay_conflict_and_read_back` checks optional keys, fresh
   unkeyed IDs and the exact conflict code and `details.execution_id` over HTTP
   and MCP. Entry 2 checks the 503 on both.

   The served HTTP and MCP text describes the installed schema: the same key and
   request return the original ID, a different request is a 409, and no expiry is
   promised. When 007 registers the schema it replaces the `Idempotency-Key` and
   MCP `idempotency_key` descriptions with: "Optional opaque retry key, scoped to
   the caller. Until five minutes after the execution ends, the same key and body
   return its execution_id, and a different body is refused with 409. After that
   the key starts a new execution. Without a key every request starts one."

   **Checks.** Clippy with `-D warnings` on the five changed crates, `fmt:check`,
   `check:deps`, `check:tenant-isolation` and `codegen:check` passed.

   **Wait accounting.** PostgreSQL statements per writer batch, whatever its
   size, all in the background writer:
   - Any keyed submission: one lock and one holder lookup.
   - Any newly admitted keyed submission: one key assignment after the insert.
     It replaces the key columns the insert used to carry, so a fresh keyed
     batch costs one statement more than before.
   - Any grouped keyed submission, or one with a lost commit reply: one lifecycle
     read.
   - Any refused target: one read of which of its Cards the tenant holds.

   A caller waits for these through its admission reply. An unkeyed, ungrouped
   submission with a valid target adds none. A grouped keyed request also
   reserves one more Scribe slot before it stages, and is refused as before when
   none is free. Direct verification is unchanged.

   **Limit.** If the server stops after a keyed grouped submission commits and
   before Scribe acknowledges its confirmation, that input schedules no activity
   itself. It still counts once published, when other activity makes the group
   due.

## Round 1 repair

Evidence at `4ea0ff84b`, which holds the repair.

1. **Missing Cards.** A submission whose Verifier or subject Card the tenant does
   not hold is refused with 404 `WYRD_VERIFICATION_404_TARGET_NOT_FOUND`. It
   queues nothing and takes no key. A key that is already held still replays or
   conflicts. An inactive Card still gets a recorded refusal and a 202.
   - `enqueue_refusals_fail_before_staging`: a missing Verifier and a missing
     subject, each repeated under one key over HTTP and then MCP. Nothing is
     queued, and a valid request can then use that key.
   - `keys_replay_conflict_and_scope`, on both schemas: the same decisions in one
     batch.
2. **Lost reply.** The writer keeps the lifecycle version it admitted until the
   commit is known, and confirms with that version, not the current one. A
   repeat has the same batch identity, so Scribe keeps one.
   `a_lost_reply_schedules_an_input_whose_execution_moved_on` holds the lost
   reply while a real worker runs the execution to an approval and publishes it.
   Nothing is scheduled until the writer looks again, then the group is scheduled
   once. With the old confirmation put back, the test fails.
3. **Served text.** See entry 5.
4. **Read costs.**
   - `current_lifecycles_cost_one_statement_at_any_size`: one statement for 1 and
     50 executions, which returns exactly those the queue holds.
   - `keyed_batches_cost_the_same_statements_at_any_size` compares the exact
     execution each key answers with, and adds batches of 1 and 50 missing Cards.
   - `writer_lookups_probe_by_identity_however_large_the_tenant`: over 100,000
     seeded rows with stale statistics, the lifecycle and Card reads probe by
     identity, without a scan or sort.
   - Wait accounting is under entry 5.

The MCP conflict's exact code is asserted, and lifecycle rows are indexed once per
batch.

`a_keyed_input_schedules_its_group_once_its_execution_is_published` could hang when
its group execution hashed to the Scribe lane its held write blocks, one chance in
four per round. It failed once here. It now checks what that group read selected
after the held write is released, so the lanes no longer matter, and passed 12
runs in a row in that form. While the write is held, it still asserts that the
unacknowledged input schedules nothing.

```bash
scripts/postgres/with-test-postgres.sh -- mise exec -- \
  cargo nextest run --locked --no-fail-fast -p wyrd-sql --lib --test integration --no-tests=fail \
  -E 'test(verifier_executions) and test(/key|submission|submitted|lifecycles|writer_lookups|refus|publication/)'
mise run dev:journey -- server_verification 'test(a_lost_reply_schedules) or test(a_keyed_input_schedules) or test(enqueue_refusals_fail) or test(enqueued_executions_replay) or test(pg_queued_admission) or test(selected_progress::admission)'
mise run dev:journey -- server_transport 'test(/openapi/) or test(/mcp/)'
```

Results: 20 of 20, 13 of 13 and 30 of 30. Clippy with `-D warnings` on the four changed
crates, `fmt:check`, `check:tenant-isolation` and `codegen:check` passed.

## Round 2 repair

Evidence at `1b52aaafb`, which holds the repair.

1. **Every decision survives a lost reply.** Before a commit is sent, the writer
   records what it decided for each submission: admission, refusal, replay,
   conflict or missing Card. Unless PostgreSQL proves a rollback, it never decides
   that submission again.
   - A decision that names an execution from the same commit stands once the queue
     is found to hold that execution. If it is gone, the caller gets 503.
   - A decision that names an execution committed earlier, or a missing Card,
     stands either way and is answered as it was made.
   - A recovered refusal is now answered as a refusal, still a 202 with its ID.

   `a_lost_reply_keeps_what_was_decided_for_every_request_under_a_key` sends the
   winner, a replay and a mismatch over HTTP, and checks that one write holds all
   three. While the lost reply is held, a real worker completes the execution.
   - With its settlement moved five minutes back by PostgreSQL time: 202, 202 and
     409, all naming the first execution.
   - With its job removed: 503 for all three.
   - Neither round queues another execution.

   With only written rows recorded, as before, the test fails because the replay
   names a second execution. Recovery still costs one lifecycle read per batch.
2. **Exact sizes.** `current_lifecycles_cost_one_statement_at_any_size` passes 1
   and 50 IDs and compares the exact executions returned. An absent ID is checked
   separately, outside the measurement.

```bash
scripts/postgres/with-test-postgres.sh -- mise exec -- \
  cargo nextest run --locked -p wyrd-sql --test integration --no-tests=fail -E 'test(current_lifecycles_cost)'
mise run dev:journey -- server_verification 'test(a_lost_reply) or test(a_keyed_input_schedules) or test(only_a_refused_commit) or test(an_enqueue_interrupted) or test(enqueue_refusals_fail) or test(a_key_names_one)'
mise exec -- cargo nextest run --locked -p wyrd-server-verification --lib -E 'test(submissions::)'
```

Results: 1 of 1, 8 of 8 and 1 of 1; the new journey also passed six repeated runs.
Clippy with `-D warnings` on the three changed crates, `fmt:check` and
`git diff --check` passed.
