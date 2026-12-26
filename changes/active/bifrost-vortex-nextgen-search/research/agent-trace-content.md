# Agent trace content and retrieval

Research for the [exploring design](../design/notes.md), December 2026.
These are source findings and proposed comparisons. No Wyrd performance
measurements have been made.

## What a recorded model call contains

[OTel GenAI spans](https://github.com/open-telemetry/semantic-conventions-genai/blob/main/docs/gen-ai/gen-ai-spans.md)
and the [attribute registry](https://github.com/open-telemetry/semantic-conventions-genai/blob/main/model/gen-ai/registry.yaml)
distinguish operational fields from optional content. A request can include
instructions, ordered role-bearing messages with multiple parts, prior tool
calls and responses, and tool schemas. A model can return several choices.
A tool span can separately carry arguments and results. A reference can
exist without a retrievable object. Producer filtering or truncation can make
content incomplete. Pin the convention revision when defining fixtures.

The [Wyrd GenAI record](../../../../crates/wyrd-spec/src/vala/trace/gen_ai_span.rs)
already distinguishes these fields, including retrieval documents. The
[span table](../../../../crates/vala/vala-bifrost-redux/src/tables/traces/spans.rs)
retains attributes as Variant, nested events and links, and selected typed
dimensions. The [OTLP export journey](../../../../crates/wyrd/wyrd-testing/tests/bifrost/otlp/trace_export.rs)
exercises structured messages. Preserve types, order, missing values and
producer redaction. A JSON string remains a string on retrieval. Do not
fetch external references or infer missing content from neighboring calls.

**Amplification example.** If request i carries i equal-sized history
parts, 100 requests record 5,050 part occurrences for 100 distinct parts.
This is a model of repeated history, not a measured compression ratio.
Summarization, retries, branches, changes to system instructions and tool
outputs break prefix assumptions. A conversation ID cannot reconstruct
the actual input. Trace links describe relationships, not message history.

## Reads that must be measured separately

| Caller | Observable contract | Dominant risk to test |
|---|---|---|
| [UI waterfall](../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts) | Exact trace, ordered IDs, names, service, timing and status without an implicit time window | File discovery across retention, accidental payload reads |
| Same UI, span detail | One trace and span ID, full stored row | Bytes fetched and decoded for adjacent large rows |
| [SDK timeline](../../../../crates/shared/wyrd-client/src/bifrost/facade.rs) | Full canonical span records including directly inbound-linked traces | Reverse-link discovery, payload decoding, transfer and client sorting |
| [Hosted trace check](../../../../crates/wyrd/wyrd-server/src/verification/hosted/traces.rs) | Exact trace only, ordered, detect overflow at 10,001 | Full evidence bytes and memory under deadline |
| Content search | Proposed explicit field and role predicates, with matched span identity | Repeated history, false phrase matches across boundaries and indexing cost |

The last two full-record paths share [SPAN_COLUMNS](../../../../crates/shared/wyrd-client/src/bifrost/rows.rs).
Optimizing file selection cannot eliminate result transfer. Measure through
the client or verifier, including the terminal and decoding. Preserve full
results or existing explicit failure. Avoid replacing existing reads with
summaries. Separate UI requests have independent cuts.

## Prior art and limits

- [SmithDB](https://www.langchain.com/blog/introducing-smithdb) separates
  large fields from core rows and chunks posting lists and positions. It
  reports trace-tree p50/p99 of 92/595 ms and single-run 71/358 ms.
  The projections, distribution and conditions do not establish an
  equivalent Bifrost comparison.
- [Langfuse](https://langfuse.com/changelog/2026-05-15-v2-observations-trace-context)
  exposes selectable observation fields. Its [architecture](https://langfuse.com/handbook/product-engineering/architecture)
  uses object storage for events and media alongside analytical storage.
- [Braintrust](https://www.braintrust.dev/articles/llm-trace-storage)
  distinguishes whole-trace fidelity, phrase search, metadata plus span
  filters and very large runs. Evaluate all separately from SearchBench.

## What would change the design

Start with [WyrdVariant](../../../../crates/vala/vala-bifrost-redux/src/vortex/variant/mod.rs).
It already separates metadata, residual bytes and typed storage. Check
actual range reads for unshredded and shredded files. Logical projection
does not prove isolation within a residual block. Compare normal encoding
with smaller independently compressed payload blocks if point reads
overfetch. Consider file-local exact sharing only if repeated bytes still
dominate after compression. Bound lookup and decompression memory. Avoid
cross-file dependencies, new external storage lifetimes and cross-tenant
sharing. Test recovery of every recorded value after compaction.

For content search, compare exact evaluation with an explicitly selected
text-path index. Distinguish user input, historical assistant output, tool
results and current output. A phrase must stay inside one text part unless
the caller explicitly asks for broader semantics. Do not index serialized
JSON syntax, binary media or reference URIs as message text. Repeated
messages must retain all matching span identities even if bytes are shared.
Test mixed representations, missing content, role changes and the same
phrase split between messages. Keep ordinary SQL semantics unchanged.
[Current authorization](../../../../architecture/bifrost-design.md) uses
table query permission for trace fields. Indexes, snippets, counts and
caches must respect the same visibility. Gateway payload rules are separate.

Use matched traces with identical topology and varying payloads, including
absent, repeated, edited, high-entropy, large tool results and referenced
media. Include misses, recent and old traces, linked spans, live/staged
data, compaction and mixed traffic. Record p50/p95/p99, span counts,
logical and returned bytes, actual storage reads, decompressed bytes,
peak memory, index bytes, write cost and concurrent OLAP impact. Verify
that a metadata-only projection skips payload decoding and that selecting
the payload changes the counters and returns the expected content.
Reject any speedup caused by dropped spans, omitted history or truncation.

## Sharing history without losing evidence

This comparison informed [REQ-018](../spec.md#req-018--lossless-local-history-sharing).
Revision 3 selects local prefix sharing. Alternatives below are research
controls. No storage benefit has been measured in Bifrost.

| Invocation | Recorded input | Prefix endpoint |
|---|---|---|
| 1 | A | A |
| 2 | A B | B under A |
| 3 | A B C | C under A B |
| 4, alternative tool result | A B D | D under A B |
| 5, trimmed history | B D | D under B |

A query matching B in input returns invocations 2–5. A match on C returns
only 3. If C was also the output of an earlier call, an output-only search
must find that call independently. Reusing bytes never changes provenance.

### Proposed encoding and read paths

1. Keep the submitted logical Variant at its current owner. The physical
   writer replaces repeated values with local references instead of adding
   a second copy alongside full attributes. Preserve message envelopes,
   field, role, part order, call IDs, omitted fields and non-text data.
   Identify exact content via hash lookup followed by equality. Never infer
   history from conversation ID, timestamps, or span ancestry.
2. The [OTLP fixture](../../../../crates/wyrd/wyrd-testing/tests/bifrost/otlp/support.rs)
   includes JSON **strings**. For supported encodings retain original token
   slices and separators for byte-exact string recovery. Extract decoded
   text for search without persisting another full decoded history. Different
   escapes may share postings while retaining different stored spellings.
   Keep native arrays and objects typed. Unsupported representations retain
   their original storage and use the same exact evaluator as unindexed rows.
3. Compare flat ordered message IDs with a prefix tree keyed by parent and
   exact message identity. Each span field points to an endpoint. A retry
   can share an endpoint, an edit branches, and a repeated identical message
   at a new ordinal remains a distinct occurrence. For detail, follow
   parents iteratively in bounded local memory, reverse and gather required
   parts in batches. Avoid one object read per ancestor. Summary projections
   skip the tree entirely.
4. Use the shared token index on distinct text parts. Map a matching part
   to its message occurrences and roles. At seal, number tree nodes in
   depth-first order so each subtree is a contiguous interval. Store
   endpoint-to-row references in that order, including internal nodes.
   A match at a node selects endpoints in its subtree. Merge overlapping
   intervals for span membership before gathering rows. No per-term list
   of every descendant span. Keep evidence for repeated occurrences when
   a caller requests counts or scoring. Phrase positions are local to a
   part. Apply role and same-message constraints before lifting matches to
   spans. Filter authorized rows before counts, ranking or snippets.
   For content BM25, compute frequencies and lengths over distinct authorized
   logical content. Physical part counts can repeat across regions.
5. Scope dictionaries to one tenant and bounded writer region. Precharge
   builders and finalization workspace. Choose fallback before committing
   a region. Preserve full raw data on an intentional unindexed path,
   fail on corruption, and release reservations on drop. Scribe must keep
   one object per direct claim. Live and old data retain exact search.
   Forge can share across source regions when rewriting surviving rows
   together, rebuilding local IDs and postings. The new layout would need
   an explicit edition and authority decision.

For 100 strictly growing inputs with one new part per call in one region,
flat lists use 5,050 part references. The tree needs 100 message nodes
and 100 endpoints plus dictionary and lookup metadata. This is an example
of reference counts, not an estimated on-disk ratio. Ingest still consumes
and validates every submitted byte. Full results still repeat requested
history. Sharing stops at region boundaries. A branch-heavy workload can
approach flat size while paying extra lookup costs.

Compare compressed Variant, part dictionary with flat histories, and shared
prefixes on the same capture. Include one-call-per-file, interleaved
conversations, long shared prompts, diverging tool output, exact retries,
summaries, mixed JSON encodings and compaction. Measure distinct parts
within and across files, indexed tokens, occurrence-map bytes, final bytes,
writer CPU/memory, read amplification and time to complete results. Verify
against original values and exhaustive search before and after rewrite.
If most repeat bytes cross file boundaries even after compaction, reconsider
the scope using measured savings against reference tracking, snapshot
retention, erasure and extra reads. Do not assume global sharing is free.

## Cross-file sharing investigation

**Recommendation** — keep each file self-contained. Rebuild local sharing
when Forge rewrites rows together. Persistent cross-file sharing is outside revision 3.

### Frequency in Exgentic

Profiled all nine [traces-v2 shards at 57f41f4](https://huggingface.co/datasets/Exgentic/traces-v2/tree/57f41f452d50ccd31e0827dca702dde50bce2b92/data/train).
This is a corpus analysis, without a Bifrost run. All 10,573 session IDs
were distinct across 626,278 spans. 10,069 sessions had captured parts.
For each nonempty gen_ai.input.messages and gen_ai.output.messages array,
parse each message and serialize each part separately with orjson defaults.
Compare exact resulting bytes within a session, using span start in UTC.
Sum byte lengths once per occurrence, then once per distinct part per
session within each time bin, then once per session across all bins.
This measures repeated parsed parts, including input/output reuse. It omits
envelopes, original JSON escaping, compression, indexes, links and metadata.
It cannot identify a production tenant's file distribution.

| Scope | Sessions repeating across bins | Part bytes after sharing within each bin |
|---|---:|---:|
| Every occurrence | — | 20,587,694,834 |
| Fixed ten-minute UTC bins | 3,818 (37.92%) | 1,538,761,626 |
| UTC hours | 1,544 (15.33%) | 1,143,845,348 |
| Whole session | — | 1,023,113,828 |

Hourly sharing captures 99.38% of the repeated bytes available within a
session in this idealized model. Removing hour boundaries saves a further
120,731,520 bytes, or 10.55% of remaining hourly part bytes. Just 474
sessions repeated at least 64 KiB across hours and account for 79.53% of
that increment. SWE-bench loses 16.32% of hourly part bytes to repetition
versus 5.51% in AppWorld despite more AppWorld sessions crossing with
repeats (24.47% versus 18.53%). Frequency alone is a poor cost estimate.

A separate sensitivity check ignoring session identity used SHA-256 of
serialized parts across the whole corpus. Distinct per-hour bytes were
1,078,822,718 versus 940,433,623 globally. This assumes a single sharing
domain. Never share across tenants or incompatible erasure boundaries.

[Span partitions](../../../../crates/vala/vala-bifrost-redux/src/tables/traces/spans.rs)
use UTC start hour. Cross-hour repeats necessarily cross partitions in this
layout. Ten-minute bins only illustrate fragmentation. The default 600 s
dwell is relative to a key or staging, not aligned to event time. Size,
pressure, arrival order, concurrent writers and dictionary limits also split
data. With ten-minute bins the incremental within-session opportunity rises
to 33.51% of remaining part bytes. Neither model measures actual files.

Record compressed payload and posting bytes before and after normal Forge
rewrites under live OTLP and bulk delivery separately. First address avoidable
dictionary resets within files. Reopen shared packs only if residual duplication
makes a stated storage or indexing target unattainable locally and a net
benefit survives extra reads, retained snapshots, cleanup and erasure.
Forge-only packs cannot fix initial indexing cost.

### What compaction can recover

[Managed compaction](../../../../architecture/bifrost-design.md#managed-compaction-and-publication)
groups by complete physical partition including spec. The current span
table partitions hourly. An output normally targets about 2 GiB and can
roll within a partition. A dictionary can be smaller than a file. Therefore
even successful compaction can leave repeated content in different regions,
especially for multi-hour agents. Rearranging primary span order has separate
effects on service and time scans and cannot remove the hour boundary.

Consider 100 calls, each adding one new 4 KiB part while retaining every
earlier part. Split consecutive calls evenly across F files and assume
one dictionary per file. File j has 100j/F distinct parts. Across all files
that sums to 50(F+1) stored copies. Ideal cross-file sharing needs 100.
For equal token counts, these counts also describe how many part bodies
a fresh index build analyzes if each document is analyzed once per region.

| Files | File-local copies | File-local MiB | Ideal shared MiB | Remaining content eliminated |
|---:|---:|---:|---:|---:|
| 1 | 100 | 0.391 | 0.391 | 0% |
| 2 | 150 | 0.586 | 0.391 | 33.3% |
| 10 | 550 | 2.148 | 0.391 | 81.8% |
| 100 | 5,050 | 19.727 | 0.391 | 98.0% |

Raw content only, excluding compression, postings, reference maps, unused
pack space, snapshots and temporary copies. A Forge-only design still pays
for initial writes and any initial indexing. Unique messages, rolling
windows and alternate representations change the result. If a late call
alone needs all 100 parts, one local read region can become ten remote
regions when each group of ten new parts lives in a different object.

## Human and agent access patterns

Research update, 2026-12-17. The sources below identify recurring workflows.
They do not establish the share of Wyrd traffic each represents. The CHI
study observes developers. Product documentation describes supported access
and vendor examples. Use these as test cases, not latency targets.

| Investigation | Evidence | What to read in Bifrost |
|---|---|---|
| Which operation regressed after a change? | [MLflow issue detection](https://docs.databricks.com/aws/en/mlflow3/genai/tracing/observe-with-traces/analyze-traces) groups recurring problems using traces, timing, errors and assessment evidence. [Phoenix MCP](https://arize.com/blog/phoenix-mcp-sql-code-mode/) demonstrates an agent computing aggregates inside the database. | Filter a time range and group by recorded dimensions using existing SQL. Return counts, latency distributions and representative IDs. Correlate available evaluation evidence by its existing identity. Never replicate verdicts into each message. |
| Where did this long interaction go wrong? | [Epperson et al., CHI 2025](https://www.microsoft.com/en-us/research/publication/interactive-debugging-and-steering-of-multi-agent-ai-systems/) found error localization in long conversations difficult in five formative interviews and studied debugging with 14 participants. [Langfuse sessions](https://langfuse.com/docs/observability/features/sessions) illustrate one interaction spanning multiple traces. | Read an ordered conversation or trace outline using IDs, parentage, times, status and names. Fetch the implicated model call and tool result. A conversation, a trace and a directly linked timeline have different membership rules. |
| Which tool calls failed or consumed the most tokens? | [Langfuse's agent instructions](https://github.com/langfuse/skills/blob/main/skills/langfuse/references/cli.md) favor observation queries with selective fields. Its [API](https://langfuse.com/docs/api-and-data-platform/features/public-api) separates usage from inputs and outputs. [MLflow CLI](https://mlflow.org/docs/latest/api_reference/cli.html) supports metadata-only search and field extraction. | Aggregate usage on model calls and failures on tool calls at their own granularity. Use recorded call IDs where available. One model call with three tool children must not triple the reported model tokens after a join. Do not infer a pairing from time proximity. |
| Did the agent see this instruction and where did it appear? | [LangSmith](https://www.langchain.com/blog/introducing-smithdb) treats run filtering, full-text search, trace trees and individual runs as distinct workloads. [Braintrust](https://www.braintrust.dev/articles/llm-trace-storage) describes large payloads and complete execution retrieval. | Find a matching authorized part, show the winning excerpt and ordinals, then fetch the recorded span when requested. A content match does not identify the first authoring turn. Full timeline and verifier consumers still require complete evidence. |

### Implications for the physical layout

**Keep the common projections cheap.** [Trace projection](../../../../crates/vala/vala-bifrost-redux/src/tables/traces/projection.rs#L68)
already promotes operation, provider, request model, conversation and token
counts alongside span identity, parent, timing and status. Use those columns
before reading Variant. Keep agent and tool names on dictionary equality
where available, with exact extraction otherwise. Trace lookup finds
owning rows, reverse lookup finds linking rows and conversation lookup
finds recorded turns across traces. Missing conversation IDs stay missing.
Do not assume every tool dimension is promoted. Test with actual SQL
projections before considering more columns, indexes or a summary table.

**Keep evidence addressable.** A selected endpoint should locate compact
node and part ranges. Batch and coalesce gathers within the existing
read budget. An outline should avoid content, an excerpt should fetch
only necessary winning parts when scoring permits, and a full record
should reconstruct all required fields. Check both bytes fetched and
bytes decompressed. A zero prompt-decode count can conceal an entire
large tool response fetched with an adjacent tiny span. Prefer existing
Vortex range reads. Try smaller independently compressed blocks only if
overfetch warrants their extra metadata and weaker compression.

**Avoid expanding the prefix tree in the reverse index.** For a chain of
100 calls with one new part each, logical histories expose 5,050 positions.
A naive part-to-every-descendant list would store 5,050 memberships even
when only 100 parts exist. Start with the [subtree interval proposal](#proposed-encoding-and-read-paths).
Store each message's part occurrence at its node and each history's row at
its endpoint. A matching node selects a range of endpoints. Include internal
endpoints and multiple retries at the same endpoint. Merge overlapping
ranges only for membership. Retain distinct occurrence coordinates for
role, ordinal and scoring. Intersect with authorized visible rows before
statistics or results. Keep the [lazy A1 walk](../../../../crates/vala/vala-bifrost-redux/src/vortex/variant/history/occurrences.rs)
as a reference for parity. This approach reduces repeated membership
storage, not the number of records owed to a full-history consumer.

**Treat local sharing as a storage optimization only.** Repeated system
instructions can occur in both authorized and restricted positions.
Neither a shared text ID nor a prefix implies identical field access,
redaction, retention or index eligibility. Rebuild references from surviving
rows during rewrite. Never carry deleted text into the new object solely
because a dead dictionary entry existed. Old snapshot retirement remains
with the current lifecycle. The [hourly model](#frequency-in-exgentic)
already captures 99.38% of modeled repeatable bytes within sessions.
Actual region fragmentation is unknown. Measure it before pursuing
cross-file dictionaries or changing sort order.

### Evidence before freezing the layout

Extend existing cases with the following observations. The [agreed design](../design/notes.md#agent-retrieval-and-storage-decisions)
uses these observations to explain performance. Existing benchmark gates remain unchanged.

| Case | Functional proof before timing | Later diagnostic on the same inputs |
|---|---|---|
| Metadata → failing tool → exact detail | Reconcile per-call counts and token sums with raw spans. Confirm no logical prompt decoding for promoted-only queries. Open a tiny span adjacent to large tool output. | Report compressed bytes fetched, bytes decompressed, result bytes and range requests per projection. |
| Conversation crosses midnight with retries and late arrivals | Compare conversation equality, trace ownership and one-hop timeline separately. Include a duplicate link and an inaccessible lookalike. Verify ordering against exact evaluation on each cut. | Break out files probed and bytes read by retention window. |
| Branching, repeated and divergent histories | Compare all occurrences and hits against A1/A2. Inspect node, endpoint and posting counts as depth and retry counts grow. Verify a rare late hit and a common first-turn hit. | Report dictionary, reference, posting and residual bytes separately, plus peak admitted memory and cold range reads. |
| Rewritten and partly deleted histories | Read before and after Forge. Verify shared surviving parts, removal of unreachable content in the replacement, revoked selection, uncovered fallback and no stale matches. | Compare actual region reuse and retained bytes to ordinary Variant and flat references. |

Keep broad discovery and bounded excerpts on the existing public paths.
A new session API, transcript materialization, automatic issue clustering
and replay execution would require separate outcomes and approval.
