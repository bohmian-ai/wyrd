---
id: TASK-002
kind: implementation
status: complete
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-005, REQ-006, REQ-015]
depends_on: [TASK-001]
---

# Admit queued work within enforceable hosted limits

Extend 001's submit_history handoff through control/service, submissions,
scheduler and github_pull_requests under the [admission design](../design/notes.md#one-execution-through-storage).
Use [focused checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence).
Generalize 001's bounded graph at ExecutionBinding and TenantEvidence.
Reuse Vala's account, shared governor and existing plan arithmetic tests.
005 owns the group trigger and generation transaction.

## Execution record

Tested tree: the commit that adds this record, on `task/verification-storage/TASK-002`
from `c16b21986`. Journeys on the isolated path start a fresh server on the
renamed queue and assert `selects_progress()` first, so an ordinary store
fails them.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_verification 'all()'` | 248 passed, 2 skipped by the lane |
| `mise run dev:journey -- server_registry 'all()'` | 191 passed |
| `WYRD_TEST_PACKAGES="wyrd-server-verification wyrd-server-bifrost wyrd-server-analytics wyrd-sql" mise run test:wyrd` | 621 passed |
| `WYRD_TEST_PACKAGES="vala-verify vala-verify-history vala-verify-eval vala-verify-agent bifrost-oracle" mise run test:vala` | 701 passed, 31 skipped by the lane |
| `WYRD_TEST_PACKAGES="wyrd-runtime wyrd-dev-fixtures" mise run test:shared` | 75 passed |
| `fmt:check`, `lints`, `check:deps`, `check:tenant-isolation`, `lint:bifrost:file-lines`, `check:workspace-hack`, `git diff --check` | clean |

Failures corrected during the work:

- The first plan check of the reserved refusal read every reserved row of the
  tenant under stale statistics. The statement now locks each row by its own
  key, as activation does.
- The memory journey first allowed 4 MiB, less than two copies of its 2 MiB
  selected chain and one read window. It now allows 8 MiB. Its comparison
  allows two frames, the number the read may hold decoded at once.
- Two `bifrost-oracle` tests outside this slice failed. The bulk eligibility test
  shared a directory name differing only in case, which macOS merges. The
  cancelled preparation test allowed 400 ms of wall time. Both tests are
  fixed; no production code changed for them.

Corrected after the first review:

- A read of stored history charges its window and each decoded copy before
  allocating them. A returned frame carries its own charge, which passes to
  the chain that keeps it, so dropping the read cannot release it.
- A query past its deadline ends before it sends the rest of a batch that was
  already cut, and the wire bound measures the encoded frame.
- A cold handoff resolved one target per member in turn. It now makes one
  lookup, through the same cache.
- The lost-response, held-acknowledgement and shared-source cases were not
  tested at the instant that matters. Each now is.

Corrected after the second review:

- The wire bound left out the children of sparse unions and run-end columns,
  though Arrow slices both, so a frame of either could exceed it.
- The one lookup of a cold handoff called the target function once per
  member. It now reads the distinct Cards in one index scan and their fitted
  baselines in another, binding its tenant in the same statement.
- The held-acknowledgement test did not show that the withdrawn member's
  input arrived after its refusal. It now requires that input to be stored.

Corrected after the third review:

- The set-wise target read ignored a Verifier's status, so a pending, failed
  or expired one read as ready. It is now unavailable, as in the single read.
  The equivalence test covers all three and fails without the status check.

Run again after that correction:

| Check | Result |
|---|---|
| `test:wyrd` for `wyrd-sql` | 337 passed |
| `pg_verification_activation`, with the equivalence and seeded plan tests | 5 passed |
| `dev:journey -- server_registry 'test(pg_pull_request_reservations)'`, with the cold handoff at 1 and 50 | 7 passed |
| `fmt:check`, `lints`, `check:tenant-isolation`, `git diff --check` | clean |

Limits:

- A group admission still cannot enter the selecting queue: `admission_at`
  is required there and 005 owns the group transaction.
- An input staged for a reservation that then ends stays stored, selected by
  nothing.
- Handing off a pull request reads every uncached target in one statement
  and one wave, then activates or refuses in one statement each, at any size.
- Oracle cuts a plan batch of several rows into wire frames of at most 1 MiB,
  framing included, for every query. Sparse unions and run-end columns are
  measured and cut by the rows they send. A single larger row is sent whole,
  as are a dictionary before its first frame and the children of a dense
  union or view list, which Arrow writes whole for any slice. Cutting inside
  a run repeats its value in each frame.
- The set-wise target read states the readiness rule of
  `wyrd.verifier_readiness` again, because calling that function reads one
  Verifier at a time and this task adds no migration.
  `targets_read_together_agree_with_each_alone` fails if the two disagree.

## Acceptance

1. **REQ-001, REQ-003, REQ-005, REQ-015.** Extend the lost-response case
   in pg_queued_admission. Interrupt staging, commit and response separately.
   Only committed activation earns 202. Same-key retry across midnight
   preserves ID, bucket, authority and progress. Changed content conflicts.

   **Evidence.** `an_enqueue_interrupted_anywhere_activates_one_selected_execution`
   holds Scribe's history write, then loses the PostgreSQL commit by ending
   its backend, then holds the answer after the commit, reads the committed
   row from another connection and disconnects the caller. It fails if an
   answer or row appears before the commit, the row is not committed while
   its answer is held, a retry changes the ID, admission instant, authority
   or selected input, or changed content does not conflict. `a_retry_the_next_day_keeps_the_accepted_execution`
   compares the whole row and authority across UTC midnight, then finishes
   with only the two remaining model calls.
   `an_input_of_several_frames_waits_for_all_its_slots` fails if any frame of
   the refused input is stored. `activation_and_refusal_read_only_their_group` pins the
   plans over 100,000 rows and
   `activating_a_generation_costs_one_statement_at_any_size` the count at 1
   and 50. `a_refused_target_settles_without_an_input` keeps refusals truthful.
2. **REQ-005.** At the schedule transaction check rollback preserves the
   cursor and commit consumes the pinned window once. At the PR reservation
   boundary use pg_pull_request_reservations via
   `mise run dev:journey -- server_registry '<filter>'`. Race late input ACK against
   refusal, cancellation and supersession. No fabricated root, authority,
   runnable work or dispatch. Leave webhook redelivery to integration.

   **Evidence.** `a_scheduled_window_is_consumed_once_with_its_pinned_population`
   loses the schedule commit and fails if the cursor moves, work is queued,
   the window is used twice or a late observation is judged.
   `an_impossible_scheduled_occurrence_is_skipped` covers the permanent
   refusal and `a_scheduled_occurrence_selects_its_input_once` the
   transaction. `a_late_history_selects_nothing_for_ended_reservations`
   races held histories against closure and a new head, with an open pull
   request as control.
   `a_member_refused_before_its_acknowledgement_stays_refused` refuses one
   member as impossible and one whose Verifier is withdrawn while Scribe holds
   the acknowledgement. It fails if either selects an input, changes the
   authority its reservation held, is claimed or dispatches after the release,
   or its healthy sibling does not run, or if the withdrawn member's input is
   not stored in the end. `a_refused_reservation_invents_no_input_or_authority`
   checks authority, history, results, attempts and dispatches.
   `an_ended_reservation_never_selects_a_late_input` covers a late input
   after refusal, closure and supersession in SQL.
   `an_impossible_member_is_refused_beside_one_that_runs` runs a pull request
   execution to completion from its selected history.
3. **REQ-001, REQ-006.** At action_bound, check_bound and consumed_by run
   concurrent producers sharing one source and reading distinct others.
   Verify first-consumer attribution and independent fit. Exercise byte
   and fact limits including framing and reserved closure. Count no effect
   without room, reject impossible admission and distinguish bounded
   permanent failure from temporary deferral.

   **Evidence.** `concurrent_attempts_are_charged_for_what_they_read_first`
   runs eight producers over one shared and eight distinct files.
   `a_source_two_steps_share_is_owed_once` gives two concurrent Agents one
   source so large that charging it twice exceeds the byte maximum. It fails
   if either Agent or the execution does not complete.
   `every_kind_of_block_runs_within_its_maximum` runs extraction, code,
   concurrent Agents and both checks; a block without a maximum never runs.
   `a_full_history_ends_without_starting_anything` fills exactly 32 MiB less
   64 KiB, and separately 49,999 facts, and requires no model or tool call
   and `execution_history_exhausted` within the reserve.
   `work_past_a_maximum_ends_and_impossible_work_never_starts` covers an
   oversized answer and the 413 before anything is queued. Vala's account
   tests separate `Later` from `Never`; the memory journey shows pressure
   defers without spending an attempt.
4. **REQ-006, REQ-015.** Feed the hosted reader an in-limit selected chain
   with over 32 MiB of physical duplicate and losing frames. Keep the
   governor budget fixed. Assert completion without retaining the scan,
   charged copies and directories within budget and release only when
   outstanding work drains, including cancellation.

   **Evidence.** `a_history_is_recovered_in_memory_its_losers_do_not_change`
   stores more than 32 MiB beside a 2 MiB selected chain and recovers it in a
   fixed 8 MiB ledger, which refuses any larger charge. It fails if the peak
   grows by more than two frames over reading the chain alone, or if a refused
   read is not `Busy`. It drops a read while its caller holds two frames and
   fails unless exactly their bytes stay charged until each is dropped.
   `a_batch_is_refused_by_its_length_before_it_is_decoded` fails if a batch is
   decoded before its memory is charged.
   `every_frame_of_several_rows_is_within_the_bound` measures whole encoded
   frames of mixed, sparse-union and run-end batches, whole and sliced, and
   `a_cut_batch_stops_at_its_deadline_and_on_cancellation` fails if the rest
   of a cut batch is sent after either.
