# Bifrost log search and agent telemetry

Use [revision 4](../spec.md) for acceptance criteria and the
[implementation plan](../plan.md) for dependencies and progress.

## Goal and context

This packet has two goals. Win the full SearchBench leaderboard with
general-purpose log search, and lead on OpenTelemetry agent trace retrieval,
content search and storage efficiency. SearchBench supplies the log workload.
Agent telemetry needs separate evidence for full histories and linked traces.

ClickBench remains in the [ongoing OLAP workstream](../../bifrost-vortex-nextgen-olap/spec.md).
Its tasks, targets and qualification stay there. Reuse the existing scan and
aggregation interfaces without depending on unfinished optimizations.
The [specification](../spec.md) governs scope and acceptance.

## Dependency and scope

The [engine](engine.md) owns text matching for every consumer.
Use the [combined sequence](notes.md#delivery-order) for dependencies.
Artifact search remains a separate consumer.

## Agreed hybrid indexing policy

Built-in telemetry tables have workload-specific index defaults. Additional
fields and custom tables require explicit index configuration. Index policy
does not enable content capture or change read permissions. The maintainer agreed to these defaults.

| Field | Index | Default |
|---|---|---|
| String log body | Positional full-text | Enabled |
| Trace ID | Exact binary | Enabled |
| Linked trace ID | Reverse lookup | Enabled |
| Agent, model and tool names | Dictionary and equality | Enabled |
| Conversation ID | Exact lookup | Enabled |
| Input and output messages | Full-text | Enabled when captured |
| System instructions | Full-text | Opt-in |
| Tool arguments and results | Full-text | Opt-in |
| Retrieved documents | Full-text | Opt-in |
| Custom table text fields | Full-text | Opt-in |

Revision 3 classifies
explicitly typed parts by role and kind before indexing. A tool result in
a later input history still requires explicit tool-result indexing. Preserve
the original captured content and exact evaluation for unindexed data.

## Agreed default for agent content search

Return one result per matching span. Three matching parts in one span
produce one result. The same historical message in ten matching spans
produces ten results, even if all ten share one stored copy.

## Agreed relevance behavior

Callers explicitly request a relevance score or relevance ordering.
Selecting a text column, matching a phrase, counting, grouping and sorting
by time alone do not activate BM25. Returning a score does not sort rows.
Oracle resolves the scoring method at planning time from the logical
search field, independent of physical index coverage.

- Log bodies and ordinary custom text use document BM25.
- Searchable GenAI content uses unique-content BM25 over the authorized
  corpus. Assign each span its highest matching content score. Repeating
  history cannot boost the score. Compaction and local dictionary IDs must
  never change logical content identity or ranking.
- Structured identifiers use exact matching.

Verify matched filter-only and scored requests through Oracle. Both must
find the same eligible spans. Require positive matching work and zero
scoring work for the filter, then positive scoring for a requested score.
Check repeated histories across files before and after compaction.
See the [approved caller contract](../spec.md#req-017--agent-content-search).

## Recommended architecture

Use the same Vortex writer, publication lifecycle and Oracle query planner.
Share token analysis, postings and positional matching. Keep the identity
of a search result specific to its source.

- For logs, index body tokens against file-local row IDs. Combine matching
  rows with structured filters before aggregation, ranking or retrieval.
- For agent content, index each distinct policy-selected text part once per bounded
  region and analyzer. Resolve matching parts through message roles and
  history occurrences to span rows. Preserve all logical occurrences.
- For trace retrieval, use binary trace and reverse-link lookups independently
  of content search. Fetch full attributes only where the caller needs them.

**Agreed storage boundary.** Keep Vortex files self-contained. Share exact
parts, history prefixes and postings within bounded local regions. Forge
rebuilds sharing when it rewrites rows together. No shared packs or persistent
cross-file references. Revisit only if measured residual duplication after
compression and compaction prevents meeting a storage or indexing target.
[Exgentic frequency analysis](../research/agent-trace-content.md#frequency-in-exgentic)
explains the tradeoff.
A query for a tool failure can find an authorized log, follow its trace ID
to a waterfall and load the selected span's recorded arguments and result.
Each request uses its own authorized cut. No trace ID grants access.

## Search implementation recommendation

Use the [native Vortex layout and common Oracle execution](../design/engine.md#search-implementation-recommendation).
The engine owns positional matching, BM25, coverage, writer admission,
field policy and edition decisions. Here we measure the [workload tradeoffs](../research/native-search-layout.md)
and specialize selection, reduction and retrieval for logs and spans.

## Recommended end-to-end flow

**Caller surface.** Use the shared SQL expressions. For agent discovery apply
field, role and part constraints on one occurrence through typed discovery.
Return span identity and matching field, role and ordinal when requested.
A part ordinal identifies evidence within a recorded call. It cannot
establish the original authoring turn across retries. Surface these
through the existing client and SDKs. Keep existing SQL, timeline, UI and
verifier projections intact. Do not give the benchmark its own evaluator.

**Data path.** Load supplied logs through BulkIngest and online traffic
through Scribe. Preserve the [engine's publication and query rules](../design/engine.md#proposed-architecture-and-end-to-end-flow).
For agent content choose lossless storage before discarding any original
representation. Restore exactly the same logical evidence on every read.

**Trace lookup at retention scale.** T1 uses file-local exact lookups for
owning trace IDs and incoming link targets, plus exact evaluation on
uncovered inputs. Preserve hourly service/time order. A resident routing
directory, partitioned global summaries, trace-first clustering and shared
content packs are deferred. Measure file probes across retention before
reopening any of those choices.

## SearchBench success criteria

Use the [upstream dataset, adapter and methodology](https://github.com/serenedb/searchbench#methodology).
The full comparison covers 92 queries on one billion OTel logs. Upstream
times client round trips, records cold and warm attempts, and reports load
time and storage separately. It does not validate cross-engine correctness.
Keep Wyrd result verification independent of the timing harness. A fast
wrong result, omitted query or incomplete stream cannot count as success.

The [published results](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/frontend/results.json)
at upstream revision `16739a8` (December 8, 2026) put SereneDB 26.09.1
first on `otel_logs_1b`. Its September 16 entry completed 92/92 queries
in both modes. Recomputing across all 16 entries gives 1.1098× hot and
2.1628× cold. Load took 309.557 s and storage was 120,492,957,248 bytes.
[Datadog BYOC won Hippodrome](https://www.datadoghq.com/blog/log-search-engine-benchmark/),
a separate 57-query cold S3 comparison excluding ranked search, joins and
other unsupported cases. It has no entry in the upstream 1B snapshot.

The [default sort](https://github.com/serenedb/searchbench/blob/16739a8/frontend/src/shared/lib/ranking.ts)
prioritizes supported queries, then completed queries, then speed.
[Hot](https://github.com/serenedb/searchbench/blob/16739a8/frontend/src/shared/model/state.ts)
uses the faster warm attempt. The [scorer](https://github.com/serenedb/searchbench/blob/16739a8/frontend/src/shared/lib/metrics.ts)
excludes times at or above 60 s from completion and averages ratios
geometrically after adding 10 ms to both times. For two complete entries
the per-query fastest denominator cancels. Aim for 92/92 and
`geomean((Wyrd_ms + 10) / (leader_ms + 10)) < 1` across all queries.
Against this snapshot that means a geometric mean of **shifted** Wyrd
hot times below 63.046 ms. A displayed 1.00× is unnecessary. Recompute
with the current field on submission. Report cold independently and monitor
load, footprint and S3 reads.

Use the [official conditions](https://github.com/serenedb/searchbench/blob/16739a8/README.md#hardware)
for a rank claim. A 1M slice can expose wrong mappings and a 100M run
can compare alternatives. Neither predicts 1B rank. No Wyrd run yet.

## Proposed end-to-end design

Load the supplied Parquet logs through Bifrost bulk ingest. Preserve field
semantics, timestamp precision, identifiers and attributes. Use the same
physical writer as ordinary ingest and compaction. A caller sends SQL through
the Bifrost client to Oracle. Oracle authorizes the sources, pins one view of
published files, committed hot objects and live captures, and returns rows
with the existing terminal status. Validate across publication and compaction
so rows neither disappear nor repeat.

## How to compete across the workload

These are recommendations. The medians below are my calculations from the
published SereneDB hot attempts grouped by [query SQL](https://github.com/serenedb/searchbench/blob/16739a8/serenedb/queries.sql).
They describe the competitor, not Bifrost measurements or per-query limits.

| Queries | Hot median | Proposed execution |
|---|---:|---|
| Q01–32 counts | 18 ms | Intersect sorted postings for sparse matches, combine dense masks for common terms. Count eligible bits without fetching bodies when exact. |
| Q33–53 ranked | 31 ms | Compute corpus statistics once per cut and query. Keep local top 100, merge globally and fetch winners. Use block score bounds only when conservative for the entire expression. |
| Q54–67 groups | 135.5 ms | Feed selections into existing grouped execution. Read dictionary keys or minute buckets only. Merge across files by value, never by local dictionary ID. |
| Q68–75 ordered | 14.5 ms | Visit newest eligible ranges first. Stop only when remaining timestamp bounds cannot improve the global result. |
| Q76–83 unordered | 7 ms | Stop after 100 qualifying rows without sorting. Q73 and Q81 need no text lookup. |
| Q84–92 joins | 1,567 ms | Project only valid trace IDs after filtering. Deduplicate and use a semi-join against service matches. Count each qualifying trace once across all partitions. |

Start performance investigation with counts and groups. They share one
selection path across 46 queries. Q61, Q62 and Q65 take 252, 247 and
258 ms versus the fastest reported 100, 112 and 108 ms. Test whether
operating directly on selected timestamp ranges removes enough decoding
and aggregation. Q27 takes 370 ms versus 68 ms. Measure dictionary bytes
and expanded postings for infix token matches before adding a substring
index. Cross-engine times are clues until match semantics are checked.
Halving nine expensive joins alone cannot compensate for doubling 46
comparably above-floor queries. Track the sum of log ratios by family.

## Workload verification

Apply the [shared regression controls](../design/engine.md#preventing-repeat-olap-regressions).
Hold unique text fixed in one region while increasing history repetitions.
Indexed token count stays fixed, matching spans grow and the SDK returns
exact evidence. Count input bytes processed, history metadata, references
and output bytes separately. Verify nonempty waterfall rows without prompt
decodes. Opening a selected span must recover the exact content and show
positive decoding on a controlled cold read.

**Proof.** Compare actual client results with exhaustive evaluation on the
same authorized cut. Include repeated terms, different tokens satisfying
different clauses, overlapping files, mixed indexed and live rows,
restricted visibility and compaction. Verify exact aggregates, valid
unordered membership and cardinality, and score/order with ties. Trace
real planner and worker selection, decoded bytes and rows. Force a scan
to check that execution evidence changes while results remain correct.
Missing measurements or a failed terminal status invalidate the comparison.

## Agent telemetry and shared execution

The [ongoing OLAP work](../../bifrost-vortex-nextgen-olap/spec.md) owns
prepared scans, fusion and reuse. Keep those defaults. A column without
text policy should pay no tokenizer, postings, position reads or index
allocation. Admit search under shared budgets and measure displacement of
prepared OLAP data, writer throughput and interactive latency during mixed
traffic. Include the cost of writing positions in the comparison above.
No change to the OLAP packet is proposed.

SearchBench trace joins measure log correlation. Agent telemetry adds
three distinct caller outcomes.

1. A [trace verifier](../../../../architecture/bifrost-design.md#durability-and-visibility)
   retrieves one exact binary ID across retained history without a time
   filter. Preserve start-time and span-ID order and the 10,001 row limit.
2. [Bifrost::trace_timeline](../../../../crates/shared/wyrd-client/src/bifrost/facade.rs)
   also needs every span of every trace that links directly to the target.
   Find authorized source trace IDs by linked target ID, add the target,
   then gather matching spans on the same cut. Never recurse. Preserve
   existing client ordering, deduplication and full-record return. Test via
   the [SDK journey](../../../../crates/shared/wyrd-client/tests/integration/pg_bifrost_e2e/trace_timeline.rs).
3. For discovery, filter on existing typed model, conversation, operation
   and usage [fields](../../../../crates/vala/vala-bifrost-redux/src/tables/traces/spans.rs).
   Preserve raw [OTel attributes](https://opentelemetry.io/docs/specs/semconv/registry/attributes/gen-ai/).
   Evaluate typed agent ID and tool name projection against actual filters.
   Read large payloads only for selected rows and requested fields.

**Agent content changes the comparison.** The [payload research](../research/agent-trace-content.md)
identifies distinct reads for waterfall, span detail, linked timeline,
verification and content discovery. The UI already separates metadata
from detail. Both timeline and verification select attributes, events and
links. Measure full-record delivery independently. Preserve each model
call's actual history, including repeated parts, missing content and
references. The maintainer confirmed first-class field-aware search of captured agent
content. Capture remains optional. Log positions do not settle the physical
design for prompts.

**History sharing in revision 3.** Within a bounded, tenant-local region of an
immutable Vortex file, store each exact content part once and index each
distinct searchable text once per analyzer. Encode ordered input histories
as shared prefixes. A span points at its own history endpoint. Resolve text
matches through role and field occurrences to authorized span rows. Keep
the logical Variant unchanged. Replace supported repeated values in physical
attributes with references. Never keep a full duplicate in the residual.
Share exact prefixes across calls, branch on edits and preserve retries,
roles and repeated occurrences. Preserve original JSON string spelling.
The [worked example and tradeoffs](../research/agent-trace-content.md#sharing-history-without-losing-evidence)
cover JSON strings, branching, reverse lookup, compaction and limits.
Revision 3 selects local prefix sharing. Ordinary compression and flat
part references are measurement controls only. A1 establishes reversible
in-memory behavior. A3 owns the durable representation under the edition
approved at integration. The [cross-file investigation](../research/agent-trace-content.md#cross-file-sharing-investigation)
quantifies repetition across files and the limits of hourly compaction.
Make the one-call-per-file case explicit. Local sharing saves no repeated
history across those files until they are rewritten together. Measure actual
payload and posting bytes after compression, before and after Forge, including
retained copies. No persistent cross-file references in this release.

**Trace retrieval in revision 3.** Retain hourly service/time order.
Changing to trace-first clustering affects the current layout authority
and still leaves cross-hour traces and incoming links unresolved. Start
with the existing trace-ID Bloom pruning as control. Compare a compact
binary ID lookup for spans and reverse link targets inside immutable
Vortex files. A target maps to candidate linking rows, whose source IDs
are read only after visibility checks. Never tokenize IDs. Keep the
planner rewrite limited to equivalent expressions. Unindexed sources and
live captures require exact evaluation. Rebuild derived data with Forge
and retire it with its file. Keep sensitive link metadata access scoped
to the authorized source. No new catalog waits or secondary publication.

File-local indexes alone can still probe every hour of history. Measure
files considered and opened as retention grows. Keep routing directories
and separate trace rollups outside this change.

Measure end-to-end p50/p95/p99 and throughput for hits, misses, direct
links, late and cross-service spans, live and compacted data, short
and large traces, cold and warm cache, with concurrent ingest and OLAP.
Track bytes fetched, files probed and decoded payloads separately.
Compare identical authorized results, retention, hardware, concurrency
and durability with named competitors before claiming leadership.
[Production workload research](../research/agent-telemetry-benchmarks.md)
prioritizes Lyft's conversation investigation in LangSmith, Ramp's bulk
trace evaluation in Langfuse and concurrent ingestion with interactive
reads. The maintainer agreed on self-hosted comparisons without paid APIs,
private data or model inference. Proprietary results are reference only.
The [harness audit](../research/agent-telemetry-benchmarks.md#self-hosted-comparison-audit)
provides context for external comparisons. REQ-021 uses internal controls.
The maintainer selected the full [Exgentic traces-v2](https://huggingface.co/datasets/Exgentic/traces-v2)
corpus of recorded benchmark runs. Its traffic distribution need not match
production. AgentLogsBench remains a secondary query reference only.

## Agreed Exgentic benchmark approach

Use the existing Wyrd capacity infrastructure and the current Vortex
baseline first. The initial comparison requires no external deployment.
Compare baseline, native indexes and local history sharing separately.
Measure residual repetition across files without building shared packs.
Approval of the approach does not authorize runs.

Pin one revision and use all nine shards once. Verify distinct identities,
parent edges, types, ordered messages, tool results and missing fields
against the original before timing. Report rejected and partial batches.
Do not inflate history reuse by cloning sessions.

- **Historical reads.** Convert Parquet sessions to canonical Arrow span
  batches using the server-described schema. Stream through
  [Bifrost::bulk_load](../../../../crates/shared/wyrd-client/src/bifrost/facade.rs)
  into an initialized spans table. The [Gate reserved list](../../../../crates/vala/vala-bifrost-redux/src/gate/mod.rs)
  excludes spans from the denial set. Verify a small round trip before
  relying on this path. The SDK [timeline journey](../../../../crates/shared/wyrd-client/tests/integration/pg_bifrost_e2e/trace_timeline.rs)
  demonstrates write_batch through Scribe as an alternative. Record load
  separately and measure settled storage including indexes.
- **Online behavior.** In a clean run send bounded OTLP/protobuf batches
  through the actual collector. Compare acknowledged spans and bytes per
  second, rejection rate and delay to complete visibility while reading.
  Use this same ingress for product comparisons. Bulk bypasses the WAL.
- **Read mix.** Reuse capacity client measurements at one and 64 clients.
  Sample short, median and long traces by span count and payload bytes.
  Measure waterfall, one payload, full timeline, role-aware message search
  and model/token grouping. Verify returned evidence through completion.
  Report cold and warm p50/p95/p99 separately, with sample counts and
  bytes read. Compare the same inputs and operations across revisions.
  Report unsupported operations separately. No runs authorized.

## Handoff

The [combined design](notes.md) records decisions for ranking, trace
routing, history storage, SearchBench mappings and qualification. Preserve
the data and comparisons above as evidence for those choices.
