---
id: TASK-001
kind: implementation
status: complete
spec: SPEC-verification-retirement
spec_revision: 1
requirements: [REQ-002, REQ-008, REQ-009, REQ-012, REQ-013]
depends_on: []
---

# Deliver a scheduled failure after removing its job

Start with [the scheduled delivery journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_operator_delivery/selected.rs#L374).
It proves delivery while publication lags. Today [claim and exhaustion](../../../../crates/wyrd/wyrd-sql/src/queries/operator_dispatches.rs)
join the queue and a foreign key prevents removal. Use the existing
dispatch for the identity and authority needed by [each attempt](../../../../crates/wyrd/wyrd-server-verification/src/operators.rs#L365).
Keep approval replay with 006 and actual expiry under cleanup with 008.

## Delivery order and shared evidence

The [design](../design/notes.md#proof-and-cutover) requires delivery proof
before schedule replay. Verify 001 on main before dependent rollout. Use
the [completed Stage 3 layout](../../../completed/2026/verification-storage.md) for
integration.
Confirm the actual owners and reusable evidence on main before delivery.

| Task | Input and independently reviewable result |
|---|---|
| 001 | A scheduled failure proves shared fenced completion and a self-contained dispatch. |
| [002](TASK-002-scheduled-jobs.md) | Use 001's isolated store and delivery to prove the common job with a real scheduled occurrence and binding read. |
| [003](TASK-003-submission-retries.md) | Use 002's enqueue operation for manual requests, writer uncertainty and the keyed input consumed by groups. |
| [004](TASK-004-group-decisions.md) | Use 002's binding and job operations for group selection, settlement and delivery. |
| [005](TASK-005-review-members.md) | Use 002's job operations for GitHub reservation, comparison and delivery. |
| [006](TASK-006-retained-access.md) | Use 001's independent dispatch status and Stage 3 published reader to inspect, cancel and replay approval after removal. |
| [007](TASK-007-switch-writers.md) | Bring 003–006 together. Install one migration and switch all producers and consumers with deletion still off. |
| [008](TASK-008-retire-jobs.md) | Use 007's ordinary installation for the deletion worker, production races and rebuild acceptance. |

Each merge keeps the ordinary server usable. Follow [REQ-009](../spec.md#persistent-changes-proposed-for-approval).
Build the **one** prospective migration outside the applied sequence on
isolated fresh stores. Extend that same source through the producer tasks.
Only 007 registers it. Use the existing [database fixture](../../../../crates/shared/wyrd-dev-fixtures/src/pg.rs)
and real owner paths. Prove the connected server sees the intended schema.
Land compatible refactors directly. Exercise incompatible changes through
isolated test composition until the switch. No parallel production protocol,
dual writes, new test server, runtime flag or edits to an applied migration.
007 must use the same owner implementations and journey assertions. If
isolation would require duplicate logic, keep the inseparable wiring in 007.
Use controlled removal only to isolate a consumer. It cannot prove
eligibility, deletion or timing.

001 owns the common completion operation for individual and batched
settlement. 004 and 005 consume it through 002's integrated job path.
They depend on 001 for that result, not on each other.
003–005 share admission and completion files and prospective SQL. Coordinate
those edits in merge order. 003 owns input confirmation, 004 owns what
happens once a group has selected its inputs. 005 and 006 share inspection
and approval fixtures. These are write conflicts, not dependencies.
Keep producer-specific decisions and their affected journeys with each owner.
Only 007 needs all four in one batch. Only 008 needs automatic deletion.

### Shared proof

Apply [REQ-012](../spec.md#retire-and-read-back) and [verification scope](../../../../TESTING.md#which-lane-do-i-run)
throughout. Each entry names the cheapest observation for a distinct
failure. Entries are acceptance criteria, not a quota of new tests or runs.
Credit equivalent coverage first. Extend an existing assertion only for a
gap. Share setup across entries. If one observation catches the same
regression, use it once. Record what a narrower check would miss before
expanding coverage.

- **Inspection** verifies ownership and removals in the actual diff.
  Do not add source-text tests. **Unit** cases cover changed pure decisions
  and in-process failures at their owner via `mise run dev:test`.
- **Integration** exercises only a real dependency needed for the assertion.
  For PostgreSQL select exact `wyrd-sql --test integration` cases via the
  [repository wrapper](../../../../scripts/postgres/with-test-postgres.sh)
  through mise. Keep the server out of isolated SQL checks.
- **Journey** covers a real caller, restart or handoff across owners that
  lower tiers cannot prove. Preserve required journeys and negative paths
  on each changed shipped surface. For Rust server cases use
  `mise run dev:journey -- <target> '<filter>'` with `server_verification`
  unless specified. It migrates ordinary stores first. Confirm [actual
  selectors](../../../../TESTING.md#named-tests). Missing fixtures, skipped
  cases and empty selections fail. Serialize Cargo on a shared target
  and users of a shared database lifecycle.

At each changed read measure the spec's statement and wave limits at 1 and
50 with StatementCapture, exact rows and a known hit. Check large seeded
EXPLAIN plans, index use and pruning. Account for waits. Inspect changed
and reused assertions. Run applicable formatting, lint, isolation, boundary
and generated-output checks. Use affected real journeys locally, credit
equivalent selected CI once and reserve combined results for 007–008.
No benchmarks. Append [execution evidence](../../../implementation-execution.md#execution-record)
to each numbered entry with revision, command, observed assertion or artifact
and limits. Link shared results once. Repeat only invalidated coverage.

## Architecture

The queue decides which completion won. The server records the winner's
producer effects in that same tenant transaction. Remove group exclusions,
PR extraction and Operator handling from the generic completion function.
The existing dispatch owns its frozen target, execution and owner IDs,
origin, subject, actor and accepted permission ceiling. Remove its queue
foreign key and both queue joins. Recheck current authority at delivery.
Keep lease fencing, batching, independent deadlines, at-least-once delivery
and nonblocking audit. Never send while settling the job.

## Acceptance

1. **REQ-002, REQ-009.** **PostgreSQL integration.** In the prospective
   migration replace the [completion function](../../../../crates/wyrd/wyrd-sql/migrations/20261220100000_verification_progress.sql#L98)
   and preserve grants. Extend [single and batch parity](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L3822)
   where a replay currently looks like an applied completion. Lose the
   completion reply and retry. Distinguish new winners, replays and stale
   leases. A stale item must not suppress a healthy neighbor.

   **Evidence** at `8688d69dade73ffb90769808c88a433b2c2ebd18`. This run
   also covers entry 2: 17 selected, 17 passed.

   ```bash
   scripts/postgres/with-test-postgres.sh -- mise exec -- \
     cargo nextest run --locked -p wyrd-sql --test integration --no-tests=fail \
     -E 'test(/^pg_verifier_executions::completion::/) or test(=pg_verification_activation::a_repeated_completion_keeps_its_dispatches_and_version) or test(=pg_verification_progress::only_committed_lifecycle_changes_are_published)'
   ```

   In `pg_verifier_executions::completion`, each case below passed on the
   installed schema and, as `*_after_retirement`, on the prospective one:
   - `a_batch_completes_many_executions_like_complete`: a repeat after a lost
     reply answers `Replayed`, a new winner `Applied` and a lost lease or
     another result `StaleLease`. Single and batch answers match. Stale items
     hold back no neighbor, even one for the same execution. Of competing
     results for one live lease the first is `Applied`, another result
     `StaleLease` and an identical one `Replayed`. The same batch sent while
     the winner is uncommitted waits, then wins nothing. The stored result and
     both dispatches belong to the winner.
   - `batched_and_single_completion_record_extracted_source_alike`: single and
     batch completions record the pull request source alike.
   - `group_snapshots_are_idempotent_and_react_in_settlement_order`: a replay
     never recompares a verdict. A group batch does not deadlock with a lease
     renewal that locks the same executions in the opposite order.

   `a_repeated_completion_keeps_its_dispatches_and_version` and
   `only_committed_lifecycle_changes_are_published` passed on the installed
   schema: a replay changes no dispatch or lifecycle version.
   `a_dispatch_outlives_its_removed_execution` checks that the old function
   signature is gone and its replacement has the same grants.

   Before the repair, the installed schema answered `Applied` for all three
   positions of the contested batch. With the repair but without its row lock,
   the concurrent repeat still answered `Applied`. The prospective function
   passed unchanged.

   **Cost** (REQ-012), same run, both schemas:
   `a_completion_batch_costs_the_same_statements_at_any_size` completes 1 and
   50 executions in a tenant seeded with 20,000 more and 5,000 bindings. Every
   completion answers `Applied`, so each measurement has a known hit.

   | Batch | Statements at 1 | Statements at 50 |
   |---|---:|---:|
   | Individual executions | 2 | 2 |
   | The same plus one group execution | 6 | 6 |

   PostgreSQL counts no sequential scan of the queue or bindings during the
   batch, including inside the completion function, and counts index scans.
   `EXPLAIN (ANALYZE)` of the context read, batch lock and completion shows no
   sequential scan. No table read or sort handles more rows than the batch.
   The sorts are intended: they fix lock order and pick the winner.

   Waits, from source against the base revision:
   - Statements run in sequence. The context read adds one round trip per
     batch. A batch of two or more that includes a group adds one more for the
     lock.
   - The context read waits only for a group's binding row, which the base
     also locked. The batch lock and the installed completion's row locks wait
     on the same queue rows the completion updates, in the renewal order.
   - The only callers are the runner's group commit and its single-settlement
     fallback, both background settlement of queued executions. Direct verify
     never reaches them.

   Limit: each group execution still costs three statements of its own, as on
   the base, because verdicts compare in settlement order. Failed verdicts also
   insert one row per reaction. Neither write cost is constant per batch.
2. **REQ-002, REQ-008, REQ-009.** **Same SQL fixture.** Extend
   [dispatch uniqueness](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L2095).
   Roll back a failed verdict, then commit and replay. Expect zero then
   one dispatch per frozen target with stable IDs. Remove the parent.
   Claim and exhaust without it, verifying attribution, isolation and
   sibling independence. Reuse [deadline and fencing cases](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L2831).
   A missing join result must not silently strand work.

   **Evidence**: the entry 1 run, in `pg_verifier_executions::completion`.
   - `failed_binding_runs_dispatch_each_distinct_operator_once`, both schemas:
     zero dispatches after rollback, one per distinct frozen target after
     commit, and the same dispatch IDs after replay.
   - `a_dispatch_outlives_its_removed_execution`, prospective schema: with the
     queue row deleted, a claim keeps the owner, origin, principals and
     accepted authority. One dispatch delivers while its sibling exhausts with
     the same attribution. Another tenant can neither claim nor exhaust them.
   - `dispatch_delivery_obeys_budget_deadline_and_fencing` and
     `expired_dispatch_deadline_fails_without_a_claim`, both schemas: attempt
     budget, lease fencing and deadline hold.

   Limit: the test deletes the queue row directly. No deletion worker exists yet.
3. **REQ-008, REQ-012, REQ-013.** **Delivery journey.** Use the scheduled
   failure above. Hold a pending dispatch, remove the completed job as
   a fixture and restart before the five-minute deadline. With the job
   absent, verify one authorized send and its status. Use the same
   parent-absent restart for [revoked owner](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_operator_delivery.rs#L2584).
   Revoke before the attempt, still inside the deadline. Require refusal
   and no send, so expiry cannot mask a missed permission check. A later
   grant cannot widen the original ceiling. Reuse [transient retry](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_operator_delivery.rs#L2416)
   for stable dispatch identity. Do not repeat the provider matrix.
   This proves independence, not production cleanup.

   **Evidence** at `0fa00c5ad1a14689ab1e44e50cf2f73a6b9a6f21`: 4 selected,
   4 passed. The two installed-schema cases passed again at
   `8688d69dade73ffb90769808c88a433b2c2ebd18`, which changes only the installed
   completion statement. The removed-job cases never run that statement.

   ```bash
   mise run dev:journey -- server_verification 'test(=pg_operator_delivery::removed_job::a_scheduled_failure_is_delivered_after_its_job_is_removed) or test(=pg_operator_delivery::removed_job::a_removed_job_still_bounds_its_dispatch_authority) or test(=pg_operator_delivery::revoked_owner_stops_the_retry_before_the_provider) or test(=pg_operator_delivery::retry_delivers_the_frozen_destination_after_an_edit)'
   ```

   - `a_scheduled_failure_is_delivered_after_its_job_is_removed`: after removal
     and restart, each of two held dispatches keeps its ID and sends one
     request. The delivery history serves the `delivered` attempt.
   - `a_removed_job_still_bounds_its_dispatch_authority`: after removal and
     restart, an owner revoked before the attempt and an owner granted access
     only after the failure are both refused with `authority_refused` on
     attempt 1. The provider receives nothing. That code rules out expiry.
   - `revoked_owner_stops_the_retry_before_the_provider` and
     `retry_delivers_the_frozen_destination_after_an_edit`: with the job
     present on the installed schema, revocation stops a retry and a transient
     failure retries under the same dispatch ID.

   The removed-job cases check that the connected server resolves only the
   prospective completion function. Transient retry was not repeated with the
   job removed.

   **Other checks** at `8688d69dade73ffb90769808c88a433b2c2ebd18`, all passing:

   ```bash
   mise run check:tenant-isolation
   mise run check:deps
   mise exec -- cargo clippy --locked -p wyrd-sql --lib --test integration -- -D warnings
   mise run fmt:check
   mise exec -- git diff --check 67e17bdf2..HEAD
   ```

   At `0fa00c5ad`, for crates unchanged since:

   ```bash
   mise exec -- cargo nextest run --locked -p wyrd-testing --lib --no-tests=fail -E 'test(/cell_tests::/)'  # 1 passed
   mise exec -- cargo clippy --locked -p wyrd-sql --lib --test integration -p wyrd-dev-fixtures -p wyrd-server-verification -p wyrd-testing --test server_verification -- -D warnings
   ```

   `cell_tests.rs` is an unchanged test moved out of `server.rs`, which is over
   the line ceiling and cannot grow to hold the fixture option.

   **Changed completion journeys** at
   `8688d69dade73ffb90769808c88a433b2c2ebd18`, in one run with the two
   installed-schema delivery cases above: 5 selected, 5 passed. Their
   assertions changed because replays no longer write and both paths call one
   function.

   ```bash
   mise run dev:journey -- server_verification 'test(/::a_completion_whose_reply_is_lost_settles_once$/) or test(=pg_verification_runtime::failed_group_commits_retry_as_groups) or test(=pg_verification_runtime::a_completion_without_its_flush_task_settles_alone_and_records_completed) or test(=pg_operator_delivery::revoked_owner_stops_the_retry_before_the_provider) or test(=pg_operator_delivery::retry_delivers_the_frozen_destination_after_an_edit)'
   ```

   - `pg_durable_verifier_work::selected_progress::settlement::a_completion_whose_reply_is_lost_settles_once`:
     the repeat after a lost reply runs and writes nothing, leaving one
     version, one result and one dispatch per reaction.
   - `pg_verification_runtime::failed_group_commits_retry_as_groups`: after the
     first batch fails, every run commits once and no claim settles alone.
   - `pg_verification_runtime::a_completion_without_its_flush_task_settles_alone_and_records_completed`:
     the claim settles its run alone, once, on the same attempt.

   Limit: these three run on the installed schema.

   **Left out of scope:** unrelated timing fixes were reverted. In
   `pg_verification_runtime.rs`, `published()` still panics if polled before
   the first publication, as it does on the base revision.
