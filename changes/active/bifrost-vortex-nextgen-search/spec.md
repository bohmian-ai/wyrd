---
id: SPEC-bifrost-vortex-search-engine
revision: 3
status: approved
---

# Bifrost search, logs and agent telemetry

## Outcome and scope

A user can find the phrase “payment failed” in an incoming log or a text
column on their own table, count matches with SQL and discover relevant
records across both sources. Indexing a field should make that work cheaper.
It must never change which values match, who can see them or how they rank.

Today Oracle, the Bifrost query engine, reads live and published rows.
Existing Vortex layouts do not provide token positions or relevance scores.
Add one native lexical engine. Scribe and bulk ingestion supply ordered data
to the shared writer. It stores optional search information with the original
data. Oracle combines indexed matches with exact evaluation of uncovered
values in one authorized view. Forge rebuilds indexes when rewriting files.
This costs write CPU and space but avoids a second publication lifecycle and
lets counts skip body reads.

The same caller can follow a trace, search captured messages by role
and open the original evidence without inflating relevance for repeated
history. Deliver logs and custom UTF-8 fields first, then span discovery.
Keep Artifact extraction, OCR and citation authority separate. Exclude
persistent cross-file sharing, vector retrieval and discovery cursors.
Unsupported sources fail explicitly.

Revision 3 allows earlier
component work and adds workload requirements. Retain the
[engine design](design/engine.md), [analyzer](design/tokenization.md) and
[workload evidence](design/workloads.md). Use the [combined sequence](design/notes.md#delivery-order)
for dependencies. The original engine examples apply to ordinary text.
REQ-017 specializes the scoring population and result identity for spans.

## Search behavior and acceptance

REQ-016 defines the limited component checks available before integration.
For every integrated runtime obligation exercise the real
client through the server, planner, selected workers and terminal result.
Check independently labeled answers as well as forced exact evaluation.
Observe work on the same execution, count remote work once and require a
known positive observation on every probe used to assert zero. Missing
measurements, skipped cases or failed terminal status cannot establish a pass.

### REQ-001 — One engine on the public paths

Expose parameterized SQL and typed discovery through the existing Bifrost
client and server. Keep wire contracts in wyrd-spec and shared transport in
wyrd-client. Rust, Python, TypeScript, HTTP, CLI and MCP callers get the same
matching, permissions and errors. Discovery uses Bifrost `search`,
`POST /v1/bifrost/search`, `wyrd search` and MCP `bifrost.search`. Preserve
the existing SQL transports, including MCP `bifrost.query`.

**Observe.** Submit the same text by OTLP into `bifrost.logs.records.body_text`
and by bulk load into a differently named custom field. On every surface
verify a positive phrase count and ranked hits from both through Oracle.
A non-string log body remains a Variant. Reject a shortcut that works only
for logs or separately searches results inside an SDK.

### REQ-002 — Stable words and original evidence

Use one versioned Unicode 17.0.0 word profile for writing, query analysis
and exact scans. Start with UAX #29 word boundaries and apply the following
tailoring. Split underscores, dots, slashes and hyphens even between digits.
Retain letters, decimal digits, attached marks, leading zeros, repetitions
and order. Equate internal straight and curly apostrophes between letters.
Use canonical decomposition, default full case folding and NFC keys. Pin
Unicode behavior to the analyzer revision. Preserve original text and source
ranges. Each token advances one position. Separators add no positions.
Do not stem, strip accents, drop stop words, expand camel case, infer a
language or truncate long tokens. No language-specific dictionaries initially.

**Observe.** Search live, indexed and rewritten data. A phrase for
`payment failed` finds `PAYMENT_FAILED`, whereas literal `payment failed`
does not. Check original excerpts after case expansion, composed and
decomposed accents, mixed ASCII boundaries, apostrophes, repeated words,
long identifiers and decimals. Require equal keys for Straße and STRASSE,
distinct keys for dotted İ and plain i, and original source ranges after
expansion. A phrase can cross a storage block but
cannot combine separate rows or fields. A missing long token fails parity.

### REQ-003 — Explicit predicates

Bind a text column and validated query arguments once. Preserve ordinary SQL
string predicates, LIKE, ILIKE, regex and three-valued Boolean logic.

| SQL operation | Meaning within one value |
|---|---|
| `has_token` | Exactly one analyzed term, matched in full |
| `has_all_tokens`, `has_any_tokens` | All or any distinct normalized list terms. Optional minimum on any ranges from one through the distinct count |
| `match_phrase`, `match_proximity` | Ordered consecutive words or specified inclusive minimum and maximum intervening token counts per adjacent pair |
| `token_prefix`, `token_like`, `token_regex` | Prefix or whole-token pattern against normalized keys. In wildcard patterns, unescaped % spans zero or more Unicode scalars and _ spans one. Preserve regex syntax |
| `token_fuzzy` | Explicit Levenshtein distance one or two on normalized Unicode scalars |

Accept bound scalar arguments including list elements. Reject empty lexical
requests, tokenless query text, invalid patterns, gaps, minima or distances
before scanning. A null field yields unknown. A present tokenless field
fails a positive predicate. Different tokens may satisfy separate clauses.
On expansion pressure evaluate exactly within budget or fail the request.

**Observe.** Through parameterized SQL exercise each operation with matches
and near misses. Duplicate terms cannot meet a distinct minimum. Reversing
a phrase fails. Two intervening tokens match exactly a two-token gap.
Check negated nulls, separate-token conjunctions and a final eligible term
beyond a constrained expansion buffer. Verify invalid input starts no scan.

### REQ-004 — Authority before search

Require verified tenant, source, field and applicable managed-row authority
on the pinned view before computing searchable statistics or results. Refuse
a mixed request containing a forbidden source before source I/O or dispatch.
Bind authority, analyzer, field and view to reusable state and peer work.
Workers verify their context before reading. Revalidate before further output.
Keep permission decisions on the existing nonblocking audit path.

**Observe.** Run an allowed query, then a mixed forbidden request, then
reuse warm state with restricted authority. A forbidden source returns no
rows. Hidden high scorers must not change visible scores, counts, excerpts
or group allocation. Include foreign-tenant data, stale peer authority and
revocation during delivery. Check positive permission and audit staging
evidence, no further output after authority loss and no audit durability wait.

### REQ-005 — Relevance on demand

`bm25(predicate)` identifies one lexical field and its positive clauses.
Accept lexical predicates joined by SQL AND, OR and NOT on that field.
A negative condition can restrict a positive match. Reject unrelated
Booleans, negative-only scores and mixed scoring fields.
Return NULL for a null or nonmatching value. Projecting a score does not
sort. Share equivalent matching work across filtering, scoring and sorting.
No automatic recency, popularity, phrase or typo boosts.

For each authorized field, count each nonempty tokenized row once. Let N be
that count, df the number containing a term, tf its occurrence count, L the
exact token length and A the mean length. Exclude null and tokenless values.
Ordinary service or time filters restrict winners without changing rarity.
An empty corpus has no positive lexical matches.

```text
term score = ln(1 + (N - df + 0.5) / (df + 0.5))
             × tf × 2.2 / (tf + 1.2 × (0.25 + 0.75 × L / A))
```

Only terms from satisfied positive branches contribute. For example, in
`(a AND b) OR c`, a row containing only a and c scores c alone. Apply
negation as a filter, so `a AND NOT b` scores only a. Sum contributing
terms once each in normalized byte order using
binary64. An empty sum is zero. For `a OR NOT b`, a present value with
neither term matches and scores zero. Phrase repetition affects matching. A pattern or fuzzy clause
contributes its strongest matching expansion, breaking equal scores by
normalized term bytes. Deduplicate shared terms across clauses. Compare
unrounded scores. Honor explicit secondary keys. SQL needs a unique order
key for repeatable ties.

**Observe.** Three equal-length values with two containing a term once
produce two scores of ln(1.6). Filtering one out preserves the other score.
Check overlapping clauses, unequal lengths, repeated terms, a match by negation alone and
expansion ties against independent scores. A filter-only execution must
match the same rows with zero scoring work. Verify scoring work occurred when
requested and verify the predicate is not recomputed per projection.

### REQ-006 — Exact distributed results

Use Oracle's existing placement, exchanges, memory ceiling, cancellation
and terminal path. Use one authorized view of published files, committed
hot objects and live captures through payload retrieval. Combine exact
authorized statistics before scoring, including scanned contributions.
Reuse summaries only for the population they describe. Do not coordinate
scoring for filter-only requests. Use competitive pruning and local limits
only when complete results and ties are safe. Merge winners before fetching
their payloads. Overlapping file order alone cannot justify stopping.

**Observe.** Compare one worker, multiple workers with skewed frequencies
and exhaustive evaluation on the same capture, including overlapping sorted
parts, deletes and live data. Check scores and ordered winners with a
unique tie key before and after compaction. Observe actual stage contributions,
each range counted once and zero score exchanges for filters. Losing a
contribution must terminate the query unsuccessfully and release the capture.

### REQ-007 — Bounded discovery

Require ordinary text and ordered, distinct, explicit sources. Accept a
match mode, total limit and optional deadline. Never execute discovery
text as SQL. A custom source identifies its qualified table and fields.
Enforce typed filters. Reject empty literal input, invalid modes and
missing, duplicate or unknown selections.
Default to any term, with explicit all, phrase and case-sensitive original
literal modes. Literal matching has no BM25 score.

Return groups in request order including empty groups. Rank within each
field by BM25. Interleave fields by local rank in declared order, combining
the same row within a source into one hit at its first appearance.
Return all matching authorized fields in request order as `matched_fields`.
The field that first produced the hit is `primary_field`. Its score, matched
terms and original excerpt travel together. Limit each excerpt to 512 Unicode
scalar values. Include the first matching term, phrase or literal. If the
match itself exceeds 512 scalars, show its first 512. Excerpt limits never
change matching or scoring. Distinct records with identical text remain separate.
Use a stable logical key for ties or literal ordering when available,
otherwise matched field and original value bytes. Indistinguishable hits
without keys are interchangeable. Never expose a hidden key.

Default to 20 hits total. Reject a limit below the source count. Take one
hit per nonempty source per round, recycling unused capacity. Honor shared
row, byte and deadline limits. Include available authorized locations and
coverage. Report more hits only on positive evidence such as one more
distinct hit. A failed source or exhausted execution budget fails the
request. If the complete selected response exceeds the existing byte
ceiling, return a resource error. Never drop a group or hit to fit.
Refinement issues a new request that may see newer data.

**Observe.** With 1,000 and two eligible records in the first two groups,
zero and 100 in two more, return 9, 2, 0 and 9. Compare with scoped results
on the same view and budget. Verify a real extra eligible hit, empty
groups, multi-field overlap, literal ordering and no cross-field score
comparison. Make a row rank first in the second field and lower in the
first. Require one slot, both fields in request order and the second
field's score and excerpt. Check a match after a long unrelated prefix,
an oversized literal, multibyte excerpts at the scalar limit and a
complete selection one byte over budget. Omitted
scope, over-budget work and a failed source must never return a successful
partial response.

## Index lifecycle and acceptance

### REQ-008 — Policy follows the field

Index string log bodies by default. Custom UTF-8 fields opt in through
`text_index_columns` on the existing layout. Resolve supplied lists after
renames, replace on supply and preserve on omission. Keep policy by stable
field ID and analyzer revision in the retained definition. Refuse duplicate,
unknown, protected or non-text fields. Enforce the existing expected-version
check. An analyzer change needs a new definition version.

Apply changes to new writes and to ordinary rewrites using that output
definition. Never launch an implicit historical rewrite. Disabling bypasses
old postings and stops new builds. Ordinary replacement and retention retire
old bytes. Show authorized file and byte counts for indexed, uncovered and
incompatible coverage separately from live data. Search uncovered or
incompatible values exactly with the pinned analyzer.

**Observe.** Register two text fields through the client, index one,
rename it, edit an unrelated property and then disable it. Inspect resolved
definitions, published coverage and actual reader work. Both fields remain
searchable through every transition. Negative edits and stale versions must
leave the definition unchanged. Reconcile reported coverage with files
across mixed definitions and prove no automatic backfill began.

### REQ-009 — Complete optional indexes in immutable files

Use `WYRD_2026_12_1` for the indexed layout, subject to confirming the
ID is unused on the integrated baseline. Keep `WYRD_2026_11_0` and
`WYRD_2026_12_0` frozen and readable. Preserve the unindexed writer path.
Enable readers fleet-wide before publishing the new edition. A reader
lacking a required edition refuses the file.
An older readable file lacking postings uses exact evaluation.

The shared native writer builds the index after final row ordering. Store
field and analyzer identity, coverage, row coordinates, term lookup and
compressed matching IDs with separately readable frequencies, exact lengths
and positions. Keep the canonical data independently readable in the same
object. Charge construction and finalization before allocation. If optional
index admission fails, discard that field's index before emitting any of
its bytes and finish the canonical data. Preserve one object per direct
Scribe claim. Corruption, required data loss and actual I/O failures propagate
as errors. Never publish partial postings as complete.

**Observe.** Inspect actual OTLP, bulk and Forge outputs, including reordered
rows, nulls and deletes. Force exhaustion during construction and finalization.
Check the reservation order, exact field fallback, claim count, original
values, released scratch and absence of orphan index output. Read both old
editions, refuse an unsupported edition and corrupt a posting range. The
last case must reach the caller as a failure, never an empty match.

### REQ-010 — Controlled historical reindexing

Through Bifrost expose `reindex`, `reindex_status` and `cancel_reindex`
under current `bifrost_table:write` authority and managed-table restrictions.
Forge accepts a table or time range against its expected version. Pin the
historical selection at acceptance. Whole intersecting files may be rewritten.
Skip compatible coverage. New arrivals do not extend the job.

After authorization, identify a request by tenant, immutable table identity
and caller key. An exact replay returns the same job ID and current status,
including terminal status, even after the snapshot advances. Changed
parameters under that key, including the expected version or window,
return HTTP 409 without changing the job or table. A competing key facing
an occupied exclusive table claim receives contention. Acknowledge a new
job only after durable acceptance. Report files, bytes and remaining gaps
with reasons. Search and concurrent appends remain available.

Use `text_reindex` in the [initial Forge task schema](../../../crates/vala/vala-sql/migrations/20260910000010_forge_tasks.sql#L9)
alongside the existing strategies. Size-based compaction cannot guarantee
the selected coverage. Retain tenant isolation, the task lease and the
existing scheduler. No forward migration, new queue or separate job table.

When no files need rewriting, return a durable completed job with zero
files and bytes. Permit paired zero estimates in the initial Forge schema
only for a successful zero-work `text_reindex` receipt. Retain positive
estimates for all scheduled work. No rewrite or publication runs for an
empty selection.

**Observe.** Submit overlapping and repeated requests through the server.
For a nonempty selection check a single durable acceptance and claim
before acknowledgment, stable identity after a lost acknowledgment and
after completion, conflict on
changed parameters with no mutation, contention for competing work and
denial without management permission. Compare a bounded selection against
actual eligible files, including an intersecting boundary file, compatible
files and a concurrent new arrival. Status must account for the pinned work.
For an empty selection, lose the first response, add an eligible file and
retry the same key. Require the original completed job, zero files and
bytes, and no rewrite or publication.

### REQ-011 — Safe publication and recovery

Use Forge's bounded retries, memory admission, existing rewrite handoff,
lineage and delete evidence. Recheck authority, version, snapshot compatibility
and lease fence at publication. Stop stale publication on version change
and require a fresh request. On cancellation stop scheduling, settle in-flight
publication and keep committed replacements. Reconcile uncertain commits
before retry or cancellation. Success requires verified complete coverage of
the selected work. A stopped attempt or successful unindexed write alone
cannot establish completion.

**Observe.** During a multi-file rewrite, cancel after one publication,
change the target version in a separate run, interrupt acknowledgment of a
commit and force an uncovered output. In separate runs revoke authority
and expire the lease immediately before publication. Each must prevent
the pending commit while preserving prior progress. Check snapshot contents, lineage,
remaining work, task state and released leases. Verify no duplicate, lost or
resurrected rows, no stale commit, no false completion and no rollback of
published progress.

## Resource and performance acceptance

### REQ-012 — Bounded work and cleanup

Reuse Oracle workers and reservations. Admit pattern compilation, expansion,
decode scratch, candidate growth, exchanges and output before allocation.
Keep [OLAP cancellation between granules](../bifrost-vortex-nextgen-olap/spec.md).
Check cancellation and deadlines before each payload I/O submission and
at the first applicable work limit per worker since its last check, including
inside a single long token or dense list.

| Work | Maximum between checks |
|---|---:|
| Input consumed during analysis | 64 KiB |
| Postings decoded | 8,192 |
| Dictionary terms examined during expansion | 1,024 |
| Candidates scored | 1,024 |

These limits measure work independently of elapsed time. Release reservations,
streams and captures on completion, error, deadline and cancellation.
Disabled diagnostics add no per-block updates, allocations, locks or clock reads.

**Observe.** Through the planner and worker loop increase fixed-width posting
blocks with fixed output and pre-admitted scratch. Require zero heap allocations
per block after setup. Hold work chunks constant while changing hit counts
and reject per-hit synchronization or polling. Interrupt each workload just
after a check, including one token larger than 64 KiB and a dense list
longer than 8,192 postings. Measure actual maximum deltas through exit, including the
final interval. Verify no further payload submission after cancellation is
observed and verify release on exit.
A single check after an arbitrarily long input finishes cannot qualify. Exercise
budget refusal before growth and recovery with a subsequent successful query.
Verify nonempty work with diagnostics enabled and absence of diagnostic
operations when disabled.

### REQ-013 — Read only what the operation needs

Fully covered exact term and phrase counts and eligible grouped counts decode
zero original bodies. Use positions for phrases. Covered ranked retrieval
reads logical payloads only for winners when selection and ordering are
decidable from the index. Account separately for physical overfetch and
original-value tie resolution. Fields without search policy add no search
bytes, reservations or inner-loop work to ordinary OLAP.

**Observe.** Require positive term, position and grouping work on matching
queries, winner reads on a cold ranked query and no search work on structured
OLAP. Force an exact scan on the same capture. It must return the same
answers, decode bodies and fail the indexed-path activation check. An
unavailable counter cannot prove a zero.

### REQ-014 — Independent cost limits

Use fixed contiguous 1M and 100M slices of the supplied SearchBench input
for early comparison and integrated evidence respectively. Freeze revisions,
host, resources, input checksums, ordering, query parameters, selectivity
and load before comparing candidates. Use separate diagnostic and unprofiled
runs. Include successful terminal delivery in measured client latency.

| Comparison | Acceptance observation |
|---|---|
| Integrated baseline against search disabled | Preserve the [OLAP acceptance contract](../bifrost-vortex-nextgen-olap/spec.md) on the full verified 43-query run. Investigate repeatable aggregate query or load slowdown above 3%. This is a diagnostic trigger only. |
| Fresh indexed against unindexed writes on the same engine | Sustain at least 80% of control input bytes per second through publication. Total durable table bytes including indexes and metadata must be at most twice control. Reconcile every eligible field and file against emitted coverage. Skipping indexing cannot win. |
| Indexed versus forced exact evaluation on the same authorized 100M capture | Selective term and phrase counts must each have median warm client latency at most one fifth of control and lower cold latency. Check genuinely unindexed files separately. |
| Competing traffic at matched offered load below both capacities | Append acknowledgment and existing non-search query p99 must each be at most 110% of unindexed control. Check publication debt through load and recovery for persistent growth and reconcile every accepted write. |

A run advertised as fully indexed must prove compatible coverage of
all selected fields in all input files, including those without hits.
A fallback or skipped field invalidates that comparison. Report the actual
fallback separately as mixed coverage. Use the same indexed build for cost
and search benefit. Include common and rare terms, Boolean, prefix, infix,
fuzzy, filtered ranked
top 100, grouping and structured-only queries. Report cold and warm times,
mixed p99, memory peak, bytes read, publication delay, load time and storage
components. Use the [existing capacity and comparison rules](../../../benchmarks/README.md).
Overlapping noise or inadequate precision leaves a target unsettled. A valid
run alone does not establish a speedup. No leaderboard claim follows.

## Authority and revision review

Carry forward the [client model](../../../architecture/wyrd-design.md#client-model),
[authorization freshness](../../../architecture/wyrd-security-posture.md#current-authority-and-freshness),
[tenant isolation](../../../architecture/wyrd-security-posture.md#tenant-and-data-isolation),
[recording](../../../architecture/wyrd-design.md#recording-and-eventual-consistency)
and [Bifrost public boundary](../../../architecture/bifrost-design.md#public-surface).
Specification approval leaves architecture authority, the database schema
and operational permissions unchanged.

### REQ-015 — Wait and durability boundaries

Keep the [append acknowledgment](../../../architecture/bifrost-design.md#durability-and-visibility)
at WAL fsync and batch fence commit. No indexing or reindex wait there.
[Oracle](../../../architecture/bifrost-design.md#query-oracle) may fetch
index and winner ranges through its existing file path under one pinned
view and deadline. Use existing live capture and peer exchanges. A warm
query with healthy listeners issues zero catalog statements. Keep existing
coalesced read-through on invalidation. Maintenance controls may await
Forge's durable acceptance, progress reads and cancellation settlement
through its existing coordination owner. No handler-side SQL writes, new
Vault waits or synchronous recording waits.

**Observe.** Trace append, warm and invalidated reads, distributed retrieval
and job control through the server. Show the actual fence, range reads,
peer activity and maintenance transitions. A known invalidation must register
on the catalog probe. Reject a warm catalog statement, a second source discovery within the same
query, a per-hit catalog call or acknowledgment delayed by index completion.

### Approval boundary

Before production integration, reconcile the indexed edition, field policy,
public and peer contracts and reader rollout with the integrated baseline
and [publication authority](../../../architecture/bifrost-design.md#table-versions-and-publication).
If the proposed ID is taken, return the replacement for approval.
Keep [Forge scheduling](../../../architecture/bifrost-design.md#scheduling-admission-and-fences)
and [managed publication](../../../architecture/bifrost-design.md#managed-compaction-and-publication)
as owners. The initial schema is unshipped. No deployed data upgrade is in scope.

**Calibration only.** On the fixed 100M slice, investigate median warm
ranked top-100 latency of at most 25 ms for selective queries and 100 ms
for broad queries, cold selective top-100 at most 500 ms and publication
delay at most 1.25 times matched unindexed writes. Freeze selectivity and
measurement conditions on the integrated control and obtain explicit
approval before making any of these acceptance limits. REQ-014 remains
unchanged. A row visible to Oracle is immediately searchable regardless
of publication or index coverage.

## Additions in revision 3

### REQ-016 — Independent components and integration

After revision approval, planning and independent review of failing tests,
allow the shared text batch evaluator, in-memory posting builder and reader,
agent part extraction, reversible local history coding and their batch
composition before OLAP completion. Allow independent workload mapping.
Keep production integration behind qualified OLAP plus integrated verdict
and citation verification. Require the [OLAP phase 5 exit](../bifrost-vortex-nextgen-olap/tasks/TASK-005-phase-5.md)
and repeat the [final REQ-009 checks](../bifrost-vortex-nextgen-olap/spec.md)
on the merged base. Record the base revisions and require all 43 results
and all five final bounds. On that same base, rerun the existing verdict
and citation journeys. A native decision must produce the expected verdict
and inspectable evidence from one invocation. An authorized mounted PDF
must resolve its original page through one extraction across runs and
restart. A restricted mount must exclude unselected evidence and citations.
A skipped journey leaves integration blocked.

Gated integration includes registration, public surfaces,
persistent formats, shared writer changes, Oracle execution, caches, resource
owners, peer exchange and Forge. Do not enable unused work on existing paths.

**Early acceptance boundaries.** These checks precede the integrated
journeys and cannot discharge them. No early component reads a catalog,
opens a file for production data or creates a private scheduler.

- **E1** accepts a batch, field selection, bound operands, supplied field
  statistics when scoring, and caller-owned work limits. Build and consume
  in-memory postings after row order is supplied. Return matching row
  coordinates and positions, with scores only on request. The in-memory
  representation creates no persisted layout commitment. Exercise the same
  exact matcher on uncovered values. Use REQ-012 work limits inside batches.
- **A1** produces reversible part and prefix references plus occurrence
  coordinates from canonical span batches. Use REQ-018 for ownership,
  admission and lossless fallback. No analyzer or index is required.
- **A2** joins those occurrences to E1 matches. The caller supplies the
  complete authorized field statistics for scored work. A batch must never
  substitute its own frequency counts or treat missing statistics as zero.
  Return local span candidates and winning provenance before global limits.
  Split one span across inputs, vary supplied rarity with the batch fixed
  and compare the combined reductions with the unsplit result. A filter
  receives no scoring statistics. Distributed collection and final ranking
  belong to Oracle after integration.
- **L1** accounts for Q01–Q92 exactly once with pinned operands, projection,
  ordering, limit, comparison rule and independently labeled examples.
  Compare lexical selections with E1 where applicable. Verify nonlexical
  cases have no text requirement. This cannot demonstrate full SQL execution,
  dataset-wide correctness or performance.

**Observe.** At the production component boundary feed real log and custom
column batches through exact matching and posting evaluation. Require identical
positions, answers and scores on known inputs, including nulls and duplicates.
Corrupt a position and require detection. Vary corpus statistics without
changing the row to expose hardcoded scores. Feed projected span batches
through the same agent encoder, reconstruction and search routines that
integration will use. Exercise admission refusal and cancellation inside
large inputs. Check release and no partial successful output. Inspect the
early diff for changes to gated owners. Component results establish only
component behavior. Repeat through the REQ-001 callers, published files,
live captures and workers after integration. A caller bypass must fail.

### REQ-017 — Agent content search

Add the spans table as an explicit discovery source. Select captured input
and output messages by default and index them by default when captured.
System instructions, tool arguments, tool
results and retrieved documents require explicit selection and opt-in for
indexing. A typed tool result inside input history remains a tool result.
Capture and authorization never follow from indexing. Unindexed authorized
selections use exact evaluation. Keep typed model, operation, conversation,
agent and tool identifiers on equality paths. Use existing promotions
where present and authorized exact attribute extraction otherwise. Index
trace, incoming link and conversation identifiers for exact lookup by
default. Use dictionary equality for agent, model and tool names by
default. Never analyze IDs as prose.

Use the same source fields, optional role and part-kind filters, modes and
limits through typed discovery on all REQ-001 surfaces. Return trace and
span IDs, field, recorded role when present, zero-based message and part
ordinals where applicable, and the matched excerpt. Preserve SQL for
structured filters and raw projections. No separate agent SQL dialect,
automatic trace grouping or unique-message result mode.

Match every clause of a discovery request within one eligible text part.
Never cross message, role or part boundaries for a phrase. For each logical
field count each distinct decoded text once across authorized occurrences,
including live and uncovered data. Compare exact UTF-8 bytes before analysis.
Ignore conversation, role and local storage IDs for identity. An occurrence
must satisfy its own role and kind filters. Those filters restrict winners
without changing field statistics. Apply REQ-005 to that population.
Within each field keep the highest scoring part per trace/span pair,
breaking ties by earliest message then part. Literal mode uses the earliest
match. Break equal span ranks by binary trace then span ID. Apply REQ-007
field interleaving and collapse to one hit per span before allocating limits.
Do not combine scores across fields.

**Observe.** Through OTLP, bulk and real discovery, put one message in ten
spans across files, including three matches in one span. Require ten hits,
one contribution to field statistics for the repeated text and unchanged
scores after Forge. Split a phrase across two parts and hide a competing
tenant's occurrence. Neither may produce a hit or affect ranking. Verify
the returned coordinates against the original span, including a nested
tool result. On fresh covered files require actual input and output posting
reads, conversation and trace lookups, reverse-link lookups and dictionary
equality work on matching queries. A nested tool result must be absent
from default results and postings. Explicit selection finds it by exact
evaluation. Only after index opt-in and publication may the same request
use its postings. It stays outside the default selection. Force a scan to
prove the activation checks fail even when answers agree.
Require zero scoring for filter-only work and positive
scoring for ranked work. Compare with exhaustive authorized evaluation.

### REQ-018 — Lossless local history sharing

Within a bounded tenant-local region of an immutable file, store each
identical supported part once, share equal ordered prefixes and retain
a distinct occurrence at every recorded position. Index distinct eligible
text once per analyzer per region. Retain field membership and roles.
Never infer history from trace ancestry. Compare bytes on hash collisions.
Keep typed Variant values typed and JSON strings byte-exact, including
escapes, separators and ordering. Preserve missing, redacted, unknown and
non-text values without fetching references. Unsupported physical encodings keep
their original value. Evaluate recognizable text exactly even when it
cannot be shared or indexed. Treat native message arrays and valid JSON
strings encoding those arrays identically for search. Malformed strings
and unknown part types remain retrievable and contribute no inferred text.
A recognized text part inside a tool response retains tool classification.

A region ends at the first file, tenant or admitted working-set boundary.
Use the caller's finite byte grant as the hard ceiling. Charge dictionaries,
prefix nodes, occurrence references, scratch and finalization before growth.
Never exceed the grant, even transiently. If the next complete history cannot
fit, close the current region and retry that history once in an empty region.
If it still cannot fit or optional finalization is refused, retain canonical
values for the affected uncommitted input. Publish no partial references.
Release all optional reservations on fallback, error or cancellation.
A required canonical write or read that cannot fit fails through the
existing resource error path. Never persist a second full residual
copy of a shared history. Use REQ-009 for optional postings and failures.
Rebuild references and coverage on rewrite. Corruption fails the read.

**Observe.** Ingest A, AB, ABC, ABD, BD, a retry and repeated positions.
Open each span through the SDK before and after compaction. Require exact
reconstruction and B in every eligible history. In one admitted region
inspect the encoded references. ABC and ABD must extend the same AB
prefix used by AB itself. BD starts a separate branch. A flat list of
part IDs per call fails even if the part bytes are interned. Repeat this
check on A1 output and on the integrated writer. Inspect writer output
and actual indexed token counts while increasing repetitions at fixed
unique content in one region. Occurrence counts grow while indexed text
work stays fixed. Force a collision, a region split and admission refusal.
Exercise exact fit, one byte short, zero optional grant and an oversized single history.
Observe the peak charged bytes against the grant and the retry count.
Verify independent file reads, released reservations and no lost history.

### REQ-019 — Trace retrieval

Keep hourly service/time order. Use separate file-local binary lookups
for owning trace IDs and incoming link targets. Verify full IDs and apply
visibility before using linking rows. Never omit uncovered, incompatible,
hot or live inputs. Use existing file reads and one authorized cut per
request. No catalog routing lookup. Preserve these four projections.

| Caller | Required result |
|---|---|
| Waterfall | All requested trace metadata in existing order without an implicit time window or prompt decoding |
| Span detail | Original record for the requested trace and span |
| Hosted verification | Only the target trace in existing order, retaining the 10,001-row overflow probe |
| SDK timeline | Target plus every span of directly inbound-linking traces, ordered by start time, trace ID and span ID, keeping the first copy per trace/span pair |

**Observe.** Through the actual UI queries, hosted verification and SDK,
cross an hour boundary with an inbound link, an indirect link, a duplicate
and a foreign tenant. Check exact membership, ordering, overflow behavior
and terminal errors. Require positive binary lookups on covered files,
zero logical prompt decodes for metadata, positive decode on cold detail
and full timeline delivery. Remove coverage on a matching file and require
a real exact scan with identical output. A lost worker fails the request.

### REQ-020 — Log workload and leadership

Use the [pinned upstream queries](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/serenedb/queries.sql)
and supplied one-billion-row logs. Bulk load through Bifrost and submit
ordinary parameterized SQL through the client. Preserve input precision
in UTC nanoseconds, inclusive window endpoints, severity, service, scope,
attributes and valid binary trace IDs. Reject lossy conversions. Retain
each query's projection, filters, ordering and limit. No query-ID branches
in production. The following maps the entire workload to REQ-003/005.

| Cases | Evaluation |
|---|---|
| Q01–09 | Exact token, all, any and minimum distinct matches |
| Q10–15 | Phrases, ordered proximity and Boolean combinations |
| Q16–27 | Whole-token regex, prefix, fuzzy and token wildcards |
| Q28–32 | Negation and structured or time restrictions |
| Q33–53 | Same positive lexical branches with explicit BM25 top 100. Structured constraints only restrict winners |
| Q54–60, Q66–67 | Group selected rows by requested severity and/or scope, honoring ordering and limits |
| Q61–65 | UTC minute buckets, preserving ordered versus unordered output |
| Q68–75, Q76–83 | Latest 100 versus any 100 eligible rows. Q73 and Q81 bypass lexical work |
| Q84–92 | Distinct nonempty matching trace IDs with the requested service witness across all partitions |

For Q13 use ordered failed then order with zero through two intervening
tokens. Label gaps 0–3 and reversed order independently. For Q24 combine
distance-two fuzzy and prefix conditions on the same row. Different tokens
may satisfy them. Record the [known adapter difference](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/serenedb/README.md).
Use the following independent labels before comparing adapters. They define
the approved Wyrd interpretation. Upstream counts may differ.

| Query | Must match | Must miss |
|---|---|---|
| Q13 | `failed order`, `failed a order`, `failed a b order` | `order failed`, `failed a b c order` |
| Q24 | `connection`, `konnection connor` in one body | `konnection` alone, `connor` alone, or those terms in separate rows |
| Q24 distance boundary | `kxnnection connor` (two substitutions) | `kxxnection connor` (three substitutions) |

The [Postgres Q13 adapter](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/postgres/queries.sql)
uses exactly one intervening token. Record its narrower result separately.
For Q24 use Levenshtein distance at most two from `connection` and prefix
`conn`. Requiring one token to satisfy both rejects the split-token positives.
Check each inclusive time endpoint and one nanosecond outside it. Report
any divergence and withhold equivalent-workload claims until reconciled.
Never alter production matching to reproduce an adapter discrepancy.

**Observe.** Check each query against independently derived answers,
including multiplicity, ties at the cutoff, unordered membership, minute
boundaries and duplicate join witnesses. Require correct terminal results
and actual execution for all 92 in cold and hot modes. Reconcile the input
and selector manifests. A missing query, timeout, silent precision loss or
incomplete stream invalidates qualification. Claim first in a mode only
when the full run ranks first under the contemporaneous upstream scorer.
A complete correct lower-ranked run supplies valid evidence but misses the
leadership target. Require first in each mode to claim both goals. Publish load
and storage alongside times. REQ-014 slices cannot establish rank.

### REQ-021 — Agent workload qualification

Use all nine [Exgentic shards](https://huggingface.co/datasets/Exgentic/traces-v2/tree/57f41f452d50ccd31e0827dca702dde50bce2b92/data/train)
once per load. Reconcile identities, links, message order, missing fields
and tool results before timing. Verify a small server-described Arrow
bulk round trip into spans first. A refusal blocks that comparison. Use
separate clean OTLP runs for online ingestion. Never equate bulk completion
with WAL acknowledgment. Compare ordinary Variant storage, flat part
references and local prefix sharing on identical inputs. Flat references
are an experimental encoding control only. Never register them as an
additional production layout. Include compressed
payload, index, metadata and retained bytes before and after Forge.

**Observe.** At one and 64 clients measure waterfall, detail, full timeline,
role-aware search and model/token grouping across short, median and long
traces. Report cold and warm p50/p95/p99 through terminal delivery, bytes
read, acknowledged throughput, visibility delay, rejects and publication
debt. At matched sustainable load require correct complete results, no
lost accepted spans and no persistent debt growth. Approved limits relative
to unmodified storage on the integrated baseline are at least 80% sustained
published input bytes per second, at most 110% append and existing retrieval p99 per
operation and lower total settled bytes for shared histories. Compare
new search against exact evaluation on the same capture. Require lower
warm p99 with matching results. Do not claim a cross-product win from an
internal comparison. Reject skipped payloads, cloned sessions or absent
measurements. Benchmark execution requires separate authorization.

The maintainer approved revision 3 on 2026-12-14, including the early
component work, integration prerequisites and workload limits. Calibration
hypotheses remain separate. See the [master plan](plan.md) for progress.
Approval does not authorize benchmark execution or certify implementation.
