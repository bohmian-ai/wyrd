---
id: TASK-001
kind: implementation
status: complete
spec: SPEC-verification-replay
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-009]
depends_on: []
---

# Resume the selected review answer in a fresh worker

Start with the [design's first result](../design/notes.md#first-working-result).
The [worker](../../../../crates/vala/vala-verify/src/engine/tests/worker.rs#L527)
currently supplies the last visible snapshot. Keep the first writer, real
consumer and selection proof together. Use the existing Vala recording,
queue and claim boundaries. In-memory resources control availability and
lease outcomes. Production Vala makes every replay decision.

## Delivery order and shared checks

Land 001 on `main` before 002 extends the validated chain to the rest of
the graph and terminal decisions. Then 003 uses the complete fact inventory
to enforce worst-case admission across concurrent effects. These are separate
review risks (ownership, fidelity and capacity). All touch live state,
history and worker fixtures. Serialize those edits and shared Cargo builds.
Do not split out a codec, fixture framework or final test-only PR.

Across all three slices keep standalone work isolated from hosted activation.
Limit partial coverage to exercised in-memory consumers. Never silently omit
unsupported facts, accept incomplete state or expose unfinished replay to
hosted callers. Keep existing snapshot journeys working. No hosted schema,
new public API, benchmark or release work. Include the approved packet and
its referenced initiative and archive changes by the first slice if still
untracked on trunk. Recheck the actual base before delivery.

For each slice use [focused verification](../../../../TESTING.md#which-lane-do-i-run).
`mise run dev:test -- <package> '<nextest expression>'` runs locked library
tests and fails on zero matches. Use exact selectors when needed. Record
[execution evidence](../../../implementation-execution.md#execution-record)
in the numbered entries, linking shared results once. Apply affected format,
lint, dependency and generated-output checks. Reuse [runtime evidence](../../../completed/2026/verification-runtime.md)
for unchanged paths. For shared changes verify the affected hosted and
direct journeys via `mise run dev:journey -- server_verification '<filter>'`
or equivalent selected CI evidence on the candidate. Confirm the actual
cases ran. CI supplies supported-platform coverage. No broad local gate.

## Acceptance

1. **REQ-001, 005, 006 — First worker restart.** Extend the real
   `a_restart_resumes_a_dependent_graph_from_stored_values_alone` path with
   `answer = 1`. Select the recorded `review` answer, discard live state
   and supply only a claim, bytes and resources. Hide the tail, then show
   a sibling alone. Observe unavailable deferral, zero effects, no new
   spend, graph attempt, progress or terminal result. Restore visibility
   with approval and time remaining. Only `publish` runs next and
   `announce` has zero attempts. Check execution identity, elapsed deadline, spend and
   ordered outcome against uninterrupted work. Count actual calls at the
   provider and tool boundaries across workers using the existing
   [dispatch resources](../../../../crates/vala/vala-verify/src/dispatch/tests.rs#L262).
   The [worker fixture](../../../../crates/vala/vala-verify/src/engine/tests/worker.rs#L68)
   records action starts and charges synthetic tool spend. Those counters
   alone cannot detect duplicate requests. A fabricated claim or a
   test-side replay decision cannot establish this.

   **Evidence.** `worker::a_restart_resumes_a_dependent_graph_from_stored_values_alone`
   runs the production `Dispatcher` and `review → sign-off → publish →
   announce` graph with an answer of 1, kills the worker after `review` is
   selected and proves its live state is gone. An older valid prefix and a
   sibling alone each defer `execution_state_unavailable` with no request,
   tool run, append, selection, attempt or result. Then only `publish` runs
   and `announce` has zero attempts. Provider requests (4), tool runs (2),
   spend and outcome over both workers equal an uninterrupted run, counted
   at the provider and tool themselves.
   `worker::a_history_continues_only_for_the_cards_it_was_admitted_for`
   changes the claim's Verifier and its subject apart. Each defers with zero
   effects, advances and results, and the admitted Cards then continue.
2. **REQ-002, 003 — Recording.** Follow [RunState](../../../../crates/vala/vala-verify/src/state.rs#L348)
   through actual incremental writes. Activation requires acknowledged
   input. Verify revision zero and multi-frame candidates against independent
   canonical vectors for the [approved identity](../spec.md#from-a-live-graph-to-a-selected-continuation) across supported
   platforms. Check stable scoped frame identities, no lease secrets and
   rejection of changed scope, root, predecessor or content. Stall a write,
   observe a single frozen batch, continued independent work and coalescing.
   Required selection precedes retry, defer and park. Retain approval wakeups.

   **Evidence.** `chain::revisions_match_independent_vectors` compares
   digests, frame splits and frame IDs of three revisions, one of them
   multi-frame, with constants computed by a separate Python program.
   `chain::every_bound_field_changes_the_identity` covers scope, root,
   predecessor and content. `engine::only_a_wholly_durable_input_is_selected`
   covers activation. `progress::every_change_reads_back_as_the_live_state`
   makes every kind of change, approvals and both endings included, apart
   and coalesced, and reads back the live state.
   `progress::a_held_batch_coalesces_and_never_repeats_old_facts` covers the
   stalled write, and `claim::no_ending_outruns_the_required_revision` the
   retry, defer and park order. No stored frame holds the lease token.
3. **REQ-004, 006 — Ownership.** Interrupt before acknowledgement, between
   acknowledgement and selection, and after selection. Require every frame
   acknowledged and the exact running, unexpired owner and predecessor for
   a one-revision advance. Drop append and selection replies separately.
   Compare retry bytes and identities, allow retry only at the authorized
   predecessor and stop on divergence. Race both reclaim orders with a
   healthy peer. After takeover a former owner observing its successor
   stops. Count one logical advance and no selected effect twice. A stored
   loser cannot become a predecessor. Unselected calls may repeat.

   **Evidence.** `worker::any_interruption_resumes_the_selected_pair` kills
   the worker at each of its five selections: before acknowledgement, before
   selection and after it. `progress::a_lost_reply_is_reconciled_into_one_advance`
   drops append and selection replies apart and together, comparing bytes
   and IDs. `progress::a_takeover_inherits_or_fences_the_advance` runs both
   orders beside a healthy peer and leaves the loser stored but unfollowed.
   In the reclaim-first order the queue itself receives the stale selection
   while its predecessor still matches, and refuses it.
   `progress::an_expired_unreclaimed_lease_cannot_select` delivers one after
   expiry without a takeover.
   `progress::divergence_and_refusal_stop_the_writer` and
   `progress::acknowledgement_alone_is_not_progress` cover the rest.
4. **REQ-005, 009 — Reader.** Exercise the shared history decoder at
   revision zero and multiple depths. Verify backwards to the exact input,
   fold once after clean completion and compare inspection with recovery.
   Accept reordered parts and exact duplicates, ignore siblings. Withhold
   an input or middle frame, fail after the final frame, interrupt under
   pressure, supply an unsupported version and conflict a selected copy.
   Even when all frames arrived before the stream failed, assert zero
   effects, advances, results and settlements before any successful retry.
   Check [each disposition](../spec.md#what-the-replacement-may-do), including
   final and expired claims, retained evidence, cancellation and isolation
   of healthy chains. Require the original chain after corruption. Discard
   partial buffers. Preserve the [hosted exhausted-claim behavior](../../../../crates/vala/vala-verify/src/claim.rs#L498).

   **Evidence.** `reader::every_depth_reads_its_exact_state` and
   `reader::a_defect_refuses_only_its_own_history` cover depth zero to two,
   reordering, duplicates, siblings, and 15 defects beside a healthy chain.
   `worker::an_unusable_history_defers_until_its_bytes_return` drives missing
   input, missing middle, failure after the final frame, pressure, newer
   format and conflicting copy through the worker, each on its own admitted
   execution whose first deferral has time remaining, with zero effects. The
   original bytes then continue it exactly while time remains and time it out
   without a call afterwards.
   `worker::inspection_and_recovery_refuse_the_same_interrupted_reads` fails
   one read at every depth and after the final frame for both readers, finds
   no memory kept, and compares their states once it succeeds.
   `worker::cancellation_outlasts_an_unusable_history` cancels during the
   deferral and during the read.
   `worker::an_exhausted_claim_waits_for_its_history` covers exhaustion.
5. **REQ-001 — Integration.** Inspect the resolved normal and isolated
   evaluation/history dependency graphs and actual worker call path.
   Preserve build isolation, static dispatch and boundary costs. Check
   changed waits and absence of added external reads. Cover hosted checkpoint
   compatibility with `batched_checkpoints_recover_exactly_the_accepted_batch`
   and `direct_execution_judges_inline_without_enqueueing` for shared paths. Confirm this merged worker
   result before extending coverage.

   **Evidence.** Candidate `aaf8b26d3`, the review repair, changes only
   `vala-verify`. On it `vala-verify` 66 and `vala-verify-history` 9 tests,
   both crates' `dev:lint` and `clippy --all-targets -D warnings`, `fmt`,
   `git diff --check` and the two journeys below passed. Every other result
   here is from `25780ebee`, whose other crates it leaves unchanged, or
   earlier: the `wyrd-spec` and
   `wyrd-server-verification` checks, `check:deps` and
   `check:workspace-hack` ran on `51a394dbb`, which differs only in the
   history reader's frame length check and its test.
   `dev:test -- <crate> 'all()'`: `vala-verify-history` 9, `vala-verify` 62,
   `vala-verify-eval` 100, `vala-verify-agent` 20, `wyrd-spec`
   `verification::` 72, all passed. `wyrd-server-verification` 161 passed
   under `with-test-postgres.sh`; without it the 26 `pg_*` cases stop on the
   unset database variable. `dev:journey -- server_verification` ran and
   passed `pg_durable_verifier_work::batched_checkpoints_recover_exactly_the_accepted_batch`
   and `pg_direct_execution::direct_execution_judges_inline_without_enqueueing`.
   `dev:lint` on those six crates, `clippy --all-targets -D warnings` on all
   but eval and agent, `fmt`, `check:deps` and `check:workspace-hack` are
   clean. Normal `cargo tree` for eval and history holds no Arrow,
   DataFusion, Parquet, `vala-drift`, server, SQL or Skald runtime crate;
   history gains `wyrd-runtime` for its byte ledger.

   Inspected: hosted recording resolves statically to whole checkpoints, so
   its read, write, reservation and wait order are unchanged and it captures
   nothing. It ignores the claim's Cards, which only selected progress checks
   against its admission. The only hosted edit renames its state read. Direct execution
   builds no `RunState`. No lock spans an await. No HTTP, SQL or Bifrost
   read, migration or registration is added.

   Ten deliberate breakages each failed a named test: acknowledgement
   taken as selection, a partial acknowledgement accepted, ownership
   ignored after a lost reply, divergence retried, a failed read folded, a
   release not captured, an older prefix folded, a sibling followed, and the
   digest or frame length check removed.

   The repair's breakages each failed a named test too: a failed read taken
   as complete, inspection reading past the failure, the queue's lease, token
   or expiry check removed at selection, a deferral spending an attempt, a
   restarted deadline, a cancelled row claimed again, and the admitted
   Verifier, subject or both unchecked. Work after a cancellation is stopped
   by both the claim and the state writer; the cancellation test fails once
   both guards are removed.

   The journey build needed one unrelated repair, committed separately:
   `Bindings.tsx` and `bindings.ts` are one path on macOS, so the console
   did not build there. `ui:check` steps pass (200 tests).
