# Bifrost search, logs and agent telemetry

Status: finalized

The maintainer agreed to the [warehouse reuse boundaries](#warehouse-reuse-and-schema-evolution),
[performance baselines and leadership goals](#cost-and-leadership-decisions)
and delivery sequence below.

**Agreed design.** Build and reopen real encoded bytes before OLAP finishes.
Keep production registration and publication on the merged base. Separate
agent storage from ranked discovery so storing a conversation efficiently
does not depend on ranking it. Defer initial performance runs while
`wyrd-vortex` is optimizing ClickBench. Use [selected milestones](#benchmark-milestones)
for regression checks once the host is available.

[Approved revision 4](../spec.md) defines the contract. Use the
[implementation plan](../plan.md) for current status and next steps.

## Outcome

Find a failure in logs, follow its trace to the relevant model call and
open exactly what the agent saw. A repeated prompt should cost less to
store and index without disappearing from any call. The same engine must
work on an unrelated UTF-8 column. Measure leaderboard performance on
SearchBench and trace efficiency on real GenAI histories separately.

## One engine for several consumers

Make lexical search a field operation in Bifrost. A user or agent can
count matching logs, group failures by service, follow a trace, search a
model call by role and open the captured evidence. Each request gets its
own authorized view. An identifier never grants access. Index coverage
changes the work required to answer a query, never visibility or ranking.

| Consumer | Matching and ranking population | What the caller gets |
|---|---|---|
| Logs | Each eligible string body is a document, even when bodies repeat. | Counts, groups, recent records, ranked hits and trace joins. |
| Custom tables | The same predicates on selected UTF-8 fields, with indexing by opt-in. | Original rows or grouped hits with matching fields. |
| Agent telemetry | Match within one eligible part. Count distinct decoded text per authorized field for rarity. | Every eligible span remains discoverable with its role, ordinals and evidence. |
| Artifact passages | Future consumer of the same engine after E4. | The separate Artifact change owns extraction, membership, retention and citations. |

**Vortex storage.** Scribe and bulk supply ordered rows to one writer.
Keep canonical values recoverable in the same immutable object. Add
optional term dictionaries, compressed IDs, frequencies, lengths and
positions with their own readable ranges. Store supported span histories
through shared parts and prefix references. Keep exact identifiers on
binary or equality paths. Forge rebuilds local coordinates on rewrite.
No second document store, sidecar publication or SDK search engine.

**Log optimization.** Oracle combines live, hot and published selections
under one cut. Intersect postings with structured filters, use positions
for phrases and gather only selected keys for severity, service and
minute groups. Preserve requested ordering for latest versus arbitrary
rows and check join witnesses across partitions. Covered counts avoid
body decoding. Fetch ranked winners late, accounting for ties and physical
overfetch. Exact evaluation supplies the same answers on uncovered data.
See the [workload analysis](workloads.md#how-to-compete-across-the-workload).

**Why storage precedes ranked discovery.** A caller with a trace and span
ID can retrieve the original input after OTLP publication and again
after compaction. That journey needs reversible storage and the existing
reader. It has no query terms to score. A caller asking which invocations
mentioned a failure also needs occurrence matching, authorized corpus
statistics and distributed winner selection. Only the latter depends on
E4. The split lets us prove storage fidelity independently while retaining
the same public span and timeline contracts.

### Locked scope of the optimizations

Oracle projection, pruning, worker execution and bounded caches remain
shared across Bifrost. The search packet does not assume a speedup for
ordinary aggregates. Decide eligibility before entering the worker loop.
Under [REQ-013](../spec.md#req-013--read-only-what-the-operation-needs),
fields without search policy incur no search bytes, reservations or
inner-loop work. Preserve ordinary column encodings on unindexed tables.

[REQ-008](../spec.md#req-008--policy-follows-the-field) enables string
log bodies by default and custom UTF-8 columns by opt-in. A phrase filter
can narrow rows before grouping by a structured field. An unrelated sum
on the same table has no reason to read postings. Indexes consume storage
and publication CPU. They do not guarantee smaller files.

Shared history encoding applies to supported captured message fields.
Trace and incoming-link lookups serve span retrieval. Neither applies
automatically to arbitrary Variant values or repeated strings. Keep
search comparisons, OLAP regression checks and agent storage savings
separate in qualification.

## Warehouse reuse and schema evolution

Generalize the operations on typed values and local
row coordinates. Bind them once from the existing immutable table definition
when constructing a writer or planning a scan. Keep interpretation of a
message, tool call or citation with its consumer. A table pays only for
the structures it selects. Do not add a registry, per-row dispatch,
parallel schema version, generic expression language or universal file header.

| Reusable operation | First uses | Boundary |
|---|---|---|
| Projection, adaptive Variant shredding, pruning, dictionary equality and selective range reads | All compatible tables, including large tool outputs and future Artifact metadata | Reuse existing readers and caches. Do not duplicate large values into a second store. |
| Exact value to local row lookup | Trace ownership, incoming link targets, conversation IDs | Share the lookup and selection machinery. Scalar and repeated keys have different extraction rules. Verify full keys and visibility. Prefer existing statistics, Bloom and exact comparison where sufficient. Exposing arbitrary user indexes is a separate decision. |
| Term, frequency, length and position ranges | Logs, custom UTF-8, authorized agent parts and later extracted passages | Map to rows or part occurrences. Keep document identity, scoring population and result assembly consumer-specific. |
| Exact part interning, ordered prefixes and endpoint ranges | Repeated agent histories | Operate on supplied typed parts and original representation. Keep the specialized history path. Require a second real use and measured savings before offering it for arbitrary sequences. |
| Selected value reconstruction | Span detail, winning excerpts and future large fields | Use range-addressable values with batched gathers. Keep lossless full-record reads. No transcript or preview copy in every file. |

### What a schema edit can actually do

The [table definition](../../../../architecture/bifrost-design.md#table-versions-and-publication)
already owns field IDs and resolved layout policy. A custom column rename
retains its ID. Bind a physical operation to that ID and a supported type.
For nested Variant use the containing ID plus an explicit, versioned path
and supported shape. A key inside Variant does not automatically have an
Iceberg column ID. Reuse the existing layout validator and expected-version
edit. Resolve names once, reject invalid or ambiguous bindings before
publication, and retain the source definition for old data. A newer policy
must never reinterpret stored references or silently broaden access.

Today [trace projection](../../../../crates/vala/vala-bifrost-redux/src/tables/traces/projection.rs#L62)
pins promoted attributes and [history extraction](../../../../crates/vala/vala-bifrost-redux/src/vortex/variant/history/plan.rs#L184)
names the input and output keys. Move knowledge of those names to the
trace owner's source mapping before freezing the codec. A1 consumes selected
history values and retains the original envelope. The storage bytes and
Oracle kernels should not have to recognize a particular OTel spelling.

Example for a future convention change: a producer moves the input array
to another attribute while preserving its shape. A revised source mapping
selects that path for new data. Read each historical region with its own
binding and carry its original spelling through Forge. Prove mixed reads
with two differently named inputs, missing values, a renamed custom field,
restricted tools and a rewrite. Compare original evidence, ordered hits and
scores. A changed message grammar, meaning or authorization rule needs
a reviewed adapter or policy change. Never infer a tool result is ordinary
text because its key changed.

**Authority boundary.** The current built-in schema is creation-only.
Custom edits allow specific additions and renames. Neither gives users a
runtime switch for managed OTel mappings. Start with an
owner-defined mapping and stable canonical columns. Exposing editable
source mappings for managed tables would require a separate authority and
specification decision covering input versions, coexistence and recovery.
Do not add legacy aliases or change the canonical schema in this packet.

For future Artifacts, apply the same operations to supported typed
metadata, identifiers and extracted text passages. A binary or media
payload does not become searchable by declaring it text. The Artifact
owner supplies extraction, source coordinates, permissions and citations.
Defer placement of original media to the Artifact design.

## Delivery order

[Revision 4](../spec.md#req-016--independent-components-and-integration)
defines the integration boundary. The [register](../plan.md#workstream-register)
records the revision 4 sequence and prior evidence. Preserve existing evidence
and independently review new work before implementation.

| When | What can start | What closes this step |
|---|---|---|
| Existing reviewed case | [L1 case 1](../tasks/TASK-004-l1.md) | Independently map all 92 pinned queries, preserving operands, UTC endpoints, ordering, limits and comparison rules. Then review case 2 against E1 and the completed map before checking lexical selections, especially Q13, Q24 and structured-only exceptions. |
| Before OLAP, after planning and acceptance review | History storage, postings, identifier lookups, statistics and result reduction below | Real byte round trips and deterministic results on supplied inputs. No editions, production files or public endpoints change. |
| After the functional OLAP handoff | E2 and E3 together, then storage and trace retrieval as soon as their shared file support lands | Real OTLP and bulk writes, Oracle results, recovery and existing retrieval journeys, including mixed coverage. |
| After E2 and E3 | E4, then L2 and span discovery in parallel once their own inputs exist | Complete log, custom field and agent journeys with exact authorized answers. |
| After the initial benchmark hold, separately authorized | Selected regression checks, then full qualification Q on preserved revisions | Report each comparison against its own matched control. Keep unmeasured outcomes open. |

### Starting point

[Tasks 001–003](../plan.md#component-verification) already supply E1, A1
and A2. The record at `8d3176eaa6` covers 87 in-memory tests. Keep these
components and their proof. Today a captured span still reaches the ordinary
Variant writer. An in-memory history that can be decoded does not reduce
published bytes, WAL bytes or the cost of returning a complete timeline.

### Early ownership and exclusions

These are the original revision 3 boundaries for E1, A1, A2 and L1.

| Work | Existing owner to reuse | Stop before |
|---|---|---|
| E1 | One Bifrost `vortex/text` analyzer, exact evaluator and positional reader for every field. The existing Bloom and Variant paths cannot supply positions or term frequencies. | Persisted codec, edition or layout registration, SQL sessions, worker and cache changes |
| A1 | Consume canonical trace batches from [trace projection](../../../../crates/vala/vala-bifrost-redux/src/tables/traces/projection.rs) or bulk input. Keep reversible history encoding beside Variant. | Altering OTLP capture, ingest projection, the Variant writer or production read paths |
| A2 | Apply A1 occurrence metadata and E1 scoring with supplied population statistics. | Assembling distributed statistics, visibility decisions, exchanges and final global limits |
| L1 | Pin the [adapter inputs](workloads.md#searchbench-success-criteria), label answers independently, then check lexical predicates through E1. | Oracle aggregation, joins, timing and leaderboard claims |

## Why this split holds

Oracle sessions, scan execution, resource grants and caching depend on
the integrated OLAP baseline. Keep batch evaluation independent until
[gate G](../plan.md#phase-2--integration-prerequisite-g) clears.

The [log schema](../../../../crates/vala/vala-bifrost-redux/src/tables/logs/records.rs)
already separates string bodies. [Trace projection](../../../../crates/vala/vala-bifrost-redux/src/tables/traces/projection.rs)
already produces typed dimensions and Variant attributes. Both permit real
component inputs without a new ingestion path. The [Variant writer](../../../../crates/vala/vala-bifrost-redux/src/vortex/variant/writer.rs)
and [reader](../../../../crates/vala/vala-bifrost-redux/src/vortex/variant/reader.rs)
own physical conversion. The [client timeline](../../../../crates/shared/wyrd-client/src/bifrost/facade.rs#L997)
already uses one bound query and expands incoming links. Reuse these owners.
Do not add prompt parsing to append acknowledgment, a second timeline API,
a detached search service or a second index publisher.

## Search implementation recommendation

Use the [native engine](engine.md#proposed-architecture-and-end-to-end-flow)
and [analyzer](tokenization.md). E1 accepts field values, query operands,
a bounded work context and explicit statistics. It never discovers a tenant,
opens a file or owns a worker. Oracle supplies eligible rows and statistics
on one authorized cut. The shared writer builds postings after sorting.
Counts read IDs and positions, groups gather selected keys and ranked reads
gather winners. Artifact extraction, passage selection and citations remain
with the Artifact consumer, which can start integration after E4.

**Agent storage.** Choose exact local part interning with ordered prefix
sharing. Preserve original strings, envelopes and all occurrences. Compare
flat references and ordinary Variant compression as controls. The [nine-shard
analysis](../research/agent-trace-content.md#frequency-in-exgentic) measures
parsed repetition. It cannot establish compressed savings. Keep files
self-contained and hourly service/time order unchanged. Defer persistent
cross-file sharing, a resident routing directory and trace-first clustering.
Retain Bloom pruning plus exact fallback for uncovered files. Full histories
remain expensive to return even with perfect deduplication.

**Global content scores.** Use Oracle's existing exchange to partition
distinct decoded parts by field and hash. Verify equality on bytes within
each partition before counting document lengths or term frequencies.
A local file ID or hash alone cannot establish equality across files.
Reuse statistics only under the exact authorized population. Charge the
exchange and comparisons to Oracle admission, propagate cancellation and
fail on exhaustion rather than substituting approximate statistics.
The unranked path skips this exchange.

**Log execution.** Use [workload analysis](workloads.md#how-to-compete-across-the-workload)
and [layout research](../research/native-search-layout.md) to prioritize
selection reuse, dictionary grouping and delayed body reads. Block sizes,
compression cutoffs and pruning thresholds remain measurements. SearchBench
ranking never determines a user's analyzer or index defaults.

## Agent retrieval and storage decisions

The [access-pattern research](../research/agent-trace-content.md#human-and-agent-access-patterns)
supports three independently testable reads. An investigating agent can
use existing SQL to group failures and token usage, then select a small
set of examples. A developer can inspect the trace outline and open one
call. Verification and timeline consumers still receive complete evidence.

- **Project first.** Use existing typed dimensions for aggregates and
  outlines. Keep conversation equality, trace ownership and incoming links
  distinct. Verify multi-turn sessions across hours and multiple tool calls
  per model invocation. Do not double-count usage after joins.
- **Read selected evidence.** Batch node and part reads for selected
  endpoints. Measure physical overfetch separately from logical decoding
  with a small span beside a large tool result. Preserve full reconstruction.
- **Keep the reverse index compact.** Prefer subtree intervals and ordered
  endpoints over a list of every descendant per repeated part. Compare
  against A1/A2 for retries, branches and overlapping hits. Rebuild from
  surviving rows only. Retain occurrence-level authorization and provenance.
- **Measure before adding storage.** Keep hourly ordering and local sharing.
  Defer global routing, cross-file dictionaries, transcript copies and new
  summary tables. Inspect file probes, overfetch and reference bytes before
  revisiting any of these choices. No new telemetry API is proposed.

The maintainer agreed to these retrieval and storage decisions. The
specification owns public behavior and qualification thresholds.

### How each request avoids unnecessary work

During publication the shared writer retains the hourly service/time order.
It assigns final row coordinates before constructing file-local lookups.
Store the history endpoint with the row, keep node and part locations
readable independently of large payloads and preserve the original envelope.
A trace lookup yields rows. A text lookup yields parts and their occurrences.
Either can select the same row without duplicating its evidence.

| Request | Storage used | Oracle execution and expected latency benefit |
|---|---|---|
| Compare latency, failure rate and tokens by model | Existing typed times, status, operation, model and usage columns | Prune by explicit time and service where supported. Filter and aggregate projected columns on workers, then merge partials. Return groups instead of shipping spans. No prompt decoding for promoted-only queries. |
| Investigate a tool failure | Recorded span IDs, parent IDs, operation, status and authorized tool attributes | Narrow the candidate rows first. Use dictionary equality where available and exact Variant extraction otherwise. Correlate by recorded identifiers. Aggregate model usage before a one-to-many tool join so three tool calls do not triple the tokens. |
| Open a waterfall | File-local owning trace IDs and projected span metadata | Verify full binary IDs, merge matching rows in the existing order and skip history reconstruction. No implicit time cutoff. File discovery across retention can still dominate a cold lookup. |
| Follow a conversation or linked trace | Conversation equality, trace ownership and reverse links are separate lookups | For a conversation, resolve its recorded ID across hours and traces. For a timeline, check visibility of linking rows before expanding only directly inbound traces. Gather each required span once in output order. Do not substitute a conversation for a timeline. |
| Inspect one model call | Selected row, endpoint, parent nodes, part offsets and original residual | Match trace and span, walk compact references iteratively, batch nearby part ranges and restore the selected record. Avoid a storage request per ancestor. Measure adjacent payload overfetch separately from returned bytes. |
| Find an instruction or tool response | Term and position ranges, part occurrences, endpoint intervals and exact fallback | Apply field policy and occurrence restrictions. Resolve phrases inside one part. Skip scoring for filters. Ranked queries combine exact authorized statistics, merge candidates, then gather winning excerpts when index data resolves ordering. Exact statistics, ties and gaps can require earlier content reads. |
| Verify a run or fetch a full timeline | Complete selected records, including shared parts | Batch reads of common ranges within the grant. Reconstruct every required occurrence. Hosted verification stays target-only with the 10,001-row overflow probe. Full timeline delivery still pays for the complete response. |

For example, if AB, ABC and ABD share the same AB node, a match on B
can select all three endpoints with one subtree interval. A retry adds
another row at its endpoint. Each qualifying span still has its own
evidence. Opening ABD follows its endpoint through AB without rebuilding
ABC. This saves repeated postings and logical reconstruction work even
when a compressed block contains parts from both branches.

### Cold and warm latency

Use the existing [Oracle cut](../../../../architecture/bifrost-design.md#admission-and-memory)
and [bounded caches](../../../../architecture/bifrost-design.md#admission-and-memory).
On a cold read, prune only with valid coverage and predicates, then
request the needed metadata, index and payload ranges. On a warm read,
reuse the pinned view within the request and cached immutable ranges
when admitted. Healthy listeners and a warm cut avoid catalog SQL.
[Approved REQ-015](../spec.md#req-015--wait-and-durability-boundaries)
routes index and winner reads through Oracle’s existing file path under
the same deadline. [Oracle checks each object before its first cached
range in a scan](../../../../architecture/bifrost-design.md#admission-and-memory).
Search adds no existence probe or other object-storage wait on cache hits.
If cache admission fails, use the ordinary read path. Do not add a
process-wide prompt cache.

Uncovered old files, hot objects and live rows participate through exact
evaluation wherever coverage is absent. Keep one deadline and cancellation
path through worker exchange and payload delivery. Compare covered, mixed
and forced-exact reads on the same authorized capture. A missing worker
or corrupt required range fails the request.

Observe files probed, range requests, bytes fetched and decompressed,
logical histories decoded, candidates scored and response bytes alongside
cold and warm client p50, p95 and p99 through terminal delivery. Separate
time spent locating files, matching, exchanging statistics, rebuilding
evidence and sending results. A fast outline cannot establish a fast
full timeline. These diagnostics explain the existing qualification goals
without setting new latency thresholds.

## Before OLAP completion

These slices reuse existing obligations. Start with the history
codec. In parallel build the text and ID encodings and the two reductions.
Use production component code with caller-supplied buffers, final row
coordinates and finite grants. Reopen fresh bytes after discarding builder
state. Reuse these same decoders at integration. No temporary file format,
mock Oracle, new runtime, catalog access or alternate publication path.

### Agent history storage first (A3 storage, REQ-018)

Extend [A1 beside Variant](../../../../crates/vala/vala-bifrost-redux/src/vortex/variant/history/mod.rs).
Take canonical, ordered spans from both input shapes. Within one bounded
tenant-local region of one file, encode unique typed parts, ordered prefix
nodes, per-history endpoints and occurrence coordinates. Preserve the
original envelope and enough information to restore exact JSON spelling.
References replace the shared value. Never retain a second full residual.
Keep unsupported values canonical and searchable where text is recognizable.
Do not infer content from parent spans or follow external references.

Reopen A, AB, ABC, ABD, BD and a retry. Inspect that ABC and ABD extend
the same AB, BD starts separately and every B resolves at its recorded
position. Compare reconstructed typed values and original bytes including
escaping, missing and redacted fields. Check collisions by bytes. Budget
finalization as well as construction. On overflow seal the region and retry
the complete history once, then preserve canonical input if it still cannot
fit. Refused optional finalization leaves no partial references. Exercise
exact fit, one byte short, zero grant, cancellation and corruption. A broken
required reference fails the read. A flat list of part IDs still repeats
every prefix and is useful only as a later comparison.

### File-local indexes (E3, A3 and T1)

- **Text.** Extend [E1 postings](../../../../crates/vala/vala-bifrost-redux/src/vortex/text/index.rs)
  with independently readable term, ID, frequency, length and position
  ranges, field/analyzer identity and explicit coverage. Compare decoded
  selections with exact evaluation across nulls, reordered rows, gaps,
  block boundaries and short tails. Test optional refusal before emission
  and distinguish unavailable coverage from corrupt bytes.
- **Content.** Once both codecs work, index each distinct eligible text
  once per analyzer per region. Expand through A1 occurrences into A2.
  At fixed unique text, adding retries must increase occurrences without
  increasing indexed tokens. Input and output messages are defaults.
  System instructions, tools and retrieved documents require explicit
  selection and separate indexing opt-in, including nested tool results.
  A phrase cannot cross parts. Preserve exact matching without postings.
- **Identity.** Map full binary trace IDs and incoming link targets to
  file-local rows separately. Keep conversation equality separate from
  lexical search. Test direct inbound membership on supplied visible rows,
  including duplicate, indirect and cross-hour cases. Preserve service/time
  order. No cross-file references or resident routing directory.
- **Hot-path complexity and integrity boundary.** Opening any immutable
  file-local index (text, identity or history postings) is strictly O(1)
  bounded framing and borrowed range binding — independent of row, region,
  term, node and occurrence counts. `open()` never enumerates records,
  allocates archive-proportional vectors, computes whole-section checksums
  over unbounded ranges, decodes bodies, parses JSON, extracts sensitive
  values or reconstructs source ownership. Covered selective searches read
  only the directory, posting and reverse-map blocks required for the query
  and validate consumed blocks lazily via per-block/page CRC32C and range
  bounds before trusting them. Semantic completeness and exact-byte
  deduplication belong to construction and canonical acceptance controls;
  ordinary queries never replay the source archive to authenticate writer
  correctness.

### Exact statistics and result reduction (E2, E4 and A3)

Use [E1 statistics](../../../../crates/vala/vala-bifrost-redux/src/vortex/text/stats.rs)
and [A2 candidates](../../../../crates/vala/vala-bifrost-redux/src/vortex/variant/history/search.rs).
These routines consume a supplied authorized population. Oracle will own
authorization, completeness and transport. Do not derive rarity from
filtered winners.

1. Accumulate document count, summed lengths and term document frequencies
   by field. Count ordinary nonempty tokenized rows separately. For agent
   content partition by field and hash, then compare decoded UTF-8 bytes
   before counting. Ten spans repeating one part contribute once to
   statistics and can all match. Test split versus unsplit inputs,
   collisions and role filters. Filter-only execution skips scoring.
2. Reduce complete supplied results against an exhaustive reference.
   Retain the best eligible part per field and span with the specified
   ordinal ties. Interleave fields by rank, collapse duplicate records
   inside a source and allocate distinct hits across sources in rounds.
   Preserve empty groups, provenance, first-match excerpts up to 512
   Unicode scalars and positive proof of another hit. Test skewed sources,
   ties and late winners. Local truncation cannot establish global results.

Keep these components independent of OLAP dictionary caches, scalar
aggregate metadata and sorted-column Top-K. The [shared selection
boundary](engine.md#proposed-architecture-and-end-to-end-flow) is exact
file-local coordinates. Do not implement a second scheduler or cache to
exercise them. Buffer layout details, compression choices and Rust module
boundaries remain implementation choices until the edition is frozen.

## Functional OLAP handoff

**Revision 4 handoff.** Require the functional retirement evidence from
[OLAP phase 5](../../bifrost-vortex-nextgen-olap/tasks/TASK-005-phase-5.md)
before binding Oracle. Verify the surviving planner, warm rebinding,
worker and follower paths, cancellation, grants, old editions and fallback
with the accepted retirement replay. The current `wyrd-vortex` proposal
requires identical assertions across 13 families before and after legacy
removal. Pin the accepted manifest at handoff. Record the merged OLAP,
verdict and citation revisions and resolved Vortex pin. On that base
verify one-invocation verdict evidence, original PDF page after restart
without repeated extraction, and restricted-mount exclusions. A skipped
journey leaves the handoff open.

Move the timed full OLAP comparison and five final REQ-009 bounds to Q.
Retain all 43 answer checks at handoff using verified evidence on the
exact base or untimed correctness checks. Repeat them with the full run.
Integration before full-scale qualification carries the risk that a
later regression requires rework.
It does not declare OLAP passed. If the OLAP packet still requires timing
to exit, use the reviewed functional evidence explicitly in
search REQ-016 instead of asserting that formal exit occurred.

Before registering anything, reconcile the three optional layouts
(text postings, shared histories and exact ID lookups), stable field
policy, reader recovery, public and peer contracts and waits with the
owning authorities. Freeze them together. Confirm `WYRD_2026_12_1` is
unused or return a replacement for approval. Keep the shared writer on
`WYRD_2026_12_0` until every writer, worker and maintenance node can
read the new edition. Then switch that writer to `WYRD_2026_12_1` for
all new files, including unindexed tables and Forge rewrites. Keep both
prior editions frozen for backward reads only. The table definition
selects optional encodings and never selects the edition. Refuse an
unsupported edition.
Do not publish an early text-only edition that later needs incompatible
history references.

## Production work after handoff

Use one integrator for shared declarations, edition registration and
writer changes. Keep [the OLAP packet](../../bifrost-vortex-nextgen-olap/spec.md)
and fork pins independent until the common base exists.

| Order and dependency | Owner and action | Observable completion |
|---|---|---|
| E2 after G and E1 | Oracle binds parameterized predicates and scores on one authorized cut across live, hot and published rows. Feed exact selections to existing workers. Use existing exchange and reservations for global statistics. | Denied rows never affect scores. Mixed, deleted and uncovered data agree with exhaustive evaluation. Counts skip bodies on covered inputs. Cancellation, resource refusal and worker loss release work and fail cleanly. |
| E3 alongside E2 | Resolve log defaults and custom opt-in by stable field ID and analyzer. Extend the shared post-sort writer and both readers. Preserve the disabled path. | Check rename, disable, stale version, old files, range reads and coverage. Uncovered data uses exact evaluation. Corruption propagates. Close integrated parity with E2. |
| E3 maintenance once file support exists | Use existing Forge scheduling for explicit, versioned reindex, status and cancellation. Pin selected files at durable acceptance. | Prove replay, conflict, zero work, lease and authority checks, uncertain commit recovery and cancellation after partial progress. Preserve deletes, lineage, prior commits and concurrent appends. Never infer coverage from job success alone. |
| A3 storage after E3 file support and reader rollout | Connect the tested history codec and postings to Variant in the shared Scribe, bulk and Forge writer. Rebuild local references after every rewrite. | Reopen both input paths through the SDK before and after Forge. Inspect actual files for shared prefixes, no duplicate residual and intact fallback. One call per file cannot share across files until rewritten together. No E4 dependency. |
| T1 after E3 file support | Apply exact ID lookups with visibility and exact fallback to the existing four projections. | Waterfall decodes no prompts. Detail returns the original span. Hosted verification retains the target-only 10,001-row probe. Timeline includes direct inbound traces only, ordered and deduplicated across hours with foreign tenants excluded under REQ-019. |
| E4 after E2 and E3 | Merge distributed winners, fetch selected ranges and expose typed discovery through wyrd-spec and wyrd-client. | Prove SQL and discovery on logs and unrelated UTF-8 fields through Rust, Python, TypeScript, HTTP, CLI and MCP. Check revocation, ties, limits, terminal errors and bounded payload reads. |
| L2 after E4 and L1 | Run ordinary client SQL for the mapped predicates, counts, ranking, grouping, latest rows and joins. | Compare terminal results with independently labeled fixtures, including structured-only cases. No query-ID branches. Full-scale workload proof remains in Q. |
| A3 discovery after E4, A2 and A3 storage | Bind distinct statistics and occurrence reduction to span discovery on every E4 surface. | Verify exact authorized scores across files and live rows, role and tool exclusions, positive index activation, trace/span IDs, message and part ordinals, and original excerpts. T1 is independent until combined qualification. |

Keep the existing append acknowledgment at WAL fsync and batch fence
commit. No history coding or indexing wait there. Preserve one object
per direct claim. Audit added or moved waits against [REQ-015](../spec.md#req-015--wait-and-durability-boundaries).
A warm query with healthy listeners issues zero catalog statements.
No per-hit lookup, new Vault wait, synchronous recording or handler SQL
write. Keep existing admitted file reads and peer exchange under one
deadline. Permission checks precede retrieval and audit remains asynchronous.

## Cost and leadership decisions

**Agreed baselines.** Keep the existing indexing budget. Generalizing
storage operations must add no write time or storage beyond the equivalent
specialized implementation.

| Workload | Control | Required result |
|---|---|---|
| ClickBench | Matched OLAP build before search, with search disabled in the candidate | No increase in durable load time or total storage-root bytes. Preserve all five OLAP bounds independently. |
| SearchBench indexing | Unindexed logs on the same engine, matched 100M input | Keep [REQ-014](../spec.md#req-014--independent-cost-limits) unchanged. Sustain at least 80% of control throughput through publication and use at most 2× durable table bytes including indexes and metadata. Retain the latency and correctness requirements. |
| SearchBench generalization | Pinned log-specific build with identical indexing features and coverage | No increase in write time through publication or durable table bytes. No loss of throughput. |
| Agent telemetry | Ordinary Variant on the same capture | Lower settled bytes with all [REQ-021](../spec.md#req-021--agent-workload-qualification) throughput, latency and fidelity requirements intact. |

Hold input, hardware, resources, durability and ordering fixed. Account for
every eligible field and file, including publication debt. The limits are
ceilings on allowable cost. Report actual load time and storage separately
on the full 1B SearchBench run.

Preserve the first equivalent indexed checkpoint as a clean commit before
generalizing it. No matching indexed control exists yet. Do not maintain
a second implementation. Missing controls or inconclusive timings leave
the comparison unsettled. REQ-023 records both zero-regression requirements.

- **Agent leadership.** Retain the internal Exgentic controls and design
  a reproducible comparison with independent systems using the same
  capture, retrieval semantics, durability and client delivery. Freeze
  adapters, hardware, completeness checks and scoring before timing.
  Use separate standings for settled bytes and end-to-end retrieval
  latency at matched sustainable ingest. Report latency per workload,
  concurrency and cache state. Require both wins for a combined leadership
  claim. Do not claim first from a self-comparison. See the [comparison
  audit](../research/agent-telemetry-benchmarks.md#self-hosted-comparison-audit).
  During benchmark planning, agree on participants and the scoring method
  before running the comparison.

## Benchmark milestones

**Initial hold.** Run no mini benchmarks, full benchmarks or profiles
while the concurrent `wyrd-vortex` ClickBench work needs the host. Continue
functional tests, wait audits, review and local commits. Preserve the
control and candidate revisions now so a deferred comparison can run
later. Once the hold is lifted, use the following sequence for authorized
milestones. Do not run a backlog of mini benchmarks for every commit.

| Milestone | Decision about a short run |
|---|---|
| Isolated codecs, workload mapping, fixtures and changes outside shared execution | Skip ClickBench. Use functional parity, bounded-memory and work-count checks. |
| First integrated E2/E3 writer and Oracle scan changes | Run one verified 15-file ClickBench comparison against the matched OLAP control to catch changes to ordinary loads, storage and queries. Combine adjacent changes unless separate results would change what gets fixed. |
| Later shared writer, scan, scheduling or cache changes | Repeat the 15-file check only when a concrete regression risk is exercised by ClickBench and a result could change the next implementation decision. |
| Search ranking, log indexing or agent history changes confined to enabled paths | ClickBench cannot exercise these features. Use a focused matched workload only when it can resolve a specific risk. Otherwise go directly to the applicable full comparison. |

1. Implement, test, commit and review the candidate. In the existing
   register record the risk, comparison and decision the result would
   change. Skip the short run if there is no such decision.
2. For a selected check, compare with the last accepted equivalent run
   on the same host, files, build settings and resources. If none exists,
   measure the pinned control first. Verify answers and inspect per-query
   deltas, load through publication and total bytes. Preserve failed runs.
3. Investigate a regression, fix it, rerun functional checks, commit,
   re-review and repeat the affected comparison against the same control.
   Keep the original baseline for cumulative regression checks. Do not
   promote a failing candidate to control.
4. Run the full verified, unprofiled workload before deep profiling.
   Use separate profiles of the same revision to diagnose structural
   bottlenecks seen at scale. Re-review fixes and repeat the affected
   full comparison. A short run never establishes qualification or rank.

## Deferred performance qualification

Preserve each verified milestone as a local commit during implementation.
Record exact control and candidate SHAs, Vortex pin, input checksums,
configuration, host and workload in the existing register. Later use clean
worktrees at those commits without resetting active development. Capture
the merged control before enabling search. Recheck affected evidence after
changes. Never infer savings from parsed repetition or compare different
loads. Benchmark execution still requires an explicit request.

- **Merged base and E4.** Repeat all 43 verified answers and five final
  [OLAP bounds](../../bifrost-vortex-nextgen-olap/spec.md) on the merged
  control. Check disabled parity, publication cost, indexed versus forced
  exact reads and competing traffic under REQ-014. Keep 1M diagnostic and
  100M qualification results separate. Require at least 80% publication
  throughput, at most twice the durable bytes, at least 5× faster median
  warm selective term and phrase counts, faster cold counts and at most
  110% append and non-search p99 under competing load.
- **L2.** Verify all 92 complete results on 1B logs and report cold and
  hot rankings separately under REQ-020, including load and storage.
  Target first in **each** mode under the then-current upstream scorer.
  A correct lower-ranked run is valid but misses that objective.
- **A3 and T1.** Use all nine Exgentic shards, separate OTLP and bulk runs,
  and one and 64 clients. Measure waterfall, detail, full timeline,
  role-aware search and model/token grouping across short, median and
  long traces. Compare ordinary Variant, experimental flat
  references and prefix sharing before and after Forge. Include compressed
  payloads, metadata, indexes and retained copies. Require lower settled
  bytes, at least 80% published throughput, at most 110% append and existing
  retrieval p99, faster warm search with identical results, no lost accepted
  spans and no persistent debt growth under REQ-021.

## Standards and handoff

**Design decision.** The maintainer agreed to isolated byte tests, the
functional handoff, initial benchmark hold and selective milestone checks. Early publication
would commit readers to a layout before the merged edition and recovery
checks. Waiting for E4 would add no proof of storage fidelity.

1. Use approved [revision 4](../spec.md) for planning. The functional
   handoff does not change the separate OLAP approval criteria.
2. Before production integration confirm the [edition and rollout](../../../../architecture/bifrost-design.md#vortex-write-editions)
   on the merged base and verify [Variant recovery](../../../../architecture/bifrost-design.md#variant-shredding)
   in both readers. Keep the logical Variant, [authorization](../../../../architecture/wyrd-security-posture.md)
   and existing publication fences. If the initial Forge schema named by
   REQ-010 has shipped, stop for specification revision. Never edit an
   applied migration or introduce a parallel queue.
3. Update the [register](../plan.md#workstream-register)
   to split A3 storage from discovery and assign the early portions of
   E2, E3, E4 and T1 once. Retain completed evidence. Follow independent
   acceptance and candidate review for each new slice. Carry every
   caller assertion to its production owner. Keep Q open until measured.
   Artifact extraction and citation ownership stay outside this packet.
