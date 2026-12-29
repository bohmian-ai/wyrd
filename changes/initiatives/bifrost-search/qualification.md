# What counts as a win

[Initiative](design.md) · [Delivery sequence](roadmap.md)

No integrated search measurements exist here. The only numeric observations
below are from the earlier corpus analysis. All thresholds are targets.
Functional checks use small independent examples and work counters.
Timing, workload runs, profiles and submissions require separate maintainer
authorization. No new benchmark runner is part of design.

## Log leadership

The goal is **first in cold and first in hot SearchBench**. Use all
1,000,000,000 supplied rows and all 92 queries. The historical input is
SereneDB SearchBench revision `16739a8c4e6d75b6156128a6f0511401a9c99521`,
`serenedb/queries.sql`, 21,400 bytes, SHA-256
`4d41ae7cce022b42242a8d3acf25bb1efd581961b4697caee79d737f77a9ee33`.
This pin identifies workload data. The engine contract lives here.

The first offline change authors one entry per ordered ID from the pinned
workload. Record bound predicate tree, exact operands, service, minimum
severity, inclusive UTC nanosecond bounds, witness service, projection,
ordering, limit and comparison. Preserve absent restrictions explicitly.
Derive labels independently of the adapter. Keep trace IDs binary and
attributes lossless. Reject precision loss. No special execution by query ID.

| Queries | Plan and proof |
|---|---|
| 01–09 | Token, all, any and distinct minima. Repetition cannot satisfy a second key. |
| 10–15 | Ordered words, intervening gaps and Boolean branches. Q13 accepts `failed` before `order` with 0, 1 or 2 words between. Reject reversal and 3. Report the narrower one-gap adapter separately. |
| 16–27 | Whole-key regex, prefix, fuzzy and wildcards. Q24 requires distance ≤2 from `connection` and prefix `conn` in one row. `connection` and `konnection connor` match. Either split token alone misses. Two substitutions in `kxnnection connor` qualify, three in `kxxnection connor` fail. |
| 28–32 | Negation, structured constraints and time. Check both endpoints and one nanosecond outside. |
| 33–53 | Explicit BM25 top 100. Check timestamp, service, body and score. Compare strictly better records and legal tied membership independently. |
| 54–60, 66–67 | Group by requested severity and/or scope, preserving counts, order and limits. |
| 61–65 | UTC minute groups across sorted runs and partitions. Distinguish ordered from unordered results. |
| 68–75, 76–83 | Latest 100 versus any 100 with multiplicity. Preserve timestamp, service, severity and body. Q73 and Q81 perform zero lexical work. |
| 84–92 | Count distinct nonempty valid matching traces with a service witness, including a witness on another worker and duplicate witnesses. |

Bulk load through Bifrost. Submit ordinary parameterized SQL through the
client. Require actual terminal delivery and independently checked answers
for every case in each mode. Preserve divergences between adapters and
withhold equivalence claims until resolved. Freeze the official hardware,
runner, cache rules, participant set and scorer at comparison time.
The pinned scorer uses shifted geometric time ratios (+10 ms) and excludes
attempts ≥60 s from completion. Require 92/92 and first by the official
unrounded score in each mode claimed. Report durable load, footprint and
object traffic separately. A smaller run cannot establish rank.

## Cost controls

Use clean revisions on the same host, build, resources, data order,
selectivity, concurrency, durability and cache state. Pin input checksums,
table definitions, resolved forks and coverage. Separate unprofiled runs
from diagnostics. Include all publication work, outstanding debt and full
client receipt. Do not trade correctness or coverage for speed.

| Comparison | Required outcome |
|---|---|
| OLAP control vs search-disabled candidate | All 43 ClickBench answers, all five bounds below, no increase in durable load time or total storage-root bytes. Investigate repeatable aggregate/load slowdown >3%. It grants no allowance. |
| First equally indexed log path vs its extension to other shapes | Same features, coverage and grants. No increase in publication time or durable bytes and no throughput loss. Preserve the first integrated log revision as a control without maintaining a second engine. |
| Indexed logs vs unindexed, same build | ≥80% published input bytes/s and ≤2× durable table bytes including indexes and metadata. Require compatible coverage of every eligible field in every file, including files without hits. |
| Covered selective term and phrase counts vs forced exact on the same capture | Each median warm client time ≤20% of control and lower cold time. Show positive posting work, zero logical body decodes and real body reads on the exact path. Report genuinely unindexed and mixed coverage separately. |
| Competing load below both sustainable capacities | Append acknowledgment and existing query p99 each ≤110% of control. Reconcile all accepted writes through recovery. No persistent publication debt growth. |

Use fixed contiguous 1M and 100M slices for diagnostics and qualification
respectively. Include common and rare terms, Boolean, prefix, infix, fuzzy,
filtered top 100, grouping and structured-only paths. Attribute time and
bytes to planning, range requests, sorting, decoding, statistics, spill,
merging and payload gathering. Report absolute times as well as ratios.
Missing controls, material noise or incomplete terminal streams leave a
claim open. The former 250-second load and 90 GB estimates are retired.

The [OLAP acceptance contract](../../active/bifrost-vortex-nextgen-olap/spec.md)
uses the 9950X, 16 effective CPUs, 32 GiB, default untuned configuration,
100 files, 99,997,497 rows and all 43 answers on each repetition.
Use the faster of repetitions two and three per query. Sum ≤1.39 s,
raw geometric mean ≤8.7 ms, measured storage root ≤7 GiB including
metadata, dead data objects 0 bytes, fresh sorted load to durable
publication ≤75 s. Measure load on fresh state. Preserve the functional
handoff separately from timed qualification.

## Comparison sequence

Preserve the merged control and the first equally indexed log checkpoint.
On authorization, start with one matched, verified 15-file ClickBench
comparison at the first shared writer and Oracle scan milestone. Repeat
that short check only for a shared-path risk it can resolve. Skip it for
isolated components. Never catch up a backlog of short timings. Compare
answers, per-query deltas, durable load and total bytes. Preserve failures,
review fixes and repeat the affected comparison against the original
control. Run the full verified workload unprofiled before deep profiling.

For the 100M slice, use warm median ranked top-100 targets of 25 ms
selective and 100 ms broad, cold selective 500 ms and publication delay
1.25× control as diagnostic reference points only. These are hypotheses.
Freeze selectivity before measuring. Never promote them to release limits
without review.

## Gateway storage

Require gateway evidence for the first storage release. Reuse the
[existing gateway journeys](../../../crates/wyrd/wyrd-testing/tests/gateway/native.rs)
and [payload denial check](../../../crates/wyrd/wyrd-testing/tests/bifrost/oracle/published.rs#L1162).
Use focused shape checks for each [declared request path](telemetry.md#gateway-request-histories)
and one real captured tool loop through the outbox, publication, authorized
SQL and Forge. Compare against the expected redacted Variant values.

- Verify complete independent replay, including retries, object references,
  response values and attempt links. Keep unselected payloads null. Check
  scalar input and unmatched shapes take ordinary storage.
- Require metadata-only reads to skip payload frames. Select one request
  as a positive control. Deny unauthorized payload projection and filtering
  before remote work. Verify deployment boundaries on authorized reads.
- Compare complete objects with sharing on and off for the same growing
  gateway history at fixed final order, file boundaries and writer settings.
  Require real reuse and a net saving on the repeated fixture, including
  after rewrite. Report unique data and canonical fallback separately.
  Keep gateway counts and bytes separate from Exgentic. A trace result
  cannot establish a gateway saving.

## Agent telemetry

The earlier Exgentic traces-v2 analysis at
`57f41f452d50ccd31e0827dca702dde50bce2b92` covered all nine training
shards, 10,573 distinct sessions and 626,278 spans. 10,069 sessions held
captured parts. For each input/output array it serialized each parsed part
with default orjson settings, grouped by session and UTC span start, and
summed exact part bytes once per occurrence or once per distinct value
within each bin.

| Counting scope | Parsed part bytes |
|---|---:|
| Every occurrence | 20,587,694,834 |
| Ten-minute bins | 1,538,761,626 |
| Hourly bins | 1,143,845,348 |
| Entire session | 1,023,113,828 |

Hourly grouping captured 99.38% of the modeled repeatable bytes within
sessions. File splits, original escapes, residuals, indexes, metadata and
compression are absent from this estimate. It motivates local sharing.
It does not predict settled warehouse bytes.

The [component byte check](../../completed/2026/bifrost-search-history.md#decisions-and-lasting-constraints)
compares ordinary 64 KiB frames, one whole segment, flat references and
prefixes. Require savings against the equal-granularity control. Justify
prefixes separately on retained bytes or selected replay work before
freezing the layout. Check ordinary fallback on weak or absent reuse.
A whole segment can already capture much of the repetition.

**At storage integration**, write and reopen the same rows with sharing
enabled and disabled. Hold sorting, partitioning, indexing and writer
settings fixed. Compare complete object sizes including footers and every
child. Record the compact growing conversation and distinct-message
control separately. Either can favor ordinary compression.

Require a net byte saving on a fixed interleaved fixture. Keep repeated
messages inside one admitted sharing region but far enough apart in final
row order to exceed the ordinary writer's effective compression window.
Verify both conditions against the actual writer. If either fails, the
fixture cannot establish the intended result. Preserve normal file order
and writer settings. Do not weaken the baseline to force a win.

Check logical parity, no duplicate full history under ordinary shredding,
zero waterfall history payload reads and no unrelated frame reads for
isolated detail. Observe cold physical ranges, then request each skipped
payload as a positive control. Include canonical exceptions and mixed
inputs through a Forge rewrite. Keep these checks separate from the
following workload comparison, which requires benchmark authorization.

1. Prove a server-described Arrow span bulk round trip and real OTLP
   capture independently. A refused bulk input blocks that comparison.
   Load all nine shards once per run without cloning sessions. Reconcile
   IDs, links, missing fields, tool classifications, ordering and exact
   reconstructed evidence. Keep ingest acknowledgment distinct from bulk
   publication.
2. Compare ordinary Variant, flat shared-part references and shared
   prefixes. The unselected alternative is a measurement control only. Use identical captures, file boundaries,
   resources and indexing policy for the storage comparison. Account for
   compressed data, residuals, keys, nodes, dictionaries, posting bytes,
   metadata and retained copies before and after Forge. Track sharing lost
   at file and region boundaries.
3. At 1 and 64 clients, stratify by short, median and long histories.
   Measure cold and warm p50/p95/p99 through terminal delivery for waterfall,
   detail, full timeline, role-aware search and model/token aggregation.
   Record publication CPU and throughput separately from append latency.
   Record memory, bytes and requests, decoded histories, rejection rate,
   visibility lag and publication backlog. Compare indexed, mixed and
   forced-exact reads on the same authorized capture.
4. Require ≥80% sustained published input bytes/s, append and each existing
   retrieval p99 ≤110% of control at matched sustainable load, fewer total
   settled bytes for shared histories and lower warm search p99 than exact.
   Zero lost accepted spans, zero persistent backlog growth, exact evidence.
   These throughput and latency limits bound acceptable regressions. Claim a
   faster write or read only for a repeatable improvement over ordinary
   Variant on that operation under matched conditions. Report a space win
   with unchanged or slower reads as such. Compare prefixes against flat
   references separately to isolate the additional value of prefix sharing.
5. Target first separately for settled bytes and end-to-end retrieval
   against self-hosted Langfuse and MLflow as the proposed comparison set.
   Before timing freeze versions, adapters and scoring with the maintainer. Match hardware, capture,
   durability, sustainable load and complete responses. A summary cannot
   substitute for a transcript. Claim both wins only if both are measured.
