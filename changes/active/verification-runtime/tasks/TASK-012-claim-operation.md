---
id: TASK-012
kind: implementation
status: done
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-004, REQ-005, REQ-007, REQ-010]
depends_on: [TASK-006, TASK-007, TASK-010, TASK-011]
---

# Drive a claim through durable delivery and fenced settlement

[Design](../design/notes.md#host-contract) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice)

Replace orchestration in [attempt](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1625)
and [conclude](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1740)
with one Vala operation per claim. Apply 011's decisions to authorized
preparation, 006's graph and 010's session-aware dispatcher. Drain work
and flush required state. For a selected result await its actual recording
receipt before settlement. Restore recorded selections directly to delivery.
Extend 007's queue contract with token-fenced settlement in both hosts.
This operation consumes an existing claim. Worker startup stays in 013.
Keep physical result construction, claim loop, renewal, batch commits
and downstream dispatch in the host.

## Acceptance

1. **REQ-001, REQ-004, REQ-005** Reuse the hosted cases with real PostgreSQL
   and Scribe. The [result hold](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L1409)
   rules out early completion. For [acknowledgement lost after acceptance](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L1498-L1553),
   preserve identical batch IDs and sealed bytes and exactly one durable
   summary and output. On [restart](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L3078)
   and [final-attempt reclaim](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L2288),
   preserve the selected ID, times and detail. Recorded failures stay terminal.
   For the judgment count, exercise real dispatch and observe one initial
   judgment and zero additional judgments on redelivery. Extend the existing
   cases where needed. [Scripted outcomes](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L793-L798)
   can prove settlement behavior but bypass execution.

   Evidence, `625cfd22b` plus the staged 002-011 and this working tree: the
   hosted run below passed 27 of 27, including
   `completion_waits_for_the_durable_result`,
   `lost_result_ack_replays_the_identical_sealed_batch_and_scribe_deduplicates`,
   `result_redelivery_is_idempotent_after_restart`,
   `terminal_failure_reclaims_without_reentering_the_engine` and both failed
   settlement reclaims. The reclaims now compare the whole sealed summary and
   output batches, so ID, times and detail are pinned on the final attempt
   too. `pg_claim_delivery::a_redelivered_result_is_judged_once` is new: an
   Agent check runs through the real engine and gateway against a counted
   model. The model had 1 request when the first settlement failed and still
   1 after the second claim completed, with an equal recorded selection and
   one retained summary and output.
   At the owner, `a_selection_completes_only_once_its_result_is_durable` and
   `a_superseded_claim_settles_nothing` prove the same through `Claim::run`
   over the in-memory queue, whose settlement checks its lease token.
   `a_lease_lost_while_building_the_result_delivers_nothing` loses the lease
   during result construction and observes no result and no settlement offer.
2. **REQ-005, REQ-007, REQ-010** Started work drains before compute
   is released. Reuse [claim capacity under pressure](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L2549)
   for pending delivery. Cover the remaining interval after receipt by
   holding settlement before the database write. Keep another eligible
   execution pending with all permits held. Observe renewal of the same
   token while that execution remains unclaimed. Release settlement and
   verify one committed outcome and the waiting execution claimed once
   capacity frees. Reuse 008 for the checkpoint barrier. The result path
   adds no request wait.

   Evidence, same tree:
   `pg_claim_delivery::a_held_settlement_keeps_its_lease_and_slot_until_it_commits`
   is new. With one slot and a 3-second lease, a statement trigger holds the
   completion before it locks a row. The result is already retained. After
   6 seconds the token is the same with a later expiry, and the second
   execution is `pending` with no attempt. After release the first commits
   `completed` once, before the second's claim commits, and each computed
   once. `held_persistence_bounds_queued_custody_by_claim_permits`,
   `deadline_terminal_waits_for_started_host_work` and
   `renewal_keeps_a_long_run_and_a_taken_token_cancels_it` passed. The
   checkpoint barrier cases moved from the host to the owner as
   `no_ending_outruns_the_required_revision` and
   `an_unaccepted_revision_never_settles_as_decided`.
   `Claim::run` owns the started host work, so losing the lease or being
   abandoned drops the graph at once and still drains that work before it
   returns or releases:
   `an_interrupted_claim_waits_for_its_started_host_work` at the owner, and
   `pg_claim_delivery::a_lost_lease_keeps_its_slot_until_started_host_work_ends`,
   where one slot keeps another due execution `pending` until the work ends.
3. **REQ-001, REQ-004, REQ-005, REQ-007, REQ-010** Use the [file readiness journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L1606)
   for real input preparation. Missing inventory exhausts retries with
   the correct error. Completing the upload during retry lets that
   execution finish. Use [scripted pressure](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L1704)
   only for the committed deferral and refunded attempt. Cancellation
   and timeout remain verdict-free. Inspect for one policy owner, no
   leaked SQL types or additional waits and a fence after required flush.

   Evidence, same tree: `inventory_readiness_preserves_execution_bounds`,
   `deferred_engine_admission_requeues_without_spending_attempts`,
   `cancellation_and_deadline_settle_without_a_verdict` and
   `terminal_failures_use_one_acknowledged_settlement` passed. By inspection
   `Claim::run` is the only place that chooses a claim's transition, and
   `vala-verify` names no SQL type or `wyrd-sql` dependency: the lease,
   completion and error are associated types the host fills.
   `a_recorded_decision_precedes_refusal_exhaustion_and_expiry` passed.

## Checks

- `mise run dev:test -- vala-verify 'test(claim) | test(engine::) | test(state::)'`:
  39 of 39.
- `mise run dev:test -- wyrd-server-verification 'test(state::)'`: 3 of 3.
- `scripts/postgres/with-test-postgres.sh` with `db:migrate:all:inner` and
  nextest over `pg_claim_delivery` and the named and affected
  `pg_verification_runtime` cases: 27 of 27.
  After the review remediation only `pg_claim_delivery` was rerun: 3 of 3.
- `dev:lint` on `vala-verify` and `wyrd-server-verification`,
  `lint:workspace:governance` against `HEAD`, `check:deps`, `cargo fmt --check`
  and `git diff --check` passed.

`dev:lint` covers libraries only, so test targets were compiled but not linted.

## Enclosing future sizes

REQ-007 diagnostic: `size_of_val` on unpolled futures over the in-memory
host, and `size_of` on the hosted future types, in `dev:test` (test profile,
macOS arm64), using temporary probes since removed.

| Future | Bytes |
|---|---:|
| `Claim::run` over the in-memory host | 4704 |
| `Claim::conclude` over the in-memory host | 3488 |
| `Claim::decide` over the in-memory host (1944 in 011) | 2408 |
| `Claim::run` over `HostedClaim` | 14936 |
| `HostedLease::attempt`, boxed once per claim | 16160 |
| `HostedLease::settle` | 2320 |
| `SubmissionQueue::settle` | 2344 |
| `ScribeRecording::record_result` | 584 |
| `HostedClaim::newest_revision` (10544 in 011) | 10544 |
| `HostedClaim::decisions` (3728 in 011) | 3728 |

`VerifierRunner::execute`, `runner::conclude` and `runner::flush`, measured
in 011, are gone. A claim still makes one boxed future, and its settlement is
borrowed, so an offer that is repeated copies nothing for a termination or
requeue; a completion is cloned into the group commit as before. The claimed
row is one shared allocation per claim, so its lease is exclusively borrowed
and keeps its settlement telemetry in a plain `Option`.

Every wait runs in a background claim: the state flush, outbox capacity, the
result receipt, the fenced settlement and its backoff. The runner already
made each one. Direct verify and submission paths gain none.
