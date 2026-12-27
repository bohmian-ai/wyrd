---
id: TASK-003
kind: implementation
status: complete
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
   `extent::every_limit_is_reached` writes and reads an open history of
   33,488,896 bytes and one of 49,999 facts, then closes them with a recorded
   failure at exactly 33,554,432 bytes and 50,000 facts.
   `extent::nothing_past_a_limit_is_offered` and
   `reader::nothing_past_a_limit_is_read` refuse one more of either, and refuse
   anything but the terminal decision in the closure reserve, in the writer and
   in the reader when another writer stored it. `extent::a_decision_is_last`
   refuses any revision after the decision, an empty one included, from the
   chain that wrote it and from the one that read it back, with room left. The
   reader refuses one another writer stored anyway.
   `account::ordinary_work_stops_where_the_reserve_begins` accepts a fact
   ending exactly at 33,488,896 bytes or 49,999 facts and refuses one more of
   either. The failure still fits, and a decision may fill the total limit
   exactly. `extent::a_file_takes_only_its_descriptor` admits 1 byte and 1 TiB
   Files at the same cost.
   `engine::work_that_can_never_fit_is_refused` stages nothing for an input
   without room for its outcome or for a fanout of 25,000. It counts every
   certain action and check: 24,999 members fill all 49,999 ordinary facts and
   are accepted, and one whole-Verifier assertion more is refused. A supplied
   array is frozen as one more fact that stores its items again: 24,998 items
   are accepted and 24,999 refused, nested selections included. One item is
   accepted 2 KiB below the ordinary bytes less its two copies' frame headers
   and refused at them, where only the headers do not fit. A step that reads
   `item.title` counts the same when every item has it and not at all when one
   or all lack it, since then no member runs; a check that reads it counts
   for exactly the items that have it. A graph
   whose paths rejoin twenty times is decided in one pass. Work behind a
   condition is not counted.
   Agents past their budget count as that many of the cheapest invocations
   any Agent of the Verifier could make: 25,001 members are accepted on a
   budget of 24,999 and refused on 25,000. The items such a fanout freezes
   count on any budget, in facts and in bytes, also when it follows another
   Agent step: such a step only has to settle. After one Agent, 25,001 items
   are accepted on a budget of 24,998 and refused on 24,999. A fanout that
   reads the output of an Agent step the budget stops is skipped and freezes
   nothing; one that reads its status, verdict or publications still does.
   An empty array is frozen whatever the step reads. The first iteration of a
   repeat counts even when its `until` can never be read: 25,001 such members
   are accepted on a budget of 24,999 and refused on 25,000. What reads a
   repeat's output counts only when its `until` is known before the run and
   holds for every member: 25,000 members after one that waits for no items
   to be `[]` are refused, and accepted when it waits for an output, status or
   verdict the run has yet to compute. An Agent step's output counts only when
   the budget covers every Agent the Verifier could run: 25,000 members after
   one that stops at its second iteration are accepted on a budget of 1 and
   refused on 2. A check that lacks a supplied value spends none of it.
   Iterations known before the run to be needed count, with
   their checks: 12,501 Agent members that each stop at their second are
   accepted on a budget of 24,999 and refused on 25,000, and 12,499 such Code
   members are accepted and 12,500 refused. Each member counts its own: when
   only the first stops at once, 12,500 Code members are accepted and 12,501
   refused, and a check counts the iterations of just the items it can read.
   One that may stop at its first counts once.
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
   A maximum is declared by the execution scope and enforced by the account:
   an attempt records only from its own room, and never takes free capacity
   for more. `worker::an_attempt_past_its_maximum_reaches_nothing_more` gives
   one Agent step fewer turns, tool calls, result bytes or source bytes than
   it uses. The provider receives no call whose turn has no room, the tool no
   run past its count, and no later step starts.
   `session::a_compaction_needs_room_for_the_call_it_precedes` stops the loop
   when a compaction took the last turn.
   `account::nothing_is_recorded_past_an_attempts_maximum` and
   `account::evidence_only_the_outcome_holds_is_owed` cover each kind of
   excess, including sources that only the outcome holds. Those are charged to
   the attempt that read them: of two running attempts, one given none or a
   byte too little is refused while the other's allowance is unused.
   `worker::no_step_reads_on_the_allowance_of_another` shows the same for
   concurrent Agent steps, and that none pays for what another read. The
   in-memory scope declares a maximum here. Hosted scopes declare none, so their effects are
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
   `reader::a_directory_is_charged_by_its_executions` charges a grouped read
   by its executions before any frame arrives, refuses it one byte short, and
   returns everything after refusal, cancellation and dropped results. Results
   are folded as they are taken, so no second directory holds them.
   `reader::compact_values_are_charged_as_decoded` charges a recovered state
   by what it occupies decoded, not by its encoded length.
   `progress::copies_of_a_compact_value_are_charged_as_decoded` does the same
   for the live state, the copies a restored run makes, which are refused
   before they are made when memory is short, and each copy of the terminal
   decision, and returns to zero after delivery.
   `worker::a_compact_input_waits_for_the_memory_it_decodes_into` defers an
   execution whose stored input fits the free memory several times and whose
   decoded input does not. It also defers one whose input is decoded and
   whose run has no memory for its copies: the run's copy, made where
   `RunState::restore_admitted` allows it, is counted and never made. Then the
   execution completes with one copy.
   `worker::a_draining_worker_renews_until_its_claims_end` returns the ledger
   to zero after a drain.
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
   checkpoints have no limits, which their types say, so neither measures,
   copies or awaits anything for admission. The hosted journeys
   `batched_checkpoints_recover_exactly_the_accepted_batch`,
   `retained_publications_keep_their_busy_attempt`,
   `deferred_engine_admission_requeues_without_spending_attempts`,
   `a_pending_approval_is_decided_once_and_resumes_the_same_execution` and
   `direct_execution_judges_inline_without_enqueueing` pass. No hosted path is
   activated, and no public surface, migration, dependency or read is added.
