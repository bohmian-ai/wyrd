---
id: TASK-002
kind: implementation
status: review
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
| `mise run dev:journey -- server_verification 'all()'` | 247 passed, 1 failed, 2 skipped; the failure is the memory comparison corrected below |
| `mise run dev:journey -- server_verification 'test(selected_progress)'` | 16 passed, after that correction, which changed only the test |
| `mise run dev:journey -- server_registry 'all()'` | 189 passed |
| `WYRD_TEST_PACKAGES="wyrd-server-verification wyrd-server-bifrost wyrd-server-analytics wyrd-sql" mise run test:wyrd` | 618 passed |
| `WYRD_TEST_PACKAGES="vala-verify vala-verify-history vala-verify-eval vala-verify-agent bifrost-oracle" mise run test:vala` | 699 passed, 31 skipped by the lane |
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

Limits:

- A group admission still cannot enter the selecting queue: `admission_at`
  is required there and 005 owns the group transaction.
- An input staged for a reservation that then ends stays stored, selected by
  nothing.
- Handing off a pull request reads one target per distinct uncached
  Verifier, through the shared target cache. Activation and refusal are one
  statement each at any size.
- Oracle now cuts a plan batch of wide rows into wire frames of about 1 MiB
  for every query. A single larger row, and a view column, is not cut.

## Acceptance

1. **REQ-001, REQ-003, REQ-005, REQ-015.** Extend the lost-response case
   in pg_queued_admission. Interrupt staging, commit and response separately.
   Only committed activation earns 202. Same-key retry across midnight
   preserves ID, bucket, authority and progress. Changed content conflicts.

   **Evidence.** `an_enqueue_interrupted_anywhere_activates_one_selected_execution`
   holds Scribe's history write, then loses the PostgreSQL commit by ending
   its backend, then disconnects the caller during the commit. It fails if
   an answer or row appears before the commit, or a retry changes the ID or
   admission instant. `a_retry_the_next_day_keeps_the_accepted_execution`
   compares the whole row and authority across UTC midnight, then finishes
   with only the two remaining model calls.
   `an_input_of_several_frames_waits_for_all_its_slots` fails if part of an
   input is staged. `activation_and_refusal_read_only_their_group` pins the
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
   request as control. `a_refused_reservation_invents_no_input_or_authority`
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
   grows by more than two frames over reading the chain alone, if a dropped
   read or history keeps a byte, or if a refused read is not `Busy`.
   `a_batch_of_wide_rows_is_cut_into_bounded_frames` bounds the wire frame.
