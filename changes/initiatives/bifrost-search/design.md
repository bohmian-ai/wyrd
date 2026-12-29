# Bifrost search, logs and Agent telemetry

Status: finalized

This initiative defines the first release of Bifrost search. It settles
the architecture and delivery order. Individual changes still need their
own design, specification and acceptance. No prior checkout is required.

**Find a failure in logs, follow its trace to the model call and open
exactly what the Agent saw.** An identical prompt sent ten times should
cost less to store and index, remain discoverable in all ten calls and
contribute once to that message field's relevance statistics. A developer
must be able to use the same engine on an unrelated table.

| Chapter | Decisions it owns |
|---|---|
| [Crate boundaries](crates.md) | Wyrd and Bifrost dependencies, module ownership and build isolation |
| [Vortex fork](vortex-fork.md) | Fork crate graph, codec modules, selective reads and memory controls |
| [Search contracts](interfaces.md) | SQL, typed discovery, stable field policy and caller surfaces |
| [Execution](engine.md) | Analysis, positional matching, exact statistics, distributed ranking and evidence selection |
| [Vortex storage](storage.md) | File layout, compression, cursors, writer admission and fallback |
| [Agent telemetry](telemetry.md) | Generic history encoding, sensitive content, occurrence indexing and trace consumers |
| [Operations](operations.md) | Reader and writer readiness, publication, authorization, budgets, coverage and Forge |
| [Qualification](qualification.md) | All 92 SearchBench cases, OLAP controls, Exgentic evidence and performance targets |
| [Roadmap](roadmap.md) | First change, independent work, integration gates and release evidence |

## Which histories qualify

**Any table can opt into sharing at a declared Variant path.** The value
there must be an ordered array, either native or encoded as a JSON string
inside Variant. A custom table can share workflow steps with no message
schema, search index or conversation ID. Plain UTF-8 and typed List
columns retain their ordinary encoding. No history is inferred across rows.

[Table policy](interfaces.md#generic-table-policy) selects eligible paths.
The [storage component](../../completed/2026/bifrost-search-history.md)
decides when exact reuse earns its overhead. Managed spans supply input
and output paths by default. Replayed tool calls, arguments and results
stay in their original sequence. Standalone tool executions remain spans.
**Gateway request histories ship in the first storage milestone** alongside
managed spans and custom opt-in. The [gateway table owner](telemetry.md#gateway-request-histories)
declares eligible captured arrays. It keeps capture policy, payload access
and deployment boundaries intact. Gateway storage has no dependency on
provider-specific full-text search.

## Follow one failure

Today's [log projection](../../../crates/vala/bifrost-storage/src/tables/logs/projection.rs)
puts an OTLP string body `PAYMENT_FAILED` in `bifrost.logs.records.body_text`.
A non-string body stays Variant. A bulk customer table might record the
same text in `detail`. Existing SQL can inspect both. Bloom filters can
exclude some files. Neither supplies word positions, corpus statistics
or a ranked investigation across those fields and captured messages.

1. Bind `payment failed` once. A parameterized `match_phrase` count finds
   both spellings on either column, even before publication. A literal
   search for that lowercase phrase misses the uppercase underscore form.
2. After publication the same count intersects two posting lists and
   checks adjacent positions. Covered rows decode zero original bodies.
   Group by service with only the selected dimension. A forced exact scan
   reads the bodies and must agree across deletes, uncovered files and live rows.
3. One discovery request includes logs, custom records and captured spans.
   It returns groups and original evidence. An error in one source fails
   the whole request. A hidden source cannot influence ranks or allocation.
4. Open the trace by its binary key. The waterfall reads metadata without
   decoding prompts. Select the relevant span and reconstruct its exact
   input. A tool result repeated inside input remains restricted. The SDK
   can open the linked timeline. Hosted verification still receives only
   its target trace. Verification judges the original evidence.

## Shared search layer

![Applications, analysts, agents and Wyrd features use one server-owned search layer across eligible sources.](multi-consumer-search.svg)

[Full-size caller diagram](multi-consumer-search.svg) · [Query execution diagram](query-execution.svg) · [Storage and trace reads](#storage-and-trace-reads)

A caller chooses a question, permitted scope and output shape. A source
defines what a match means. Those decisions are independent. An MCP agent
and a Python application can search the same field. Either can search
several fields and tables together without opening a client per source.

| Boundary | Responsibility |
|---|---|
| Calling application, analyst, agent or Wyrd feature | Supply a parameterized expression or typed discovery request. Choose fields, constraints, ordering or limits and how to use returned evidence. |
| Wyrd server and Oracle | Validate every choice against the caller's authority. Bind both request forms to the same relational execution path. Hold one view and budget through terminal delivery. |
| Shared lexical operations | Accept bound operands, eligible values or postings, work limits and exact field statistics when scoring. Produce selections, positions and optional scores. No caller names or product-specific dispatch. |
| Source owner | Define the searchable unit, classification, record identity and evidence coordinates. Resolve part occurrences or passage locations before limiting results. |
| Result consumer | Use rows, aggregates or bounded hit groups. Opening evidence requires its own authorization. A citation or verification judgment remains with its owner. |

**Adding a caller.** A support application can search a declared
`tickets.detail` field through the existing client. A CLI user can group
the same matches by severity in SQL. Neither requires a table-specific
matcher, new publisher, public plugin interface or additional service.
A genuinely new content shape requires a reviewed source binding. Future
Artifact passage extraction and citation validation stay with that owner.

## How one request crosses sources

[Query flow from field selection to result delivery](query-execution.svg) · [Execution details](engine.md)

Follow `payment failed` through the [example request](interfaces.md#typed-discovery).
In logs, `PAYMENT_FAILED` is one matching row. Two custom records with the
same `detail` are two matches. A captured assistant part repeated in three
authorized spans contributes once to rarity for that field and can return
three span hits. Splitting the phrase across two parts yields no hit.
A future Artifact consumer can supply passages and locations. Its owner
retains extraction, source eligibility and citation validation.

Oracle never compares scores between unrelated fields. For discovery it
takes one hit per nonempty source per round. With a limit of four and the
sources ordered logs, spans, custom records, the example returns one log,
two spans and one custom record. A SQL phrase count instead skips ranking
and reads no original bodies on fully covered rows.

## Storage and trace reads

![Scribe, bulk and Forge write Vortex columns and optional shared histories. Oracle combines live and stored rows for log, custom, Agent and future Artifact consumers.](architecture.svg)

[Open the full-size schematic](architecture.svg) · [Agent write and read paths](telemetry.md#what-gets-faster) · [Delivery order](roadmap.md)

Read down the left for writes and down the right for queries. The dashed
arrow carries live rows. The solid arrow in the middle carries selected
ranges from committed objects. The left bypass goes straight to ordinary
columns, text and key layouts for fields without a history binding.
The four consumers share matching and authorization. Each defines its
own result unit. Artifact integration remains future work.

**Target first place in both the cold-run and hot-run SearchBench rankings.**
All 92 queries must be correct on one billion rows. A correct result below
first place misses the target. Agent storage has its own success criteria.
It can serve existing gateway and trace reads before ranked discovery.

| What runs | What Vortex contributes | What Oracle still has to do |
|---|---|---|
| Log phrase count | Read matching row IDs and positions without decoding covered log bodies. | Combine visible matches across files and live rows. |
| Ranked log search | Read frequencies, lengths and block bounds separately from message bodies. | Compute global weights, preserve ties and gather winning rows. |
| Groups, recent records and trace joins | Read selected dimensions, ordered runs and full trace keys. | Merge groups, handle overlapping runs and find witnesses across workers. |
| Gateway call inspection | Share repeated request elements and retain every captured call. Skip both payloads for metadata reads. | Enforce deployment and payload access, then reconstruct selected requests. |
| Agent trace detail | Reuse exact elements and parts where beneficial. Preserve every captured sequence. | Select the authorized span and reconstruct its recorded input and output. |
| Agent content search | Analyze each distinct eligible text once per region and analyzer. Map hits back to occurrences. | Deduplicate text for rarity across the authorized field and return every matching span. |

**Agent storage is a separate performance objective.** In the example
above, calls A, AB, ABC and ABD contain nine one-part message occurrences.
In the prefix candidate, one admitted region stores four distinct parts
and four prefix nodes. AB is both a complete call and the parent of two
branches. Opening AB reconstructs neither C nor D. Searching B finds
three calls. Its text contributes once to that field's relevance statistics.
A waterfall needs no history at all. The writer still receives all nine
occurrences. No write or read speedup has been measured.

A log table with no history binding incurs no history work. Sharing Agent
histories cannot improve the SearchBench score directly. Both workloads
depend on selective range reads, cheap row selection and delayed payload
reads. Track cold-run object requests and bytes separately from hot-run decoding,
scoring, grouping and exchange costs. Use [the complete workload](qualification.md)
to locate the limiting queries. Never specialize the engine by query ID.

## Implementation owners

Keep search within the five existing Bifrost crates. The shared search
operation is the contract that callers reuse. Storage owns persistent
representations and analysis. Execution owns matching, scoring and physical
operators. Oracle binds and coordinates them. Scribe, bulk ingestion and
Forge share the writer. See the [crate and module map](crates.md) for
the agreed dependency boundaries and the evidence behind them.

## Why these choices

| Decision | Alternative considered and consequence |
|---|---|
| Fresh implementation in current owners | A bulk port brings detached formats, full posting sorts, early payload reads and assumptions about the retired crate structure. Reuse reviewed pure routines and independent examples only where they implement this contract. |
| One native positional engine and one exact evaluator | Bloom can prune but cannot prove order or rank. An external engine would need a second authorization, snapshot and deletion lifecycle. A general UTF-8 column is the first parity control. |
| One edition, three optional layouts | Define all three together so shared histories can serve trace reads before ranked discovery. Keep independently readable pages, complete field indexes and exact fallback. A high-cardinality field can lose acceleration under a small grant. Measure that loss explicitly. |
| File-local exact sharing | Compare flat references against prefix reuse on bytes and replay work. Keep ordinary encoding for poor reuse. Cross-file references complicate expiry and tenant isolation. Hourly grouping captured 99.38% of modeled repeated bytes. Only settled compressed bytes can establish savings. |
| Exact authorized statistics with late evidence | Per-file rarity changes winners after compaction. Comparing full decoded bytes costs exchange and cold reads but prevents collisions and repeated prompts from skewing scores. Filters skip this work entirely. |
| Typed opt-in on compatible custom tables | Restricting history and keys to managed spans would duplicate the implementation for other producers. Separate declared Variant storage paths from the optional fixed message grammar for search. Arbitrary JSON inference risks indexing restricted payloads. |
| Preserve service/time order and add exact keys | Trace clustering can penalize time scans. Local full-key probes avoid a global directory. Measure cold file discovery and range overfetch independently. |

## First release

- [SQL over captured parts](interfaces.md#sql-over-captured-parts) lets
  callers aggregate every eligible occurrence or count the calls containing
  it. Managed spans and custom tables use the same relational projection.
- [Discovery](engine.md#discovery-reduction) returns one hit per trace/span
  pair. The selected capture supplies every matched field and the excerpt.
  [Span detail](telemetry.md#reconstruct-only-requested-evidence) reopens
  that exact row under current authority.
- Create managed logs, spans and gateway calls with their [initial layout defaults](operations.md#durability-and-activation).
  There is no installed population to migrate. No upgrade command, startup
  rewrite, backfill campaign or parallel writer is needed.
- [Forge](operations.md#coverage-and-explicit-reindex) applies the current
  sharing policy on ordinary rewrites even when postings are disabled.
  Reuse the same explicit maintenance job for gaps after a policy change.
  Keep one writer and one job lifecycle.

## Scope and decision boundary

The new work expands compatible custom table policy to history and exact
keys. It preserves the original distinction between search, evidence
retrieval and verification. Future Artifact passages can supply text and
locators. Media extraction, OCR, passage selection and citation authority
stay with their consumer. Exclude embeddings, automatic conversation
grouping, inferred history, automatic capture, new Agent SQL dialects,
arbitrary user indexes, cross-file sharing and discovery cursors.

The design changes today's write edition, layout controls, Oracle
operators, peer payloads and public operations. Amend the narrow owners
before approving each affected specification. Existing owner contracts
apply until then. The [roadmap](roadmap.md) separates design agreement,
component acceptance, production activation and measured qualification.
The first disproofs are simple. A covered phrase count that decodes bodies,
a lost retry, a changed score after compaction or one exposed restricted
part each defeats the design even if a workload is fast.
