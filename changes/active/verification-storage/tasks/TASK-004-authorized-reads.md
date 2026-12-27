---
id: TASK-004
kind: implementation
status: review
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

Tested tree: the commit that adds this record, on
`task/verification-storage/TASK-004` from `913452c13`. Journeys on the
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
- **Dedicated reads.** The queue row decides which record answers. With a row,
  its selected pair is read. Without one, one statement reads the published
  versions and the history they select, and stops at the first row when its
  recorded parent is refused.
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

- The published reader costs no PostgreSQL statement. The HTTP operation
  around it still asks the queue whether a live row exists, resolves authority,
  and reads dispatches and approvals where there are any, as the existing
  operations the budget leaves separate.
- A lane is ordered, so a stalled lifecycle batch delays the later history of
  executions in its lane. 003 chose the shared lane.
- When a direct outcome's frames are lost but its summary is not, `results`
  has its row, `execution_outputs` has none, and details are unavailable.
- Publications are served from their exact stored object. Declared File
  inputs name only a digest and size, and still resolve by those within the
  tenant.
- A source queried without an execution ID scans every published history.
- How a distributed plan carries the derived sources to a peer is unproven;
  008 owns peer execution.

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
   without its lost detail.
4. **REQ-003, REQ-011, REQ-015.** At Oracle's source boundary exercise
   disjoint input, event, output and summary grants. Direct records follow
   delivery. Queued input requires published activation, progress validated
   terminal selection and detail a winning result. Check output-only access,
   denied physical access and filtering before expressions, joins, counts
   and paging. Preserve separate evidence and approval permissions and
   audit. Pin live and published costs. Prepare the grant reference.

   **Evidence.** At Oracle's source, over controlled rows,
   `each_source_follows_the_published_selection` fails if a source shows an
   execution too early or anything of an unselected revision.
   `hidden_rows_reach_no_expression_join_count_or_page` gives a scoped reader
   expressions that fail on hidden rows, and fails if a join, count or page
   sees one. `each_source_needs_its_own_table_grant` fails if one grant admits
   another source. Through the server, the visibility journey reads
   `execution_outputs` with its grant alone, and fails if that reader reaches
   another source, a full reader reaches a private table, or a reader without
   `verifier:approve` decides an approval.
   `a_detail_costs_one_statement_whatever_its_history` reads 1 and 50
   revisions, live and then retired. It fails unless each detail costs one
   queue lookup and one Bifrost query, both sizes issue as many PostgreSQL
   statements, and the published plan restricts every scan to the execution
   and returns the expected rows. The lookup is the capture's control.
