# Native Vortex search layout and the SereneDB comparison

Design recommendation, December 13, 2026. No Bifrost timing or new file edition
is claimed. Keep the agreed self-contained storage boundary. The physical
constants below are starting values for comparison, not public contracts.

## Where to compete

I checked the current upstream 1B rows against the [pinned results](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/frontend/results.json).
They match. SereneDB 26.09.1 is the only entry completing all 92 queries
in both modes. The [SQL](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/serenedb/queries.sql)
and [scorer](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/frontend/src/shared/lib/metrics.ts)
give these comparison points. For each completed query take the first time
for cold and the faster of the two warm times for hot. Convert to ms, add
10 to each time, then take the geometric mean within each row. Fastest
counts include ties and compare only available entries for each query.

| Queries | Hot shifted ms | Cold shifted ms | SereneDB fastest hot / cold |
|---|---:|---:|---:|
| Q01–32 counts | 37.37 | 449.22 | 29 / 9 |
| Q33–53 ranked | 44.98 | 1,862.88 | 16 / 4 |
| Q54–67 groups | 149.22 | 1,089.81 | 3 / 2 |
| Q68–83 recent and unordered | 21.68 | 63.76 | 12 / 11 |
| Q84–92 trace joins | 1,554.23 | 5,274.33 | 8 / 4 |
| All 92 | 63.05 | 644.49 | 68 / 30 |

Beat the unrounded all-query means independently with 92 valid results in
each mode. Recompute for submission. This compares complete entries without
depending on the per-query fastest denominator. The times below are raw ms.

- **Protect the floor.** 22 hot queries finish in 10 ms or less. For example
  Q01 takes 7 ms and Q33 takes 6 ms. Measure the entire client round trip.
  Avoid per-file tasks, new catalog calls, result caching and per-block setup.
- **Win repeated operations.** Q61, Q62, Q65 take 252, 247, 258 ms hot.
  Quickwit reports 100.443, 112.313, 107.5 ms. Q31 takes 117 ms versus
  Elasticsearch DSL at 28.405 ms. Q27 takes 370 ms versus Manticore at 68 ms.
  Matching those five fastest results with every other time unchanged gives
  a 0.945 overall hot ratio. Just 6.17% slower shifted times elsewhere would
  erase the gain. These are opportunities to investigate, not proof that
  different adapters return identical answers.
- **Cold ranking has a distinct problem.** Q36–45, Q48–49 and Q51 each take
  6.04–10.24 seconds cold. Q40 goes from 7,164 ms cold to 47 ms hot.
  Halving raw cold times on these 13 alone at parity elsewhere gives a
  0.907 cold ratio. Timings cannot distinguish index opening, scanning,
  scoring and payload fetch. Attribute each separately. Do not assume
  SearchBench cold timings measure remote object storage.
- **Joins matter for both modes.** All nine hot times fall between 1,402
  and 1,632 ms despite different predicates. Test the shared trace-membership
  step before spending effort on individual token queries. The range alone
  does not establish a bottleneck.

## What competitors already do

SereneDB's [adapter](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/serenedb/create.sql)
enables frequencies, norms, positions and BM25 top-k optimization. IResearch
describes [adaptive 128-document blocks](https://serenedb.com/blog/search-optimization-5),
[vectorized scoring and MaxScore](https://serenedb.com/blog/search-optimization-2)
and [batched winner selection](https://serenedb.com/blog/search-optimization-1).
These are published techniques. The exact path taken by the submitted binary
is unverified. [Lucene](https://lucene.apache.org/core/10_3_1/core/org/apache/lucene/codecs/lucene103/Lucene103PostingsFormat.html)
also packs blocks and separates positions. [ClickHouse](https://clickhouse.com/blog/clickhouse-full-text-search-object-storage)
documents sparse term routing and batched dictionary reads. [Tantivy](lexical-search.md)
exposes decoded ID and frequency blocks. Matching these techniques alone is
unlikely to win. Our opportunity is to carry the same row coordinates from
the inverted index through time filtering, grouping, joins and payload reads.

## Proposed physical layout

Use one optional versioned layout per indexed field inside the existing
immutable file. Keep the regular data child independently readable. The
[writer](../../../../crates/vala/vala-bifrost-redux/src/vortex/mod.rs) owns
the ordered input, reservations and publication. Put the common analyzer,
writer and reader under its vortex/text module. Oracle owns expressions,
statistics, row eligibility and final results. Follow the [Bloom](../../../../crates/vala/vala-bifrost-redux/src/vortex/bloom/mod.rs)
and [Variant](../../../../crates/vala/vala-bifrost-redux/src/vortex/variant/mod.rs)
patterns for attachment and selective reads. Neither supplies an inverted index.

| Independently addressable data | Contents | Reader |
|---|---|---|
| Field directory | Field ID, analyzer and format version, document kind, coverage, checked region bases and lengths, term block boundaries, document and token totals | Once per selected file and field |
| Sorted dictionary | Front-coded terms with restart points, exact document counts and offsets to posting streams. Inline singleton IDs where smaller. Start with 16 KiB pages | Locate requested terms together. Stream adjacent pages for prefixes |
| Posting directory and IDs | Counts, first and last ID, cumulative posting ordinal, byte offsets and codec tag. Short lists skip extra directory levels | Seek by ID, skip disjoint ranges and count fully eligible blocks |
| Frequency and length | Frequency minus one in posting order. Omit all-zero blocks. Exact packed token lengths in document order | Scoring and locating repeated positions |
| Position stream | Document-local token gaps with restart offsets per block. Bound seeks within an exceptionally long document | Phrase and proximity verification after candidate intersection |
| Score bounds | Maximum frequency and minimum length per block, separate from the ID path | Derive safe upper bounds at query time for compatible positive BM25 clauses |
| Original data and occurrence maps | Log row data or distinct content, ordered histories and endpoint-to-span mappings | Selected projections, evidence and matching occurrences |

Keep these as ranges, not independent objects. Coalesce adjacent needed
reads under the I/O budget. Avoid one request per posting block. Record fetched
versus consumed bytes so coalescing cannot hide excessive payload reads.
Do not replicate a dictionary per execution tile. Use checked region-local
IDs with a file base. Larger regions must split before ID overflow.

**Posting compression.** Start with blocks of 128 matches. Use packed gaps
for sparse IDs, a local bitset for dense ranges and a short integer tail for
partial blocks. Choose by actual encoded bytes including headers. Bound the
bitset span before allocating. For example, 128 hits spanning 256 rows need
32 bytes as bits. Gaps requiring four bits each need 64 bytes. Conversely a
65,536-row mask costs 8 KiB even for a handful of hits. A dense posting's
nth set bit corresponds to its nth frequency. Preserve that ordinal across
skips. Defer additional codecs until observed distributions justify them.

**Execution boundaries.** A block of 128 matches may span many existing
8,192-row granules. Clip by row ID, feed sparse selections or reusable
masks to the existing 65,536-row segment and worker tile interfaces. Preserve
null and delete masks and the short last tile. Use no global hit vector.
Choose the path once during planning. Unindexed OLAP columns retain the
existing writer, cache footprint and inner loop.

## How queries use the layout

1. **Q01, Q31 and Q61–65.** For a single term covering a fully visible
   region, use exact document frequency. For a contiguous eligible interval
   count matches by subtracting the number preceding each boundary. Seek
   with cumulative posting ordinals and decode only boundary blocks. For
   compound expressions first intersect or union matches, then count them
   in order without double counting. Use popcount on dense selections.
   Never add term counts to answer an OR. For Q63 verify positions first.
2. **Physical ordering matters.** The [log definition](../../../../crates/vala/vala-bifrost-redux/src/tables/logs/records.rs#L109)
   orders by environment, service, version and descending time within an
   hour. Time is monotone only inside a complete sort-key run. Derive exact
   time and minute boundaries from existing sorted columns once per run.
   Merge equal minute keys across runs, parts and workers. Avoid a per-hit
   timestamp conversion and hash insert. Use ordinary grouped execution
   if ordering is unproven or runs are too fragmented. Start without a
   persisted minute index. Q73 and Q81 bypass text entirely.
3. **Q27 and pattern queries.** A leading wildcard has no usable prefix.
   Scan the term dictionary once per selected region, verify matching terms
   and union their postings. Measure dictionary versus posting work before
   adding any substring structure. Use exact fallback on expansion pressure.
   Preserve row-level combinations for Q24, whose [adapter documents a
   divergence](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/serenedb/README.md).
4. **Q33–53.** Combine authorized corpus statistics across indexed, uncovered
   and live data once. Apply structured eligibility before admitting winners.
   Score batches of matches from frequency and length columns. Use bounds only
   when valid for the entire expression and actual scoring statistics. Skip
   only strictly below the competitive threshold unless ties are proven safe.
   Keep bounded worker winners, merge globally, group winning IDs by payload
   range and restore final order. Never read every body to return 100 hits.
   Uncovered rows may require exact analysis. Check multi-term, expansion
   and phrase ranking independently against exhaustive scores.
5. **Q68–83.** A time bound may stop work only after all remaining eligible
   runs, overlapping files and live input are unable to improve results.
   Unordered limits can stop after enough exact eligible rows.
6. **Q84–92.** Filter first, gather only nonempty trace keys, and use the
   existing equality semi-join against service-filtered keys. Use exact
   fixed-width IDs only if conversion is lossless. Deduplicate qualifying
   IDs across partitions. Compare a batched key scan with selective lookup
   before considering another durable index. Avoid a lookup per log hit.

**Agent telemetry.** Use identical posting mechanics with distinct part IDs.
Never apply row-based count shortcuts directly to part hits. Intersect
authorized role and history occurrences with eligible spans, reduce by
maximum matching content score per span, then limit. Distinct logical
statistics span files even though storage remains local. Phrases stay within
one part. Payload compression block boundaries cannot split a scoring document.

## Construction and proof

Build from final ordered batches under the existing shared memory budget.
Charge dictionary, token buffers, sort scratch, positions and finalization
before growth. Flush bounded complete index regions inside one object.
If a region cannot be indexed, omit the optional field index for that
object. Keep the coverage decision atomic at field level for the first edition. Never discard canonical data, split a direct
claim, introduce local spill or publish a partial region as complete.
Verify the writer can omit the optional layout before committing irreversible
bytes. A known uncovered region scans exactly. Invalid required data or a
failed read propagates through the ordinary query terminal status. Forge
rebuilds all affected IDs after rewrites. No new append acknowledgement,
catalog lookup or independent publication lifecycle.

Start comparisons with the normal client, writer, planner and worker path.
Use a forced exact evaluation on the same authorized cut as the correctness
control. Check a boundary crossing two versions, one delete, overlapping
sorted parts, null bodies, missing coverage and a repeated phrase. Break a
range endpoint and a score bound independently to verify the comparator.
Measure actual dictionary, ID, position, norm and payload bytes, physical
requests, blocks scored and skipped, scratch peak, allocation and cancellation.
Require positive execution evidence alongside zero-work claims. Separate
instrumented diagnosis from uninstrumented timing. Report complete load
time, storage and mixed-ingest latency. Preserve the landed OLAP baseline.

Keep positions independently readable by default. Compare positional and
exact residual phrase evaluation across the 14 affected queries and include
the writer cost on all rows. Keep the simple gap codec as a control against
adaptive blocks. Change the layout only if end-to-end evidence warrants it.
The edition, policy, authorized waits and exact scoring semantics still
need agreement before specification. No benchmark runs are authorized here.
