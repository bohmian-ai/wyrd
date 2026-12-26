---
id: TASK-002
kind: implementation
status: review
spec: SPEC-verification-replay
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-005, REQ-006, REQ-007]
depends_on: [TASK-001]
---

# Recover the remaining graph decisions and exact terminal detail

Use the [merged worker and shared checks](TASK-001-selected-restart.md#delivery-order-and-shared-checks).
Extend its selected history across the [reconstruction inventory](../../../inactive/verification-engine/design/reconstruction.md#what-must-survive).
The [design](../design/notes.md) requires both next-work equivalence and
historical fidelity. The existing [outcome helper](../../../../crates/vala/vala-verify/src/engine/tests/worker.rs#L915)
normalizes durations and approval IDs. It cannot establish exact restoration.
Keep the same evaluator, history decoder and claim lifecycle. Queue publication,
hosted result delivery changes and new inspection endpoints are excluded.

## Acceptance

1. **REQ-002, 005, 006 — Scheduling.** From actual mutations through
   [Checkpoints](../../../../crates/vala/vala-verify/src/state.rs#L884)
   recover released and reused attempt occurrences, interrupted spend,
   settlements and sources, frozen fanout, speculative disposition and
   routing. Compare next runnable work, remaining limits and order after
   folding with uninterrupted evaluation. Vary flush grouping so a release
   followed by reuse cannot disappear. Reuse evaluation checkpoint tests
   for readiness rules. Exercise the changed continuation through the worker.

   **Evidence.** `worker::any_interruption_resumes_the_selected_pair` now also
   runs `scheduled()`: a fanout with two equal items, admitted and discarded
   speculation, a skipped step, an approval and an Agent check, under a budget
   that fits exactly. One item is refused capacity after its tool call was
   spent. The worker dies before acknowledgement, before selection and after
   selection at every revision. Where the selected state holds no unanswered
   attempt, the provider requests and tool sessions still to come, their
   order, spend, released attempts, scheduling decisions and outcome equal
   the uninterrupted run. An unanswered attempt keeps its spend and is
   retried under the next number.
   `progress::a_fresh_claim_makes_every_later_change_the_same` cuts the change
   sequence at every point, release and reuse included, and continues from
   stored bytes to the state of one uninterrupted claim.
   `progress::every_change_reads_back_as_the_live_state` varies the grouping.
2. **REQ-002, 006 — Suspended and external work.** Restore waits and explicit
   clears, approval occurrences and evidence IDs, ordered Agent turns and
   compaction replacements. Verify no repeated turn, resurrected wait or
   lost wakeup. Preserve evidence and File barriers. Recover tool receipts
   with original producer, order, lineage, charges and exact File identity.
   Drive a selected publication through a fresh worker. Verify the original
   receipt, zero repeated external calls or File writes, and rejection of
   changed arguments and same-digest substitutes. Extend the [state tests](../../../../crates/vala/vala-verify/src/state/tests.rs)
   across stored bytes. Check restored authority cannot widen and a revoked
   source blocks a new protected call with zero upstream requests while
   the selected receipt remains intact. Reuse existing
   Agent and hosted checks for unchanged policy.

   **Evidence.** `worker::a_suspended_execution_wakes_only_for_what_arrived`
   gives every claim a fresh worker. A claim with nothing new changes nothing.
   Evidence clears only its own wait, the approval ID and evidence ID stay,
   and each step is asked once. Turns and compaction replacements are in the
   cut sequence above.
   `worker::a_publication_outlives_its_worker_and_its_source` publishes a File
   through the live state and loses the worker. The next worker stores zero
   Files, does not ask for the draft again and keeps the exact receipt. With
   the source revoked the next step makes zero provider and tool calls and
   the receipt is unchanged.
   `state::a_call_keeps_its_original_publication` and
   `state::a_call_keeps_its_original_file` now also restore from selected
   history: the original call replays, changed arguments and a same-digest
   substitute conflict. Unchanged authority policy is covered by the hosted
   `recovered_authority_bounds_every_agent_tool` and
   `hosted_authority_grant_and_external_source_revocation`.
3. **REQ-002, 005, 007 — Terminal recovery.** Stop after actual terminal
   selection before settlement. With expired time and exhausted attempts
   recover the original decision without evaluation, provider calls or
   rebuilding from a mutable plan. Compare original and recovered values
   for the same execution without normalization, including result ID, times,
   order, skipped items, captured outputs, approval IDs, citations,
   provenance, nulls and omissions. Check a sanitized no-result failure
   produces no judgment. Inspection and recovery must agree.

   **Evidence.** `worker::a_selected_decision_is_delivered_exactly_as_it_was_made`
   withholds the result write after terminal selection, then claims with no
   time, no attempt left and another Verifier body. The delivered and the
   inspected values equal the one the dead worker held by `PartialEq` and as
   serialized JSON, with a skipped step, a `null` output, a compared `null`,
   an approval ID, provenance and a citation present. Nothing runs or is
   recorded again. This found one defect: `RequirementResult.actual` read a
   compared `null` back as absent. It now uses the decoder step outputs use,
   pinned by `execution::a_compared_null_is_not_a_missing_actual_value`.
   `worker::a_selected_failure_never_becomes_a_judgment` recovers a timeout
   with its original error and no result.
4. **REQ-001, 007 — Settlement.** Stall terminal persistence. Observe
   compute released at graph exit, renewal and claim capacity through
   selection and fenced settlement, and no stale settlement after lease
   loss. When cancellation or revocation wins during the stall, a late
   success must remain suppressed. Reuse unchanged runtime evidence for
   that guarantee. Extend [claim tests](../../../../crates/vala/vala-verify/src/claim/tests.rs)
   at the changed boundary. Retain the hosted result acknowledgement
   behavior. Use affected hosted Agent, publication and direct journeys
   where shared code changed. Reuse 001 selection proof unless invalidated.

   **Evidence.** `worker::a_slow_decision_keeps_its_claim_without_compute`
   stalls the append holding the decision past two lease lengths. Compute is
   free, the claim is held and renewed, and nothing is delivered or settled.
   Released, it settles once. After a cancellation, noticed or not, or a
   takeover, it is neither selected, delivered nor settled. `Claim` and the
   hosted acknowledgement are unchanged, so `claim/tests.rs` has no changed
   boundary to extend and its settlement and lease tests are reused.
