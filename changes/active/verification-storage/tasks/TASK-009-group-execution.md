---
id: TASK-009
kind: implementation
status: complete
spec: SPEC-verification-storage
spec_revision: 2
requirements: [REQ-001, REQ-005, REQ-006, REQ-007, REQ-009, REQ-010, REQ-012, REQ-013, REQ-015]
depends_on: [TASK-005, TASK-007, TASK-007-remediation]
---

# Judge the group that the scheduler selected

005 admits a snapshot. The [selected runner](../../../../crates/wyrd/wyrd-server-verification/src/runner/selected.rs#L123-L141)
rejects its grouped claim as unreadable. Complete [group execution](../design/notes.md#1-evaluate-and-inspect-the-selected-group)
from that committed input through worker, settlement and authorized detail.
Keep scheduling and the selection digest unchanged. Follow [shared proof](TASK-001-hosted-restart.md#shared-proof).

## Acceptance

1. **REQ-001, 005, 007, 009, 013.** Extend
   [a_snapshot_holds_what_was_ingested_before_it_was_due](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_groups/selected.rs#L657).
   Let later evidence arrive after handoff. Interrupt the worker after a
   selected step and reclaim. Judge the original ordered slots, repeated
   references, supplied inputs even after refusal, missing values and
   named winning outcomes. Compare exact evidence on detail readback.
   No reselection, replay of a selected effect or private candidate.
   Only a later generation may include the new evidence.
2. **REQ-006, 007, 013, 015.** Share resolution between runner and detail
   outside the scheduling lock. At the reader, reuse a nested source across
   slots. Hold back a selected frame, then restore it under memory pressure.
   Missing data and temporary pressure defer without partial inputs,
   verdict or dispatch. Verify live charges cover buffers and decoded
   copies before retention and return to baseline through drain. Reuse
   005's separate five-minute incomplete-selection refusal.
3. **REQ-012, 013, 015.** Extend `a_selection_costs_one_statement_at_any_size`.
   Retain its locked selection ceiling. Capture the complete published
   detail request at 1 and 50 sources, including the initial one-statement
   history read and one batched selector read per nonempty level. Compare
   totals and waves at equal depth, check actual values and seeded pruning.
   A member-only probe misses the first read. Retain 004's live read limits.
4. **REQ-009, 010, 012, 013.** In the selected group fixture use
   [on_verdict_change](../../../../fixtures/cards/verify_in_real_time/refund.yaml#L15).
   Drive four successive snapshots of one group through the worker to
   settlement. Require passed, failed, failed, passed and exactly one
   dispatch each for the second and fourth executions only. Compare each
   dispatch's current and previous result IDs and verdicts. The fourth
   must refer to the third, even though the third sent nothing. Match all
   four published winners to their settled execution and result IDs.

Locally select the two named `server_verification` cases in
`pg_verification_groups::selected`, covering item 4 in the same snapshot
journey, and the reader gap. Reuse 001's generic takeover and 005's
scheduling matrix.

## Execution record

Tested tree: `13315aac3`, on `task/verification-storage/TASK-009` from
`9fcc5f70b`. The [round 1 repair](#repair-of-review-round-1) records its own. The journeys start a
server on the selected queue with the two private tables and assert that it
does. No ordinary server selects them.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_verification` selecting `a_snapshot_holds_what_was_ingested_before_it_was_due` | 1 passed |
| `mise run dev:journey -- server_verification` with exactly `a_selection_costs_one_statement_at_any_size`, `publication::a_page_costs_two_statements_at_any_size` and `reads::a_detail_costs_one_statement_whatever_its_history` | 3 passed |
| `mise run dev:test -- wyrd-server-verification 'test(groups::) \| test(history::) \| test(published::)'` | 15 passed |
| `mise run dev:test -- vala-verify 'test(claim::)'` | 21 passed |
| `mise run lints`, before the last edit to `selected.rs` | passed |
| `mise exec -- cargo clippy --locked -p wyrd-testing --test server_verification -- -D warnings`, after it | passed |
| `mise run fmt:check`, `mise run check:deps`, `mise run check:tenant-isolation`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check` | passed |

The snapshot journey, library tests and workspace lints ran before one last
edit, which changed only how the size journey measures its detail request.

The run was widened once. The publisher reads winning revisions with
`EndReader`, which is now generic, and details changed their handler. The two
neighbouring cost journeys in the second row would show a fault in either.
Both had failed in a run of 45 neighbours at once, on a publication wait and
on one extra look at a read cut, and both pass here.

Three other journeys in that run of 45 still fail, and are not repaired here:
`a_lost_worker_resumes_only_from_its_selected_history`,
`exactly_the_committed_lifecycle_is_published` and
`a_late_success_loses_to_whatever_ended_its_execution`. Each compares a
recorded nanosecond time with its published microsecond one.
`vala-verify/src/claim.rs` records `Utc::now()` untruncated, in code this
task does not change. They were not run on the base commit.

What was built:

- **One reader.** `groups/values.rs` resolves a pinned selection for both the
  selected runner and execution details, outside the scheduling lock. It reads
  each nonempty level in one statement and a source once, whichever slots or
  nested groups name it. It never selects.
- **Runner.** A grouped claim judges those lists. A source that cannot be read
  whole, or has no memory now, defers before anything is judged and spends no
  attempt. The execution's deadline bounds both. 005's five-minute refusal
  before admission is unchanged.
- **Details.** The resolved slots are served as the execution's evidence.
  Their memory, the history's and the outcome's stay charged until the
  response is encoded. An unreadable source answers
  `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE`.
- **Winning outcomes.** `vala-verify-history` reads only the requirement
  outcomes of a verified winning revision, charged before they are decoded.

Reads at 1 and 50 sources, one level deep, once the read cuts are cached. A
cut dropped by a late publication notice costs one PostgreSQL lookup first:

| Operation | Bifrost | PostgreSQL | Tenant connections | Waves |
|---|---:|---:|---:|---:|
| Selection under the lock, unchanged | 1 | 0 | 0 | 1 |
| Whole detail request: its history, then its sources | 2 | 0 | 0 | 2 |

The two detail statements run in sequence, because the second is written from
the selection the first returns. Each further nonempty level adds one.

The plan of the source statement has the same four scans at both sizes. Each
pushes down the execution IDs, the earliest selected ingest and the cutoff.
The input scan returns one row a source, and so does the join that keeps the
winning revisions. The same source's input was stored again three days earlier
and three days later, and neither scan of the history opens a file of those
days.

Where each acceptance item is proved:

1. `a_snapshot_holds_what_was_ingested_before_it_was_due` judges its four
   snapshots after a later turn arrived, and compares the evidence served with
   the turns and outcomes each one pinned. A refused source keeps its input.
   A stored result that no snapshot had named stays null. Only the snapshot
   handed off afterwards lists the late turn. Its second Service loses the
   worker while it parks on an approval after a selected code step. The next
   worker finishes on the original facts, and the step still has its one
   recorded attempt.
2. `a_nested_source_is_read_once_and_listed_wherever_it_is_named` and
   `a_selection_is_whole_or_deferred` cover nested reuse, repeats, a hidden
   input, winning frame and published end, pressure at three levels and the
   return to baseline. `many_sources_are_charged_before_they_are_kept` and
   `the_directory_of_many_ends_is_charged_while_it_is_held` cover the
   directories and published versions of many sources.
   `an_unpublished_input_defers_only_within_its_bound` covers both new
   deferrals.
3. `a_selection_costs_one_statement_at_any_size` holds the table and plan
   above.
4. The first journey also runs the refund Service: passed, failed, failed,
   passed. The dispatch table holds exactly the second and fourth. The fourth
   names the third's result and verdict. All four published winners match the
   queue's settled execution and result IDs.

Corrections made on the way:

- The source read first relied on a range of execution IDs to skip files. An
  ID derived from an `Idempotency-Key` does not follow time, so that range
  skipped nothing. The read now uses the selection's own range, with a day's
  margin at each end. The journeys send keyed requests to keep this covered.
- `a_selection_costs_one_statement_at_any_size` failed before it reached this
  task's assertions. It pinned `sequence` at scan column 3, and the history
  has it at 4. It now accepts the column at any position and still requires
  `= 0`.

Limits:

- A level's statement lists every source ID, so it grows with the group.
- The interruption is after a selected code step. It does not cover a model
  call or a tool effect, which 001 covers for any origin.
- The dispatch check reads the durable dispatch rows, not what the receiver
  was sent.
- Deferral under a hidden frame or memory pressure is proved at the reader and
  the outcome mapping, not through a running worker.

### Repair of review round 1

Tested tree: the commit that adds this section, on `843ea10f2`.

**Uncharged memory.** A selection of many sources could hold more than its
budget, because only payloads were charged. Now charged before they are made:

- `EndReader`: its map, its boxed chain readers and the map of answers. The
  answers come back in `Ends`, which owns their charge and only lends the
  map, so neither outlives the other. The lifecycle publisher uses the same
  reader. A page whose directory does not
  fit is halved, as one whose frames do not fit already was.
- `Pinned`: each source's entries in every map and list of its level and of
  the selection, and its text in the statement, before the source is named.
- `Level`: each published version, its error text included, before it is
  copied out of the batch. A repeated version gives its charge back. The
  published end is found in place, so versions are no longer cloned.

Every refusal is `HistoryError::Pressure`, which defers without an attempt.

**Test selection.** The `all()` row is gone. The named reader and
winning-outcome tests below replace it.

| Command | Result |
|---|---|
| `mise run dev:test -- vala-verify-history` selecting exactly `the_directory_of_many_ends_is_charged_while_it_is_held`, `a_judged_outcome_is_charged_for_what_it_keeps` and `an_end_is_read_from_its_selected_revision_alone` | 3 passed |
| `mise run dev:test -- wyrd-server-verification` selecting exactly `many_sources_are_charged_before_they_are_kept`, `a_nested_source_is_read_once_and_listed_wherever_it_is_named` and `a_selection_is_whole_or_deferred` | 3 passed |
| `mise run dev:journey -- server_verification` selecting exactly `a_snapshot_holds_what_was_ingested_before_it_was_due`, `a_selection_costs_one_statement_at_any_size`, `publication::a_page_costs_two_statements_at_any_size` and `reads::a_detail_costs_one_statement_whatever_its_history` | 4 passed |
| `mise run dev:lint` for `vala-verify-history`, `bifrost-oracle` and `wyrd-server-verification` | passed |
| `mise exec -- cargo clippy --locked -p vala-verify-history -p wyrd-server-verification --lib --tests -- -D warnings` | passed |
| `mise run fmt:check`, `mise run check:tenant-isolation`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check` | passed |

`many_sources_are_charged_before_they_are_kept` resolves 50 sources, half of
them refused with 16 KiB of error text. It is refused one byte short of its
directories, before anything is read, and one byte short of its peak. Each
refusal and the whole read return the ledger to zero. The test failed when
the source entries, the error text or the release of a repeated version was
taken out of the accounting in turn.

Limits: directory charges are upper bounds computed from entry sizes, not
allocator measurements. Refusal is proved at the reader. No running worker
was put under pressure.

### Repair of review round 2

Rustdoc for the fixture size in `many_sources_are_charged_before_they_are_kept`.
No code changed, so the round 1 repair's evidence, from `042a2b883`, stands.
`mise run fmt:check` and `mise exec -- git diff --check` passed.
