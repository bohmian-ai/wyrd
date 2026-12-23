# Browser RUM SQL/read contracts

Status: Performance, Sessions, Errors, shared inputs and surface scope agreed.
Implementation, architecture/contract updates and runtime verification pending.
These files are the reconciled per-view source of truth for CLOSE-003 RUM work;
the containing folder's name does not change implementation ownership:

- [Performance](performance.md): useful vital/page/resource visuals, seven
  statements, section-local outcomes.
- [Sessions](sessions.md): paged session summaries and selected timeline.
- [Errors](errors.md): paged groups/occurrences, selected error and retained mapper.

## Ownership and surfaces

Rust server owns SQL, aggregation, authorization, cursor semantics and response
meaning. TypeScript UI uses existing authenticated SvelteKit BFF HTTP reads
(server/rum-explorer.ts), shared wire/UI types and the existing RUM explorer/
standalone HTTP owners. Keep wire definitions in wyrd-spec.

The maintainer rejected public SDK RUM read implementations and clarified that
TypeScript read support is needed for the UI. Do not add/extend public Rust,
Python or TypeScript SDK read wrappers merely to mirror these views. Inventory
and remove unused existing RUM exploration-read exposures/callers as part of
closeout; the UI already reads HTTP without a native SDK read path. Preserve
browser collection, relay ingestion, setup and source-map write capabilities.
This ruling concerns RUM exploration, not unrelated Card/Bifrost SDK capabilities.
Read evidence is HTTP/server and TypeScript UI journeys; producer SDK journeys
remain at their existing owners. No new MCP read surface is approved.

Existing collection, consent/customer policy, sampling controls, Service/release
attribution and retention decisions remain settled. No Session Replay, policy
engine or alternative ingestion path is introduced.

## Shared request contract

Remove the old generic optional limit from RUM explorer/event-read requests.
Do not accept and silently ignore it or retain a compatibility request alias.
Update normal typed request validation, wire schemas and TypeScript UI together.
The application-selector endpoint keeps its own existing pagination/limits.

| Read | Agreed fixed bound |
|---|---|
| Vital tiles | Three vitals |
| Vital trends | Existing analytics interval owner; <=200 points per vital |
| Slow pages/requests | Ten rows each |
| Sessions/error groups/error occurrences | Read 51/show 50, opaque cursor |
| Selected timeline | Read 51/show 50, separate event cursor |
| Selected error | One exact event |

Common inputs: application name and inclusive from/exclusive to. The server
resolves/authorizes application_id; SQL binds its stored string form. Controls
remain 1h/6h/24h/7d with 24h default. Persist resolved absolute from/to across
cursor, tab and drill-down navigation. App/range/filter changes or explicit
refresh clear obsolete cursors/drawers and resolve a new window.

The source is bifrost.rum.events, whose declared partition time is ingested_at.
These contracts preserve ingestion-time selection; client_time describes browser
event time and does not silently replace the pruning/time-window column. Exact
page/group selections and cursor parameters are defined in each page file. No
arbitrary SQL/WHERE/facet UI is implied.

Use the existing explorer to request only changed sections and share application/
catalog selection. Unrequested sections trigger no event reads. Existing root
permission/metadata failure gates requested data; section-local failures preserve
successful siblings. SQL/auth/audit/catalog counts are separately captured at
existing owners, not presumed absent from the page event-query counts.

## SvelteKit and verification

Use existing authenticated loads, URL state, cancellation, invalidation and
framework preload reuse. Real internal links inherit hover preloading. Rendering
lists does not preload every row, mapping, trace or timeline. A deliberate hover
has that destination's normal bounded budget. Reuse loaded parent data on drawer
close and independent section navigation; discard obsolete responses. No polling
by default or new cache/prefetch framework.

Use existing HTTP/UI journeys, StatementCapture at two sizes (e.g. 1/50 rows),
repository-managed Postgres and native Bifrost plan fixtures. Owner tests cover
shared aggregation/cursor/bucket/map machinery once; callers protect their own
scope/section requests and navigation. No SQL-text assertions, new harness or
benchmark. LIMIT bounds output, not grouped scan/memory work. Record actual
partition/index/Bloom/sort behavior and approximate accuracy during implementation.

Required authority amendments: Browser RUM read surfaces become HTTP/TypeScript
UI; Performance moves from the old one-to-three ceiling to seven statements;
exact-percentile/old coverage and sampling-list claims change to these agreed
outputs; list/timeline/request bounds become cursor/fixed-preview contracts.
These are agreed design inputs, not claims architecture/code already changed.
This contract itself changes no production code/migration; see runtime proof below.
Follow the [parent contract](../README.md).

## Runtime evidence

[Runtime SQL proof](../../closeout-001-runtime-sql-proof.md) records successful
actual RUM queries, 53 result/cursor checks, native plans and the retained PG
mapper plan test. Published-file skipping, integrated page/HTTP statement counts
and UI behavior remain implementation verification; do not claim this isolated
query proof completes them.
