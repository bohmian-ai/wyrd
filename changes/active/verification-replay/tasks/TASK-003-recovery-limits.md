---
id: TASK-003
kind: implementation
status: review
spec: SPEC-verification-replay
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009]
depends_on: [TASK-002]
---

# Bound queued effects and recovery through drain

Use the [complete facts and terminal values](TASK-002-graph-and-terminal.md)
to enforce the [approved limits](../spec.md#resource-limits) before effects
and across restart. Follow the [design](../design/notes.md) and
[shared verification scope](TASK-001-selected-restart.md#delivery-order-and-shared-checks).
Existing spend and output charges alone cannot establish encoded growth or
reserve closure. Use the existing evaluator dispatch, RunState, history
and shared memory owners. No new capacity service, physical cleanup,
hosted activation or performance sweep.

## Acceptance

1. **REQ-002, 008 — Growth and fit.** Compare actual selected bytes and
   logical facts at increasing depths with one large early value followed
   by small updates, flushed separately and coalesced. Account for the
   input, distinct additions, framing and final-only data. Repeated old
   payloads or grouping-dependent event counts fail. Check exact ordinary
   and total limits and one byte or event over each, including bounded
   File descriptors. Refuse impossible plans before activation.

   **Evidence.** `extent::a_history_grows_only_by_what_is_added` measures the
   stored frames after 1, 10 and 100 small updates behind a 1 MiB input. Each
   update adds only its own bytes and one header. One batch of them holds the
   same number of facts and is exactly the headers smaller.
   `extent::both_limits_are_exact` writes and reads 33,554,432 bytes and
   50,000 facts. One more of either is not offered, and is refused by the
   reader when another writer stored it.
   `account::ordinary_work_stops_where_the_reserve_begins` accepts a fact
   ending exactly at 33,488,896 bytes or 49,999 facts and refuses one more of
   either. The failure still fits, and a decision may fill the total limit
   exactly. `extent::a_file_takes_only_its_descriptor` admits 1 byte and 1 TiB
   Files at the same cost.
   `engine::work_that_can_never_fit_is_refused` stages nothing for an input
   without room for its outcome or for a fanout of 25,000, and accepts one of
   24,000 or one behind a condition.
2. **REQ-006, 007, 008 — Concurrent admission.** At the real effect boundary
   hold one admitted effect open while another fits alone but both exceed
   capacity. Exercise bytes and events independently. Observe no unauthorized
   dispatch, including when an outcome lacks a safe maximum. Follow charges
   through pending, frozen and selected states and restart without loss or
   double counting. When the held effect finishes below its maximum, admit
   work that fits only after the unused reservation is released. At permanent exhaustion stop effects and select a
   recoverable failure within the closure reserve at full ordinary capacity.
   Temporary pressure defers without spending an attempt or consuming closure.

   **Evidence.** `worker::steps_that_do_not_fit_together_run_apart` holds one
   Agent step at its provider for a full lease. A second that fits only alone,
   by bytes and by facts in turn, opens no tool session and sends no request,
   while a small step completes beside them. After the first settles below its
   maximum the second runs, once. `account::attempts_never_hold_more_than_fits_together`
   shows that the settled facts alone do not admit it, only the released
   remainder. `account::an_attempt_spends_its_own_room` and
   `account::a_restart_rebuilds_the_same_account` follow the charge from room
   to pending, frozen and selected, and rebuild the same total from history.
   `worker::an_execution_that_cannot_go_on_ends_with_a_failure` runs a step
   without a maximum, a history of exactly 33,488,896 bytes and one of exactly
   49,999 facts. No step starts, `execution_history_exhausted` is selected
   within the total limit, and a fresh worker delivers the same failure.
   `worker::memory_pressure_only_defers` checks that nothing starts, no
   attempt is spent and nothing is recorded, then completes.
   A maximum is what the execution scope declares and enforces. The in-memory
   scope declares one here. Hosted scopes declare none, so their effects are
   refused under these limits until hosted activation adds them.
3. **REQ-005, 009 — Memory.** Stream an in-limit chain with enough duplicates
   and losing candidates to exceed 32 MiB of physical input. Compare next
   action and invocation count with the clean chain. Observe actual shared
   charges and high-water bytes for retained frames, decoder, directories
   and transient buffers as loser volume grows. No retained loser collection
   or extra selected copies. Force pressure, cancellation and drain. Check
   partial state cannot dispatch, charges remain until outstanding work ends
   and return to baseline. Reuse the existing state charge assertions where
   they cover these lifetimes.

   **Evidence.** `worker::losers_change_neither_the_next_step_nor_its_memory`
   restarts among more than 32 MiB of losing batches and copies. Tool
   sessions, provider requests, spend and outcome equal the clean restart. The
   ledger's peak is the same among one or 60 losers per revision and at most
   one frame above the clean peak. `reader::only_selected_bytes_are_charged`
   shows the same at the reader. `reader::spare_capacity_is_charged` charges
   allocations, not lengths, for captured and arriving buffers. The reader
   charges its directories, joined copy and decoding too.
   `progress::a_waiting_attempt_goes_on_or_ends_with_its_writer` and the
   cancelled case of `steps_that_do_not_fit_together_run_apart` admit nothing
   after the lease is lost and return the ledger to zero.
   `calls::a_room_is_kept_until_its_work_ends` keeps the room of a dropped
   attempt until its host work ends. Output charges through settlement stay
   covered by the existing state and fanout charge tests.
4. **REQ-001, 002, 005–009 — Combined worker proof.** On the combined
   candidate confirm the real hidden-answer restart and terminal recovery
   under the final accounting rules. Verify direct calls and hosted snapshot
   consumers remain unchanged at affected seams. Use focused Vala tests
   locally and applicable selected CI or integrated journey results once.
   Reuse valid 001–002 results for untouched branches. Report gaps against
   the full approved revision at final change review on `main`.

   **Evidence.** `worker::a_restart_resumes_a_dependent_graph_from_stored_values_alone`,
   `worker::any_interruption_resumes_the_selected_pair`,
   `worker::a_selected_decision_is_delivered_exactly_as_it_was_made` and
   `worker::a_selected_failure_never_becomes_a_judgment` pass with their
   assertions unchanged. Direct execution has no checkpoints and hosted whole
   checkpoints have no limits, so neither reserves room. The hosted journeys
   `batched_checkpoints_recover_exactly_the_accepted_batch`,
   `retained_publications_keep_their_busy_attempt`,
   `deferred_engine_admission_requeues_without_spending_attempts`,
   `a_pending_approval_is_decided_once_and_resumes_the_same_execution` and
   `direct_execution_judges_inline_without_enqueueing` pass. No hosted path is
   activated, and no public surface, migration, dependency or read is added.
