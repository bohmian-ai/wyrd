# Durable execution and OLTP research

[Verification engine design](notes.md) · source investigation, 15 and 23 December 2026

See the [current design](notes.md) for decisions. The traces below describe the starting point.

## One operation through each system

A request, a log record, a replica of that record and a queryable result
are four different things. Counting one does not measure the others.
The following traces distinguish what must survive from who owns it.

### Restate runs a handler

1. In the [keyed invocation example](https://restate.dev/blog/building-a-modern-durable-execution-engine-from-first-principles),
   ingress routes the invocation by key to a partition log. Its leader
   processor consumes that event, checks deduplication state and dispatches
   the handler. The service runs the user code outside the processor.
2. Suppose the handler calls a model inside a [durable action](https://docs.restate.dev/foundations/actions).
   The service sends back the result. The processor appends it to the log,
   consumes the ordered event, updates the invocation journal and acknowledges
   the step. Journal entries describe one invocation. The partition log
   orders events for many invocations. These are distinct responsibilities.
3. If the service dies after the action is recorded, replay can supply that
   recorded value as the handler runs again. If the model charged the caller
   and the worker died before recording the result, a retry can charge again.
   A durable journal cannot close a transaction with an unrelated provider.
4. If a processor dies, a replacement needs its materialized state. Restate
   [builds local state from the log](https://restate.dev/blog/distributed-restate-a-first-look)
   and can restore a [partition snapshot and later records](https://docs.restate.dev/server/snapshots#log-trimming-and-durability).
   This snapshot serves the processor. It is distinct from saving a single
   application graph after every change. [Replication](#what-restate-actually-copies)
   protects log bytes under the configured failure model. One logical append
   may involve several server writes, without a second application submission.

### TigerBeetle commits a database request

1. A client submits a batch of operations. [Batch sizes adapt to demand](https://docs.tigerbeetle.com/concepts/performance/).
   A transfer ID lets an application [recognize a retry](https://docs.tigerbeetle.com/coding/reliable-transaction-submission/).
   An application object ID and a position in the replication protocol serve
   different purposes.
2. In [normal replicated operation](https://github.com/tigerbeetle/tigerbeetle/blob/50ff0945475e001ff92e3c2054a71433dfc1d05d/docs/internals/vsr.md#protocol-normal),
   the primary assigns an operation number and timestamp to the request.
   Each replica overlaps writing that prepare to its own WAL with forwarding
   it down the chain. Each acknowledges its own WAL write to the primary.
   One batch shares consensus work. Every storing replica still writes bytes.
3. Multiple prepares can be outstanding. The primary [checks the oldest
   prepare and its quorum](https://github.com/tigerbeetle/tigerbeetle/blob/50ff0945475e001ff92e3c2054a71433dfc1d05d/src/vsr/replica.zig#L4605-L4632).
   If batch 12 reaches quorum before 11, 12 waits. The replica
   [executes in order](https://github.com/tigerbeetle/tigerbeetle/blob/50ff0945475e001ff92e3c2054a71433dfc1d05d/src/vsr/replica.zig#L4920-L4946)
   and the primary replies. Consensus orders operations. Their business
   outcomes still depend on validation against the preceding state.
4. A [checkpoint](https://github.com/tigerbeetle/tigerbeetle/blob/50ff0945475e001ff92e3c2054a71433dfc1d05d/docs/internals/vsr.md#glossary)
   advances the database recovery point so covered WAL space can be reused.
   Recovery applies ordered operations to durable state. Reapplying a transfer
   has deterministic rules. Reissuing a model call can yield a different
   answer and another bill. Only recorded decisions belong in such a replay.

### Selecting history independently of cleanup

[Temporal’s History Service](https://github.com/temporalio/temporal/blob/main/docs/architecture/history-service.md#consistency-guarantees)
appends events before committing the mutable state that identifies valid
history. Its [reverse reader](https://github.com/temporalio/temporal/blob/main/common/persistence/history_manager.go#L958-L1018)
follows transaction predecessors. [Trimming](https://github.com/temporalio/temporal/blob/main/common/persistence/history_manager.go#L197-L286)
is separate. Restate’s [leadership change](https://restate.dev/blog/building-a-modern-durable-execution-engine-from-first-principles)
also leaves late writes from a superseded leader outside the accepted
journal. TigerBeetle distinguishes preparation from commitment as above.

Wyrd can use its queue pointer and digest chain for the same distinction.
These examples do not establish a bound on Oracle scan or sort cost.
The [selected design](notes.md#7-reconstruction) accepts retained unused
bytes in exchange for removing a storage rewrite from recovery.

### Wyrd runs one graph in two modes

Consider two parallel checks A and B feeding a final judgment C.
[One evaluator](../../../../architecture/wyrd-design.md#L2621-L2643) releases C
from live settlements. It never needs a storage round trip between A and C.

- **Direct.** Reserve two bounded outbox slots, run the graph, stage input
  and result, return. No checkpoint, replay or durability wait. The
  [outbox](../../../../crates/wyrd/wyrd-server-outbox/src/scribe_outbox.rs#L288-L312)
  delivers details and summary separately. One reservation covering two items does
  not imply two disk writes. A crash before delivery can lose these records.
- **Queued.** [Accept input and commit admission](../../../../architecture/wyrd-design.md#L2554-L2566)
  before returning success. PostgreSQL coordinates claims and cancellation.
  [First claim](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L725-L759)
  skips checkpoint lookup. The worker changes memory while one background
  [flush](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L374-L427)
  freezes a coalesced revision. Scribe groups independent writes, overlaps
  WAL work with prior fencing and orders completion within the
  [volume pipeline](../../../../crates/vala/bifrost-ingest/src/scribe/shards/volume.rs#L100-L119).
  A group sync, a revision identity and a queue lease have different scopes.
- **Crash.** If only A's settlement is readable on reclaim, reuse A and
  potentially rerun B. Even a newer acknowledged revision may be temporarily
  invisible. Revision conflicts fence competing saves, but cannot undo a
  model call. The [existing integration scenario](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work.rs#L3617-L3709)
  holds a revision in flight and checks that a replacement inherits the
  accepted batch and the stale writer loses. This is source evidence only.
- **Completion.** At `d7d81b501` the runner retains its claim
  through terminal revision acknowledgement, result acknowledgement and
  fenced settlement. If it dies after the terminal choice becomes readable,
  a replacement delivers that same result ID without rejudging. An output
  pointer whose target has yet to be written would break this property.

## Existing Wyrd foundations

The investigation describes `d7d81b501`. Links follow the current owners.

- [HostedBlocks](../../../../crates/wyrd/wyrd-server-verification/src/hosted/blocks.rs#L1)
  already constructs one engine per execution with a common graph and
  executor implementation. The process shares Python and workspace
  resources. A separate direct deployment target is available, so topology
  and semantic separation do not require distinct engines.
- [Direct admission](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L716)
  reserves two outbox slots. [Result staging](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L876)
  runs before return. Asynchronous delivery does not remove the cost of
  encoding or the effects of shared memory pressure.
- [Queued state](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L1)
  already coalesces changes in memory. Each accepted revision contains
  complete state. [Reclaim](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L745)
  skips recovery on first claim and otherwise reads the newest visible
  compatible snapshot. [Terminal delivery](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1743)
  waits for the decision, then result delivery, before settlement.
- [Scribe routing](../../../../crates/vala/bifrost-ingest/src/scribe/routing.rs#L13)
  maps a tenant and table onto local CPU lanes. [The volume writer](../../../../crates/vala/bifrost-ingest/src/scribe/shards/volume.rs#L1)
  combines multiple parts for one sync and one fence transaction. Its
  two-slot pipeline orders fences and prevents later groups passing a
  failed earlier insertion. These are existing mechanisms, not gains
  attributable to the new design.
- [Scribe durability](../../../../architecture/bifrost-design.md#durability-and-visibility)
  transfers custody from WAL through staged and published data. A
  [segment can retire](../../../../architecture/bifrost-design.md#L952-L956)
  independently of any execution's lifetime. Durable command identity
  and ordering therefore belong to retained Bifrost records. Never use
  a physical WAL offset as an execution revision or make Oracle tail the
  local WAL. A query may lag acceptance.
- [Recoverability limits](../../../../architecture/operations/reliability-and-recovery.md#L347-L348)
  explicitly require retained storage. Recovery may wait for a volume.
  Permanent loss of unpublished WAL is outside today's guarantee.

## Permanent volume loss

Restate's [cluster guide](https://docs.restate.dev/server/clusters) distinguishes
log replication from processor replication. Log servers hold copies of
accepted writes. Additional processors reduce takeover delay. The documented
three-node example with replication two tolerates one node failure given
available metadata quorum. Placement determines whether copies share a
failure domain. The default syncs each batch. Disabling sync changes what
happens during correlated power loss. A [snapshot](https://docs.restate.dev/server/snapshots)
can bootstrap a replacement processor, but later records still need a
surviving log. A single lost volume containing the only copy of the tail
cannot be repaired from an older backup.

### What Restate actually copies

At Restate commit 19d1adae, the [provisioning default is one](https://github.com/restatedev/restate/blob/19d1adae2c1a055be2d20cf8db84db1bd515081a/crates/types/src/config/common.rs#L1617).
With log replication two, the sequencer [dispatches the same batch](https://github.com/restatedev/restate/blob/19d1adae2c1a055be2d20cf8db84db1bd515081a/crates/bifrost/src/providers/replicated_loglet/sequencer/appender.rs#L372-L389)
and [checks quorum](https://github.com/restatedev/restate/blob/19d1adae2c1a055be2d20cf8db84db1bd515081a/crates/bifrost/src/providers/replicated_loglet/sequencer/appender.rs#L478-L489).
Each receiving server [encodes and stores payloads](https://github.com/restatedev/restate/blob/19d1adae2c1a055be2d20cf8db84db1bd515081a/crates/log-server/src/rocksdb_logstore/writer.rs#L507-L535).
This establishes at least two copies of retained log records. Snapshots
permit trimming. Neither total storage nor physical IO follows a fixed
multiplier. Wyrd rejects application-level log and staged-file replication.
