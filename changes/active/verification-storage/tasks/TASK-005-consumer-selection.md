---
id: TASK-005
kind: implementation
status: complete
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-005, REQ-010, REQ-013, REQ-015]
depends_on: [TASK-002, TASK-004]
---

# Select and activate one cumulative group snapshot

Join 002's admission handoff to 004's source reads in scheduler and
[GroupPoller](../../../../crates/wyrd/wyrd-server-verification/src/groups.rs#L145-L248).
The real group trigger needs both. Follow the [consumer design](../design/notes.md#activation-and-acceptance)
and [focused checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence).

## Local verification for group selection

Use focused source selection tests for slots, ordering, ties, duplicate
collapse and cutoffs. Use only the affected pg_verification_groups cases
for the real due-group transaction, visibility, query cost and overdue
refusal. Reuse the scheduling fixture and control the due timestamp.
No general scheduler, admission, registry or end-to-end group suite.
008 follows the selected snapshot through evaluation and dispatch.

For local handoff, stop when the changed assertions and acceptance
entries have focused evidence and required checks pass. Use exact test
filters, combining related cases once. No `all()`, unfiltered journey
targets or family sweeps for routine task proof. If a mandatory gate or
a specific uncovered regression requires more, name it and use the
narrowest covering check. Reuse valid results on repair and review.
Keep cross-surface integration in 008.

## Execution record

Tested tree: the commit that adds this section, on
`task/verification-storage/TASK-005` from `c80412203`. The journeys of the
`selected` module start a server on the renamed queue with the two private
tables. No ordinary server selects them.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_verification 'test(/^pg_verification_groups::selected::/)'` | 5 passed, three runs in a row |
| `mise run dev:test -- wyrd-server-verification 'test(/^groups::/)'` | 8 passed |
| `mise run dev:journey -- server_verification` with exactly `pg_verification_groups::available_rows_form_expiring_group_snapshots`, `incomplete_snapshots_retry_then_error` and `failed_handoffs_retry_without_consuming_source_work` on the ordinary path, and `selected_progress::publication::one_highest_version_is_read_whatever_order_they_arrive_in` for the changed outbox notification | 4 passed |
| `mise run fmt:check`, `mise run lints`, `mise run check:tenant-isolation`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check` | passed |

The third row ran before the last corrections, which changed only unit test
fixtures and the `selected` journeys. No `Cargo.toml` changed.

What was built:

- **Selection.** Where the queue selects progress, `GroupPoller` reads the
  published lifecycles and the stored history in one Bifrost statement,
  instead of the recorded inputs, results and outputs. Slots, order and the
  snapshot digest are computed by the code both paths share.
- **Activation.** The selection is the group execution's admitted input. It
  goes through 002's `submit_history`, as a schedule's does, and its
  acknowledgement admits the execution and consumes the selected generation in
  one transaction.
- **Activity.** A supplied input with every frame acknowledged, a queued
  version with a result and a direct summary schedule their group. Their
  writer is notified only once that activity is recorded.
- **Unrecordable selection.** One too large to store is refused once and
  consumes only the generation it was selected from.

Failures corrected during the work, all in the journeys:

- A settled outbox does not mean the input was admitted: admission is offered
  just after the acknowledgement. The journeys wait for the row instead.
- Any publication drops a cached Oracle cut, so a measured read may refill
  one. The cost check rejects every other statement and passes only when a
  read asks PostgreSQL nothing.

Limits:

- History rows carry no group. An input no lifecycle names yet is found by
  comparing the execution IDs of its subject's inputs with those of its
  published lifecycles, so that comparison grows with the subject, not the
  group. Its payload says which group it was supplied to. A group column on
  `execution_history` would bound the read by the group, but the registered
  layout is approved without one, and changing it needs a spec decision.
- The read covers the revision headers of every source in the group. Payloads
  are read for the inputs no lifecycle names and, to order by a declared key,
  for the inputs of the subject the cutoff leaves.
- The incomplete journey withholds a winner's input. Missing outputs are
  proven at the reader.
- The isolated runner does not evaluate group executions. 008 does.

### Repair of review round 1

Tested tree: the commit that adds this section, on `4fb8794bd`.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_verification 'test(/^pg_verification_groups::selected::/)'` | 6 passed |
| `mise run dev:test -- wyrd-server-verification 'test(/^groups::/) \| test(/^history::/)'` | 11 passed |
| `mise run dev:test -- wyrd-server-outbox 'test(/^scribe_outbox::/)'` | 5 passed |
| `mise run fmt:check`, `mise run lints`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check` | passed |

- **F1.** The statement also reads the subject's inputs that no published
  lifecycle names, and their payloads say whether they are this group's. It is
  still one Bifrost statement and asks PostgreSQL nothing.
- **F2.** Every frame of a grouped input carries that input's activity, which
  is recorded only once Scribe acknowledged all of them.
- **F3.** A committed admission whose reply is lost is offered again, and a
  winner is selected while its acknowledgement is held.

## Acceptance

1. **REQ-001, REQ-005, REQ-013, REQ-015.** Drive a due group through
   pg_verification_groups under the scheduling lock. Interrupt before
   input ACK and commit. Verify rollback preserves pending generation,
   activation consumes only the selected generation, concurrent activity
   survives and lost-response retry creates no second execution.

   **Evidence.** `an_interrupted_selection_admits_its_generation_once` drives
   the real group pass. It has Scribe refuse the input, then terminates the
   database session of the admission before it commits. It fails if either
   admits an execution or changes the pending generation. Two schedulers then
   offer the same generation while another turn arrives. It fails unless one
   execution is admitted holding only the first turn, the turn's newer
   generation survives, and that generation selects both turns. Both
   commits lose their reply, so the queue writer offers each committed
   admission again. It fails if either retry adds an execution, changes the
   committed one or consumes the newer generation.
2. **REQ-003, REQ-010, REQ-013, REQ-015.** At source selection vary visibility
   and scheduling ACK around the exclusive cutoff. Check repeated slots,
   ordered IDs, missing values, staged inputs later refused, first ingest,
   duplicate collapse, result-ID ties and later cumulative inclusion.
   Private candidates never schedule activity. Verify qualifying input
   and summary ACKs do. Capture source query cost.

   **Evidence.** `a_snapshot_holds_what_was_ingested_before_it_was_due` lists
   five sources in two slots by a declared key: two winners stored twice, one
   waiting, one refused after its input was stored, and one whose end is
   acknowledged but not stored. It fails if the slots differ, the order or a
   missing result is wrong, an end ingested exactly at the due time is
   selected or one a microsecond before it is not, or the hidden end does not
   join the next snapshot once stored. It also fails if an unchanged snapshot
   is admitted twice or an earlier one changes. Before any lifecycle is
   published, the refusal's included, it fails unless a snapshot lists all
   five without a result.
   `only_an_acknowledged_input_or_summary_schedules_its_group` holds each
   acknowledgement in turn. It fails if a held write, an admission or a
   recorded candidate schedules the group, or an acknowledged input, winning
   summary or direct summary does not. It also fails unless the group,
   already pending for its input, selects the winner's result while the
   winner's acknowledgement is held.
   `an_input_missing_a_frame_schedules_nothing` has Scribe reject the first of
   an input's two frames and store the last. It fails if that creates or moves
   the pending generation, or if the same input wholly stored does not.
   `a_selection_costs_one_statement_at_any_size` selects 1 and 50 sources. It
   fails if a read makes a second Bifrost statement or a warm one asks
   PostgreSQL anything or takes a tenant connection, after a known lookup
   proves both are seen. One statement is one wave. The executed plan must
   restrict every scan of the group's lifecycles to the group, owner, subject
   and Verifier and return its 50 rows only, and every history scan to the
   subject and cutoff. The scan that finds unpublished inputs may read only
   execution IDs, and only the one unpublished input may give its payload.
   At the reader, `a_tied_ingest_selects_the_greatest_result`,
   `a_result_counts_once_at_its_first_ingest_before_the_cutoff`,
   `every_supplied_input_is_listed_whatever_became_of_it`,
   `an_input_counts_before_any_lifecycle_names_it` and
   `a_declared_key_is_read_from_the_stored_inputs` fail on a wrong tie, a
   repeat that moves a result, a lost input or a wrong key.
3. **REQ-013.** Hold selected detail incomplete at and beyond five minutes
   by PostgreSQL time. Require pending then one atomic snapshot-incomplete
   refusal without authority, evaluation or dispatch.

   **Evidence.** `an_incomplete_selection_is_refused_five_minutes_past_due`
   keeps a winner's input behind the cutoff. It fails if the group is refused
   or consumed 270 seconds past due, or if at 301 seconds it is consumed when
   the refusal cannot be written. It then requires one
   `WYRD_VERIFICATION_409_SNAPSHOT_INCOMPLETE` naming the source, with no
   authority, selection, stored input, result, claim or dispatch, and nothing
   selected again. `a_winner_without_its_whole_history_is_incomplete` fails if
   a missing input, step or last revision, or two different ends, is taken as
   whole.
