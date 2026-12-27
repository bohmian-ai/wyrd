# Search Bifrost records and open the original evidence

Status: finalized

Next-generation search is required for Wyrd. A caller can count a phrase
in logs, discover related records across logs, custom tables and captured
Agent messages, then open the exact span that supplied a hit. Index coverage
changes the cost of that request. It must never change visibility, matches,
rank or evidence.

[Roadmap and source commits](roadmap.md) · [Approved revision 4](https://github.com/bohmian-ai/wyrd/blob/9647f455888fd205c507d847d9006ff4ff384741/changes/active/bifrost-vortex-nextgen-search/spec.md) · [Original design](https://github.com/bohmian-ai/wyrd/tree/9647f455888fd205c507d847d9006ff4ff384741/changes/active/bifrost-vortex-nextgen-search/design)

Carry forward revision 4's behavior, including its negative cases and cost
limits. Its approval predates the Bifrost split and verification refactor.
Current [Bifrost](../../../architecture/bifrost-design.md),
[public contracts](../../../architecture/wyrd-design.md#client-model) and
[security](../../../architecture/wyrd-security-posture.md#current-authority-and-freshness)
govern the port. Resolve conflicts in those owners before approving affected
changes. Historical acceptance applies to the recorded source only.

## Follow one failure

On main at `4b4a2ad64`, the [log projection](../../../crates/vala/bifrost-storage/src/tables/logs/projection.rs#L403)
puts an OTLP string body `PAYMENT_FAILED` in `bifrost.logs.records.body_text`.
Non-string bodies stay Variant. Oracle already reads live, committed hot and
Iceberg-published rows. It lacks the shared positional predicate and ranked
multi-source operation. The branch can match supplied batches and reopen
isolated byte ranges. It cannot answer this request through the server.

The first public result is a correct SQL count using
`match_phrase(body_text, $1)` with `payment failed`. The same predicate
must work on a differently named bulk-loaded UTF-8 field. Literal search
does not match the underscore. Repeat while live, after publication, with
mixed coverage and after Forge rewrites. A covered count must read positions
and decode zero bodies. A forced scan must decode bodies and agree. Either
wrong answers or an unused index disproves success.

Later, a single discovery request also finds a captured message. Open its
trace and span IDs without rerunning search. Preserve the different readers
already using that evidence.

| Consumer | What must survive the storage change |
|---|---|
| Waterfall and detail | All trace metadata in order across hour boundaries without prompt decoding. Detail reconstructs the original selected record. |
| [Hosted verification](../../../crates/wyrd/wyrd-server-verification/src/hosted/traces.rs#L50) | Only the requested trace, ordered by start time then span ID. Row 10,001 signals overflow. Missing, late and failed reads retain their meanings. |
| [SDK timeline](../../../crates/shared/wyrd-client/src/bifrost/facade.rs#L1087) | Target and all spans of directly inbound-linking traces, sorted by start time, trace ID and span ID, first copy per pair. No transitive expansion. |

Conversation equality is independent of links. Verification keeps its
accepted caller, deadline, evidence and replay semantics. A hit grants no
access and cannot stand in for the original record or a Verifier decision.

## One engine, different populations

- **Binding and analysis** (REQ-001–003, 008, 022). Resolve stable field ID,
  type, analyzer revision and any nested Variant path and shape from the
  retained definition once. The trace owner maps OTel attributes. Renames
  preserve identity and a new mapping cannot reinterpret old evidence.
  Use the [Unicode 17 profile](https://github.com/bohmian-ai/wyrd/blob/9647f455888fd205c507d847d9006ff4ff384741/changes/active/bifrost-vortex-nextgen-search/design/tokenization.md)
  for indexing, queries and scans. Preserve positions and original ranges.
  Support exact tokens, all/any with minima, ordered phrase and proximity,
  prefix, wildcard, regex and explicit fuzzy distance. Validate before
  scanning. Preserve SQL nulls and ordinary string predicates.
- **Authority** (REQ-004, 006, 015). Oracle validates every requested source,
  field and applicable row scope before source I/O or dispatch. Pin one
  authorized view through final retrieval. Workers verify scope, caches bind
  it and delivery rechecks authority. Hidden content cannot influence rarity,
  group allocation or excerpts. Preserve nonblocking audit, existing peer
  exchanges and zero warm catalog statements with healthy listeners.
- **Ranking** (REQ-005–007, 017). Count each token-bearing ordinary row per
  field, including duplicates. For Agent content, count distinct decoded
  UTF-8 bytes per authorized field across workers, verifying hash collisions.
  Match within one part. Role, kind, time and service filters narrow winners
  without recomputing rarity. Combine exact statistics before BM25 scoring
  on demand. Filters skip statistics entirely. Reduce split spans before
  limiting, retain the best part and its coordinates, merge globally and
  fetch winners on the same view. Preserve revision 4's branch scoring,
  tie rules and literal ordering. Never compare scores across fields.
- **Discovery** (REQ-001, 007, 017). Keep parameterized SQL and add typed
  `Bifrost.search`, `POST /v1/bifrost/search`, `wyrd search` and MCP
  `bifrost.search` through wyrd-spec and wyrd-client across Rust, Python and
  TypeScript. Require explicit ordered sources. Default to any term and 20
  hits total. Support all, phrase and case-sensitive unscored literal.
  Interleave fields by rank, collapse repeated identities within a source,
  then take one hit per nonempty source each round. Preserve empty groups,
  all matched fields and the winning field's score, terms and original
  excerpt (512 Unicode scalars maximum). Require evidence of another hit
  before reporting more. A forbidden source, missing worker contribution,
  expired budget or oversized response fails the whole request.

## Immutable files and recovery

Keep one shared writer after final ordering for Scribe, bulk and Forge.
Keep Iceberg publication, hourly service/time order and the existing WAL
fsync and batch fence acknowledgment. No index wait on append. A separate
search store would need another publication and recovery protocol. A
scan-only implementation cannot satisfy covered reads.

| File-local structure | Mandatory behavior |
|---|---|
| Text postings | Store coverage, field and analyzer identity, term dictionary, compressed row IDs and independently readable frequencies, lengths and positions. Index string logs by default. Custom fields opt in via version-checked `text_index_columns`. |
| Shared Variant histories | Intern exact parts and ordered prefixes within one bounded tenant/file region. Preserve every occurrence, role, ordinal, endpoint, residual and original JSON byte or typed value. Index distinct eligible content once per analyzer per region. Expand through endpoint intervals. No ancestry inference or duplicate full residual. |
| Exact keys | Use separate trace, inbound link and conversation lookups with full key verification. Keep scalar and repeated extraction distinct. Keep model, Agent and tool names on equality paths. |

Default message search and indexing cover captured input and output.
System instructions, tool arguments, results and retrieved documents need
explicit selection and separate indexing opt-in. A nested tool result stays
restricted. Neither capture nor permission follows from indexing.

Under REQ-009, 012–013 and 018–019, reserve before growth and share one
finite grant across stages. Check deadlines and cancellation before payload
I/O and within 64 KiB of analysis, 8,192 postings, 1,024 expansion terms or
1,024 scored candidates. Release on every exit. Optional refusal preserves
canonical values without partial references or postings. Scan uncovered,
disabled or incompatible fields exactly. Corruption, failed I/O and missing
required data fail the read. Unindexed ordinary workloads incur no search
bytes, reservations or inner-loop work.

**Cutover.** [Current writers](../../../architecture/bifrost-design.md#variant-shredding)
use `WYRD_2026_12_0`. The [registry](../../../crates/vala/bifrost-storage/src/vortex/edition.rs)
also reads `WYRD_2026_11_0`. Recheck availability of proposed
`WYRD_2026_12_1` on the integrated base. Obtain approval for any replacement.
Reconcile the edition and lossless Variant recovery with Bifrost authority.
Freeze all three layouts together. Prove both readers reconstruct values
and deploy read support to every writer, worker and maintenance node before
switching the shared writer once for **all** new files, including ordinary
tables. Retain both older editions for reads. Reject unknown editions.
After first publication a rollback must retain new read support.

**Maintenance.** Show indexed, uncovered and incompatible files and bytes
separately from live rows. Policy changes affect future writes and ordinary
rewrites. No implicit backfill. Forge rebuilds from surviving rows. Preserve
REQ-010–011's authorized, versioned, idempotent reindex, status and cancel
operations, pinned selection, durable zero-work receipt, publication fences,
delete evidence and reconciliation of uncertain commits. Keep committed
progress on cancellation. The [initial schema](../../../crates/vala/vala-sql/migrations/20260910000010_forge_tasks.sql)
limits strategies and requires positive estimates. Establish deployment
history before changing it. If shipped, revise the specification first.
Never edit an applied migration or add a parallel queue.

Artifact passages may later reuse field operations. Extraction, OCR,
citations, vector retrieval, discovery cursors, persistent cross-file
sharing and a new verification workflow remain outside this initiative.
