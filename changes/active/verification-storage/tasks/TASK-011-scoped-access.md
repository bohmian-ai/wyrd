---
id: TASK-011
kind: implementation
status: complete
spec: SPEC-verification-storage
spec_revision: 2
requirements: [REQ-001, REQ-003, REQ-011, REQ-012, REQ-015]
depends_on: [TASK-007, TASK-007-remediation]
---

# Grant output alone and count it across Oracle peers

007 established four logical identities. Complete [the administrator path](../design/notes.md#3-grant-and-enforce-scoped-sql-access)
and prove what a real peer returns. Keep the [grant example](../design/sql-grants.md)
in this packet until activation. Use [shared proof](TASK-001-hosted-restart.md#shared-proof).

## Acceptance

1. **REQ-001, 011, 012.** As a User administrator read `tenant_id` from
   `Principals::me`. Show the existing [ExecutionGrant mapping](../../../../crates/vala/vala-sql/src/queries/olap_catalog.rs#L109-L156)
   for summary, input, progress and output. Exercise the example through
   the real role binding for `bifrost_query:read` with a table scope and
   independent parent access. Check the example's IDs against the owner.
   A foreign tenant's UID or a physical UID must confer no execution rows.
   No wire, catalog, tool or role-default changes. Supply 012 with the
   same scoped setup for summary.
2. **REQ-003, 011, 015.** Adapt [the distributed reader case](../../../../crates/wyrd/wyrd-testing/tests/bifrost/oracle/distributed.rs#L2061)
   on the isolated path. PeerCluster uses WyrdTestCluster's shared
   PostgreSQL fixture. Select that store and both sources on producer,
   coordinator and executing peers. Keep the ordinary case. Require actual
   remote work and real writes spanning two parents. Keep the direct
   producer. Also run a queued claim on a worker-capable target sharing
   the store. For an authorized parent retain a distinct losing candidate
   beside the selected outcome. Hold back terminal publication, then
   release it. Derive expected IDs and counts from those writes. Compare
   both local and peer results over live and persisted rows. Neither
   candidate is visible before publication, only the winner afterward.
3. **REQ-011, 012, 015.** With output alone, read only winning outputs,
   never summaries, progress or private candidates. Check authorized IDs
   and counts before and after revocation. An uncovered join must refuse,
   and expressions, aggregates and pages cannot reveal another parent
   or tenant. Reuse 004/007's local matrix, diagnostic, stream revocation
   and receiver cost proofs. Keep the distributed differences here.

Use one focused role journey for item 1 if the peer setup cannot exercise
the User flow. For items 2–3 use the [serialized Oracle setup](TASK-007-remediation.md#execution-record)
with repository Postgres after migration, `-P journey --test-threads 1
--run-ignored=all --no-tests=fail --test oracle` and only the exact
affected case names. Plain `dev:journey` skips the ignored peer case.

## Execution record

Tested on the diff over `9d8a850b1f` that this commit holds. Items 1–3 share
one journey, `execution_grants::output_grants_show_only_winners_across_pods`.
Its four pods (two `bifrost-query`, one `direct`, one `worker`) share one
selecting store and both sources.

1. A User administrator reads `tenant_id` from `Principals::me`, defines the
   role and binds it at each right's table scope beside the parent. Summary,
   input, progress and output readers each see only their own records.
   Binding any of a foreign tenant's four UIDs is refused with
   `WYRD_SPEC_400_VALIDATION`. The physical UIDs of both tables bind, and the
   reader is still refused with `WYRD_VALA_403_QUERY_FORBIDDEN`.
   [The example](../design/sql-grants.md#grant-one-reader-outputs-alone) uses
   the IDs pinned by the owner's unit test in `olap_catalog.rs`. They were
   also recomputed independently and match. Its CLI commands were checked
   against the parser source, not run; the journey uses the same access API
   through the Rust client. `wyrd_testing::verification::ExecutionGrants` is
   the setup 012 reuses, already exercised here for `Summary`.
2. Expected execution and result IDs come from the writes. In a live round
   and a persisted round, the worker completes a queued claim while its
   lifecycle is withheld, and a losing outcome is stored beside it. A SYSTEM
   read confirms the selected digest, exactly one more revision and no
   lifecycle row. Neither candidate is visible before release, and only the
   winner is afterwards. Each check runs on peers (Analytical, a peer graph
   lease and peer body polls) and again from the worker. The live round also
   requires Scribe fragments on a producing pod and a local capture on the
   worker. With every other pod stopped, the worker alone returns the same
   persisted rows without peer traffic.
3. The output reader's kinds, counts and pages hold its parent's winners and
   nothing else. A summary read and a join to it are refused. A count of the
   other parent's outputs is zero for this reader and nonzero for an
   administrator. A division that fails for a reader of both parents
   succeeds here. Unbinding one parent leaves only the other's IDs, and
   unbinding output refuses the source, on peers and on the worker.

| Command | Result |
|---|---|
| `cargo nextest run --locked -P journey --test-threads 1 --run-ignored=all --no-fail-fast -p wyrd-testing --test oracle --no-tests=fail -E 'test(=execution_grants::output_grants_show_only_winners_across_pods)'`, through `mise exec` and `with-test-postgres.sh` after `db:migrate:all:inner` | 1 passed on the final tree |
| The same command, also selecting `test(=distributed::scoped_readers_query_only_their_parents_records_across_pods)` | 2 passed; only a temporary probe was removed afterwards |
| `mise run dev:test -- bifrost-oracle 'test(/oracle::verification::/) + test(/oracle::analytical::/) + test(/oracle::exec::tests::projection_and_routing/)'` | 30 passed |
| `mise exec -- cargo clippy --locked -p bifrost-oracle --lib --features test-support -p wyrd-testing -- -D warnings` and `mise exec -- cargo clippy --locked -p wyrd-testing --lib --test oracle -- -D warnings` | passed |
| `mise run fmt:check`, `mise run check:tenant-isolation`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check` | passed |

**Correction in Oracle.** The journey first failed with
`QueryExecutionFailed` on a grouped read of `executions` by a tenant whose
rows sit in one file. With one input partition, nothing ended the remote
stage below the published source. The planner sent the source to peers,
which cannot decode it (`PublishedExec is not a Vortex file scan`), and the
query failed after ten seconds. `PublishedBoundary` now merges directly below
each source in the distributed planning session, as `LiveUnionBoundary` does
beside live leaves. Peers still scan and the source stays on the
coordinator. The journey's read of the other tenant's summaries covers it.
No wire, codec, catalog or role default changed.

**Limits.** Persisted rounds rely on the flush and do not assert that Scribe
memory went unread. Workspace `lints` was not run on this tree, as the
maintainer asked.

### Round 1 repair

Tested on the diff over `ab79e088ee` that this commit holds, on base
`0d0c36c2ab`. Only comments in the journey changed after it ran.

- **F1.** A stage opened above the source, to broadcast or shuffle its rows to
  the other side's tasks, still shipped it. The distributed planning session
  now answers the planner's task-count question: a published source and
  everything above it runs as one task, so the planner drops any such stage.
  `PublishedBoundary` also merges the other inputs of an operator that reads
  a source, so peers still scan the joined table. An input already placed by
  a hash repartition is left alone, as it ends a stage of its own.
- **F1 regressions.** Both failed before the fix. The journey's output reader,
  also granted its own table of three persisted files, joins it without an
  equality so the history is the broadcast side. It failed with
  `QueryExecutionFailed` (`PublishedExec is not a Vortex file scan`). It now
  returns exactly three rows per winning output in each of two groups, on
  the Analytical path with a peer graph lease and peer body polls. An input
  or progress row, or the other parent's, would change those counts. The
  unit test `a_distributed_join_ships_the_other_table_and_never_the_source`
  plans a broadcast with the source on either side and a hash-partitioned
  join in the production planning session. It requires that no remote stage
  holds the source and that one reads the other table.
- **F2.** `refusal` fails when a query yields a row before its error. Round 2
  found it still read on after that row; see below.
- **F3.** `build_node` documents its errors.

| Command | Result |
|---|---|
| The journey command above, selecting `test(=execution_grants::output_grants_show_only_winners_across_pods)` and `test(=distributed::scoped_readers_query_only_their_parents_records_across_pods)` | 2 passed |
| `mise run dev:test -- bifrost-oracle 'test(/oracle::verification::/) + test(/oracle::analytical::/) + test(/oracle::exec::tests::projection_and_routing/)'` | 31 passed |
| Both `cargo clippy` commands above, and `mise exec -- cargo clippy --locked -p bifrost-oracle --lib --tests -- -D warnings` | passed |
| `mise run fmt:check`, `mise run check:tenant-isolation`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check` | passed |

**Limits.** An operator that reads a source runs on the coordinator, and a side
merged for it arrives there as one partition, as beside a live leaf. A
capped `LiveScribeExec` joined to a multi-task table may have the weakness F1
describes; that was not tested and is outside this repair.

### Round 2 repair

Tested on the diff over `f90d52e37f` that this commit holds, on base
`0d0c36c2ab`.

- **F2.** `refusal` returns an error on the first batch that holds a row and
  reads no further, so a stream that yields rows and never ends cannot stall
  it or pass as refused. The wait for a revocation to propagate polls again
  after such an answer, since the grant still holds until then. It must end
  on a refusal with no rows.
- **F4.** `PublishedBoundary::task_count` documents its errors. Its code is
  unchanged, so the Round 1 unit evidence stands.

| Command | Result |
|---|---|
| The journey command above, selecting `test(=execution_grants::output_grants_show_only_winners_across_pods)` | 1 passed |
| `mise exec -- cargo clippy --locked -p bifrost-oracle --lib --features test-support -p wyrd-testing -- -D warnings` and `mise exec -- cargo clippy --locked -p wyrd-testing --lib --test oracle -- -D warnings` | passed |
| `mise run fmt:check`, `mise exec -- git diff --check` | passed |
