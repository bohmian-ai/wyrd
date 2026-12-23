# Vortex source research for Bifrost

Source: upstream develop commit `fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915`,
dated 2026-11-30. Research was read-only against a shallow clone outside the
Wyrd workspace. No builds, tests, benchmarks, dependency changes, or production
edits were performed. Findings about this commit are not promises about a
published release.

## Assessment

Vortex's strongest advantage is preserving compressed representations long
enough to avoid decoding, copying, and writing intermediate arrays that a
query does not need. Its file layout, encodings, compute kernels, and scan
planner cooperate to achieve that. It is general columnar processing
infrastructure; these mechanisms do not depend on AI-specific workloads.

The tradeoff is additional scan preparation, encoding-aware dispatch, richer
writer decisions, and eventual Arrow materialization. Those costs can exceed
the savings for small or unsupported operations. There is no source basis for
a fixed latency surcharge on every Wyrd request, or a universal speedup.

Some algorithms can improve our existing Arrow/DataFusion/Parquet owners.
The full benefit of keeping FSST/ALP/FastLanes values encoded through computation
requires compatible representations and kernels. Importing the compressor
after Parquet decoding does not recover work already performed.

## Coverage

All workspace areas were inventoried; core CPU execution and storage paths
were traced in depth. Peripheral bindings and GPU/tooling areas were inspected
for integration, maturity, and portability consequences.

| Area | Coverage and role |
|---|---|
| Arrays, buffers, masks, compute, sessions, macros and utilities | Lazy execution, canonicalization, kernel dispatch, selection representation, ownership and fused primitive chains. |
| Specialized encodings and BtrBlocks compression | FSST, ALP, FastLanes, dictionaries, runs, sparse values, Variant; other codecs inventoried and checked for edition restrictions. |
| Expressions, functions, Arrow, scan and DataFusion | Expression conversion, fallback predicates, native scan boundary, Arrow output, V1/V2 behavior and cache lifetimes. |
| Layouts, files, I/O, cloud and IPC | Segment layout, footer handling, custom metadata, coalescing, in-flight reads, streaming, writers and content identity. |
| JSON, tensor, spatial and row extensions | Optional domain functionality; not required for the Bifrost format comparison. Row encoder has explicit unsupported extension/Variant types. |
| Table abstractions | Experimental file-list abstraction, not a replacement for Iceberg coordination or semantics. |
| DuckDB, Python, Java, C/C++, FFI, CUDA | Maintained integration surfaces; DuckDB can consume some encoded representations directly. GPU path cannot provide Wyrd's identical Apple Silicon CPU path. |
| Benchmarks, SQLLogicTest, fuzzing, compatibility, release/CI, CLI/web | Methodology, supported targets, edition compatibility, correctness infrastructure and inspection tools. |

## Execution and request latency

The normal file-backed DataFusion flow is:

```text
Oracle source binding
  -> Vortex file/schema/expression preparation
  -> native pruning and supported filter/projection
  -> Arrow RecordBatch export
  -> residual DataFusion expressions
  -> ordinary DataFusion joins, sorts and aggregates
  -> Wyrd result IPC
```

The adapter does not replace every DataFusion operator with encoded execution.
Unsupported expressions remain residuals, and those residuals can require
additional raw columns. One unsupported computed projection conservatively
keeps the complete projection in DataFusion. See
[expression splitting](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-datafusion/src/convert/exprs/mod.rs#L181-L234)
and [scan/export/residual ordering](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-datafusion/src/persistent/opener.rs#L670-L690).

Concrete costs and countermeasures:

- File open can issue a HEAD, tail read and additional footer reads. Supplying
  known size or a cached footer removes some I/O, but the caller must preserve
  immutable identity and stale-object checks. Plain open does not automatically
  enable all available caches.
  [Open options](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-file/src/open.rs#L122-L192).
- Per-file schema adaptation, expression simplification/binding/conversion,
  metrics and reader setup remain even when payload bytes are deferred.
  [VortexOpener](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-datafusion/src/persistent/opener.rs#L252-L529).
- Canonical primitive buffers can be shared with Arrow. Compressed strings
  still need decoding when returned. Arrow string-view export defaults to
  buffer compaction, which may copy selected backing bytes; turning that off
  may retain substantially more memory.
  [Arrow compaction option](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-arrow/src/options/mod.rs#L61-L70),
  [byte-view export](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-arrow/src/executor/byte_view.rs#L54-L72).
- The V2 scan cache holds lowered plans, predicates, dictionary values and
  retained segments, but the DataFusion map keeps weak references. Overlapping
  scans can share state; independent queries do not automatically retain it
  indefinitely.
  [ScanCache](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-scan/src/execution/cache.rs#L26-L64),
  [weak-cache integration](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-datafusion/src/persistent/opener.rs#L777-L795).
- At this commit the persistent adapter defaults to V1; `scan_v2=false`.
  Predicate pushdown defaults on; computed-projection pushdown defaults off.
  Projection pruning is still distinct from computed-expression pushdown.
  [Actual defaults](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-datafusion/src/persistent/format.rs#L197-L236).
- The ordered branch of the V2 driver collects and sorts mapped batches before
  yielding them. That is a source-proven first-batch/memory concern for this
  specific branch, not a measured regression in the default adapter.
  [Ordered driver](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-scan/src/execution/driver.rs#L176-L191).

For Wyrd, staged and published Oracle queries pay the relevant file-scan costs.
Memtable reads already start from Arrow. Scribe encoding runs in background;
verification and gateway calls do not start paying a file decoder solely
because storage changes. Background compression can nevertheless raise caller
latency indirectly through CPU/memory contention. The experiment must keep
the existing asynchronous acknowledgement boundary intact.

## Actual encoded-compute advantages

| Mechanism | What source implements | Important limit |
|---|---|---|
| FSST strings | Compress a constant for equality against encoded strings; read byte lengths without reconstructing strings; retain compressed values through filtering. | Returning strings requires decoding; ordering/nonconstant predicates and some pattern forms fall back. |
| ALP floats | Translate a constant predicate to encoded integer bounds and handle exceptional values separately. | Applicable predicate/type/encoding combinations are limited; exceptions add work. |
| Bitpacked integers | Unpack and compare into a selection bitmap without allocating a complete primitive result array. | Blocks may still be unpacked; dense/heavily patched selections can use full decode. |
| Delta encoding | Group sparse takes by touched chunk and decode each touched chunk once. | One selected value can require a whole chunk decode. |
| Dictionary predicates | Evaluate a constant predicate on dictionary values and gather results through codes. | Declines the optimization when dictionary size exceeds row count, or the RHS is unsupported. |
| Primitive-chain fusion | Execute compatible operations in 1,024-row scratch blocks; only final output needs a full-length allocation. | Fusion is disabled for arrays of 2,048 rows or fewer because overhead can exceed saved traffic. |
| Adaptive selection | Reuse all/none, bitmap, indices and contiguous-range masks; select sparse, dense, SIMD or ownership-aware compaction paths. | Extra representations consume memory; thresholds and codec capabilities matter. |

Sources:
[FSST equality](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/encodings/fsst/src/compute/compare.rs#L25-L122),
[FSST byte lengths](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/encodings/fsst/src/compute/byte_length.rs#L20-L35),
[ALP comparison](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/encodings/alp/src/alp/compute/compare.rs#L25-L99),
[bitpacked compare](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/encodings/fastlanes/src/bitpacking/compute/compare.rs#L4-L9),
[delta take](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/encodings/fastlanes/src/delta/compute/take.rs#L30-L94),
[dictionary crossover](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-array/src/arrays/dict/compute/compare.rs#L21-L54),
[fusion eligibility](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-array/src/executor.rs#L561),
[selection strategy](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-buffer/src/filter/mod.rs#L5).

These are source constants and mechanisms, not measurements of Bifrost gains.

## Writer, layout and I/O tradeoffs

The default writer uses separate granularities: 8,192-row statistics zones,
roughly 1 MiB uncompressed data segments and 2 MiB physical buffering. It
can combine cheap statistics with appropriately sized I/O and decoding units.
Parquet already has row-group/page/index distinctions, so the existence of
multiple levels alone is not a new benefit.
[Writer strategy](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-file/src/strategy.rs#L84-L156).

Adaptive compression samples data, evaluates candidates, reuses sample/stat
work, detects constants and limits cascades. It canonicalizes and compacts
input, which can allocate/copy. Default encodings favor inexpensive reads;
heavier general compression is a separate preset choice.
[Compression input](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-compressor/src/compressor/cascade.rs#L165-L197),
[selection](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-compressor/src/compressor/select.rs#L78-L190),
[presets](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-btrblocks/src/builder.rs#L33-L116).

Integration must supply real Bifrost budgets:

- Compression and statistics concurrency default to host parallelism, not our
  configured role budget.
  [Compression concurrency](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-layout/src/layouts/compressed.rs#L76-L102).
- `Backpressure` tracks byte progress; it is not a complete byte-admission
  limit. Bounded channels alone do not prove a bound on all concurrent column
  work and buffers.
  [Accounting contract](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-io/src/backpressure.rs#L19-L40).
- Object-store reads default to 192 requests per source; coalescing can span
  16 MiB and include 1 MiB gaps. Those defaults can increase both unused bytes
  and contention. Use the existing node-wide store owner/limiter.
  [Reader](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-io/src/object_store/read_at.rs#L40),
  [coalescing](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-io/src/read_at.rs#L61).
- Read coalescing and shared in-flight requests save round trips but introduce
  driver, future and coordination overhead.
  [FileSegmentSource](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-io/src/segments/file.rs#L300).
- Zone maps skip children beneath nullable struct ancestors for correctness.
  Nested pruning must be proved for our exact data.
  [Statistics guard](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-layout/src/layouts/zoned/writer.rs#L119-L136).

Native keyed metadata segments at this commit can hold tenant proof, including
duplicate-key rejection. Loading metadata is optional and must be explicitly
enabled before decoding. Availability in a chosen release remains to be
checked. Keep Bifrost's own streaming checksum: the writer summary still has
a checksum TODO.
[Metadata writer](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-file/src/writer.rs#L228),
[metadata reader](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-file/src/open.rs#L192),
[summary](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-file/src/writer.rs#L956).

## What Bifrost already does

The Wyrd source investigation found actual enabled behavior, not merely
dependency features:

- `OracleSessionShape::apply` enables filter pushdown, predicate reordering,
  Bloom reads and page indexes:
  [resources.rs](../../../../crates/vala/vala-bifrost-redux/src/resources.rs).
- `FileReadPlan` calls the fork's `PerFileParquetReadPlanner` for projected
  leaves, decode-time row filters, row-group/page predicates and adapted
  schemas:
  [nested_pushdown.rs](../../../../crates/vala/vala-bifrost-redux/src/oracle/nested_pushdown.rs).
- Frequent Variant keys are shredded; tests exercise real nested-leaf scans.
- Warehouse reads reuse decoded footer metadata and compressed byte ranges;
  hits share `Bytes`. A per-open HEAD enforces stale-object behavior:
  [exec.rs](../../../../crates/vala/vala-bifrost-redux/src/oracle/exec.rs),
  [range_cache.rs](../../../../crates/vala/vala-bifrost-redux/src/storage/range_cache.rs).
- Scan sizing uses surviving row groups and projected decoded bytes.
- DataFusion's view-type preference is enabled by default and not overridden.
  That does not prove every expression preserves views; plan/profile evidence
  is needed before asserting avoidable string copies.
- Predicate-cache and fully-matched-group machinery exists in the fork, but
  effective use/hit rates were not established.

Consequently, none of these findings establishes a missing Bifrost optimization.

## Transfer options while retaining Parquet

| Direction | Existing owner | Assessment |
|---|---|---|
| Fuse decode, predicate evaluation and mask construction | Parquet decoder / DataFusion scan | Strong algorithmic candidate if profiles show decoded values immediately discarded. Reuse existing decoder filters first. |
| Sparse takes grouped by decode unit, with dense fallback | Parquet decoder | Applicable where that decoder permits indexed/chunk decode. Vortex's encoded bit layout itself is not portable to Parquet. |
| Dictionary-domain predicates and metadata-derived operations | Arrow/DataFusion expressions and Parquet scan | Avoid repeated value expansion when exact semantics permit; establish gaps before porting. |
| Reduce full intermediate arrays and view-to-owned conversions | Arrow kernels / bounded DataFusion expressions | Potential CPU/memory benefit. A general Vortex-style executor would be a new architecture, not an individual kernel improvement. |
| Reuse masks, bounded per-file plans and in-flight reads | Existing Oracle/scan/cache owners | General techniques; Bifrost already implements several. Preserve memory accounting, immutable identity and invalidation. |
| Encode-selection heuristics aware of decode cost | Existing Parquet writer | Borrow heuristics only within standard Parquet encodings. Writing Vortex encoding trees inside binary fields would change semantics and interoperability. |
| Adopt FSST/ALP/FastLanes compressed execution end to end | Vortex representation plus scan/kernel integration | This is the principal migration opportunity, not a free Arrow or Parquet feature switch. |

The standalone underlying `fsst-rs`, `alp` and `fastlanes` libraries are
separate from Vortex's array wrappers. Their algorithms and licenses must be
assessed at the actual adoption boundary. Vortex's own crates use Apache-2.0.

Do not add a Parquet -> Arrow -> Vortex recompression step per query. It pays
the Parquet decode first, then introduces extra work. A persistent compressed
cache might amortize that work, but adds representation ownership, invalidation
and memory duties; the inspected code provides no evidence that Bifrost needs it.

## Maturity, compatibility and benchmark interpretation

There is substantial substrate validation: independent Arrow conformance
inputs, nested/Variant fuzzing, SQLLogic tests for DataFusion and DuckDB, and
old-reader/new-writer edition compatibility checks.
[Arrow harness](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-arrow/src/test_harness/mod.rs#L4-L13),
[Variant fuzzing](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/fuzz/fuzz_targets/variant_file.rs#L40-L57),
[compatibility tests](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-test/compat-gen/README.md#L3-L6).

Frozen editions and experimental encodings have different guarantees.
File-format stability does not imply stable Rust APIs or that every encoding
at HEAD belongs to a stable edition.
[Edition contract](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/vortex-edition/src/lib.rs#L4-L6).
CPU packaging covers Wyrd's three platforms; that is promising evidence, not
a successful Bifrost integration test.
[Targets](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/.github/workflows/package.yml#L27-L33).

The public random-access benchmark takes known row indices. It distinguishes
warm handles from reopened files; it is not equivalent to Bifrost SQL trace
lookup, tenant validation and IPC. Its Parquet baseline is reasonably tuned,
but differs from Bifrost's own layout and encoding policies.
[Random-access methodology](https://github.com/vortex-data/vortex/blob/fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915/benchmarks/random-access-bench/README.md#L3-L37).

The newer V2 scan path and some encodings are opt-in/experimental. Record the
actual release/commit, edition and effective options in the Bifrost experiment;
do not combine claims from different configurations.

## Consequences for the experiment

Keep the agreed Scribe -> publication/promotion -> Oracle comparison.
This research adds concrete things to verify within that scope:

- Preserve our CPU, memory, object-store, asynchronous recording and
  acknowledgement boundaries while integrating Vortex's workers.
- Prove actual filter support and exact nested/Variant behavior, including
  fallbacks. Record the selected scan implementation and stable edition.
- Measure first-result behavior where existing diagnostics permit, alongside
  complete-query latency; do not silently adopt an all-results buffering path.
- Ensure footer/layout cache reuse is real under our owner lifetimes; preserve
  stale-object and tenant validation rather than obtaining a speedup by
  skipping them.
- Preserve checksums and exact Iceberg publication evidence independently of
  upstream writer convenience APIs.
- Keep any proposed Parquet/Arrow improvement separate from the baseline
  comparison, or apply it as an explicitly identified control. Do not blur
  format effects by optimizing only one unrelated part of an arm.

No evidence here establishes a Bifrost performance gain, a current Bifrost
defect, or completed Iceberg integration. Those remain experimental questions.
