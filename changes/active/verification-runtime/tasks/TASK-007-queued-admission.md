---
id: TASK-007
kind: implementation
status: done
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-007, REQ-010]
depends_on: [TASK-001]
---

# Submit every queued origin through one acknowledged handoff

[Design](../design/notes.md#behavior-through-the-extraction) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice)

Add `submit` to 001's handle. For [manual work](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L985),
[schedules and groups](../../../../crates/wyrd/wyrd-server-verification/src/scheduler.rs#L883)
and [PR reservations](../../../../crates/wyrd/wyrd-server-verification/src/github_pull_requests.rs#L820),
use `VerificationQueue` capacity and `VerificationRecording` receipts
in both hosts. Keep origin selection, producer reservations, reply
channels, [batched transactions](../../../../crates/wyrd/wyrd-server-verification/src/submissions.rs#L73)
and refusal status staging in the host. Route all origins through the
same handoff so they cannot disagree about when input is safe to run.

## Acceptance

1. **REQ-001, REQ-003, REQ-007** In memory reserve queue capacity
   before staging one owned input. Refusal releases unused capacity.
   Only the matching acknowledgement transfers custody once. Use
   [the held-input journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L3753)
   for cross-origin ordering. No runnable work before its own receipt.

   Evidence, working tree on the staged 006 index: `dev:test` passed 6 in
   `vala-verify` `engine::`, two new:
   `only_its_own_durable_input_makes_work_runnable` and
   `a_refused_submission_holds_nothing`. The held-input journey passed. By
   source, every origin queues through `Verification::submit`; `handoff`,
   the scheduler's `stage` and both `reserve` copies are gone. The boundary
   is generic, keeps the one boxed acknowledgement, and adds no wait, lock,
   task or payload clone. No benchmark was run. The changed Scribe lane
   regression, `outbox_unit::tests::queued_inputs_stay_off_the_history_lane`
   in `wyrd-testing --test scribe`, passed 1 of 1.
2. **REQ-003, REQ-010** Reuse [keyed HTTP admission](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L492).
   No 202 before commit. Disconnect after staging and observe the committed
   runnable ID before retry. The same scoped key and content return that ID.
   Changed content conflicts without replacement. Unkeyed calls stay fresh.

   Evidence, same tree: the linked test and
   `staging_refusal_recovers_the_same_enqueue_identity` passed. New
   `pg_queued_admission::an_enqueue_abandoned_after_staging_is_recovered_by_its_key`
   passed over a bound socket, reading the runnable ID before any retry.
3. **REQ-003, REQ-010** In [failed scheduled and group handoffs](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_groups.rs#L1610),
   rejection leaves the exact cursor or pending generation eligible.
   Retry commits it once with its execution through the existing batch.

   Evidence, same tree: `failed_handoffs_retry_without_consuming_source_work`
   passed 1 of 1 with strengthened assertions. The pending row's binding,
   generation and due time, captured before rejection, are unchanged after
   the Scribe refusal and after the failed writer transaction. The retry
   then consumes that row and admits exactly one execution for the
   scheduled binding and one for the group binding, under the staged IDs.
4. **REQ-003, REQ-010** Use the [PR fixture](../../../../crates/wyrd/wyrd-testing/tests/server_registry/pg_github_pull_requests.rs#L1388)
   in `server_registry` with real reserved IDs. Check eligibility after
   commit and a late acknowledgement following cancellation or refusal.
   Only eligible reservations may run. Preserve terminal ID and reason
   on retry. Check committed state independently of the reply.

   Evidence, same tree: `server_registry` passed 3. The linked refusal test
   moved to `pg_pull_request_reservations`, for the file size ceiling, and
   now covers a late acknowledgement and a redelivery. New
   `a_late_acknowledgement_never_revives_a_cancelled_reservation` covers
   cancellation. `interrupted_handoff_completes_the_same_fanout_after_restart`
   covers replay.
