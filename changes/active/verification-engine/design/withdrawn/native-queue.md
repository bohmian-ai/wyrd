> **Withdrawn.** This historical alternative is excluded from the [agreed design](../notes.md), specification and tasks.

# Native queue alternative · declined


[Final decision](hybrid.md#why-retain-the-queue). The alternative below
explains the obligations that would move with the queue.

## Separate three goals

| Goal | What would actually disappear |
|---|---|
| No synchronous recording SQL on direct verification | Already true on a warm path, including a multi-step graph. The graph still does real model, tool, File and permission work. Async writers still persist evidence. |
| No verification queue SQL | A Bifrost-owned ordered commit and ready index could replace the queue table, claims and renewal writes. The [proposed conditional append](bifrost.md) alone still uses PostgreSQL for receipts and stream heads. |
| No PostgreSQL dependency for queue or progress commit | Replace the authoritative Scribe batch fence, writer ownership and coordination clock for this path. The catalog and Iceberg can remain separate. Removing even cold Card, authorization and File metadata lookups would be a much larger project. |

Hiding the queue behind a Bifrost client would satisfy none of the performance
goals by itself. Evaluate durable submit latency, successful dispatches and
settlements per second, recovery safety and direct p99 under the same load.

## Where the current queue earns its cost

- [Submission](../../../../../architecture/wyrd-design.md#L2695-L2717) waits
  for Bifrost input then a batched queue transaction. That transaction
  resolves scoped retries and conflicts, and scheduled and grouped work
  consumes the correct cursor or generation. Two sequential acceptance
  boundaries are a real opportunity for consolidation.
- [Claims](../../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs#L387-L473)
  use bounded due and expired scans, skip competing locks, choose work,
  mint tokens and preserve the original deadline. The
  [tenant selector](../../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs#L708-L750)
  and scheduling rounds provide fairness. A compare-and-append operation
  on a known key cannot discover which of millions of keys is due.
- [Renewal and settlement](../../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs#L475-L538)
  already batch work. [Completion](../../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs#L3050-L3098)
  can compare with a previous group verdict and create durable Operator
  dispatch obligations in the same transaction. Losing that transaction
  can miss or duplicate a downstream action.
- [Revocation](../../../../../crates/wyrd/wyrd-auth/src/revoke.rs#L94-L124)
  cancels unfinished work in the principal transaction. The
  [admission lock](../../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs#L625-L654)
  closes the concurrent submit race. The [security contract](../../../../../architecture/wyrd-security-posture.md#L336-L348)
  requires revocation to commit without waiting for Bifrost. An async
  notification, cache check or mirrored cancellation event cannot substitute.

## A genuinely native design

Use the same server and one shared evaluator. Bifrost provides an optional
ordered partition with atomic append of a bounded group of related records,
conditional on the expected key versions, and a rebuildable ordered index
over the committed log. Verification defines the queue transitions, tenant
fairness, retry policy, deadlines and result semantics. Never teach Scribe
about Verifiers. Keep ordinary analytics ingestion outside this protocol.

1. One fenced writer per partition orders commands. Admit a queued run by
   committing its identity, input and ready transition together. In-memory
   state can be prepared speculatively. Dispatch and acknowledge only after
   the durable boundary. The caller receives 202. A matching retry returns
   the same ID. A conflicting retry cannot become runnable.
2. Apply committed transitions to an active-state map, a due-time ordered
   index and an expiry index. Select ready work from memory, never through
   Oracle polling or repeated history scans. Batch claims and persist
   attempt tokens before dispatch. Stale tokens cannot settle. Delayed
   retries, suspended work, release and cancellation change index membership.
   An input to one execution need not rewrite all its prior outcomes.
3. Run the same graph as direct verification. Commit facts necessary
   before dependent effects. End with a single ordered decision containing
   the selected terminal values, removal from runnable work and the durable
   obligations for reporting and dispatch. A lost reply is replayed by
   operation identity. Rebuild the public analytical index asynchronously
   if the contract permits. Replay pending obligations idempotently.
4. Restore from a bounded checkpoint of active coordination metadata plus
   the committed suffix. Preserve completed decision identity for retries.
   Rebuild timers, check ownership and time, and fence paused old writers
   before allowing new claims. A partition must not serve after losing
   commit authority. Local disk sync alone cannot select a winner across
   two isolated pods. Without another durable copy, permanent loss of the
   sole unpublished volume remains unrecoverable.

This replaces the earlier verification-specific partition proposal only as
a hypothetical database architecture. [Scribe shards today](../../../../../architecture/bifrost-design.md#L875-L899)
are pod-local CPU lanes. They are not exclusive partition leaders. A native
path would need a portable authority for ownership, fencing after partitions,
time, recovery and commit continuity. Reusing PostgreSQL for occasional
leadership or time coordination is a possible intermediate design, but a
lease alone cannot prevent a paused owner from committing to its own disk.
No claim of a PostgreSQL-free implementation follows from local batching.

**Placement is a hard constraint.** Co-locate related transitions within a
partition or coordinate across partitions. Partitioning by execution scatters
principal revocation and group verdict history. Partitioning by tenant
simplifies those cases but a hot tenant can saturate a writer. Identity
remaining in a separately committed database still prevents an independent
queue from satisfying same-commit revocation. A native replacement must
move the relevant authority into the same transaction domain or receive an
explicit change to that guarantee. A transactional outbox alone gives
eventual propagation. PostgreSQL-owned coordination timestamps, durable
admission, terminal delivery and the Bifrost acknowledgement contract also
need explicit decisions before any such change.

## Where a performance gain could come from

A warm indexed claim can avoid a database round trip for selection. Durable
dispatch still pays for ordering and commitment. In a simple submitted run,
a native admission could replace the input ACK followed by queue acceptance
with one durable commit. A native terminal command could similarly combine
result selection, queue disposition and durable publication obligations.
This moves work off the critical path only if asynchronous publication is
allowed. It does not remove the cost of writing evidence or handling retries.

Compare the present indexed batched queue, proposed conditional appends
with that queue, and a native partition under equal crash guarantees.
For each partition, if B commands commit per group, the sustained group
interval is T seconds and each successful run consumes C commands including
claims and retries, ideal queue capacity is B / (T × C) runs/s before
resource limits. Separately the caller pays for sequential durable barriers.
Test a hot tenant, skewed deadlines, held model capacity, a lost submit
reply, interrupted settlement, revocation racing admission, and recovery
of a full active set. Count durable successes, direct refusals and loss,
p50/p99, CPU, bytes per execution, failover time and drain. Neither generic
OLTP nor another product's throughput is a numeric baseline.

[Restate's partition and log roles](https://docs.restate.dev/server/clusters)
illustrate recoverable processors. [TigerBeetle's batched requests](https://docs.tigerbeetle.com/coding/requests/)
illustrate how independent commands share durable work. Neither establishes
that a new Bifrost queue will outperform the current Wyrd implementation.

**Disposition.** The [hybrid architecture decision](hybrid.md) retains
PostgreSQL queue coordination and declines a native queue in this change.
No dual writing, migration or replacement of authority is approved.
