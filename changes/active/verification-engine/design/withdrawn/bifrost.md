> **Withdrawn.** This historical alternative is excluded from the [agreed design](../notes.md), specification and tasks.

# Workflow A · Conditional append and checked reads


[Current design](../notes.md) · source baseline `d7d81b501`.

## Decision

The [hybrid architecture decision](hybrid.md) selects the existing group
fence as commit authority and adds a bounded key-retirement requirement.

Keep ordinary Bifrost ingestion as it is. Add **opt-in conditional append to
one ordered stream** for tables that need it. A stream is a sequence of
batches for one key inside one tenant and immutable table identity. An
append says “accept this whole batch only if the last accepted revision is
7.” The winner becomes revision 8. The next writer can rely on that number
even if revision 8 has not reached an analytical reader.

One complementary read guarantee is needed. A reader given a committed
revision must reconstruct the requested range in order or report that the
range is unavailable. Use a bounded SQL query plus validation of revision
and entry coverage. No new point-read database, mutable customer rows,
distributed SQL transactions or global write order. No generic requirement
to read a stream before every append.

## What Bifrost already provides

| Question | Evidence and implication |
|---|---|
| Who owns storage? | [Scribe, Oracle and Forge](../../../../../architecture/bifrost-design.md#L30-L76) own ingestion, queries and lifecycle. The server supplies identity and transport. Product independence requires a clean data contract, not a new service or database. |
| What commits? | An authenticated append to one table is one logical batch. Its [receipt](../../../../../architecture/bifrost-design.md#L2463-L2485) follows WAL sync and a durable PostgreSQL batch fence. Publication, promotion and compaction proceed later. [Client write_batch](../../../../../crates/shared/wyrd-client/src/bifrost/facade.rs#L736-L778) waits for durability. A buffered producer may return earlier. |
| How much PostgreSQL? | A [volume group](../../../../../crates/vala/vala-bifrost-redux/src/scribe/shards/volume.rs#L99-L119) can carry many independent appends. The [normal fresh path](../../../../../crates/vala/vala-sql/src/queries/scribe_batch_commits.rs#L609-L686) inserts receipts with one array-based statement in a shared transaction. A batch is neither one application row nor necessarily one transaction. |
| Can I retry? | [Batch identity](../../../../../architecture/bifrost-design.md#L258-L304) is tenant, table and batch ID. A matching retry is recognized and a changed payload conflicts while that receipt is retained. The default recent window is one hour and the newest 10,000 identities per tenant table. [Handoff safety](../../../../../architecture/bifrost-design.md#L1247-L1268) can retain receipts longer. Once removed an old ID can be fresh again. |
| Does a successful query include my last write? | [Oracle](../../../../../architecture/bifrost-design.md#L820-L872) pins a published cut and captures the selected live sources. An owner unavailable before discovery may be outside the roster. Query success cannot prove that an arbitrary acknowledged tail is visible. A publication revision, WAL location or schema version is not an application sequence. |
| Does a single key have a permanent winner? | [The fence](../../../../../crates/vala/vala-sql/src/queries/scribe_batch_commits.rs#L25-L63) identifies a logical batch and its accepted physical attempt. It does not test the predecessor of a new batch with a different ID. A unique ID, ordered timestamp or query for MAX cannot supply that test. |

Existing [fence scenarios](../../../../../crates/vala/vala-sql/tests/integration/pg_scribe_batch_commits.rs#L164-L346)
and [replay scenarios](../../../../../crates/wyrd/wyrd-testing/tests/bifrost/scribe/lifecycle.rs#L441-L601)
are source evidence for the baseline. They do not prove the proposed behavior.

## Product boundary

The [current shard route](../../../../../crates/vala/vala-bifrost-redux/src/scribe/routing.rs#L13-L40)
is local to a pod and keyed by tenant and table. It cannot serialize
cross-pod stream writes. Use the existing shared fence authority. Do not
rely on sticky clients or route each application to a dedicated database.

Keep schema registration, authenticated table identity, authorization,
bounded ingest, WAL and replay, generic stream order, query cuts, storage
and maintenance in Bifrost. The [server integration](../../../../../architecture/bifrost-design.md#L2488-L2510)
retains reserved-table policy, trusted actor and parent attribution.
Applications define tables, produce records, validate domain transitions,
construct projections and own retention requirements. Do not move the
Verifier, Run lifecycle or task scheduling into the generic engine.
Standalone here means a usable contract for an unrelated producer within
the same server. It does not require a new listener, independent binary,
new cluster or removal of existing managed-table protections.

## Which producers need transactions?

| Workload | Smallest useful guarantee | Decision |
|---|---|---|
| Telemetry, gateway captures, audit, bulk datasets | Append many independent facts with bounded retries and existing loss semantics | Ordinary path. No stream keys, head lookups or new waits. |
| Direct verification, including parallel steps and tool calls | Evaluate in memory, stage final evidence and result asynchronously | Ordinary path. The number of steps adds no history commits. |
| [Experiment tracking](../../../../../crates/wyrd/wyrd-sql/src/queries/experiment_runs.rs#L44-L85) | Lifecycle and sequencing already live with the Run owner | Keep existing coordination. A recorded revision is not evidence that a second sequencing system is needed. |
| [Approval](../../../../../crates/wyrd/wyrd-server/src/verification/approvals.rs#L85-L129) or [evidence](../../../../../crates/wyrd/wyrd-server/src/verification/evidence.rs#L147-L238) | One winner per decision key, then immutable readback | Expected-empty append is a possible reuse if durable exclusion beyond transport deduplication is required. No automatic migration. Multi-subscriber delivery still belongs to the producer. |
| A keyed change log with competing publishers, including queued progress | At most one successor to an accepted revision, and bounded recovery through a known revision | Conditional append. Prove it with a producer-neutral stream before integrating verification. |

## Transaction contract

Illustrative semantics, not wire names or an SDK proposal.

```text
append(table, batch_id, rows)                                  ordinary
append_if(table, key, expected_revision, batch_id, rows)       opt-in

empty = 0
append_if(changes, K, 7, A, [x, y])  → accepted 8, two ordered entries
append_if(changes, K, 7, B, [z])     → conflict, current 8
retry original A unchanged         → confirmed 8 if identity proved
```

- Enable ordering explicitly for a table or protected writer binding.
  Validate the key, tenant, immutable table UID and schema version before
  writing. A normal append cannot bypass ordered rows. A mixed-mode table
  needs an enforced distinction, such as reserved server-owned record kinds
  with disjoint key spaces. Ordinary user input cannot assign revisions.
- One batch has one stream, one expected revision and a fixed ordered set of
  entries. All its entries commit together or none do. A revision denotes a
  batch. Persist its revision, operation identity, count and ordinal in
  retained Bifrost data so a reader can prove completeness after compaction.
  Supplying zero means create only if absent. Never reset a reused key
  silently. Retain the head while the stream is active. Retire sealed
  heads only under the [generation closure protocol](hybrid.md#the-cardinality-constraint-changes-the-design).
  Initially allow only retained history, bounded keys and no key reuse.
- Scope the logical operation to its stream and original expected position.
  The caller retains the frozen request across uncertainty. Match the key,
  predecessor, operation ID, table version and exact logical contents.
  Changed content at the same position cannot succeed. Never resubmit an
  uncertain operation with a new predecessor. Arbitrary business uniqueness
  across positions is the producer's concern.
- For a lost reply, use the existing recent receipt when sufficient. Beyond
  that window the head still prevents a second successor. Verify the
  original position from retained history for a definitive old retry. If
  the data is inaccessible return unavailable or indeterminate, never a
  fresh success or permission to redo an external action. No indefinite
  PostgreSQL receipt ledger. Retained history supplies definitive old-retry identity.
- Publish a committed revision only to authorized callers. Given revision
  H, query a bounded authorized range through H with one ordered set query.
  Validate tenant, stream, supported versions, every revision, each ordinal
  and count, and a valid query terminal. Reject gaps, duplicates, accidental
  truncation and conflicting rows. Defer unavailable ranges. Never infer
  absence from a partial result. A zero-row query cannot prove an empty
  stream. A conditional append against zero can.
- Do not promise that an ordinary SELECT immediately sees the winner, that
  a range query knows the latest head, or that unrelated tables share one
  snapshot. A separate linearizable head-read API is unnecessary for the
  takeover protocol below. An append conflict can carry the current head
  after authorization. Never implement an empty write disguised as a read.

## Admission, races and retirement

Use the existing Gate admission and tenant/table authorization before
revealing a head or conflict. Require authority over the complete ordered
key and all records used to validate a range. A caller who can see only a
subset must not learn a hidden revision or infer it from a gap. Restrict
managed writers to the existing server boundary. Carry the condition and
receipt through the typed append path. Keep buffered ordinary writes
unchanged. The producer owns the frozen request across an ambiguous reply.

Use one bounded per-key admission decision in the group transaction. For
an absent key, serialize first creation with a transaction-scoped,
nonblocking key lock covering tenant, immutable table and key before
attempting insertion. All creating paths must participate. A lock hash
collision can defer work, never establish identity. Check the full key for
every mutation. For an existing key, conditionally advance its locked row.
Return a retryable busy outcome on contention. Do not repeat the group
for one busy key. A skipped WAL candidate has no acceptance receipt.
Reconcile uncertain outcomes before admitting a later operation on that
key. Reuse the group's ordinary receipt resolution for unchanged traffic.

For finite-lived keys follow [generation closure](hybrid.md#the-cardinality-constraint-changes-the-design).
Use a shared creation guard on the current generation and an exclusive
guard for closure. Acquire guards and keys in stable order. On contention
defer the affected work without holding a mixed group open. Generation
closure and first creation must be mutually ordered. Never use time alone
as permission to forget a head. Seal is a conditional final append.
A duplicate seal proves its original identity or defers. Retirement waits
for both generation closure and durable evidence of sealing. Background
cleanup is bounded and independent of acknowledgement. Capacity pressure
refuses new streams first while reserving progress and closure capacity.

## Where the cost goes

Apply the shared [storage growth limits and retirement tests](../growth.md) to both workflows.

Use a small Bifrost-owned coordination record per ordered key containing
the accepted revision. The data path remains append-only. The control
record is mutable metadata, like a catalog pointer. PostgreSQL already
owns the batch fence. It is the simplest existing place to serialize two
Scribes receiving writes for the same key. No application queue join,
producer callbacks, execution tokens, leases, business status or payload
values in that transaction. No new database or replication protocol.

1. Validate and reserve bounded capacity. Bind stream preconditions into
   the canonical logical identity before WAL encoding. Assign the candidate
   revision as expected plus one. The WAL sync alone cannot commit it.
2. In the existing [group transaction](../../../../../crates/vala/vala-bifrost-redux/src/scribe/shards.rs#L5234-L5288)
   conditionally create or advance the matching head and record that batch's
   receipt atomically. A replay never advances a head. If the transaction
   outcome is unknown, preserve current reconciliation and refusal to
   continue on unresolved ownership. Recovery must suppress synced losers
   and must retain proof of accepted bytes through WAL retirement.
3. Keep ordinary-only groups on today's statement. Batch conditional work
   across independent keys in stable order. Admit at most one fresh
   contender per key per group. A duplicate, stale predecessor or busy key
   must not abort or hold unrelated submissions. Exclude a contended key
   and retry independently under bounded backpressure. First creation can
   also contend on a unique index. Nonblocking row selection alone does
   not solve that race. Prove creation, conflict and mixed-group isolation
   before enabling shared traffic. Existing [conflict handling](../../../../../crates/vala/vala-bifrost-redux/src/scribe/shards.rs#L4980-L5040)
   can roll back and re-offer the group. It cannot simply be reused for
   normal stream contention.
4. A durable, tenant-scoped key index has a real storage cost. Enforce
   per-tenant cardinality, admission and lifecycle limits. On table drop
   or retention changes keep retry and deletion safety tied to immutable
   table identity. Never expire a stream's head on the transport timer.
   A million one-off keys imply a million head entries. Do not assign one
   to every span, audit event or direct run.

For Q queued completions/s, R fresh conditional batches per run, and T
takeovers/s, budget roughly Q × R + T successful head advances/s before
failed runs and retries. Count both start and seal in R. At 1,000 runs/s
with one start, two progress batches and one seal, that means 4,000 head
changes/s plus takeovers. Batching shares transactions. The design
targets one shared transaction per group and zero additional ordinary-path
statements. It still adds PostgreSQL WAL, row versions, contention and
possible latency on mixed groups. A hot key is serial. Pipeline independent
keys. [Earlier capacity arithmetic](fencing.md#capacity-model) illustrates
the sensitivity to fence time, not measured speed. The design avoids queue-row
contention in ingest but introduces per-stream coordination.
It cannot promise unchanged throughput.

## What to borrow

[TigerBeetle batching](https://docs.tigerbeetle.com/concepts/performance/)
amortizes expensive IO and adapts to available work. Its [linked events](https://docs.tigerbeetle.com/coding/linked-events/)
separate all-or-nothing groups from independent outcomes. [Stable application
IDs](https://docs.tigerbeetle.com/coding/reliable-transaction-submission/) let
callers retry after losing a reply. Use those lessons for a single stream
batch and independent outcomes inside a shared persistence group. Scribe
already pipelines groups. Do not copy ledger semantics, global order, replica
consensus or a second journal. [KurrentDB's revision precondition](https://docs.kurrent.io/clients/dotnet/v1.2/appending-events)
and [bounded forward reads](https://docs.kurrent.io/clients/dotnet/v1.2/reading-events)
are closer to the specific primitive. None of these references proves
Bifrost performance.

## Alternatives tested against the failure cases

| Design | Lost reply and takeover | Cost and disposition |
|---|---|---|
| Existing deterministic batch IDs and latest visible SQL | Protects matching slots during recent deduplication. A hidden tail or an expired receipt makes absence ambiguous. | Suitable for the current weaker recovery contract. No new OLTP. |
| Producer appends immutable candidates then updates its queue pointer | Can select a winner after storage ACK if every reader follows only the selected chain. An ACK before pointer commit leaves an orphan, and the next worker can repeat work. | Valid for a producer willing to define acceptance at that later commit. Adds a second sequential commit, branch selection and orphan retention. No Bifrost changes. |
| Scribe updates the producer queue | Can order acceptance with lease changes in the same transaction. | Withdrawn. Couples every participating storage deployment to a business schema and locks queue rows used for renewal and cancellation. |
| Generic conditional append | One durable successor, no ambiguous rebase. A recovery marker can serialize takeover with the last old write. | Selected for ordered workloads. Does not enforce a producer's lease, cancel an external request or atomically update a second system. |

## Two workflows in this packet

**A. Standalone Bifrost capability.** Prove a generic tenant-scoped append
with an expected predecessor and a checked read through a known revision.
Use an unrelated changes table and independent writers. Exercise first-create
races, two Scribes on the same revision, lost replies before and after
receipt expiry, a missing tail, unavailable owner, ACL changes, schema edits,
WAL restart, handoff, compaction and deletion. One winner survives replay.
Ensure an ordinary producer needs no key, new transaction, new grant or
head read. Demonstrate ordinary-only and mixed traffic behavior, including
one hot key, bounded retries, drain and successful throughput. No dependency
on a Verifier, queue or domain migration.

**B. Verification reconstruction.** One shared evaluator, two core tables
and independent approval/evidence owners as in [the engine design](architecture.md).
Direct work of any depth has no ordered appends. A queued execution's
immutable input creates revision 1. Keep activation, leases, deadlines,
retry, cancellation and settlement in the verification owner. Index facts
are ordinary projections. Coalesce accepted decisions and use conditional
appends only for recoverable history. The first claimant already knows the
start revision. [Workflow B](architecture.md#bounds-and-cutover) owns lifecycle and migration. The following protocol replaces a queue cursor.

1. A replacement with a new lease reads the bounded visible prefix and
   validates it. Before attempting takeover it revalidates its own live
   lease **after** observing the candidate predecessor. Append a producer
   history entry recording takeover with that expected revision. This is
   a real write once per takeover and a producer-side lease check, not an
   additional action for every step.
2. Suppose the candidate ends at 7. If an old writer already won 8, the
   marker loses. Obtain the committed revision, wait for a complete prefix,
   and retry only under a revalidated lease. If the marker wins 8, the old
   writer's append against 7 fails. A worker must never automatically rebase
   a failed append or attach to another worker's marker. On a lost marker
   reply confirm the exact same marker before proceeding.
3. Before resuming effects recheck cancellation and lease validity. A
   terminal decision found on recovery leads only to delivery or settlement.
   A replacement must establish exclusive progress before new effects.
   Stale owners can finish work already in flight. The storage handoff
   boundary is the accepted marker, **not** the instant PostgreSQL changes
   the lease. An old in-flight decision winning just before the marker is
   inherited. This resembles [today's admitted race](../../../../../architecture/wyrd-design.md#L2815-L2829).
   If strict atomic rejection at queue cancellation time is required,
   this protocol is insufficient. No cross-store atomicity is implied.
4. Keep the existing queue token fence for settlement and the terminal
   lifecycle winner. Do not infer queue completion from an append. Preserve
   fixed effect IDs and provider deduplication where possible. Include
   marker bytes and deferred claims in the bounded history policy. Test
   a three-worker race, lost marker reply, delayed old worker, terminal
   selection, cancellation and partial visibility before enabling recovery.

The graph, reconstruction logic and isolated authorization projections can
be designed independently. Integration of stronger queued recovery depends
on A. No need for general SQL updates, multi-key atomic writes, an extra
read before each effect, or a public transaction session. Retain the current
permanent-volume-loss assumption. No changes to production code, migrations,
authority or benchmarks are part of this investigation.
