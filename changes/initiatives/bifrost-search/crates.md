# Crate boundaries for Bifrost search

[Initiative](design.md) · [Caller diagram](multi-consumer-search.svg) · [Execution](engine.md) · [Vortex layouts](storage.md)

**Agreed for the first release.** Keep the five Bifrost crates.
Expose search through the existing Wyrd contracts and Oracle entry point.
Put the code that changes during search tuning in `bifrost-execution`.
Keep the durable representation and the analyzer shared by writers and
readers in `bifrost-storage`. Start supplied-buffer work on the pinned
[Vortex fork](vortex-fork.md). The search modules below do not exist yet.

## What depends on what

Arrows point from a Rust crate to a dependency. This is the subset relevant
to search, with third-party edges and some direct imports omitted.
The client reaches the server over the wire.

```mermaid
flowchart TD
  sdk["Rust, Python and TypeScript SDKs"] --> client["wyrd-client"]
  cli["wyrd-cli"] --> client
  tools["wyrd-mcp"] --> client
  client --> spec["wyrd-spec"]
  inbound["wyrd-server-mcp"] --> analytics["wyrd-server-analytics"]
  verify["wyrd-server-verification"] --> analytics
  verify --> bridge["wyrd-server-bifrost"]
  analytics --> spec
  analytics --> bridge
  analytics --> oracle["bifrost-oracle"]
  bridge --> oracle
  oracle --> execution["bifrost-execution"]
  oracle --> ingest["bifrost-ingest"]
  oracle --> forge["bifrost-forge"]
  oracle --> storage["bifrost-storage"]
  execution --> storage
  ingest --> storage
  forge --> storage
  execution --> adapter["vortex-datafusion"]
  storage --> vortex["Vortex layouts, files and segments"]
```

The [workspace](../../../Cargo.toml) at `024900da9` resolves the three
direct Vortex packages from `bohmian-ai/vortex` at
`ca4c389223eb0ae7ec461559721854708b900b9f`. The Wyrd branch named
`wyrd-vortex` is an ancestor of this baseline. It records the earlier
crate split. Use the [lockfile](../../../Cargo.lock) and the resolved fork
source for API decisions. Recheck on the merged OLAP base.

## One request through the owners

A Python application searches `tickets.detail` for `payment failed`.
An MCP agent can make the same request. Today the query service can
authorize and execute SQL. The proposed typed operation adds field
selection, matching and grouped evidence to that path.

1. [wyrd-spec](../../../crates/wyrd-spec/src/vala/api.rs) owns the request,
   result, field policy and stable errors. Keep expression trees, physical
   IDs, layout readers and scoring scratch private to Bifrost. Define the
   search payloads in a focused `vala` module and re-export the intended
   wire types through the existing API.
2. [wyrd-client](../../../crates/shared/wyrd-client/src/bifrost) owns
   `Bifrost.search`, transport and decoding for SDKs and CLI.
   [wyrd-mcp](../../../crates/wyrd/wyrd-mcp/src/lib.rs) remains a client
   transport. [wyrd-server-mcp](../../../crates/wyrd/wyrd-server-mcp/src/lib.rs)
   exposes `bifrost.search` via `wyrd.read`. Neither adapter owns matching
   or per-source fan-out.
3. [wyrd-server-analytics](../../../crates/wyrd/wyrd-server-analytics/src/query/service.rs)
   handles public admission, typed validation and bounded collection.
   Its [MCP descriptors](../../../crates/wyrd/wyrd-server-analytics/src/mcp_tools.rs)
   supply the operation schema to the inbound adapter. [wyrd-server-bifrost](../../../crates/wyrd/wyrd-server-bifrost/src/query.rs)
   shares dispatch, peer services and settlement. Preserve the existing
   coarse route check and Oracle's authoritative decision on resolved
   objects. A scoped server caller keeps its existing authority context.
4. [bifrost-oracle](../../../crates/vala/bifrost-oracle/src/lib.rs) binds
   the field and operands once, checks all sources and pins the view.
   It plans exact or indexed ranges, global statistics and final retrieval.
   It owns exchange, cancellation, budget and terminal failure.
5. [bifrost-execution](../../../crates/vala/bifrost-execution/src/lib.rs)
   uses the same predicate on scanned text and posting cursors. A covered
   phrase count needs two ID lists and positions. Discovery also needs the
   field's authorized statistics and original winning excerpts. Only
   selected results cross the public boundary.
6. Adding a caller ends at the transport or scoped server operation.
   Adding another compatible field ends at table policy. Adding a new
   content shape needs a reviewed extraction and reconstruction contract.
   Artifact extraction and citation decisions remain with the Artifact
   owner. Analytics and Bifrost never import the verification server to
   interpret a match.

## Module map

Paths below are relative to each crate's `src/`. Extend current owners
first. Keep implementation modules private. The named exports below
are the only cross-crate surface proposed for search. The history component
ships its two [storage operations](#cross-crate-contracts) together.
Introduce other exports as their callers need them.

| Crate and proposed location | Owns | Keep out |
|---|---|---|
| `bifrost-storage` · `catalog/layout` and `tables/{logs,traces,gateway}` | Resolve retained IDs, types, paths, shape, classification and defaults into field operations. Map OTel attributes and gateway request arrays here. | Per-row schema lookup, scoring, caller identity. |
| `bifrost-storage` · `text` | One versioned analyzer for writer, live rows, exact scans, bound operands and evidence. Return keys, positions and original ranges. | Vortex pages, Arrow, SQL syntax, regex compilation and scoring. |
| `bifrost-storage` · `history` | Message search owns the shared `messages_v1` adapter here. Classify leaves and emit typed uses independently of storage selection. | OTel key names, query filters and physical prefix encoding. |
| `bifrost-storage` · `vortex/text` | Dictionaries, postings, lengths, positions, occurrence mappings and checked page decoders. | Query patterns, BM25, heaps and worker state. |
| `bifrost-storage` · `vortex/key` and `vortex/variant/history` | Key pages and ID blocks in `key`. Generic Variant sequence sharing, opaque part classes, savings checks and selected replay in `history`. | Message grammar, provider logic, search occurrences, visibility and ranking. |
| `bifrost-execution` · `search` | Bound predicate representation, exact and positional evaluation, pattern expansion, phrase windows, BM25 arithmetic, safe score bounds, occurrence reduction and deterministic top K. | DataFusion, Vortex, Oracle and transport types in the algorithms. |
| `bifrost-execution` · `vortex_scan` and `fused` | Adapt DataFusion expressions and storage readers to worker selections, range requests, physical operators, partial aggregates, group, join and late gather. | New scan loop per consumer or retained query state in storage. |
| `bifrost-oracle` · `oracle/search` beside planner, session and codec | Lower SQL and typed requests to the same operators. Coordinate statistics, broadcast weights, combine split identities and allocate discovery groups. | A second scorer, index reader or task pool. |
| `bifrost-ingest` · `scribe`, `bifrost-oracle` · `bulk`, `bifrost-forge` · `forge` | Supply ordered rows to the same writer. Preserve the WAL fence. Forge owns rebuild, lease and publication. `vala-sql` owns durable reindex state. | Copies of the analyzer, sequence codec or index publisher. |

**Keep the interfaces small.** Storage exposes typed, read-only field
metadata, borrowed pages and decoding operations. Execution owns the
mutable cursor, candidate selection and reusable scratch for one worker.
Use batch operations over borrowed slices with concrete result types.
Keep sort, decode and scoring loops inside their owners. Avoid exporting
large generic or forced-inline implementations to downstream crates.
Use existing Vortex traits only at the layout boundary.

Oracle supplies the authorized population and execution inputs. The
arithmetic for partial counts, weights, scoring and merging has one
implementation in execution. Oracle schedules it locally or across peers.
An unranked filter requests no statistics. A cached plan never retains
authority, a live capture, a cancellation token or a previous query's
heap. Bind those through the existing [execution attempt](../../../crates/vala/bifrost-execution/src/attempt.rs)
and `TaskContext` after admission. Share the caller's bounded work
accounting with the analyzer without an execution dependency in storage.

## Cross-crate contracts

These names illustrate responsibility and visibility. Reuse equivalent
owner types where available. Keep fields private and construct validated
values at the boundary.

- **Storage to execution.** Export `TextAnalyzer`, `MessageExtractor`,
  read-only `Occurrence` views and checked text/key page accessors through
  explicit `bifrost_storage` root exports as search consumers arrive.
  The independent storage component exposes bounded history build
  and selected replay there as narrow Rust operations over opaque storage
  state. Keep `vortex/text`, `vortex/key`
  and `vortex/variant/history` private or `pub(crate)`. Keep constructors
  for raw references private. The extractor alone interprets `messages_v1`
  and classifies nested content for the writer, exact evaluator and
  winner replay. The trace owner supplies paths. Execution applies filters
  to returned occurrences without parsing messages again.
- **Execution to Oracle.** Export validated `BoundPredicate` and
  `FieldWeights` values with constructors and read accessors plus the
  function and operator factories needed by the planner. Keep query
  algorithms on borrowed terms, positions, lengths, counts and bounded
  scratch. DataFusion adapters implement the functions and operators in
  execution. Oracle registers them and coordinates exchanges. A cached
  expression never owns the current weights.
- **Oracle to server.** Expose the authorized operation and its result
  through the existing Oracle owner. Keep current
  [Vortex re-exports](../../../crates/vala/bifrost-oracle/src/lib.rs) for
  [benchmark](../../../crates/wyrd/wyrd-server-platform/src/platform/benchmark.rs)
  and [test](../../../crates/wyrd/wyrd-testing/src/server.rs) users.
  New storage exports stay outside that re-exported namespace. Do not
  expose raw postings, decoders or worker operators through Oracle.

### Distributed execution

Oracle owns the private wire encoding, protocol versions, peer negotiation
and authentication. Use standard DataFusion expression nodes for registered
functions and validated scalar arguments wherever they round-trip exactly.
Bind field identity, analyzer revision, predicate operands and required
operator semantics to the authenticated plan. Reconstruct through the same
execution constructors locally and remotely. Send weights as exact binary64
values keyed by field and term in the admitted statistics exchange, outside
cached plans. No exchange for unranked filters.

The [current extension decoder](../../../crates/vala/bifrost-oracle/src/oracle/codec.rs#L377)
accepts only remote-scan leaves. Never overload that tag. If a physical
operation cannot round-trip through existing nodes, introduce a distinct
versioned encoding in Oracle, with matching preflight, child validation,
encoding and decoding. Require compatible peer capabilities before
dispatch. Reject an unsupported peer before source access. Prove same-view
single-worker and distributed parity, including incompatible revisions and
missing statistics, at integration.

### Analyzer identity

For Unicode 17.0.0, declare exact workspace requirements on
`unicode-segmentation` 1.13.3 and `unicode-normalization` 0.1.25, the
versions already resolved in the lockfile. Use ICU4X `icu_casemap` and
`icu_properties` 2.2.0 with compiled data for full default folding and
classification. Pin those direct versions. Check the separately resolved
ICU data packages and property classifications as well as case mappings.
Keep analyzer dependencies in storage and query regex dependencies in
execution. Existing normalization users retain the same resolved version.
These are proposed manifest changes for implementation.

Check the Unicode version and representative keys, boundaries and original
ranges inline in storage. Include full folding, composed accents, dotted I
and an identifier split. Check folding against the Unicode 17 common and
full mappings. A dependency update that changes index keys requires a new
analyzer revision, retained interpretation of existing data and exact
fallback on incompatible postings. A lockfile refresh alone must never
change persisted search semantics.

## Rust workspace conventions

- **Expose operations through the owning crate.** Use private child
  modules and [crate-scoped visibility](../../../agent_docs/rust.md)
  for implementation details. Use named `pub use` exports for bounded
  sequence construction and selected replay. Other exports require a cross-crate caller.
  Follow the
  [Rust visibility rules](https://doc.rust-lang.org/reference/visibility-and-privacy.html)
  and import across tiers through the owning crate.
- **Keep feature sets stable.** Inherit dependency versions and lints
  from the [workspace](https://doc.rust-lang.org/cargo/reference/workspaces.html#the-dependencies-table).
  Keep the existing resolver. Enable [additive features](https://doc.rust-lang.org/cargo/reference/features.html#feature-unification)
  at the narrowest owner.
  Use table policy to select indexes at runtime. Keep all supported
  readers available in every deployment. Avoid a `search` Cargo feature,
  per-crate profiles or a second Arrow, DataFusion or Vortex build.
- **Preserve the shared test build.** Follow the repository's
  [Hakari configuration](../../../.config/hakari.toml). Keep
  `workspace-hack` dev-only and existing test seams out of production.
  On dependency changes use `mise run check:workspace-hack` and
  `mise run check:deps`. Regenerate through Hakari if needed.
- **Keep implementation files focused.** Add query behavior in child
  modules instead of extending the large planner and scan entry files.
  Keep those entry points responsible for wiring. The existing
  [Bifrost file check](../../../mise.toml#L1034) covers all five crates.
  Keep small owner tests inline. Add cross-crate integration cases to
  [Oracle's existing integration binary](../../../crates/vala/bifrost-oracle/Cargo.toml)
  once the real owners are connected. Reserve surface journeys for the
  corresponding public operations.

## Where the fork stops

The [fork design](vortex-fork.md) owns the Vortex dependency graph,
codec boundaries and the open and decode paths to verify on the OLAP base.
Wyrd owns the meaning and compatibility of stored evidence.

Keep `wyrd.text.v1`, `wyrd.key.v1` and `wyrd.variant.v2` in
[bifrost-storage](../../../crates/vala/bifrost-storage/src/vortex/edition.rs).
Change the fork for a demonstrated missing general mechanism,
such as a bounded segment operation that cannot be expressed with the
existing sink. Reproduce it with ordinary Vortex data without tenant,
telemetry or scoring concepts. If required, land that primitive first,
then update the workspace revisions, lockfile and [Oracle peer revision](../../../crates/vala/bifrost-oracle/src/oracle/codec.rs)
together. Review plan and [stage compatibility](../../../crates/vala/bifrost-oracle/src/oracle/peer.rs)
even if the fork stays fixed. A new on-disk edition and a new peer
operator have separate compatibility requirements.

## Integration risks found in the current code

- **A field can have several roles.** The fork rejects overlapping writer
  overrides. [TableLeafRouting](../../../crates/vala/bifrost-storage/src/vortex/mod.rs)
  already handles Bloom, sort/time rules and shared OnPair parsers.
  Resolve one composed strategy per physical path. Preserve its chosen
  data child and Bloom behavior, then wrap compatible key and text pages.
  Reject conflicts in layout validation before the fork can assert.
  Attach repeated-key extraction at the owning list to retain row offsets.
  Delegate the ordinary list to a strategy without nested overrides.
  Group history paths at the Variant root. Do not independently register
  overlapping parent and child writers. Validate policy before dispatch.
- **A new wrapper affects existing readers.** Teach the storage owner to
  traverse the canonical child and identify both Variant revisions. Use
  that view in [footer evidence](../../../crates/vala/bifrost-storage/src/vortex/evidence.rs)
  and [Forge shredding](../../../crates/vala/bifrost-forge/src/forge/managed/variant_combine.rs).
  Keep original field widths from the seal for binary IDs. A search index
  must preserve ordinary column statistics. Rebuild coverage from
  surviving rows and report any declined field explicitly.
- **Storage pages and query cursors have different lifetimes.** Follow
  the [Bloom writer](../../../crates/vala/bifrost-storage/src/vortex/bloom/writer.rs)
  for ordered emission after data. Reserve the entire optional field before
  emitting index bytes. Use the existing [worker cursor](../../../crates/vala/bifrost-execution/src/vortex_scan/worker_cursor.rs)
  on the surviving OLAP path. Prove that irrelevant pages stay unread.
  Preserve hard failure on corrupt selected search data even where a
  different optional hint currently permits fallback.

## Build isolation and the decision to split

Across the 74 workspace packages at the inspected revision, the following
counts come from `cargo metadata --locked --offline --no-deps`. Follow
non-optional normal workspace dependencies in reverse, count each package
once and exclude the edited crate. These are potential dependents, not a
prediction of recompilation. Features, selected targets and changed public
metadata affect what Cargo actually rebuilds.

| Edited crate | Other workspace packages downstream | Other Bifrost crates downstream |
|---|---:|---|
| `wyrd-spec` | 59 | All five |
| `bifrost-storage` | 19 | Execution, ingest, Forge and Oracle |
| `bifrost-execution` | 16 | Oracle |
| `bifrost-oracle` | 15 | None |
| `wyrd-server-analytics` | 5 | None |

Keep changes to query algorithms out of the wire crate. Put HTTP and MCP
projection changes in analytics. Keep ranking
and aggregation out of writer dependencies. Keep the shared analyzer
stable and versioned because its behavior is part of stored index identity.

The [recorded five-crate comparison](../../active/bifrost-vortex-nextgen-olap/results/build-timings/post-5crate/BUILD_DECISION.md)
reported these historical medians. These measure rebuilds, not search speed.

| Private edit | Debug seconds | Release rebuild seconds | Bifrost crates rebuilt in release |
|---|---:|---:|---|
| Storage engine | 6.80 | 24.23 | All five |
| Scan | 13.20 | 24.47 | Execution and Oracle |
| Fused operator | 14.17 | 20.14 | Execution and Oracle |

Every release class above also rebuilt `wyrd-server`. The smaller
rebuild set did not always make the release build faster. For this
initiative, treat the historical 12.33 s scan and 13.02 s fused debug
thresholds as investigation triggers on a comparable host. Both medians
missed them. The OLAP owner retains its own acceptance decision.
Put frequently changing algorithms in execution to isolate dependencies.
A module boundary helps review and visibility but cannot isolate a Cargo
build on its own.

| Alternative | Assessment |
|---|---|
| One `wyrd-search` crate for all callers | Couples wire changes to physical implementation and risks pulling server dependencies into clients. Reject. |
| One `bifrost-search` crate used by writer and query | If it imports storage it creates a cycle. If storage imports it, ranking edits can invalidate every writer. Reject that shared placement. |
| One new execution-only library of pure algorithms | Viable if the edit loop warrants it. Keep its inputs as borrowed terms, positions, lengths, integer counts and bounded scratch. Only execution imports it. Leave analyzer and codecs with storage. |
| Five existing crates with narrow named exports | Agreed. No new cross-tier edges, feature combinations or shared test harness. Retains separate write, read and orchestration owners. |

Reconsider extraction only if an actual edit bottleneck survives OLAP
retirement. With separate measurement authorization, capture the
post-retirement baseline before search integration. Compare identical
private predicate, scoring, decoder and server edits plus the focused
unit-test loop on the same warm build and features, both before and
after an isolated extraction. Record
median wall time, rebuilt crates and release link cost. Require repeatable
improvement on the affected loop without a wider rebuild or a release
regression. Measure clean builds separately. Retain the simpler structure
if results are inconclusive.

## Protect the dependency graph

The existing [dependency check](../../../scripts/checks/deps.sh) covers
server tiers, client isolation and test features. It does not enforce
the Bifrost layering. In `bifrost-search-text` extend that
owner's normal-edge checks to reject an execution dependency from ingest
or Forge, including transitive paths. Check the actual supported feature
graphs. Cargo already rejects cycles. This check protects two otherwise
legal imports that would couple writers to query tuning. Do not add a
parallel lint or restrict legitimate dev-only test dependencies.

## Delivery consequences

Start with supplied log and custom batches. Keep analyzer and page checks
in storage and predicate parity in execution. In parallel, test reversible
history and key construction in storage without Oracle or a server. Neither
path needs a new Cargo feature. Keep `test-support` out of shipped builds.

After the [functional handoff](roadmap.md#functional-handoff--open), use
the shared writer from [Scribe](../../../crates/vala/bifrost-ingest/src/scribe/parquet_writer.rs),
[bulk](../../../crates/vala/bifrost-oracle/src/bulk/sealer.rs) and
[Forge](../../../crates/vala/bifrost-forge/src/forge/managed/vortex/writer.rs).
Exercise a Bloom-enabled indexed field with ordinary reads, a repeated
link key and shared and canonical histories through rewrite. Reuse the
existing dependency check and focused integration journeys. Require reader
readiness and OLAP exit before enabling writes. Trace consumers can benefit before
ranking or discovery ships.
