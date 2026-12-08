# Source snapshots for fast and correct Oracle reads

Status: finalized for Phase 1–2 remediation. The maintainer selected the
snapshot proposal and directed a complete remediation packet. Original
remediation item 11 revision 2 and structural-plan Phase 1 now record this
mechanism; implementation and measured acceptance are still outstanding.

## Outcome

Every finding remains mandatory within this plan. Final acceptance retains
ClickBench leadership under the declared measurement method and the structural
plan's latency, load, disk and correctness targets, together with production
behavior comparable to main's DataFusion/Parquet path. No work is deferred.

## Reference-system evidence

The earlier empty-grant/revocation recommendation was made before researching
reference systems and is withdrawn. Subsequent primary-source inspection found:

- [pgrust](https://github.com/malisper/pgrust/blob/df8a9bb44e98dc01f54e383affe3980aaaef0d49/README.md#whats-new-in-v04-beta)
  reads its row-store front and immutable columnar parts under MVCC snapshots.
- [Local ClickHouse MergeTree](https://clickhouse.com/docs/resources/develop-contribute/introduction/architecture)
  publishes immutable parts; SELECT retains an active-part snapshot.
- [SharedMergeTree](https://clickhouse.com/docs/products/cloud/features/infrastructure/shared-merge-tree#consistency)
  publishes shared parts through Keeper. Remote metadata refresh is asynchronous;
  stronger cross-node freshness requires additional synchronization. Its local
  snapshot mechanism does not establish immediate remote visibility for free.
- [ClickBench](https://github.com/ClickHouse/ClickBench/blob/main/lib/benchmark-common.sh#L752-L781)
  completes loading before timed queries. It does not exercise concurrent ingest.

These are architectural references, not code to copy. They favor statement
snapshots of authoritative sources over caching a Boolean about absent data.

## Selected implementation flow

Keep DataFusion, Vortex, atomic BulkIngest and existing Scribe durability.
Reuse Oracle's existing complete statement view: a pinned published cut plus
frozen captures of any eligible Scribe sources, checked by publication revision.

For local sources, acquire a fresh source snapshot directly from the existing
memtable/hot-source owners for each statement. Use their actual guards and
revision validation; an empty snapshot is valid for that statement. A query
selected before a new append can keep its snapshot. A later selection must
observe the source under the same ownership boundary. Cache immutable file,
metadata, dictionary and plan preparation by exact identity; do not cache a
past empty capture as permission to omit sources from later statements.

Optimize local acquisition and the empty-result path at their current owner.
Reuse the existing guarded capture first and measure it against the full-SDK
latency target. If snapshot acquisition is material in a profile, reduce its
allocation/locking cost at that owner while preserving its selection point.
Do not replace it with independent atomic counters or another source registry.
A no-Scribe deployment can use its genuinely empty frozen roster.

For remote sources, retain the existing frozen-roster capture and cut-revision
validation. This is the demonstrated production correctness path. Remote live
selection can still require RPCs; no new global write barrier or metadata
freshness guarantee is introduced. A committed bulk snapshot does not prove
that concurrent Scribe writes are prohibited.

Original item 11 revision 2 records this selected replacement of the universal
distributed empty-proof mechanism. The implementation handoff is the
[complete Phase 1–2 packet](../review/phase1-2-decision-complete-remediation/phase1-2-R2-complete-remediation.md).
All benchmark and production acceptance outcomes remain required.

## Existing owners and newly established defect

`LiveCapture::take` in `scribe/memtable.rs:1890` acquires shard read guards,
selects writable/immutable sources and calls registry `capture_staged` to
resolve staged sources and publication revisions. `Oracle::list_live_routes`
compares those revisions with its pinned cut and forces repinning when stale.
Those owners already handle the actual source-selection boundary.

The current local empty shortcut is itself incorrect for a fresh Scribe's
first small acknowledged append. `Memtable::insert_with_layout` appends to a
writable bucket without registering a frozen generation. Once completion
releases the pending count, `has_no_live_data_fast` can observe pending zero
and the never-registered registry as empty while writable rows exist. Registry
registration occurs on freeze/adoption. Separate source and pending counters
also do not establish an atomic source-selection point.

This was independently traced by `cache_review` and `bulk_review` after the
initial review, including `insert_committed_slice`, `complete_fenced_group`,
`acknowledge_visible`, `finish_stage`, and the production local discovery caller.
It strengthens existing FIND-R12-05 rather than introducing a new product
requirement. No executable reproduction or new acceptance PASS is claimed.

## Closure and measurements

- Through the real SDK/server, query immediately after the first acknowledged
  small streaming batch, before rotation/publication. Return its rows, including
  when an immutable plan/template was warmed before that append.
- Cover local selection overlapping append and publication, cut-revision
  mismatch/reselection, and exact persisted-plus-live results without duplicate
  or omitted generations. Test the shared capture owner once and use a focused
  journey for the production shortcut wiring.
- Preserve real TLS multi-node capture, restart/fence, publication and failure
  behavior. Source-level remote correctness cannot be inferred from local tests.
- Run the declared load-then-query ClickBench workflow through the full SDK;
  use its profiles to verify the source-selection path and remaining costs.
  Retain all 43 result checks, Q00/Q06 warm targets, 100M durable load, live/total
  disk thresholds and final latency/size/load targets. No result cache or
  benchmark/query-specific source mode is permitted.
- Complete production type, tenancy, memory, cancellation, recovery,
  distributed and final affected-lane proof under the existing plan. A benchmark
  win does not establish those properties. No benchmark was run in this design.

## Decision and handoff

Selected mechanism: authoritative per-statement source snapshots, with an
optimized local path and preserved distributed capture. Item 11 revision 2
records the contract; the complete packet defines routing, fences, empty
revision preservation, repinning/refreeze, error/degraded terminals, deletion
of negative-proof state, and required proof. No additional coherence decision
is left to the implementer. Private helpers and layout remain implementation-owned. Bounded empty grants/leases are a rejected recommendation
for this packet: they add an inter-node visibility/availability protocol that
reference-system research has not justified for the stated benchmark goal.
