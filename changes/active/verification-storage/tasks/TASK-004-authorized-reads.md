---
id: TASK-004
kind: implementation
status: complete
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-004, REQ-007, REQ-010, REQ-011, REQ-012, REQ-015]
depends_on: [TASK-003]
---

# Record direct outcomes and authorize both execution modes

Use the existing Scribe outbox at control/service/direct to write 001's
layout. Read those records alongside 003's lifecycle versions in the
[two read paths](../design/notes.md#which-record-answers-each-question).
Keep Vala's reader and Oracle's managed-source enforcement. Follow
[focused checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence).
Leave distributed and full caller journeys to 008.

## Local verification for recording and access

Use reservation and outbox tests for capacity, loss and release. Select
only the held-delivery case in pg_direct_execution for the real response
boundary. At the dedicated reader and Oracle source, use controlled records
and focused permission, visibility and query-cost cases. Reuse existing
authority, File and audit proof where unchanged. Do not boot a separate
server for every grant combination. Peer execution, complete caller
journeys and direct versus queued parity belong to 008.

For local handoff, stop when the changed assertions and acceptance
entries have focused evidence and required checks pass. Use exact test
filters, combining related cases once. No `all()`, unfiltered journey
targets or family sweeps for routine task proof. If a mandatory gate or
a specific uncovered regression requires more, name it and use the
narrowest covering check. Reuse valid results on repair and review.
Keep cross-surface integration in 008.

## Execution record

Tested tree of this table: `10ad01888`, on
`task/verification-storage/TASK-004` from `913452c13`. The
[repair](#repair-of-review-round-1) below was tested by itself. Journeys on the
isolated path start a server on the renamed queue with the two private
tables. No ordinary server selects them.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_verification` with `test(=pg_direct_execution::a_held_history_never_delays_the_reply)`, `test(selected_progress::visibility::)`, `test(selected_progress::reads::)`, `memory::a_history_is_recovered_in_memory_its_losers_do_not_change`, and, on the ordinary path, exactly `pg_verification_routes::details_preserve_retained_execution_evidence`, `details_preserve_visibility_and_read_authority` and `status_reads_audit_their_decisions` | 9 passed |
| `mise run dev:journey -- server_verification` with exactly `selected_progress::a_refused_target_settles_without_an_input`, `limits::a_full_history_ends_without_starting_anything`, `limits::an_input_of_several_frames_waits_for_all_its_slots`, `publication::exactly_the_committed_lifecycle_is_published` and `publication::one_highest_version_is_read_whatever_order_they_arrive_in` | 5 passed |
| `mise run dev:test -- bifrost-oracle 'test(/^oracle::verification::sources::tests::/)'` | 3 passed |
| `mise run dev:test -- wyrd-server-verification 'test(=published::tests::a_winner_without_its_history_is_unavailable) \| test(/^history::tests::/)'` | 3 passed |
| `mise run dev:test -- wyrd-server-outbox 'test(a_direct_pair_spends_its_reservation)'` | 1 passed |
| `mise run dev:test -- wyrd-runtime 'test(=outbox::tests::a_pair_is_refused_whole_when_one_fits) \| test(=outbox::tests::large_items_shed_on_bytes_before_items)'` | 2 passed |
| `mise run fmt:check`, `mise run lints`, `mise run check:tenant-isolation`, `mise run check:deps`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check` | passed |

The second row ran just before the last lint corrections: a boxed field, a
type alias and two `match` rewrites. Every other test and check covers the
final code.

What was built:

- **Direct.** The two existing outbox slots carry the input revision, then
  the outcome with one narrow lifecycle version. All share the execution's
  start as `admission_at`.
- **Dedicated reads.** One statement reads the published versions and the
  stored history. A published end answers by itself, once its recorded parent
  is authorized. Without one the same statement waits, open, while the queue
  row is read and authorized. The pair it selects is then folded from the
  rest of that statement.
- **SQL.** The four registered sources are derived from the private tables
  below the reader's row filter. Only SYSTEM may name a private table.
- **Grant reference.** [sql-grants.md](../design/sql-grants.md) is prepared
  text. 008 publishes it, because ordinary servers do not behave so yet.

Failures corrected during the work:

- The visibility journey first held a lifecycle batch before Scribe. An
  execution's history and lifecycle share one ordered outbox lane, so the
  Agent waited for its own progress. The journey now withholds lifecycle
  batches after acknowledging them, which delays only what SQL can read.
- The held-delivery case counted the queue under its old name, which the
  isolated store does not have. It now reads `wyrd.verification_queue`.

Limits:

- A published detail costs no PostgreSQL statement while the caller's
  authority, the tenant's SYSTEM principal and the table definitions are
  cached. A miss is one shared lookup each. A status read adds the approval
  and dispatch reads the budget leaves separate, where there may be any.
- A row that advances after the statement began can select a revision the
  statement does not hold. That read is refused as unavailable, like any
  incomplete selected history, and the caller asks again.
- A lane is ordered, so a stalled lifecycle batch delays the later history of
  executions in its lane. 003 chose the shared lane.
- When a direct outcome's frames are lost but its summary is not, `results`
  has its row, `execution_outputs` has none, and details are unavailable.
- Publications are served from their exact stored object. Declared File
  inputs name only a digest and size, and still resolve by those within the
  tenant.
- A source reads only the files and rows its execution, parent or, for inputs,
  admission filters leave. Any other filter reads every published history the
  caller's parents cover, since the history table holds no such column.
- How a distributed plan carries the derived sources to a peer is unproven;
  008 owns peer execution.

### Repair of review round 1

Tested tree: the commit that adds this section. It repairs F1 to F8 of
[review.md](../review.md).

| Command | Result |
|---|---|
| `mise run dev:test -- bifrost-oracle` with `test(/^oracle::verification::/)`, `test(/^oracle::live::tests::/)`, `test(/^oracle::profile::/)` and exactly the admission, SYSTEM-only and row-scope cases of `oracle::tests` | 44 passed |
| `mise run dev:test -- wyrd-server-verification` with `published::tests::`, `history::tests::`, `cache::tests::` and `control::service::inspection::tests::` | 9 passed |
| `mise run dev:test -- wyrd-runtime 'test(/^resources::/)'` | 24 passed |
| `mise run dev:journey -- server_verification` with `selected_progress::admission::` and exactly `limits::a_full_history_ends_without_starting_anything` and `limits::an_input_of_several_frames_waits_for_all_its_slots`, since a submission's stored input grew | 5 passed |
| `mise run dev:journey -- server_verification` with `selected_progress::visibility::`, `selected_progress::reads::` and exactly `selected_progress::a_refused_target_settles_without_an_input`, `pg_direct_execution::a_held_history_never_delays_the_reply`, `pg_deferred_evidence::publication_is_matched_retained_and_resumes_the_waiting_execution`, and three `pg_verification_routes` reads: `details_preserve_retained_execution_evidence`, `details_preserve_visibility_and_read_authority`, `status_reads_audit_their_decisions` | 10 passed |
| `mise run dev:journey -- server_registry 'test(=pg_github_delivery::a_code_review_report_becomes_one_check_and_one_comment_review)'` | 1 passed |
| `mise run fmt:check`, `mise run lints`, `mise run lint:bifrost:file-lines`, `mise run check:tenant-isolation`, `mise run check:deps`, `mise exec -- git diff --check` | passed |

The evidence publication, GitHub and ordinary route cases cover callers of the
record reader and review selection, whose signatures changed.

- **F1.** `execution_events` shows a publication's public fields. The stored
  object descriptors never leave the history.
- **F2.** Where the private tables answer, every named verification table,
  `evidence` and `approvals` included, needs its own grant. Ordinary servers
  are unchanged.
- **F3.** A frame is used only under the admission its lifecycle names.
  Versions that name two parents publish nothing.
- **F4.** An unprovable parent is logged and answered as an unknown execution,
  for administrators too.
- **F5.** Detail reads Bifrost first. See the budgets under Acceptance 4.
- **F6.** Both tables are read in execution order and joined as they arrive.
  Everything kept is charged to the query's memory pool, and a batch is
  emitted at 1024 rows or 4 MiB. The inner scans apply the caller's valid
  filters to rows as well as files.
- **F7.** A submission's activation keeps its key, request digest and
  accepted authority in the stored input, and SQL shows them.
- **F8.** Every added item has rustdoc.

The new checks found two defects that the first design would have shipped:

- The managed sources pruned files with the caller's filters but never applied
  them to rows, so a file's other executions were read and sorted. The plan
  check for F6 failed on it.
- A `UNION ALL` ordered by a literal tag did not plan while one branch was
  still only in Scribe. The live leaf forgot that a literal it absorbed is
  constant. It is fixed in `LiveScribeExec`, for every query.

### Repair of review round 2

Tested tree: the commit that adds this section. It repairs F5, F6 and F9 of
[review.md](../review.md).

| Command | Result |
|---|---|
| `mise run dev:test -- bifrost-oracle 'test(/^oracle::verification::sources::tests::/)'` | 7 passed |
| `mise run dev:test -- wyrd-server-verification 'test(/published::tests::/)'` | 2 passed |
| `mise run dev:test -- vala-verify-history` with exactly `lifecycle::tests::the_greatest_version_is_current_and_contradictions_are_refused`, since `latest` changed | 1 passed |
| `mise run dev:journey -- server_verification` with `selected_progress::reads::` and `selected_progress::visibility::` | 4 passed |
| `mise run dev:test -- wyrd-runtime 'test(/^resources::/)'` on `ebe1c570b`, for the `ByteLedger` overflow, with `a_refused_charge_returns_its_backing_grant` | 24 passed |
| `mise run fmt:check`, `mise run lints`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check` | passed |

- **F5.** Stored frames are no longer buffered. The statement returns lifecycle
  rows first and is paused while the queue is asked. Its frames then go
  straight to the history reader, which drops repeats and losers as they come.
- **F6.** The current version is found by sorting the group in place, with no
  second map and no copy. A version's text and the group's growing directory
  are charged to the query's pool before they are allocated.
- **F9.** `execution_events` has rows only for an ended execution whose
  selected history was validated. One refused or cancelled before activation
  has no row in any source; the dedicated read still reports how it ended.

The detail cost check failed intermittently on one Oracle table-cut lookup.
A flush announces what it published after it returns, which could drop the
cached cut between the warming and the measured read. The check now waits for
those announcements before it warms the caches. Every read it measures counts.

### Repair of review round 3

Tested tree: the commit that adds this section. It repairs what was left of F5
and F6 of [review.md](../review.md).

| Command | Result |
|---|---|
| `mise run dev:test -- bifrost-oracle 'test(/^oracle::verification::sources::tests::/)'` | 7 passed |
| `mise run dev:test -- wyrd-server-verification 'test(/published::tests::/)'` | 2 passed |
| `mise run dev:journey -- server_verification` with `selected_progress::reads::` and `selected_progress::visibility::` | 5 passed |
| `mise run fmt:check`, `mise run lints`, `mise exec -- git diff --check` | passed |

- **F5.** No live read makes a second Bifrost statement for its history. A
  selected history that is not whole in the first is unavailable.
- **F6.** An execution's identity is charged from the stored row before it is
  copied.

### Repair of review round 4

Tested tree: the commit that adds this section. It repairs F10 of
[review.md](../review.md) and changes only a test helper.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_verification 'test(selected_progress::reads::)'` | 3 passed |
| `mise run fmt:check`, `mise exec -- git diff --check` | passed |

- **F10.** Each measured detail read must again be answered as the warming read
  was, in status and body. Only a refusal's `instance`, which names the
  request, is left out of the comparison.

### Repair of review round 5

Tested tree: the commit that adds this section. It finishes F10 of
[review.md](../review.md) and changes only the same test helper.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_verification 'test(selected_progress::reads::)'` | 3 passed |
| `mise run fmt:check`, `mise exec -- git diff --check` | passed |

- **F10.** `instance` is removed only from a refusal. A successful body is
  compared whole.

## Acceptance

1. **REQ-001, REQ-004, REQ-015.** At the reservation boundary exhaust item
   and byte capacity separately. Include room for exactly one item when
   two are required. Observe immediate refusal before effects
   without partial staging. In the focused pg_direct_execution case hold
   delivery with capacity available. Verify response without persistence
   wait, lease, checkpoint or recovery reads.

   **Evidence.** `a_pair_is_refused_whole_when_one_fits` leaves room for one
   of two items and fails if the pair is admitted or keeps a slot.
   `large_items_shed_on_bytes_before_items` exhausts bytes with items to spare.
   `a_held_history_never_delays_the_reply` delays every WAL sync by three
   seconds. It fails if a warm reply takes half of that, issues a PostgreSQL
   or Bifrost statement, or queues anything. A cold request, a delivery that
   outlasts the wait, and a later detail read show each probe can fail.
2. **REQ-003–004.** Inspect actual writes for one logical input, outcome
   and narrow summary with matching identity and bucket. Inject delivery
   failure and check counted loss and reservation transfer or release
   through success, error and cancellation. Compare modes in 008.

   **Evidence.** `a_held_history_never_delays_the_reply` also reads the stored
   rows. It fails unless there is one input, one outcome following it and one
   summary selecting it, with one execution, digest chain and admission
   instant, and unless the details read back equal the reply.
   `a_direct_pair_spends_its_reservation_and_is_counted_when_lost` drops a
   reservation, retries a delivery and rejects one. It fails if a slot is not
   given back, a retried row is counted lost, or a lost write is not.
3. **REQ-001, REQ-007, REQ-010–012, REQ-015.** At control/service, inputs
   and results, pause admission and terminal publication independently.
   Verify live status and dedicated detail follow the queue under scoped
   SYSTEM access. Check sibling, incomplete and conflicting records,
   sensitive data, unknown parent, surviving grant after Card deletion,
   revoked access, tenant isolation and exact private File identity.

   **Evidence.** `inspection_follows_the_queue_and_sql_the_publication` keeps
   the admission and then the end out of storage. It fails if inspection lags
   the queue, SQL leads what is stored, or status or detail changes once the
   row is retired. It then removes one report's object while another execution
   holds the same bytes, and fails if the bytes are served for the first.
   `only_a_proven_history_is_served_to_its_parents_readers` fails if a sibling
   changes the answer, a wrong or missing selection or two different ends are
   served, an unknown execution, another parent's or another tenant's differ,
   a hidden read is not audited, a grant is lost with the deleted Card, or
   access outlives its revocation.
   `a_winner_without_its_history_is_unavailable` fails if a summary is served
   without its lost detail. `an_unprovable_parent_is_an_unknown_execution`
   fails if a missing, malformed or contradictory published parent can be told
   from an unknown execution, even by a reader allowed every parent.
4. **REQ-003, REQ-011, REQ-015.** At Oracle's source boundary exercise
   disjoint input, event, output and summary grants. Direct records follow
   delivery. Queued input requires published activation, progress validated
   terminal selection and detail a winning result. Check output-only access,
   denied physical access and filtering before expressions, joins, counts
   and paging. Preserve separate evidence and approval permissions and
   audit. Pin live and published costs. Prepare the grant reference.

   **Evidence.** At Oracle's source, over controlled rows,
   `each_source_follows_the_published_selection` fails if a source shows an
   execution too early, any row of one that ended before activation, anything
   of an unselected revision, or where a published File is stored.
   `misplaced_frames_and_conflicting_parents_publish_nothing` fails if frames
   of another admission are used or an execution with two parents is shown.
   `a_submission_shows_the_activation_it_was_accepted_with` fails if a keyed
   submission loses its key, digest or authority.
   `a_read_takes_and_returns_the_pools_memory` fails if a read outgrows its
   pool without a refusal, or keeps memory once it ends.
   `many_versions_take_and_return_the_pools_memory` fails if 2,000 versions of
   one execution are grouped in a pool that cannot hold them, or if a
   finished, refused or contradictory read keeps memory.
   `hidden_rows_reach_no_expression_join_count_or_page` gives a scoped reader
   expressions that fail on hidden rows, and fails if a join, count or page
   sees one. `each_source_needs_its_own_table_grant` fails if one grant, or
   parent access alone, admits another source, `evidence` or `approvals`. Through the server, the visibility journey reads
   `execution_outputs` with its grant alone, and fails if that reader reaches
   another source, a full reader reaches a private table, or a reader without
   `verifier:approve` decides an approval.
   `a_detail_costs_one_statement_whatever_its_history` reads 1 and 50
   revisions with the end withheld, published, and retired, and again with
   more than 32 MiB of repeated and losing frames stored. It fails unless
   each costs one Bifrost query, plus one queue lookup in the first state and
   no PostgreSQL statement or tenant binding in the others, all three answers
   are equal, and the plan restricts every scan to the execution. A separate
   queue lookup is the capture's control.
   `an_incomplete_live_history_is_refused_in_one_statement` selects a revision
   whose predecessor is not stored. It fails if that is not refused as
   unavailable, or costs more than one Bifrost statement and one queue lookup.
   Storing the predecessor is the control: the same read then finds an
   execution that has not completed.
   `a_claim_reads_any_history_in_one_statement` also reads
   `execution_inputs` through SQL by execution and admission. It fails if a
   scan lacks that predicate or opens a file of another admission day.
