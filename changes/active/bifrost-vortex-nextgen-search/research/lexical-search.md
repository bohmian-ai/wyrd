# Choosing a lexical index for Bifrost and Wyrd

Design research, December 13, 2026. No dependency, format or new verification
wait approved. This is a source comparison. No Bifrost timings were collected.

## Scope of the comparison

The [engine design](../design/engine.md#search-implementation-recommendation)
selects native Vortex indexing. The library comparisons below explain which
techniques informed the design. They introduce no additional runtime or
dependency.

## What to take from each

### Tantivy for lexical matching

A posting lists a document containing a term. Frequencies tell us how often it
appears. Positions let us check that words occur together in order. The
[inverted reader](https://github.com/quickwit-oss/tantivy/blob/ce201d5ed094d9fc220d872f3ee48f28a77839e3/src/index/inverted_index_reader.rs#L284)
exposes blocks and individual postings and supports selective warming.
Index searchable text without storing a second retrievable body. Keep term
frequencies, positions and field lengths where ranking and phrases require them.
Do not pay for positions on a plain term count. Compare the actual ranges read.

Use a typed query with the agreed analyzer. Verify punctuation, case, repeated
terms, long identifiers, token infix and phrase boundaries against the SQL
contract. A parser default must never silently change matching. Use a separate
document per logical part so a phrase cannot cross messages. For logs preserve
the mapping even for empty or null bodies.

The [statistics interface](https://docs.rs/tantivy/0.27.0/tantivy/query/trait.Bm25StatisticsProvider.html)
accepts document count, token count and term document frequency. Both
[term](https://github.com/quickwit-oss/tantivy/blob/ce201d5ed094d9fc220d872f3ee48f28a77839e3/src/query/term_query/term_query.rs#L100) and
[phrase](https://github.com/quickwit-oss/tantivy/blob/ce201d5ed094d9fc220d872f3ee48f28a77839e3/src/query/phrase_query/phrase_query.rs#L120)
weights use it. This lets Oracle supply common statistics across files.
It does not compute those statistics for us. Verify score arithmetic, length
encoding and ties against the agreed reference. If scores differ, keep postings
and calculate the required score at Oracle. [Block pruning](https://github.com/quickwit-oss/tantivy/blob/ce201d5ed094d9fc220d872f3ee48f28a77839e3/src/query/boolean_query/boolean_weight.rs#L74)
has query shape and frequency prerequisites. Require exhaustive equivalence
before using a bound for filtered, phrase or combined expressions.

The [single-segment writer](https://github.com/quickwit-oss/tantivy/blob/ce201d5ed094d9fc220d872f3ee48f28a77839e3/src/indexer/single_segment_index_writer.rs#L10)
is hidden from generated documentation in the inspected source and exposes
memory usage. A usage reading after allocation cannot enforce admission.
Check the chosen release's supported writer path, peak buffers during finalize,
worker ownership and cancellation. Prefer the ordinary supported API if it
meets those constraints. Reject an unbounded build even if reads are fast.

### Quickwit for remote reads

Quickwit's [packager](https://github.com/quickwit-oss/quickwit/blob/7e8ddb7e14344031741d079c00ab985c9a1bba08/quickwit/quickwit-indexing/src/actors/packager.rs#L206)
prepares frequently needed metadata for an immutable split. The
[leaf](https://github.com/quickwit-oss/quickwit/blob/7e8ddb7e14344031741d079c00ab985c9a1bba08/quickwit/quickwit-search/src/leaf.rs#L133)
opens the footer and cached metadata, then warms required ranges. Its
[reservation path](https://github.com/quickwit-oss/quickwit/blob/7e8ddb7e14344031741d079c00ab985c9a1bba08/quickwit/quickwit-search/src/leaf.rs#L211)
shows where cache misses can charge memory before fetching. The
[root fetch phase](https://github.com/quickwit-oss/quickwit/blob/7e8ddb7e14344031741d079c00ab985c9a1bba08/quickwit/quickwit-search/src/root.rs#L1128)
retrieves selected documents after partial results have been combined.

Apply this by storing the segment directory and offsets with the Vortex file.
Use existing async reads and admitted buffers before synchronous decoding on
existing workers. Trace every unexpected read during decoding. A missing
prefetch must yield to the I/O owner or use exact evaluation, never block an
async worker or return a false miss. Test both rare terms and wide dictionary
expansion. Warming an entire dictionary for a tiny result can dominate cold
latency. A separate Quickwit deployment would also require reconciling split
visibility, deletes and merges with Oracle's authorized live and sealed view.
There is no independent serving requirement to justify that here.

### OpenObserve for columnar execution

The [builder](https://github.com/openobserve/openobserve/blob/d167b1217138756c99e4b8b840018448ea2ef802/src/tantivy_utils/src/index_builder/mod.rs#L60)
packages a separate Puffin object. Its [text schema](https://github.com/openobserve/openobserve/blob/d167b1217138756c99e4b8b840018448ea2ef802/src/tantivy_utils/src/index_builder/mod.rs#L157)
uses Basic postings and disables field norms on the full-text field. This
configuration cannot by itself supply phrase positions or normal length-aware
BM25. The [parallel builder](https://github.com/openobserve/openobserve/blob/d167b1217138756c99e4b8b840018448ea2ef802/src/tantivy_utils/src/index_builder/parallel.rs#L130)
merges chunks in order and [checks row alignment](https://github.com/openobserve/openobserve/blob/d167b1217138756c99e4b8b840018448ea2ef802/src/tantivy_utils/src/index_builder/parallel.rs#L344).
The [search result](https://github.com/openobserve/openobserve/blob/d167b1217138756c99e4b8b840018448ea2ef802/src/search/src/tantivy/search.rs#L42)
can exclude a file or supply a row bitmap. Borrow this execution pattern.
Prove segment and document to row correspondence across sorting, nulls,
multiple batches and compaction. Use an explicit map where order is insufficient.
Never expose those physical IDs as durable identifiers.

OpenObserve's [billion-log report](https://openobserve.ai/blog/openobserve-vs-clickhouse-one-billion-logs-benchmark/)
covers 19 queries and changes file sizing. Its headline result cannot predict
the [92-query SearchBench result](../design/workloads.md#searchbench-success-criteria).
Compare matched file layouts before attributing any difference to the index.

## Three different result identities

| Caller | Unit indexed | What must happen before returning results |
|---|---|---|
| Oracle log query | Log body | Intersect row selection with visibility and structured filters. Count or group directly. For relevance, merge eligible hits with common statistics and deterministic ties, then fetch winners. |
| Agent trace query | Distinct searchable part within a bounded region | Resolve eligible role and history occurrences, take each span's maximum matching score, deduplicate spans, then limit. Use trace and reverse-link lookups independently. |
| Verifier Agent | Passage from a canonical extraction unit | Restrict to authorized source selections, rank passages, recover original context and issue invocation references. Validate selected evidence before recording. |

For example, if the 100 highest-scoring documents are ineligible, filtering a
top 100 afterward returns nothing even if the next 100 qualify. Likewise 100
matching parts can belong to one span. Stop only when remaining candidates
cannot improve the requested number of distinct eligible results.

**The hardest telemetry cost is global uniqueness.** A prompt occurring in
20 files can be stored once per file and still count once in the logical
ranking corpus. Summing local document frequencies is wrong. Compare a
reference distinct union of authorized content identities, including live
rows, with any proposed maintained summaries. Count its bytes, CPU and waits.
Revision 3 keeps storage local to each file. Keep filter-only queries free
of this scoring work. Repeated occurrences still identify every matching span.

## Can this beat SereneDB?

I recalculated the following from the [1B results](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/frontend/results.json)
and [query definitions](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/serenedb/queries.sql).
For each query take the faster warm time in ms and add 10. The middle column
is the geometric mean of that quantity for SereneDB over the full family.
The last column is the geometric mean of Quickwit divided by SereneDB on
only their shared completed queries. Lower is better.

| Family | SereneDB shifted ms | Quickwit ratio and coverage |
|---|---:|---:|
| Counts | 37.37 | 2.38× on 29/32 |
| Ranked | 44.98 | 4.77× on 19/21 |
| Groups | 149.22 | 0.72× on 13/14 |
| Recent and unordered | 21.68 | 2.58× on 16/16 |
| Trace joins | 1554.23 | No coverage on 9 |
| All | 63.05 | 2.35× on 77/92 |

These are application results. [Quickwit's adapter](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/quickwit/README.md)
documents differences including Q67 grouping and checks ranked totals rather
than winning documents. OpenObserve has no entry in this snapshot.
[SereneDB already indexes positions, frequencies and norms and optimizes BM25](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/serenedb/create.sql).
No library choice establishes an advantage.

If ranked queries cost 1.5× on shifted times and 25 remaining queries tie,
the 46 counts and groups must average below 1.5^(-21/46) = 0.831×.
At 0.80× the overall ratio is 0.981×. This is a sensitivity calculation,
not a forecast. Report both modes independently. Compare OpenObserve on
identical data and semantics before making a direct performance claim.

### Differences between query families

- Q01 and Q61 share the common term error. Count directly from term metadata
  only when all rows are visible and coverage exact. Otherwise intersect
  eligible rows. For Q61 count intersections with contiguous minute ranges
  inside each sorted service run and merge by minute. Neither requires bodies.
- Q33 and Q53 compare plain ranking with constrained ranking. Apply filters
  before admitting winners. Measure how many candidates actually get scored.
  Recheck score bounds against exhaustive results with skewed file statistics.
- Q46–50 require an explicit expansion and scoring rule. Tantivy's
  [regex](https://github.com/quickwit-oss/tantivy/blob/ce201d5ed094d9fc220d872f3ee48f28a77839e3/src/query/regex_query.rs#L78)
  and [fuzzy](https://github.com/quickwit-oss/tantivy/blob/ce201d5ed094d9fc220d872f3ee48f28a77839e3/src/query/fuzzy_query.rs#L182)
  paths use a [constant scorer](https://github.com/quickwit-oss/tantivy/blob/ce201d5ed094d9fc220d872f3ee48f28a77839e3/src/query/automaton_weight.rs#L90).
  For per-term BM25, stream matching dictionary terms and score their
  postings under the agreed expansion semantics. Never silently truncate
  expansions or treat a constant as relevance. Verify against exact scoring.
- Q84 probes service membership by trace ID after lexical selection. Q73
  exercises service/time alone. Both expose work outside the index library.

### Large payloads

For 100 calls containing successively 1 through 100 unchanged prefix parts,
there are 5,050 logical occurrences but only 100 distinct parts if each turn
adds one new unique part. Within one region index 100 documents and store
100 parent links plus span endpoints. Keep reverse access from a matching
part to prefix nodes and from their subtrees to span endpoints. A flat list
of every inherited part per span recreates quadratic metadata. Compare the
cost of subtree traversal with flat lists on short histories and branching.
A match on the first part still has 100 eligible spans. Returning all histories
still requires emitting 5,050 occurrences. This example describes logical work,
not a compression ratio. Measure physical bytes read for a single large part,
a full history and a metadata-only waterfall separately. Avoid decoding a
whole history to show one matching part. A single giant unique part remains
one scoring document even if its payload spans many compressed blocks.
