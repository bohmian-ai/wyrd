# Background ingress accounting proposal

Current handoff, 2026-11-25: the maintainer-agreed
[decision record](decision-recommendations.md) and
[merged-main reconciliation](notes.md#merged-main-reconciliation--2026-11-25)
govern this research. PR #244 is integrated. Earlier awaiting-agreement or
pending-integration language below is historical, not an open decision or scope
exclusion. The finalized design is ready for spec; no spec approval or production
implementation is implied.


Status: background accounting direction and freshness tradeoff agreed by the
maintainer, 2026-11-25. Detailed implementation mechanics below remain the
proposal for specification. Replaces the per-acceptance usage projection in
the initial backend research. No implementation or latency measurement has
been performed. Inspected OSS HEAD: `b80c67cb6`.

## Outcome and chosen approach

Tenant Usage shows hourly/daily accepted logical ingress, with source breakdown
and recording freshness. Record aggregated deltas in
`bifrost.system.usage_hourly`; never a usage row per user request. Core has no
commercial cap. Enterprise consumes core accounting for billing and implements
its own admission controls.

Calculate bytes from accepted rows during existing background Scribe staging,
not ingress preprocessing. Save the summary with staging/publication recovery
metadata. A background worker combines contributions and delivers aggregate
deltas through the process Scribe outbox. The incoming request's code path,
WAL payload, batch fence, group scheduling and acknowledgement remain unchanged.

The maintainer accepts delayed visibility after staging/publication and the
background flush, with visible freshness and provisional totals. The request
path must gain no accounting work or waits. Shared background resource cost
is acknowledged; zero measured latency impact has not been established.
This agreement is design input, not approval of a spec or production changes.

## Connected flow

```text
Caller
  -> existing validation/admission/preprocessing
  -> existing grouped WAL sync + batched acceptance fences
  -> memtable insertion
  -> acknowledgement to caller

Existing background persistence
  -> frozen accepted memtable generation
  -> calculate sums by ingestion hour and source on persistence CPU lane
  -> durable staged runs + summary in the same staged record
  -> existing assembly combines members into a publication claim
  -> publish files + persist claim's usage summary in existing SQL transaction

Background usage projector, every 60 seconds
  -> claim unassigned contribution records in bounded batches
  -> combine all matching tenant/hour/source/meter-version keys
  -> persist immutable delivery identity and membership
  -> Scribe outbox -> one multirow aggregate append
  -> acknowledge delivery -> bulk checkpoint source contributions

Tenant Usage / enterprise consumption
  -> authorized hourly SUM(bytes_delta), or daily SUM of those hours
  -> exact integer bytes, decimal GB, freshness and incomplete-period status
```

The source hour comes from existing `wyrd_ingested_at`, not user event time,
staging time or projector time. A generation can contain several ingestion
hours; split its summary by those hours. Staging rows are already accepted;
never count an attempted append that did not survive the acceptance fence.

## Sources, units and inclusion

Meter version 1 measures non-null logical values, excluding managed bookkeeping
columns and storage/transport framing. Fixed-width scalars contribute their
declared logical width (Boolean one byte); UTF-8/binary contribute content byte
length; lists/structs/maps recurse over visible values and keys; null contributes
zero. Dictionary and run-length encodings count expanded logical values, not
dictionary storage. Decimal and temporal values use their declared logical
width. Variant values use compact canonical JSON with sorted object keys,
existing canonical scalar rendering and preserved array order. Unsupported
logical types require a meter-version decision before exposing that table type;
never silently substitute physical allocation size. No stringification of
ordinary typed Arrow columns is needed.

Meter every newly accepted tenant evidence/custom-data row once. Reads,
transport retries, WAL replay, publication, compaction and physical copies add
zero. Exclude this usage table and its internal control metadata to prevent
recursion. Deletion does not subtract historical intake. An identical-content
independent new submission is new ingress.

The maintainer requires one shared collection path, including object ingress.
The maintainer explicitly agreed to the inventory-based flow below and reuse
of its completion record without a second usage event or collector.
Reuse the existing `bifrost.storage.objects` completed-object inventory:

```text
Logical object completion -> ObjectInventory -> Scribe outbox
  -> storage.objects memtable -> shared background usage calculation
  -> shared hourly summaries -> shared projector -> usage_hourly
```

Do not emit a second usage event from the object write or build a separate
object-usage polling/projector path. The shared background calculator recognizes
inventory rows as a source of object-content bytes as well as their own stored
metadata bytes. Opaque content contributes accepted length without unpacking
archives. Its logical completion owner supplies stable acceptance identity;
reconciliation, retries and references must not charge the object again.
Existing inventory rows alone do not establish once-only accounting: extend
the inventory completion contract with explicit stable ingress identity and
new-intake/reconciliation semantics, preserving those facts through the shared
summary recovery path. Cross-generation duplicate completion facts must be
resolved durably, not with a process-local seen set.

Newly captured binary content and any uncovered durable object producer must
record logical completion through the same inventory owner. Do not instrument
every low-level PUT: staged/published Parquet, compaction and physical copies
already represent accounted data. Generic storage GET/PUT metrics are not
accounting inputs. ObjectInventory already waits for its own Scribe inventory
acknowledgement; usage adds no second acknowledgement or synchronous usage
write. This does not claim every current object producer already uses inventory.
Keep object-content bytes and the inventory row's own logical metadata bytes
distinct; physical Parquet output is not an opaque object intake.

Source is a closed low-cardinality category (traces, logs, metrics,
verification, gateway, custom data, object content, other managed data), not
request ID, principal, model, arbitrary path or dynamic table name. Meter
version and source categorization are immutable for accepted summaries.

## Durable custody and batching

1. Extend the versioned staged-member record with its sorted hourly summary.
   Calculate from `ImmutableGeneration.rows` before encoding; share its Arrow
   buffers and use the existing bounded persistence CPU lane. Do not retain a
   second payload or allocate a per-request usage object. Persist the summary
   with the already-required staged record before existing WAL retirement.
2. Carry member summaries into the deterministic publication manifest. Combine
   each member once. In the same background publication transaction that commits
   file-list/lineage state, insert one tenant-qualified usage-contribution
   record per publication claim. Its unique identity is the publication claim;
   its body is a bounded array of hourly/source sums. Publication reconciliation
   validates identical summaries, not a second addition to a mutable counter.
3. This proposed control table, `vala.usage_contributions`, is temporary durable
   transport state, not per-request accounting history. It leads with
   `data_tenant_id`, uses tenant RLS and contains no payload. Once it is durable,
   normal staged-file cleanup need not wait for Bifrost usage-table availability.
   Restore the summary whenever staged records/publication manifests recover;
   compaction and other rewrites do not create contribution records.
4. Every 60 seconds, the owning server background projector claims pending
   contributions in bulk. Cap one delivery at 4,096 aggregate rows and 1 MiB
   of encoded summary data; drain another bounded delivery when full. These
   are proposed initial operating limits, not benchmark-derived optima.
   Multi-replica workers use existing tenant transaction/lease patterns; persist
   delivery membership and ID before sending so a takeover replays identical
   contents. A lease expires by the Postgres clock. One tenant's retry does not
   hold another tenant's worker slot indefinitely.
5. Extend ScribeOutbox with a stable-delivery form accepting a multirow aggregate
   frame. Reuse its writer, memory bounds, peer routing and retries. Ordinary
   transient outbox grouping cannot replace the delivery's persisted identity.
   All aggregate rows in that delivery travel as one stable batch. Mark source
   contributions delivered in one bulk background transaction after ACK.
6. Pending and ambiguous deliveries retain their source payload and Scribe
   deduplication receipts until resolved. Receipt cleanup must protect them;
   time-based retry expiry alone is not safe. After checkpoint, retain the
   compact delivery tombstone until the corresponding source publication can
   no longer be offered again under existing recovery rules. Checkpointed
   contribution payloads can then be cleaned in bulk. No unlimited request
   history or forever-retained WAL is introduced by usage projection.

There is background storage/transaction work here, but its unit is a staged
publication or aggregate delivery, never each incoming request. Existing
publication and recovery owners must carry the summary atomically; a detached
fire-and-forget callback would create a loss window.

## Usage table and read contract

Managed `bifrost.system.usage_hourly` is append-only. Each row contains
`delivery_id`, `meter_version`, `hour_start`, `source`, `bytes_delta`,
`rows_delta`, `object_count_delta`, and normal managed tenant/attribution fields.
The internal writer owns the accounting attribution; summaries do not pretend
to identify an individual requesting principal. A delivery contains at most
one row per tenant/hour/source/meter-version key.

Read totals by summing deltas. Do not overwrite cumulative snapshots or sum
snapshots as if they were deltas. A million requests in an hour typically
becomes approximately 60 deltas per active source, per independent projector
delivery stream, plus backlog/catch-up batches. This is hourly-bucketed data,
not a promise of exactly one physical row per hour. Batched catch-up and
multi-replica delivery can produce additional rows; uniqueness is the stable
delivery, not the hour. No per-request rows are projected.

Core's tenant-authorized Usage read/export contract returns UTC hourly/daily
totals and source breakdown, meter version, accounting start and projection
health. Tenant credentials cannot read another tenant or the internal queue.
Never expose control-table SQL to the browser or give platform identities
implicit tenant access. Bind period/range parameters and cap exports.

Dashboard freshness is eventual: staging delay + configured publication dwell
+ up to 60 seconds of projector delay during healthy operation. Do not force
extra memtable seals or smaller files to make Usage look live. Show the latest
successful projection time and whether staging/projection has a backlog;
that timestamp is not proof that all earlier intake is accounted. Current and
recent periods remain provisional; enterprise invoice close must reconcile
outstanding source streams before declaring a period final. Late projection
adds to its original ingestion hour. No fixed timeout makes late data disappear.

Retain hourly aggregate history for at least 13 calendar months by default;
enterprise may configure longer accounting retention. Start at an explicit
rollout cutoff and drain/reconcile pre-cutoff WAL under existing rules. Existing
staged members without a meter version contribute no historical backfill.
Do not infer uncompressed history from compressed retained file sizes.

## Latency contract and honest limits

Added foreground usage work: **none**. No byte traversal, counter lock, channel
send, queue reservation, extra fence field, WAL field, fsync, SQL statement,
outbox acknowledgement or timer is added to the incoming append path.

The cost is additional background CPU to size logical values, small staged
metadata, publication control writes and aggregate Bifrost appends. Reuse
existing resource-governed background lanes; no unbounded task spawning, second
payload copies or extra synthetic flush triggers. The usage projector has
bounded concurrency and pauses delivery on its own sink outage; durable
contributions accumulate independently of memtable retirement.

This removes direct request-path latency, but cannot honestly guarantee zero
effect under resource saturation. Slower staging can retain memory longer and
eventually increase existing admission pressure. Disk/SQL exhaustion from an
indefinite outage likewise affects a shared deployment. Preserve durable
accounting, expose backlog/oldest age and let existing resource limits operate;
do not silently drop usage or promise unlimited buffering. If strict isolation
is required, that needs separate resource provisioning, not a claim that async
work is free.

## Verification and implementation boundary

Prove the production ACK path has no usage dependency by source/wait audit and
test hooks that stall the projector while normal admitted appends ACK. Check
statement/sync counts remain those of existing group commit. Test millions of
logical input events through small functional fixtures using aggregate counts,
not a new synthetic load generator: row count grows with flush groups and
source/hour keys, not input-event count.

Crash tests cover: before staged-record durability (WAL recovery), after record
but before publication, ambiguous publication commit, aggregate ACK lost before
checkpoint, worker takeover and receipt cleanup during a pending delivery.
Assert exact totals once, including cross-hour generations, late input event
timestamps, compaction, retry/replay, inventory reconciliation and metering's
own output. Test tenant denial and byte equivalence across transport/dictionary/
slice representations.

No latency result exists yet. Maintainer-requested performance verification
would compare identical existing ingest workloads with accounting disabled and
enabled, reporting append p50/p95/p99, throughput, foreground SQL/sync counts,
staging lag, resource pressure and accounting lag. Agree an acceptable regression
budget before calling measurements a pass; do not invent a threshold or add a
benchmark gate without the maintainer's explicit request.

The spec must name the new managed table, temporary SQL contribution state,
versioned staged/publication metadata, outbox delivery form, recovery/cleanup
invariants and tenant read contract. Existing WAL and acceptance-fence formats
do not change. Revalidate against integrated PR 244 before implementation.

## Evidence and alternatives

- The maintainer agrees that `usage_hourly` and internal accounting state must
  be excluded before usage calculation, using trusted managed-table identity.
  They still stage normally. The maintainer also requires object ingress to
  join the same Scribe/memtable/background aggregation path through inventory.
- `ImmutableGeneration` in `scribe/persistence.rs` shares the original accepted
  Arrow batches and append metadata. `stage_member` runs on the persistence
  CPU lane. Its staged record becomes authoritative before WAL retirement.
- `StagedHotSourceRecordV1` in `scribe/hot_stage.rs` survives recovery without
  the memtable or retired WAL. `claim_publication.rs` persists the deterministic
  publication manifest and reconciles ambiguous publication before retirement.
- [Architecture: staging/publication](../../../../architecture/bifrost-design.md#append-rotation-and-staging)
  defines these custody boundaries. Extending their versioned metadata is a
  design change; this document does not claim those summaries exist today.
- [Stripe](https://docs.stripe.com/billing/subscriptions/usage-based/recording-usage-api.md)
  recommends periodic pre-aggregation at high event volume.
  [OpenMeter](https://openmeter.io/docs/collectors/clickhouse) demonstrates
  count-or-age batching. [ClickHouse's connector](https://github.com/ClickHouse/clickhouse-kafka-connect/blob/main/docs/DESIGN.md)
  documents stable batches and recovery state for idempotent delivery.

Rejected here: per-request usage rows, foreground canonical byte traversal,
foreground tenant total updates and an independent WAL tailer. They either
increase foreground work or duplicate existing custody machinery. Scanning
published Parquet afterward could also avoid foreground work, but adds object
reads and coordination with retention/compaction. Calculating while staging
already owns the rows avoids that extra read path.
