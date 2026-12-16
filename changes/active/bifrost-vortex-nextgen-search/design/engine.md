# Bifrost native search engine

[Revision 3](../spec.md) defines the contract for this engine. See
[design notes](notes.md) for the component boundaries and the
[implementation plan](../plan.md) for delivery order.

A log body and a user-selected text column share the
same [matching rules](tokenization.md), [SQL and discovery interfaces](#public-interface),
[ranking](#agreed-distributed-ranking) and [index lifecycle](#agreed-reindex-controls).
The [qualification contract](#agreed-performance-qualification) measures cost
and benefit separately. Artifact discovery and specialized agent search
follow on the integrated engine.

## Problem

Users need to search text in their own tables as well as logs, Artifact
passages and agent histories. All four need consistent matching, ranking
and visibility across different document identities. Existing Vortex layouts support selective
reads, but neither the Bloom nor Variant layout supplies positional postings.
Oracle already combines live and published data. Search must see exactly
that same authorized view, including rows with no index.

## Desired outcome

Make lexical search a field operation. A user can search a description in
a custom table using exactly the same predicates as a log body. Opting that
column into indexing changes the work required to find matches. It must
preserve the answers, including when only some files have an index.
Use the log path as the first production integration.
A caller appends a string log through OTLP, searches it using the existing
Bifrost client, counts exact phrases and explicitly orders matches by
relevance. The same request works before sealing, after publication and
after compaction. A restrictive caller sees the same results and scores
as if inaccessible documents did not exist. Bulk-loaded rows behave identically.

## Constraints and non-goals

Use one Rust implementation within Bifrost. Keep public contracts in
`wyrd-spec`, client operations in `wyrd-client` and durable execution in
Vala. Preserve the single-server deployment, ordinary SQL semantics,
tenant boundaries, existing append acknowledgement and independent OLAP
path. No external index service, shared cross-file objects, duplicate body
store, consumer plugin system or new catalog dependency on a warm query.

The first delivery proves log-body and user-defined text search. The
[workload design](workloads.md)
owns full SearchBench qualification, telemetry-specific optimizations,
history sharing, occurrence mapping, trace routing and Exgentic. The
sibling Artifact packet owns source membership, publication readiness,
citation reachability, tool behavior and evidence retention. Neither
consumer's release blocks the shared engine.

## Agreed delivery order and consumer boundaries

Keep one implementation in Bifrost. The engine owns lexical analysis, the
Vortex index and its query primitives. Oracle owns the authorized scoring
population, common ranking and retrieval, planning, visibility and execution.
A consumer defines the searchable unit, how it becomes eligible, and how
matches become results. No consumer-specific writer, second ranking engine
or generic plugin framework is needed.

| Consumer | Searchable unit | Result owner |
|---|---|---|
| User-defined text | One value per row in the selected UTF-8 column | Oracle returns the caller’s requested rows or aggregates |
| Logs | One string body per row | Oracle returns rows, groups, counts or joins |
| Artifact discovery | Canonical passage with immutable source coordinates | Wyrd returns authorized context and execution references, then validates citations |
| Agent telemetry | Distinct content part with role and history occurrences | Bifrost resolves matching spans before limiting and retrieves trace evidence |

**Integration boundary.** The [delivery order](notes.md#delivery-order)
distinguishes component development from integration. E1 supplies the
same analyzer, postings and scorer to both consumers. Prove the integrated
path on log bodies and a differently named custom field through the real
writer and Oracle. Include mixed live and sealed data, compaction and an
inaccessible high scorer. Artifact delivery and workload qualification
have no dependency on each other.

## Search implementation recommendation

**Agreed direction.** One native search engine serves logs, captured agent
content, Artifact passages and user-defined text. Use separately readable
positions by default on indexed fields.
Enforce ingestion and storage targets independently. Compression parameters
remain tunable within the versioned decoding contract.

Choose a native Vortex inverted index for Bifrost. Own one lexical writer
and reader under `vortex/text`. Keep Tantivy as research only. The
[comparison](../research/lexical-search.md) explains the alternative and
[benchmark tradeoffs](../research/lexical-search.md#can-this-beat-serenedb).
The deciding factor is direct control of selection, scoring and retrieval
for row, passage and content identities. No measurement establishes a speed advantage.

The [native layout and comparison](../research/native-search-layout.md)
recommend one sorted term dictionary per bounded region, adaptive blocks
of 128 matching IDs, separately readable frequencies, exact lengths and
positions, and late retrieval of winning payloads. The main opportunity
is to use row IDs directly in Oracle. Count matches by interval inside
each ordered environment, service and version run. Merge minute groups
across runs. Never infer file-wide time order. Test cold ranked retrieval
separately from hot grouping and trace membership.

Follow the existing [Bloom layout](../../../../crates/vala/vala-bifrost-redux/src/vortex/bloom/mod.rs)
for attaching search metadata to a data child and the
[Variant layout](../../../../crates/vala/vala-bifrost-redux/src/vortex/variant/mod.rs)
for independently readable data. Neither implements postings today.
Build sorted term dictionaries and compressed ID blocks after final ordering.
Read frequencies, lengths and positions only as required. Feed row selections
or part matches directly into Oracle. Own analyzer parity, pattern expansion,
phrase semantics, ranking, safe score bounds and versioned decoding. Start
with exact scoring as the reference for any pruning. Budget construction
and finalization before allocation. Measure writer cost and cold range reads.

Standard BM25 counts eligible logical documents in the authorized corpus.
Content BM25 counts distinct searchable content across that corpus, including
live data. Local part counts cannot simply be summed across files. Measure
the cost of distinct statistics independently of physical sharing.

## Proposed architecture and end-to-end flow

**Caller contract.** Use typed SQL expressions in Oracle for term, Boolean,
minimum-match, phrase, proximity, token pattern, fuzzy and relevance queries.
Preserve existing SQL LIKE and regex behavior. Match and count without scoring
unless the caller explicitly requests a score or relevance ordering. Selecting
a score does not request sorting. Prevent phrases from crossing documents.
Field semantics determine the scoring population. Physical index coverage never
chooses the scoring model. The engine supplies document BM25 first. The
telemetry consumer supplies distinct authorized part identity and span
reduction using the same scorer. Never apply a document limit before a
consumer's required eligibility and result reduction.

**Field selection.** Resolve the requested field by schema and stable ID.
The tokenizer receives text, never a consumer type. Use the existing nullable [body_text](../../../../crates/vala/vala-bifrost-redux/src/tables/logs/records.rs#L80)
on `bifrost.logs.records`. Leave non-string Variant bodies untouched.
Declare policy against stable field IDs on the retained table definition.
Keep built-in defaults distinct from explicit custom-field opt-in.
Index policy neither enables capture nor grants access. For example, enabling
search indexing on tickets.description leaves tickets.notes unindexed. Both
can be searched with the same lexical predicates under existing permissions.
Each field has its own scoring population. Do not concatenate columns or
build secondary token streams based on names or observed values.

**Ingest and publication.** Use BulkIngest for bulk logs and OTLP
through Scribe for online traffic. Keep the WAL and fence acknowledgement
independent of analysis. A live capture is searchable by exact evaluation
before any index exists. Apply policy at the shared writer after final
ordering. Honor each table’s declared sort order. Add an immutable edition
that permits independently readable index and payload ranges. Store
coverage, analyzer identity, row boundaries and offsets with the data.
Do not open an index range for a query that does not need it. Reserve
writer memory including finalization before selecting an encoding.
Keep canonical data independently readable when indexing cannot fit.
Publish with existing file custody. Forge rebuilds row references after deletes and reordering.

**Query.** Oracle pins the authorized cut once per statement. Carry typed
predicates to local, analytical and live execution. Select per source
between exact lookup, compressed scan and safe candidate pruning followed
by exact checks. Intersect only selections with the same file and row
coordinates. A worker can emit aggregate state or bounded winners instead
of full rows. Keep retrieval in the same capture and deadline. Drop query
scratch and release streams on cancellation or error. A warm lookup adds
no synchronous catalog discovery. New object reads require an explicit
authority decision before implementation.

**Oracle execution.** Bind once and carry the expression and analyzer
identity into ordinary and analytical sessions, peer codecs and live paths.
Use the same analyzer for writing, indexed queries and exact evaluation.
Apply source and row authority before statistics, counts, ranking or
snippets. Apply ordinary query filters to candidate eligibility before
selecting winners. A query may filter by service without redefining term
rarity. Reuse only statistics proven to cover the same authorized population.
Resolve term patterns against the dictionary. On expansion pressure switch
to complete exact evaluation without truncating results. Preserve null
semantics on negation. Combine Boolean clauses by document.

## Agreed distributed ranking

Reuse Oracle's existing local and analytical planner, stage graph, streamed
exchanges, admission, cancellation and terminal handling. Keep one pinned
authorized view and one deadline through final retrieval. No search-specific
scheduler, second query or independent worker pool.

Only requests needing relevance compute statistics. For each logical field
combine authorized document count, length sum and frequency per scoring
term across indexed, uncovered and live data. Use exact summaries only when
they cover the same population. Otherwise collect the missing contributions
before scoring, using an Oracle stage dependency when distribution requires
coordination. Pass identical statistics to every scorer. Never sum local
distinct-part counts when the same content may occur on multiple workers.
The telemetry change owns exact distinct identity reduction for that case.

Apply service and window filters to result eligibility. Use worker-local
top-k only when each result is complete there and ordering is consistent.
Reduce split results before limiting. Merge winners, then gather requested
payloads on the original view. Score blocks exhaustively if pruning could
lose a winner or tie. Charge scratch, exchanges and merge state to the
existing query budget and release on every exit.

Compare one-worker and distributed scores against exhaustive evaluation
with skewed term frequencies, hidden high scorers and mixed live and sealed
rows. Verify unchanged scores after compaction, zero statistics exchange
for filter-only execution and terminal failure on lost contributions.

## Relevance contract

**Agreed ranking behavior.** BM25 measures lexical relevance. Recency,
popularity and other signals never change the score automatically. Callers
can order by relevance, time or explicit combinations of sort keys. A time
tie-breaker changes the order of tied results only. The following scoring
details complete the design for review.

Use one BM25 calculation with exact token lengths. Start with k1 = 1.2
for diminishing returns on repeated terms and b = 0.75 for length
normalization, consistent with [Lucene defaults](https://lucene.apache.org/core/10_3_1/core/org/apache/lucene/search/similarities/BM25Similarity.html).
Use natural log of 1 + (N - df + 0.5) / (df + 0.5) for term rarity.
For each matching positive term multiply rarity by
tf × (k1 + 1) / (tf + k1 × (1 - b + b × length / average_length)).
Here tf counts occurrences in the document and df counts documents
containing the term. Exclude null and tokenless values from N and average
length. An empty population yields no positive lexical matches.

Use one authorized field population per pinned view. Required scope such
as a Verifier's allowed policy versions restricts statistics. An ordinary
time or service predicate filters results without changing term rarity.
Never merge raw scores across unrelated populations.

- Standard fields count one value per row. Artifact passages count one
  passage each, with metadata scored independently. A filename match
  alone supplies no evidence of a policy statement.
- For content BM25, count exact distinct searchable text once within the
  authorized logical field across files and live inputs. Keep role,
  conversation and span identity on occurrences. Filter occurrences first
  for eligibility, then use the highest matching part score per span before
  limiting. Do not merge merely because different texts tokenize alike.
- Count each distinct positive query term once. Repeated phrase tokens still
  require distinct positions. Phrase and proximity clauses enforce matches
  without an extra multiplier. Negated clauses never contribute a score.
  For a pattern or fuzzy clause, take its strongest matching expansion per
  document. Include only satisfied positive clauses. A match through negation alone
  in a mixed expression has an empty sum and scores zero. If clauses select
  the same normalized term, count it once. Break equal expansion scores
  by normalized term bytes. Sum terms in normalized byte order using
  binary64. Compare unrounded scores. Do not add automatic boosts.
- Order by descending score when requested, then explicit secondary keys.
  Use stable logical identity where available. Require a unique caller key
  for guaranteed repeatable ties on arbitrary tables that lack one. Never
  promise stable pagination from physical file or row IDs.

For a hand-check, use three visible values with equal length. Two contain
the term once and the third omits it. The first two tie at ln(1.6) under
the formula above. An additional hidden match must leave that tie and
the numeric scores unchanged. An ordinary filter selecting one matching
row changes the result count but leaves its score at ln(1.6).

Verify with hand-computed rankings, plus exhaustive execution across live,
sealed and rewritten data. Adding an inaccessible document must change
neither scores nor results. Replaying an identical prompt in another
eligible span adds a result without changing existing content scores.

## Public interface

**Agreed direction.** Expose precise search through ordinary Bifrost SQL and
ranked discovery through one typed operation with explicit sources. The
names below are the recommended public spelling. Both reach Oracle.

- **SQL.** Use the existing [Bifrost client](../../../../architecture/bifrost-design.md#public-surface)
  and [MCP query path](../../../../crates/wyrd/wyrd-server/src/query/collect.rs).
  Start with a bound predicate such as `match_phrase(body_text, $1)`.
  Combine with ordinary SQL filters, projections, grouping and ordering.
  Bind search text as data. Keep the same expressions for user columns.
  Score references must identify their matching expression unambiguously
  when a query has multiple fields or predicates.
- **Discovery.** Use `Bifrost.search` and MCP `bifrost.search`.
  Reuse wyrd-client and the server's typed wire contract across Rust,
  Python, TypeScript, HTTP, CLI and MCP. Avoid a second query client or
  client-side fan-out. Keep specialized tools such as `artifacts.search`
  restricted to their own declared scope.
- **Agreed scope.** Require at least one explicit source in the first release.
  Reject omitted or empty sources before dispatch. A scoped tool can supply
  its fixed source without asking the caller to repeat it. A
  source names a built-in collection or a custom table and text fields.
  One request may contain multiple sources. Validate all requested sources
  under caller authority before lookup. Never silently ignore an unsupported
  or forbidden source. A future default scope must be discoverable and
  bounded independently of which columns happen to have indexes.
- **Results.** Bound total rows, bytes and time across the request. Return
  grouped hits with source identity, field, authorized excerpt, source-local
  relevance and typed location where available. Distinguish a truncated
  page, incomplete source coverage, zero matches and a failed request.
  Do not promise a reopenable row identity for arbitrary tables without a
  stable key. Never issue a Verifier citation solely from a discovery result.
- **Completion.** Follow [Oracle’s existing contract](../../../../architecture/bifrost-design.md#explicit-non-goals).
  If one requested search fails or exhausts its execution budget, cancel
  remaining work and return an error. A completed top-k query may limit
  output. Missing optional coverage requires exact evaluation. An Artifact
  without extractable text has a declared coverage gap. Neither case
  permits silently dropping a failed source.
- **Delivery.** Prove both surfaces on logs and a user-defined column.
  Artifact and agent-content scopes arrive through their respective changes.
  The first client journeys should show equivalent SQL matches across both
  fields, scoped discovery, denial and explicit truncation through real
  server execution.

### Query contract for specification

Use the existing parameterized SQL call for precise questions. For example,
the same expression works against a selected custom column.

```sql
SELECT time_unix_nano, body_text, bm25(match_phrase(body_text, $1)) AS score
FROM bifrost.logs.records
WHERE match_phrase(body_text, $1)
ORDER BY score DESC, time_unix_nano DESC
LIMIT 20
```

Bind `$1` once as text. The planner recognizes `bm25(predicate)` before
lowering the predicate to a Boolean. It retains the bound field, analyzer
and positive clauses. Reject arbitrary Boolean values, purely negative
scores and a score spanning different field populations. Return NULL for
a nonmatching or null value. Share equivalent predicate work across filter,
projection and order. Never interpret the last evaluated predicate as the
scoring input. SQL leaves ties without a unique order key unspecified.

Use `has_token`, `has_all_tokens`, `has_any_tokens` (optional minimum),
`match_phrase`, `match_proximity` (minimum and maximum gaps), and
`token_prefix`, `token_like`, `token_regex`, `token_fuzzy` (distance).
The first argument is a text column. Bind a single text argument for
individual terms, patterns or ordered text and a list of terms for set
operations. Support scalar binds in SQL list constructors. Use existing
SQL Boolean operators and raw string predicates. Validate constants and
parameters once before executing the plan.

Expose `search` on Bifrost in Rust, Python and TypeScript, `wyrd search`
in the CLI, `bifrost.search` in MCP and a typed HTTP POST at
`/v1/bifrost/search`. Define a single wire request in wyrd-spec with text,
ordered distinct sources, match mode, limit and optional deadline. Each
source names the collection or qualified table, fields and typed filters.
No caller-provided SQL in discovery. Reject unknown modes, duplicate
sources or fields and out-of-budget requests. Return ordered groups with
source, hits, coverage and more-results indication. Each hit carries
`primary_field`, `matched_fields`, excerpt, matched terms, nullable score and its authorized locator
when available. Honor the existing request and output ceilings. Return a
resource error if the complete selected response cannot fit.

## Unified discovery

Agreed product goal. Support one discovery request across authorized logs,
agent telemetry, user-defined text and Artifact metadata and passages.
Deliver consumers incrementally. A scoped call such as `artifacts.search`
uses the same retrieval path with its source set fixed by the server.
A Verifier grant for Artifacts never unlocks other sources. A result from
general discovery does not become a citation in a separate execution.

### Agreed discovery behavior

Use any-term matching by default, BM25 within source groups and bounded
refinement for the first release. Keep stricter matching explicit. Defer
cross-source cursors. The allocation and response details below describe
the recommended implementation.

A search for `payment refund failed` across logs, spans, one custom
ticket field and Artifacts returns four groups in request order. A user
can narrow to one group, select a stricter match or open the underlying
evidence. The first delivery supports logs and user-defined text. Reject
unavailable sources until their consumers ship.

**Match.** Default to any distinct analyzed term. Offer all terms and
ordered phrase explicitly. Apply these within one eligible field value,
part or passage. Keep literal matching explicit over original text with
no BM25. Treat plain input as data. Never infer a date, filter, typo,
Boolean expression or recency boost. Caller-supplied filters are mandatory.
Expose which terms matched in the excerpt so partial matches are obvious.
Evaluate broad questions with common words against judged examples before
introducing any automatic query rewriting.

**Rank.** Use the agreed BM25 scorer within each authorized population.
Do not compare raw scores across populations. Display results by source.
Within a source with separately scored fields, maintain field-specific
lists. Interleave by local rank in declared field order and combine hits
on the same logical row. Keep the first occurrence and use its field as
`primary_field` for score, excerpt and matched terms. List all matching
authorized fields in request order as `matched_fields`. Keep Artifact
file metadata and passage evidence visibly distinct. Never let a file name
stand in for a matching passage. Keep distinct passages and conflicting
versions. Do not collapse different log records or spans with equal text.
Reduce by span before limiting in the agent consumer. For discovery ties
and literal-only results, order by the source’s stable logical key where
available. Otherwise use canonical matched field and original value bytes
as the tie-break, reading only tied candidates when necessary. Identical
visible hits without stable keys are interchangeable. Never disclose a
hidden identity or promise a cursor across changing snapshots.

**Bound the response.** Use 20 total hits by default, subject to
existing request ceilings. Take one hit from each nonempty source in
request order per round until the limit or exhaustion. Redistribute
unused slots. Reject a limit smaller than the number of requested sources
rather than silently omitting a source. Return a group for each requested
source even when empty. Apply the same shared deadline and byte budget.
Limit original excerpts to 512 Unicode scalar values. Return a resource
error if the selected response exceeds the byte ceiling. Never remove a
hit or group to fit. Show typed source locations. Do not fetch full
histories or documents by default. Distinguish zero hits, more matches
and declared indexing or extraction gaps. Only say more hits exist with
positive evidence such as an extra distinct eligible hit. Avoid an exact
total count by default. Cap candidate and merge state under admission.
If execution fails, fail the request under Oracle's terminal contract.

**Follow-up.** Start with bounded top-k and scoped refinement. A user can
raise the limit within bounds, narrow filters or open a selected result.
A new discovery request may observe a newer view. An active Verifier
continues using its pinned Artifact generation under current authority.
Defer general continuation tokens until callers need exhaustive traversal
and snapshot lifetime, stable identities, ordering and reauthorization
are defined. SQL handles explicit ordered traversal where keys allow it.

**Proof.** With 20 slots and available group sizes 1000, 2, 0 and 100,
return 9, 2, 0 and 9. Adding hidden high scorers changes no visible
ranking, excerpt or allocation. Compare a scoped search with the matching
group under identical authority, snapshot, query and hit budget. Compare
Artifact references by resolved evidence because each execution issues
its own. Preserve exceptions and coverage gaps. A successful top-k result
cannot prove the absence of another applicable policy. Compare grouped
and blended results only on judged cross-source questions.

## Artifact consumer boundary

Artifact search can consume this engine independently. Artifact extraction,
publication, access and citation validation belong to the Artifact change.

## Decisions and alternatives

**Positions.** Fourteen queries use phrases or proximity across all five families.
SereneDB enables positions. Use separately readable, delta-coded
token positions so phrase verification can skip body reads and other
queries can skip position bytes. Compare against intersecting postings
and reanalyzing surviving bodies with identical semantics. Revisit the
default only if measurements show a material cost or missed target. Compare full hot and cold ratios,
candidate counts, body bytes, peak writer memory, load and total bytes.
Block sizes and codecs are private tuning choices within a versioned layout.

**Proof.** Compare actual client results with exhaustive evaluation on the
same authorized cut. Include repeated terms, different tokens satisfying
different clauses, overlapping files, mixed indexed and live rows,
restricted visibility and compaction. Verify exact aggregates, valid
unordered membership and cardinality, and score/order with ties. Trace
real planner and worker selection, decoded bytes and rows. Force a scan
to check that execution evidence changes while results remain correct.
Missing measurements or a failed terminal status invalidate the comparison.

## Standards conflicts and implementation constraints

- [Bulk ingest](../../../../architecture/bifrost-design.md#table-versions-and-publication)
  already produces sorted parts whose ranges can overlap. A newer matching
  row can occur in another part or a live capture. File order cannot justify
  early termination. Both existing [editions](../../../../crates/vala/vala-bifrost-redux/src/vortex/edition.rs)
  are immutable. Introduce a new immutable edition containing the text
  layout only for tables opting into that layout, using `WYRD_2026_12_1`
  pending confirmation it is unused on the integrated branch. Keep read support for both
  existing editions. Enable readers on every writer, worker and maintenance
  node before publishing new files. A reader missing the required edition
  refuses it. A known older file without postings remains searchable.
- [Direct Scribe claims](../../../../crates/vala/vala-bifrost-redux/src/scribe/parquet_writer.rs)
  publish exactly one object. Rolling a file whenever index memory fills
  violates that rule. Prefer a bounded optional index with an explicit
  unindexed outcome for the whole affected column in that object. Preserve
  the claim and scan exactly. Never publish partial postings as complete.
  Follow the [Bloom writer](../../../../crates/vala/vala-bifrost-redux/src/vortex/bloom/writer.rs#L352)
  sequence. Stream the ordinary data child once. Accumulate bounded
  compressed posting regions under a reservation that includes finalization.
  Do not send optional bytes to the segment sink until the complete field
  fits. If index admission fails, drop its scratch, finish the ordinary
  child and mark that field uncovered. A real sink, decoding or integrity
  failure fails the operation. Never downgrade it to missing coverage.
  Verify the reservation and finalization path under exhaustion. Measure
  uncovered bytes so falling back to scans cannot pass a speed target.
  Keep this work outside the append acknowledgment.
- [VortexTopKScanExec](../../../../crates/vala/vala-bifrost-redux/src/oracle/fused/top_k_scan.rs)
  accepts simple column sort keys. A computed BM25 score does not qualify
  directly. Reuse selection and gathering where demonstrated. Compare an
  exhaustive scorer with safe pruning before committing to a new operator.
  Verify actual planner selection, worker decoding and execution. A helper
  test or profile alone cannot demonstrate this.
- The [public surface](../../../../architecture/bifrost-design.md#public-surface)
  requires source and row visibility before search or aggregation. File-wide
  statistics cannot stand in for a restricted corpus. Oracle must preserve
  [capture and terminal semantics](../../../../architecture/bifrost-design.md#durability-and-visibility)
  across scoring and retrieval. No second discovery, per-query catalog
  lookup on a warm hit or independent search service is proposed.

## Integration after OLAP lands

[Gate G](../plan.md#phase-2--integration-prerequisite-g) applies to integrated
execution and publication. Keep search format changes and extension hooks
out of OLAP remediation.
Use the landed Wyrd and Vortex revisions as the comparison point. Preserve
the [OLAP contract](../../bifrost-vortex-nextgen-olap/spec.md) and keep
qualification in its own workstream.

- Decide eligibility per field and plan before entering a worker loop.
  With no search policy, retain the same file encoding, scheduling,
  specialization and cache admission. No index footer, per-tile branch,
  allocation or reserved search memory on that path. Scope any extension
  edition to opted-in layouts, subject to an explicit authority change.
- Map posting IDs and trace occurrences to existing file-local selection
  coordinates. A 128-posting block may span multiple 8,192-row granules.
  Translate by row ID, preserving 65,536-row segment boundaries, validity
  and short final tiles. Stream selections into existing workers using
  reusable scratch for up to 1,024 values. Avoid a global row list or
  intermediate Arrow batch for eligible fused aggregation.
- Reuse bounded morsel scheduling, worker reservations, partial merges
  and existing immutable-cache ownership. Do not nest worker pools.
  Convert candidate matches to exact predicates before condition reuse.
  Incomplete coverage remains unknown. Include analyzer and field semantics
  in any search-specific cache key. Keep BM25 bounds and corpus statistics
  separate from ordinary sorted-column Top-K and scalar metadata.
- Compare the original 43 queries on identical hardware and defaults
  before and after integration, with verified output, fresh load, storage,
  unprofiled times and separate work evidence. Inspect per-query changes
  even when totals pass. Separately test mixed workloads for cache eviction,
  admission waits and background writer contention. A comparison against
  Wyrd's own landed baseline establishes regression risk, not pgrust parity.

## Preventing repeat OLAP regressions

Preserve the landed [OLAP acceptance contract](../../bifrost-vortex-nextgen-olap/spec.md)
when integrating the search engine. Use its measured baseline for comparisons.

| Risk | Proposed execution rule | Observable proof and counterexample |
|---|---|---|
| Planner silently misses the fast path | Prove eligibility at the actual Oracle consumer, including worker execution. Retain exact evaluation for unsupported cases. | Indexed phrase count must consume postings and positions on a known-positive file with zero body decodes. Repeat unindexed with the same answer and positive body evaluation. Mixed sources must account for both. |
| Per-row synchronization or runaway cancellation delay | Check before each payload I/O and at the earliest of 64 KiB analyzed, 8,192 postings decoded, 1,024 expansion terms examined or 1,024 candidates scored per worker since the last check, including inside long tokens. Reuse the scheduler's cancellation and deadline owners. | Count checks against actual work chunks, vary hits at fixed chunk count and interrupt a long running chunk. Verify bounded stop and release of reservations and captures. |
| Repeated setup and allocation | Prepare readers and metric handles outside inner loops. Each worker pre-admits reusable decode scratch. Charge variable candidate and result growth separately. | After setup, supported fixed-width posting decode has no heap allocation per block. Grow block count with fixed scratch and output. Track cumulative allocation and peak retained bytes independently. |
| Early dictionary or payload expansion | Group on selected codes and merge by value. Gather payloads only for necessary predicates or winners. | Verify nonempty indexed groups with zero body decodes. Retrieve winners and require the exact bodies and positive decoding on a controlled cold read. Measure physical overfetch separately. |
| Hidden serial work or skew | Use the landed bounded scheduler for eligible independent work. No second pool or task per hit. | Observe actual work by worker and range on a multi-range fixture, exercise a dominant file and compare width one. Count completed ranges once and check correctness after cancellation and retry. |

Reuse the [OLAP diagnostic design](../../bifrost-vortex-nextgen-olap/design/query-work-diagnostics.md).
Measure at the consumer. Tie observations to the same execution, count
remote work once and reject incomplete evidence for a performance claim.
Disabled diagnostics must add no per-block updates, allocation, locks or
clock reads. A missing diagnostic must never change a user's query result.

Before production edits, planning owns the executable assertions and an
independent reviewer checks the failing path and negative controls. Use
deterministic work bounds for each change. Calibrate numerical throughput,
latency and memory thresholds on matched controls before evaluating a
candidate. For authorized measurements, change one mechanism at a time,
separate diagnostic runs from unprofiled timings and compare fresh writes,
cold and warm reads, storage and mixed contention. Recheck affected paths
after edits. Escalate a regression at its owning operator before layering
another optimization. No runs or changes to the OLAP tasks are requested.

## Column configuration

Extend [PhysicalLayoutWire](../../../../crates/wyrd-spec/src/vala/api.rs#L506)
alongside bloom_columns with an opt-in text_index_columns list for user
tables. Resolve names to stable field IDs in the retained definition.
Reuse [TableConfig](../../../../crates/shared/wyrd-client/src/bifrost/table.rs#L252)
and [Bifrost::sql](../../../../crates/shared/wyrd-client/src/bifrost/facade.rs#L927).
The same predicate searches indexed and unindexed eligible text. Unified
discovery is an additional scoped consumer, independent of layout selection.

**Agreed lifecycle.** Apply the selected policy to new writes. Enabling
indexing never launches a full rewrite. Disabling stops new index builds.
Expose coverage and evaluate uncovered or incompatible values exactly.
Use ordinary compaction when its selected output definition includes the
policy. Offer an explicit background reindex for historical data.

[Managed compaction](../../../../architecture/bifrost-design.md#managed-compaction-and-publication)
pins its output definition and never migrates history automatically.
Ordinary maintenance cannot promise complete coverage.

### Agreed reindex controls

Use a background Forge rewrite for the whole table or a selected time
range. Require the existing [table management permission](../../../../architecture/bifrost-design.md#public-surface)
`bifrost_table:write` to start or cancel. Preserve managed-table
restrictions. Bind table identity, expected version, selected time window
and the historical file selection at acceptance. Rewrite only missing or
incompatible coverage under the pinned policy. Select files intersecting
the window and disclose that a complete file may be rewritten. New arrivals
do not extend a running job.

Use Forge's existing admission, publication fences and bounded retries.
Return a job identifier. Report files, bytes and remaining coverage. On
cancellation, stop scheduling, settle in-flight publication and preserve
committed replacements. On a target version change stop stale publication
and require a fresh request. Confirm complete coverage for the selected
work before reporting success. Surface unresolved gaps and reasons.
Keep concurrent writes available and search uncovered data exactly.

**Policy and coverage.** Preserve omitted lists on edits. Resolve supplied
lists after renames and reject duplicate, unknown, protected or non-text
columns. Bind the canonical field IDs and analyzer revision to the new
definition using the existing version check. A rename retains the policy.
A disabled field bypasses old postings. Reclaim those bytes through normal
replacement and snapshot retention. Show indexed, uncovered and incompatible
file and byte counts for the authorized selection separately from live rows.
An analyzer change requires an explicit new version. Use the pinned query
analyzer on older data until compatible rewriting completes.

**Control contract.** Expose `reindex`, `reindex_status` and `cancel_reindex`
through Bifrost. Validate table management authority on each operation.
Return a stable job ID only after durable acceptance by the existing
[Forge owner](../../../../architecture/bifrost-design.md#scheduling-admission-and-fences).
Scope a caller key to the tenant and immutable table identity. Authorized
exact retries return the original job and current status even after
completion or snapshot advance. Changed parameters under the same key
return HTTP 409 without mutation. Include `text_reindex` in the unshipped
initial Forge strategy set. No forward migration. Use the
existing exclusive table claim. Report contention rather than building a
second scheduling queue. Persist only coordination and progress metadata.
Use the existing maintenance task lifecycle for bounded retries and recovery.
Preserve the five-field rewrite handoff, delete evidence and row lineage.
Recheck authority, target version, snapshot compatibility and lease fence
before publishing. Resolve uncertain commits before retry or cancellation.
Report changed definitions, cancellation and remaining uncovered fields
explicitly. An accepted request is not a claim of complete coverage.

## Agreed performance qualification

Keep the full leaderboard, trace history, Artifact recall and citation
journeys with their consumers. Prove the common path through real SDK,
Oracle, writer and worker boundaries, using the same text in a log body
and a user-defined UTF-8 column. No benchmark runs authorized here.

**Controls.** Freeze the integrated OLAP, verdict and citation revisions, Vortex
revision, host, resource settings, input manifest, ordering, load and query
parameters. Compare that baseline to the engine with indexing disabled
for existing operations. On the same engine compare fresh indexed and
unindexed writes for cost. For search latency compare indexed execution
with a forced exact evaluation of the same logical query on the same
authorized capture. Include analysis, scoring, payload retrieval and
terminal delivery in both. Use independent known answers for semantics.
Repeat on genuinely unindexed files to expose layout effects.

**Calibration hypotheses only.** On 100M rows, investigate warm median
ranked top-100 at 25 ms selective and 100 ms broad, cold selective top-100
at 500 ms and publication delay at 1.25 times unindexed control. Require
separate approval before enforcing these limits. Live rows remain searchable
as soon as Oracle sees them.

**Agreed relative targets.** No Bifrost search results have been measured.
Use the integrated control to calibrate remaining absolute limits before
candidate evaluation. The 3% observation below is a diagnostic trigger,
not permission to relax the approved OLAP thresholds.

| Outcome | Qualification target |
|---|---|
| Index disabled | No search-specific work or bytes. Preserve the landed OLAP acceptance contract. Investigate a repeatable slowdown above 3% on existing query and load aggregates even if absolute targets pass. |
| Index enabled | At least 80% of unindexed sustained input bytes/s through publication and at most 2× total durable table bytes for the same log corpus, including all index streams and metadata. |
| Search benefit | At least 5× faster median warm client latency for selective term and phrase counts separately on the 100M slice versus exact evaluation. Require a cold win for each. |
| Concurrent work | At matched offered load below both capacities, keep append acknowledgment and existing non-search query p99 within 10% of the unindexed control. No persistent growth of unpublished work or dropped accepted records. |

Use a fixed contiguous 1M slice of the upstream SearchBench input for
early comparisons and 100M rows for integrated evidence. Pin the queries
and selectivity on the control before testing candidates. Include common
and rare terms, phrase, Boolean, prefix, infix, fuzzy, filtered ranked
top 100, grouping, and a structured-only query. Report each cold and warm
time, p99 under ingest, memory peak, actual bytes read, publication delay,
fresh load time and storage by component. Do not extrapolate the smaller
slices to a leaderboard result. Fix ranked, broad-query and freshness
budgets after measuring the integrated control, before candidate evaluation.

**Evidence.** Validate positive indexed work and zero body decodes for
fully covered exact counts, zero scoring for filters, and winner-only
logical payload retrieval for covered ranked queries. Measure physical
overfetch separately. Require the same results on mixed coverage, after
rewrites and across worker counts. A deliberately disabled index must
fail the activation check even when all answers agree. Reject missing
measurements, incomplete selectors and failed terminal status. Exercise
admission refusal, cancellation, overload and recovery.

Use [existing capacity lanes](../../../../benchmarks/README.md) for
Bifrost reads, writes and competing traffic and the approved
[OLAP acceptance contract](../../bifrost-vortex-nextgen-olap/spec.md)
for the full 43-query check. Search-specific cases still need coverage in
the existing harness. Keep diagnostic captures outside timed comparisons.
Follow each lane's existing comparison rules. If the noise or histogram
resolution obscures a proposed limit, report it as unsettled. A valid
measurement alone cannot establish target attainment.
