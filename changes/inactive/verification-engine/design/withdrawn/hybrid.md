> **Withdrawn.** This historical alternative is excluded from the [agreed design](../notes.md), specification and tasks.

# Bifrost hybrid architecture decision


Final design rationale for [both workflows](../notes.md) at `d7d81b501`.
This document resolves the choice between [native queue ownership](native-queue.md)
and the [conditional append contract](bifrost.md). It does not approve a
schema change, a new durability wait or a production deployment.

## Decision

Build a **narrow transactional capability in the append-only warehouse**.
Keep the current Scribe WAL, PostgreSQL group fence, Oracle and Forge.
Order writes only for opted-in keys. Expose checked reads of a committed
range. Keep the indexed verification queue in PostgreSQL. Do not build a
second durable row store, a general SQL transaction manager, an embedded
database, a distributed partition scheduler or application WAL replication.

This target is hybrid in one specific sense. It supports an atomic
read-condition-and-append operation on one key and analytical queries over
the same retained facts. It does **not** offer general OLTP, immediate
arbitrary point reads, secondary indexes over mutable rows, multi-key
serializability or instantaneous parity between transactional and analytical
reads. If Bifrost must independently replace the queue, this feature is
insufficient. That would require another product decision.

## Why this is the smallest useful boundary

| Architecture | What it buys | Deciding cost |
|---|---|---|
| Keep current ordinary writes only | No new write coordination. Good for independent observations and best-effort direct recording. | A query may omit an accepted tail. Expiring transport identities cannot enforce one permanent successor per key. |
| **Conditional append with existing group fence** | A durable predecessor check across Scribe pods. One authoritative batch for a key and revision. | One small head change per accepted ordered batch and bounded key lifecycle management. Keeps PostgreSQL in the commit path. |
| Native partition owner with a WAL and in-memory ready indexes | Could combine queue admission and storage, and select runnable work without a database call. | Requires exclusive writer failover, a trustworthy clock, index reconstruction, hot-partition control and a new authority model for revocation, scheduling and settlement. |
| Full row engine plus analytical copy | Indexed transactions and broad analytics can be tuned independently. | Additional durable representation, synchronization, recovery and storage costs with no established need for arbitrary row mutation. |

[Snowflake hybrid tables](https://docs.snowflake.com/en/user-guide/tables-hybrid)
use a primary row store and asynchronously populate an analytical copy.
[TiFlash](https://docs.pingcap.com/tidb/stable/tiflash-overview/) asynchronously
maintains columnar replicas and validates read progress. Borrow the explicit
freshness boundary. Wyrd has no requirement for a second full durable layout.
[FoundationDB](https://www.foundationdb.org/files/fdb-paper.pdf) separates
transaction ordering, conflict resolution, logging and storage. Those jobs
still exist when moving commit authority out of PostgreSQL.
[TigerBeetle](https://docs.tigerbeetle.com/coding/requests/) shares persistence
cost across operations. [PostgreSQL also groups WAL syncs](https://www.postgresql.org/docs/current/wal-intro.html).
Compare equivalent durable outcomes, not a memory lookup against a commit.

## Write once at the producer, serve two access patterns

```text
ordinary facts ───────────┐
                           ├─ Scribe admission → grouped WAL sync
ordered changes + expected ┘                         │
                                                    ▼
                                existing PostgreSQL group transaction
                                • batch receipts for accepted appends
                                • predecessor check and advance for ordered keys
                                                    │
                                   commit → acknowledge or reconcile
                                                    │
                     live rows → staged files → published objects → Iceberg
                         └──────────── Oracle pinned queries ────────────┘
```

This shows logical custody. Hot publication may skip local staging.
The [existing WAL](../../../../../architecture/bifrost-design.md#L766-L797)
and Parquet pipeline still write bytes during staging, publication and
compaction. There is no second application submission of a payload.

1. **Ordinary traffic.** No new key allocation, metadata update, preflight
   query or transaction for telemetry, bulk ingestion, audit, gateway or
   direct verification. Keep the existing array insert on ordinary-only
   groups. The same physical volume can still experience contention.
2. **Ordered traffic.** Accept one authenticated tenant, immutable table,
   stream key, expected revision, stable operation ID and bounded ordered
   entries. One Scribe group can hold unrelated keys. In its existing
   transaction select one winner per predecessor, insert its receipt and
   advance its head together. A losing local WAL record cannot become
   visible on restart. Distinguish conflicts, exact retries, busy keys and
   unknown outcomes. Reconcile ambiguity before retry. A busy key cannot
   be allowed to hold the whole group or trigger a loop of group rollbacks.
   [Current conflict handling](../../../../../crates/vala/vala-bifrost-redux/src/scribe/shards.rs#L4980-L5040)
   does not establish that property. First-create races need explicit
   coverage alongside existing-key conflicts.
3. **Read a known commit.** The receipt identifies the accepted revision.
   Validate the bounded authorized range through it using a single set
   query per attempt and ordered incremental decoding. Check identity,
   counts, sequence, ordinals, payload validity and the terminal status.
   Return complete data or an unavailable/error outcome. Never treat a
   missing acknowledged value as an empty result. No new SQL read of
   PostgreSQL on each warm Oracle request. A client without a known
   upper bound cannot use ordinary SELECT to prove freshness.
4. **Analytical reads.** Keep today's [published cut plus captured
   sources](../../../../../architecture/bifrost-design.md#L820-L872).
   Preserve filters at the source before user predicates, aggregation,
   counts and export. No freshness wait on an unrelated analytical query.
   Indexes and projections can lag. They never authorize new work.
5. **Failure.** A retained WAL plus accepted fence survives restart.
   [Receipt retirement](../../../../../architecture/bifrost-design.md#L1247-L1268)
   is independent of logical key lifetime. A lost response after commit
   must resolve against the original entry. Loss of the sole unpublished
   volume can still destroy accepted data. A head is not a backup. No
   acceptance when the required fence authority is unavailable.

## The cardinality constraint changes the design

A permanent head for every historical execution would recreate much of the
sprawl we are trying to remove. At an illustrative 1,000 new queued runs/s,
that would create 86.4 million heads per day. With a 60-second mean live
lifetime, the mean live set is about 60,000. Neither number is a workload
measurement. The difference is why transport receipt expiry cannot double
as key retirement.

**Use explicit lifetime for short-lived ordered keys.** For this workload
bind a stream to an immutable creation generation carried in its stable
identity. The generic storage owner permits first creation only in an
open generation. Existing keys may keep advancing after that generation
closes to new keys. Close a stream with a final conditional batch. Keep
its sealed head until creation is irrevocably closed for its generation,
then retire completed heads in bounded background work. Persist a monotonic
closed-generation watermark per tenant/table scope. Check creation against
that fence atomically, including late transactions already in flight.
Never recreate a missing old key. Reconcile old retries from retained
records or defer. No silent reassignment to a fresh generation.

The producer must keep retries bound to the original identity, including a
lost first response, and must arrange closure of abandoned, cancelled and
never-activated streams. Admission must distinguish an uncommitted input
from a runnable job. A final result choice can precede queue settlement.
Seal only when no more history is needed. Budget open, sealed-but-uncollected
and orphaned keys. Live keys alone underestimate the total. At steady
rate λ, a creation window of W seconds can hold another λW short-lived
keys before cleanup. Put generation checks on creation and retirement,
not on every ordinary append. The head and watermark are PostgreSQL
coordination metadata only. Generic long-lived keys may keep a head for
life under a tenant quota. Prove safe retirement and bound backlog before
enabling one stream per queued execution. Current receipt cleanup
does not provide this protocol.

## Why retain the queue?

[Claims](../../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs#L387-L473)
already use two bounded indexed selections, one for due work and one for
expired leases. Renewals and completions batch. A conditional append knows
how to advance a supplied key. It does not know which tenant is next, which
work is due, or which authorized claims should stop.

The decisive constraint is [principal revocation](../../../../../architecture/wyrd-security-posture.md#L336-L348).
Revocation cancels unfinished work in the same transaction without depending
on Bifrost availability. The [implementation](../../../../../crates/wyrd/wyrd-auth/src/revoke.rs#L94-L124)
and [admission lock](../../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs#L625-L654)
cover both sides. [Scheduled and grouped activation](../../../../../architecture/wyrd-design.md#L2695-L2717)
and [Operator dispatch](../../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs#L3050-L3098)
also have atomic obligations. Substituting a notification creates a race.
Do not move these invariants into Scribe or run two competing queues.

Removing PostgreSQL from the storage commit would separately require a
durable cross-pod winner. [Pod-local shards](../../../../../architecture/bifrost-design.md#L876-L899)
and a [node-local WAL sequence](../../../../../crates/vala/vala-bifrost-redux/src/scribe/wal.rs#L99)
cannot reject a partitioned former owner writing to its own disk. A new
implementation needs shared enforceable storage fencing or a replicated
commit protocol with equivalent guarantees. Neither is part of this decision.

## Verification and the two workflows

**A. Standalone database.** Prove conditional append and checked range
recovery using an unrelated producer, two Scribes and one contested key.
The [detailed storage contract](bifrost.md) owns retry identity and races.
All new metadata must follow tenant-first keys, forced RLS and explicitly
approved schema ownership. Keep ordinary producers out of the feature.

**B. Verification.** Preserve one graph evaluator. Direct runs of any depth
stage final inputs and outcomes asynchronously, with no new synchronous
recording or per-step history. For queued work retain input then admission,
the existing queue, lease and settlement owners, and the [takeover
protocol](bifrost.md#two-workflows-in-this-packet). Record immutable outcomes
and choices in private history and sparse searchable rows in the public
index. Approvals and deferred evidence remain independently owned. Never
issue a new external effect from an incomplete prefix. The accepted takeover
marker orders history. It cannot supersede cancellation or authorize queue
settlement. A lost provider reply still requires idempotency.

The [two-table design](architecture.md) and [history inventory](../reconstruction.md#what-must-survive)
describe the payloads. The new design adds a storage head per open ordered
stream alongside the queue lease. These are distinct costs. It is justified
only for **stronger recovery**. Changing checkpoint encoding alone neither
requires a transactional engine nor proves a throughput gain.

## Decision gates and authority

- Resolve a real discrepancy before specification. [Execution design](../../../../../architecture/wyrd-design.md#L2775-L2828)
  and [the current reader](../../../../../crates/wyrd/wyrd-server/src/verification/inputs.rs#L283-L314)
  allow latest-readable recovery and no direct checkpoints. [Operations](../../../../../architecture/operations/reliability-and-recovery.md#L294-L318)
  describes direct revisions and exact accepted-prefix recovery. Preserve
  checkpoint-free direct work and adopt the stronger queued prefix. Neither contract is edited by this research.
- Verify races on initial creation, takeover, lease loss, revocation,
  first response loss, receipt expiry, old key resurrection, concurrent
  generation closure, cleanup, compaction and a missing volume. A stale
  owner may win just before the marker. Require inheritance and no stale
  settlement. Preserve tenant and parent access under all projections.
- Compare the current engine, changed encoding alone and conditional
  history under equivalent durability. Account separately for any stronger
  waits between dependent external effects. Evaluate ordinary-only and
  mixed traffic, skew, hot-key conflicts and delayed publication. Count
  durable successes, direct p99, refused and lost work, WAL/fence times,
  additional PostgreSQL statements, head growth, replay bytes and drain.
  Fewer statements or smaller payloads alone do not establish a win.
- Require bounded history bytes, entry counts and decoded memory, as well
  as bounded head retirement. Numeric budgets and OLTP latency targets
  are unvalidated. Do not approve production cutover without them. No production changes, migrations or performance results here.
