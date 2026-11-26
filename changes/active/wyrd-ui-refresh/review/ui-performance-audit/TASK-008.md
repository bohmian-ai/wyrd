# TASK-008 UI performance audit

Audited checkout: c6185ce98fd8d77e5b87d892095487cc3d937009. Ownership boundary: additions and changes in `git diff ca7b3c2565^1 ca7b3c2565`. Source inspection only; no runtime, test, benchmark, EXPLAIN, or service commands were run. No source or tests were changed.

Result: **6 blocking findings, 0 minor findings** under implementation-plan.md hard rule 2. Counts below are source-derived, not measured timings. Ranking prioritizes unindexed/unbounded work and request amplification; relative wall-clock impact depends on tenant traffic and artifact history.

## Counting and coverage

Path prefixes used below:

- UI = `crates/wyrd/wyrd-server/wyrd-ui/`
- server = `crates/wyrd/wyrd-server/src/components/rum/`
- SQL = `crates/wyrd/wyrd-sql/`
- Bifrost = `crates/vala/vala-bifrost-redux/`

TASK-008 changes exactly three files under the requested UI route/library trees: `src/routes/t/[tenantKey]/rum/+page.server.ts`, its `+page.svelte`, and the Browser navigation link in `src/routes/t/[tenantKey]/observe/+layout.svelte:238`. It changes no `packages/ui/src/lib/**` functions, form actions, layout loaders, or `+server.ts` BFF endpoints. Its additional host helper, `src/lib/rum-host.ts`, was also inspected.

The RUM loader uses `admin.read`, not nodeExecutor: `UI/src/lib/server/admin.ts:12,19` → `BrowserSession.api` at `UI/src/lib/server/auth/browser-sessions.ts:171` → one HTTP GET to `/v1/rum/...` → handler in `server/routes.rs` → `Rum` in `server/service.rs` → `RumSql`/Postgres query owner. There is no batching hidden by the helper and no second UI proxy hop. All supplied `app` section reads start concurrently with the application listing; without `app`, the loader must first await the listing to choose a name (`+page.server.ts:33–44`).

Notation: H = BFF-to-Rust RUM HTTP requests; P = directly attributable Postgres SELECT statements; B = Bifrost SQL executions. P includes each `system_principal_id` SELECT invoked by the new RUM query wrapper, but excludes transaction begin/tenant setup/commit and shared authentication, Oracle admission/catalog/cut machinery. These exclusions are not zero: their counts depend on serving topology and catalog state. The task-owned domain statement counts are exact; they are not a claim about total database traffic of a cold HTTP request. Every B execution adds its own Oracle work.

For a populated registered event table, one tab request costs one application lookup plus one SYSTEM lookup per B statement: sessions/errors = P2+B1; performance = P4+B3. Timeline = P2+B1. Error detail = P2+B1, plus P1 when a parseable stack requires artifact matching. Listing applications = P1. A missing/unwritten table skips B and its SYSTEM lookup. No SQL or HTTP request occurs per session/error-list row.

On a fresh tenant page, unchanged shared infrastructure also performs the browser-session lookup in hooks and two tenant-layout HTTP reads (session metadata and `/principals/me`, concurrently). The root layout has no backend read. These are outside the RUM H column and TASK-008 findings. The tenant layout does not list RUM applications, and the sibling Observe layout is not an ancestor of `/rum`; there is no layout/page duplicate RUM read to charge here.

## Summary

Targets combine the findings below. Initial-page targets use one composed server read to share selected-application metadata and requested sections. Navigation targets reuse SvelteKit's still-mounted parent/list data, with detail reads scoped to the changed URL field; this requires no new cache. P targets retain required authorization and tenant isolation.

| Loader/interaction | Calls now | Target | SQL issues | Finding ids |
| --- | --- | --- | --- | --- |
| `/rum`, sessions, no `app` | H2 in sequence; P3+B1 | H1; P2+B1 | Unbounded application list; repeated selected-app metadata across list/read | UIPERF-008-4, UIPERF-008-5 |
| Named-app sessions or Errors, initial load | H2 concurrent; P3+B1 | H1; P2+B1 | Same application-table duplication and unbounded selector | UIPERF-008-4, UIPERF-008-5 |
| Named-app Performance, initial load | H2 concurrent; P5+B3 | H1; P2+B1 | Three same-table/range executions; unbounded rate groups; selector | UIPERF-008-3, UIPERF-008-4, UIPERF-008-5, UIPERF-008-6 |
| Initial session deep link over sessions/errors | H3; P5+B2 | H1; P3+B2 | Duplicate app lookups and selector; list and timeline themselves are bounded | UIPERF-008-4, UIPERF-008-5 |
| Initial error deep link over sessions/errors, with stack | H3; P6+B2; up to F serial object GETs | H1; P4+B2; at most K distinct object GETs | Artifact history scan/sort; duplicate app lookups; frame-based GET loop | UIPERF-008-1, UIPERF-008-2, UIPERF-008-4, UIPERF-008-5 |
| Initial Performance with timeline/error | H3; P7+B4 (timeline), P8+B4 (error with stack) | H1; P3+B2 (timeline), P4+B2 (error) | Performance executions plus detail issues | UIPERF-008-1, UIPERF-008-2, UIPERF-008-3, UIPERF-008-4, UIPERF-008-5, UIPERF-008-6 |
| Open/change session drawer over sessions/errors | H3; P5+B2 | H1; P2+B1 for changed detail | Application list and underlying tab reread | UIPERF-008-4 |
| Open/change error drawer over sessions/errors | H3; P6+B2 with stack | H1; P3+B1 for changed detail, plus distinct objects | Underlying tab reread; artifact query and GET loop | UIPERF-008-1, UIPERF-008-2, UIPERF-008-4 |
| Open/change either drawer over Performance | H3; P7/B4 or P8/B4 | H1; P2/B1 or P3/B1 for changed detail | All three Performance executions repeat | UIPERF-008-1, UIPERF-008-2, UIPERF-008-3, UIPERF-008-4 |
| Close drawer | H2; P3+B1, or P5+B3 over Performance | H0; P0+B0 | Full base tab reread to remove a URL field | UIPERF-008-4 |
| Switch tab/application/range | H2; P3+B1 or P5+B3 | H1; P2+B1 | Identical selector reread; Performance issues where applicable | UIPERF-008-3, UIPERF-008-4, UIPERF-008-5, UIPERF-008-6 |
| Empty tenant, no named app | H1; P1+B0 | H1; P1+B0 | No additional read; application listing still needs a bound | UIPERF-008-5 |
| Missing named app | H2; P2+B0; H3/P3 if a detail is supplied | H1; P1+B0 | Section requests start before listing proves app missing | UIPERF-008-4 |
| Browser nav link / rum-host helpers | H0; P0+B0 before navigation | Same | None | — |

F = number of parseable stack frames referencing live-index artifacts. K = number of distinct such artifact IDs. An object absent from storage is still live in the SQL index and counts toward K. Tombstoned artifacts cause no object GET. A stackless error subtracts the artifact P1 and all object GETs. A URL containing both `session` and `error` reads only the error detail, as the loader explicitly suppresses the timeline.

## Ranked findings

### UIPERF-008-1 — blocking — Error mapping scans and returns artifact history without matching indexes or a row bound

Loader: `UI/src/routes/t/[tenantKey]/rum/+page.server.ts:44`. Handler: `server/routes.rs:455`. Owners: `server/service.rs:1106–1122`, `SQL/src/queries/rum.rs:293–314`.

Current: each error detail with a parseable stack adds one artifact SELECT, after its application and event reads. That statement matches application plus release/path `ANY(...)` or debug-id `ANY(...)`, includes live and deleted rows, orders all matches by upload time, and uses `fetch_all` without LIMIT. Rust then discards all but the first row per identity. The query count is fixed but scanned/returned rows grow with deployment and replacement history.

Index proof: `SQL/migrations/20261125008000_rum.sql:82` provides only a tenant/artifact-id primary key for historical rows. The path and debug-id indexes at lines 89–94 both require `deleted_at IS NULL`; the read intentionally has no such predicate. They cannot cover its live-plus-tombstone lookup. At best the primary-key tenant prefix narrows a scan to all artifacts of that tenant, followed by filtering/sorting. This is not an index-defeating concatenation: the mismatch is the partial-index predicate. All tables have FORCE RLS and the tenant policy at lines 96–100, so a missing explicit tenant predicate is not a defect.

Consequence: opening a single error becomes slower as unrelated releases, deleted maps, and superseded uploads accumulate. Every UI reader pays the history scan even if the error uses one file.

Conventional fix: batch identities once, using `unnest`/indexed equality or `= ANY(...)`. Add non-live-only indexes for `(data_tenant_id, application_id, release, minified_path, uploaded_at DESC, artifact_id DESC)` and `(data_tenant_id, application_id, debug_id, uploaded_at DESC, artifact_id DESC)`, optionally partial only on the identity being non-null. Select the newest row per requested identity inside SQL, using indexed lateral `ORDER BY ... LIMIT 1` branches or equivalent; retain tombstones and debug-id-to-path fallback. Project only identity, artifact ID and deletion state needed by this resolver; it derives the object path and does not use stored size/hash/timestamps after choosing a winner. Do not simply add `deleted_at IS NULL`, which changes unavailable-map behavior.

Target: one indexed batch SELECT, at most one current row per distinct requested path/debug identity; no history-sized intermediate response. H and B are unchanged by this fix alone.

Count test: one detail request with many frames and many superseded/tombstoned uploads must execute exactly one artifact SELECT and return no more than the requested identity count. Verify a deleted latest row remains unavailable. A focused real-Postgres plan check should demonstrate indexed key probes rather than a tenant-wide history scan.

### UIPERF-008-2 — blocking — Resolver issues serial object requests from the frame loop and repeats misses

Loader/handler: `UI/src/routes/t/[tenantKey]/rum/+page.server.ts:44`; `server/routes.rs:455`. Owner: `server/service.rs:1133–1167`; decoder boundary: `server/source_map.rs:29`.

Current: the error-detail request performs the one artifact SELECT above, then iterates frame-derived keys and awaits `get_object_bounded` inside that loop. Successful objects enter `objects`, preventing another GET for that ID. `ObjectNotFound` does not enter any visited set, so every frame using an expired map retries the identical object. A 50-frame stack from one expired bundle produces 50 serial storage requests, despite one SQL match. Different existing maps also load serially. Up to F GETs occur; success-only dedup reduces the all-success case to K.

Consequence: an ordinary bucket-expired map produces per-frame network latency. A many-bundle stack accumulates serial latency and up to K × 32 MiB of raw map buffers before acquiring the two-per-process decode semaphore. The semaphore bounds decoding jobs, not downloaded bytes or waiting requests. This path runs even for an event reader whose response suppresses original frames, because mapping status is still computed.

Conventional fix: derive a distinct artifact work list before I/O and mark every attempted ID, including not-found results. Fetch distinct required objects with bounded concurrency, then resolve only the frames using each map and release its bytes rather than retaining every raw map until the final decode. Apply the existing work admission before accumulating map buffers. Preserve mapping status for event-only readers. Separate objects require separate storage GETs in the existing storage contract; there is no demonstrated bulk-object-read API, so claiming one GET for arbitrary K would be false. The avoidable defect is frame-driven requests, repeated misses and serial independent reads.

Target: at most K GETs, once per distinct artifact, independent of F, with bounded concurrent work and retained bytes. For the 50-frame expired-single-map case, 50 → 1 GET. UI H, P and B counts are unchanged by this fix alone.

Count test: one detail read with 50 frames pointing at the same absent object must count exactly one attempted storage GET; repeat with one present object and assert one GET. A multi-map case should prove the chosen concurrency ceiling and that live/tombstoned/expired mappings retain their existing observable states. No request per returned frame is allowed.

### UIPERF-008-3 — blocking — Performance executes three queries for the same application/time range

Loader: `UI/src/routes/t/[tenantKey]/rum/+page.server.ts:42`. Handler: `server/routes.rs:486`. Owners: `server/service.rs:1229–1236`, `server/sql.rs:97–124`, query wrapper at `server/service.rs:822–831`.

Current populated page: H2, P5, B3. The Performance request itself is H1, P4, B3: one application lookup and three repeated SYSTEM SELECTs, plus three separate Oracle executions. `tokio::try_join!` correctly makes these independent queries concurrent, but concurrency does not remove their repeated planning, authorization, admission and table-range work. Opening an error over Performance increases this to H3, P8, B4 with a stack.

The three SQL statements read final vital samples, view coverage by sampling rate, and resource percentiles from the same `bifrost.rum.events` application/range. Each has the same hourly pruning predicate. `kind` is not a partition, sort, or Bloom key in `Bifrost/src/tables/rum/events.rs:68–76`; the layout does not demonstrate disjoint physical scans for these requests. Column projection differs, so this report does not claim an exact 3× byte-read multiplier.

Conventional fix: one SQL execution with server-side grouped/conditional aggregates and tagged result sections, preserving the latest-sample window before exact p75 aggregation. Combine view counts and support totals into SQL rather than reducing a potentially large sampling-rate breakdown in Rust. Use a shared scoped relation, and inspect the resulting physical plan: a CTE name or UNION alone does not prove scan reuse. No cache or materialized view is needed. Resolve SYSTEM/table authority once for this execution.

Target: Performance H1, P2, B1; whole initial page H2, P3, B1 before the independent loader-composition fix. With UIPERF-008-4, initial page H1, P2, B1. Exact percentile/count semantics must remain unchanged.

Count test: change the actual Oracle execution assertion at `UI/src/lib/ui-rum.integration.test.ts:443` from three to one, and assert one SYSTEM lookup. Test several samples per vital, unknown/unsupported coverage, several rates and resources, and empty results. Pin one B execution with an open-detail increment of one. The SQL-string test at `server/sql.rs:142` currently encodes three and is not proof of an optimized runtime plan.

### UIPERF-008-4 — blocking — Drawer and filter navigation reload unrelated sections and repeat application metadata

Loader: `UI/src/routes/t/[tenantKey]/rum/+page.server.ts:29–47`. Interaction sites: `+page.svelte:21–23,114,143,201,232,246`. Handlers: `server/routes.rs:355,388,455,486`; application-read owner `server/service.rs:173–194,761–771`, `SQL/src/queries/rum.rs:129`.

Current: every `goto`/link changing a drawer field reruns the same loader because it reads the complete search parameters. It always launches the application listing, the active tab, and any selected detail. Opening a session costs H3/P5/B2; opening a stacked error costs H3/P6/B2, or H3/P8/B4 over Performance. Closing costs H2/P3/B1, or H2/P5/B3 over Performance, although only the open drawer has changed. Tab/range/application changes also reread the identical application selector. On a deep link, the application list plus the tab plus detail independently read metadata of the same selected application (three application-table SELECTs in total).

These tab reads use a freshly computed trailing window, so they are not literally identical timestamp predicates across navigations. The application-list read is identical. Advancing the clock when dismissing a drawer does not justify reexecuting its underlying analytics; a user requesting a new range or refresh is the boundary for that work.

Consequence: navigating through a sequence of errors repeatedly scans and aggregates the entire active tab's range. The number of calls is independent of displayed row count per single load, but grows by redundant base-list work on every selected row. Existing journey assertions explicitly pin the waste: `UI/src/lib/ui-rum.integration.test.ts:390–391,410–411,426–427,449–455`.

Conventional fix: split the base application/range/tab load and detail load at the SvelteKit route/layout boundary with precise URL dependencies, reusing already-loaded parent data. Keep drawer state shareable in the URL. Closing a drawer should need no data request. For an initial deep link, compose the required sections into one server read and share one authorized application lookup and request-scoped authority rather than fetching the same configuration independently. A bounded bootstrap listing can also choose the default application server-side, eliminating the list-then-tab HTTP dependency without speculative requests. Return section-level errors as today.

Target: initial populated page/deep link H1, one application SELECT, one SYSTEM lookup per remaining B execution, and one artifact SELECT if needed. An in-page drawer change H1 and B1 (plus P2, or P3 for a stacked error); closing H0/P0/B0. Tab/range/application change H1, without selector reread. Initial sessions/errors stay B1; initial deep links stay B2 because they need both sections. UIPERF-008-3 separately reduces Performance to B1. No cross-request cache is proposed.

Count test: retain real HTTP interception and Oracle counters; assert opening a detail requests only that detail, closing issues zero backend calls, and changing a range does not list applications again. Assert deep-link bootstrapping shares one selected-app read. Include `app=gone` with and without a detail: one metadata read, no doomed tab/detail calls. Keep authorization refusal tests and verify a newly requested resource is authorized.

### UIPERF-008-5 — blocking — Application selector fetches and renders every tenant application on every load

Loader: `UI/src/routes/t/[tenantKey]/rum/+page.server.ts:33,46`. UI: `+page.svelte:59,67–69`. Handler: `server/routes.rs:112` list_applications. Owners: `server/service.rs:289–311`, `SQL/src/queries/rum.rs:148–156`.

Current: one HTTP request and one `ORDER BY name` SELECT with no LIMIT/cursor and `fetch_all`. The server allocates all tenant rows and checks Service-family permission per row in memory; the UI serializes the full list, searches it for the selected name, and renders all names as options. This is not a per-row SQL authorization fan-out: permission checks are in memory. It is unbounded database/result/DOM work and includes denied applications in the database-to-server transfer. No application-count bound exists in the task's table or request contract.

Index proof: `SQL/migrations/20261125008000_rum.sql:19,25–27` supplies `(data_tenant_id,name)` ordering and RLS tenant restriction. The query can be index-backed, but an index does not bound the number of rows retrieved. No additional sort index is required for ordinary tenant/name keyset paging.

Consequence: all RUM loads and interactions scale with total tenant applications even when the reader investigates one application. A narrowly scoped reader can pay for every tenant application before receiving a short visible list.

Conventional fix: a bounded, searchable, keyset-paginated application selector on the existing tenant/name key. Apply representable Service permission predicates before LIMIT; if permission evaluation requires a server-side scan, bound that scan and continuation without falsely treating a denied page as end-of-list. Read the explicitly selected application by its existing indexed name key, independently of which selector page contains it. Select the first authorized application server-side for an unnamed URL. Return only selector fields and selected setup metadata that the page needs. Do not fetch all selector pages automatically.

Target: one bounded application listing statement per requested selector page, not per tab/drawer interaction. Initial bootstrap can share it with the selected application read as described in UIPERF-008-4; explicit selector searches/pages each cost H1/P1 and no B. At most the declared page size reaches the UI.

Count test: seed more than one page of applications with readable and denied Service families. Assert a bounded selector response, one listing statement per requested page/search, correct continuation and direct access to a selected app outside that page. Switching tabs or drawers must count zero application-list requests. No automatic pagination loop.

### UIPERF-008-6 — blocking — Performance's sampling-rate GROUP BY has unbounded output despite the advertised row limit

Loader/handler: `UI/src/routes/t/[tenantKey]/rum/+page.server.ts:42`, `server/routes.rs:486`. Owners: `server/sql.rs:109–114`; `server/service.rs:1239–1251`; rendering `UI/src/routes/t/[tenantKey]/rum/+page.svelte:95–96`.

Current: one of the three Performance executions groups every view by `sample_rate` and has no LIMIT. Sampling rate is an arbitrary validated floating-point value in (0,1], not a finite enum (`crates/wyrd-spec/src/rum.rs:626`). Consequently each view/batch can introduce another group. `RumRange.limit` advertises a 1–500 row bound (`crates/wyrd-spec/src/rum.rs:955–972`), but it is not used by this statement. Rust sums coverage over every returned group, sorts all rates, and the UI joins the entire rate array into text. A GROUP BY is not itself an output bound; the current SQL test explicitly accepts GROUP BY in place of LIMIT at `server/sql.rs:187–189`.

Consequence: even a request with `limit=1` can return a range-sized sampling-rate breakdown, consuming server memory, serialization bytes and browser rendering work. The UI's seven-day maximum bounds time, not event or distinct-rate count. Hour/application pruning does not limit group cardinality.

Conventional fix: compute exact total/support counts in one SQL aggregate independent of rate enumeration. Make the displayed rate breakdown explicitly bounded with a continuation or an overflow/distinct-count field; do not silently LIMIT the rows currently used for coverage totals, and do not silently omit rates from a contract promising the distinct list. This needs an explicit typed response adjustment so the UI can show that more rates exist. Fold the bounded summary into the single execution in UIPERF-008-3.

Target: no additional HTTP request for the first bounded summary; one Performance B execution after consolidation, fixed-size coverage totals and a bounded number of returned rate values. Only an explicit request for more rate detail may fetch another page. This fix alone can leave the existing execution count unchanged while bounding returned rows.

Count test: ingest more distinct rates than the response bound; assert exact full-range view/support totals and a bounded rate list with truthful continuation/overflow metadata. Count one initial Performance execution after consolidation and no implicit follow-up pages. Replace the GROUP-BY-means-bounded assertion with an observable result-cardinality check.

## Statement-by-statement assessment

| Statement owner | Predicates / pruning and index evidence | Bound, columns and aggregation | Verdict |
| --- | --- | --- | --- |
| `SQL/src/queries/rum.rs:129` application lookup | Tenant via TenantConn/RLS; `name=$1`; `(tenant,name)` PK, migration `20261125008000_rum.sql:19,25–27` | One unique row; projects six application metadata columns, including timestamps not displayed in this page | Indexed; repeated across sections under finding 4 |
| `SQL/src/queries/rum.rs:148` application listing | Same RLS; ordered tenant/name PK | No LIMIT; all six columns; Service visibility filter is in Rust | Finding 5 |
| `server/sql.rs:50` sessions | Application equality plus half-open `ingested_at` range; hourly partition and application Bloom, `Bifrost/src/tables/rum/events.rs:68–76` | Default LIMIT 100/max 500; SQL GROUP BY, exact counts/min/max; only summary columns | Optimal standalone query shape |
| `server/sql.rs:63` timeline | Same scope plus `session_id`; session Bloom in same definition | LIMIT 10000; event Variant plus release/environment/rate/ingestion time; order by sequence/client time is not the table sort order | Bounded, selected-session query; full event payload supports timeline and typed detail links; no extra query per event |
| `server/sql.rs:73` error groups | Same scope plus `kind='error'`; application Bloom/time pruning; no kind Bloom or sort key | Default LIMIT 100/max 500 after SQL GROUP BY; exact count and count-distinct; only grouping/summary columns | Optimal standalone query shape; group/aggregate necessarily processes qualifying range before LIMIT |
| `server/sql.rs:85` error event | Same scope plus kind and event_id; event Bloom | LIMIT 1, required typed event/context fields | Optimal standalone event lookup |
| `server/sql.rs:101` vitals | Same scope and kind=vital; application Bloom/time pruning | Latest per view/name via row_number; exact percentile_cont; output bounded by the three validated vital names; no LIMIT needed for this finite domain | Correct exact aggregate; redundant independent execution under finding 3 |
| `server/sql.rs:109` view coverage/rates | Same scope and kind=view; application Bloom/time pruning; LIKE support checks are aggregate conditions, not pruning predicates | Arbitrarily many sample-rate groups; no LIMIT; Rust reduces totals and sorts rates | Findings 3 and 6; no expression index would fix cardinality |
| `server/sql.rs:117` resources | Same scope and kind=resource; application Bloom/time pruning | Exact percentile/count/failures; grouping by normalized name/method; LIMIT 100 default/max 500 | Correct bounded aggregate; redundant execution under finding 3 |
| `SQL/src/queries/rum.rs:293` artifact matching | RLS tenant plus app/release/path ANY or debug ANY; live-only identity indexes cannot serve all-history lookup, migration lines 89–94 | No LIMIT; all historical matches plus unused size/hash/path/timestamp fields returned before Rust winner selection | Finding 1 |
| Unchanged `SQL/src/queries/auth/service_accounts.rs:318` SYSTEM lookup reached once per new `Rum::query` | RLS tenant, principal_kind=system, status=active; unique tenant partial index `SQL/migrations/20260601000028_system_principal.sql:40–42` | Unique SYSTEM row; selects id only; no LIMIT necessary | Indexed; three repeated reads in Performance caused by TASK-008 wrapper, finding 3 |

All RUM Bifrost statements operate on the tenant-bound table through ScheduledQueryCaller/SystemReadAuthority, not a public cross-tenant table scan (`server/service.rs:761–855`). No literal tenant condition inside the authored SQL is needed to substitute for that boundary. Application identity restricts the Service-owned population; the UI has no additional Service/Card/environment filter to push down. The physical layout adds shared attribution Blooms and sorts environment, Service name, Service version, then ingestion time (`Bifrost/src/tables/mod.rs:257–280`). Application/session/event keys are Blooms, not B-tree indexes or sort prefixes. Hour pruning and Bloom declarations are source evidence; no runtime pruning percentage or query plan was measured. ORDER BY sequence and aggregate ORDER BY require work within the pruned range; the report does not mislabel LIMIT as a cap on scanned input.

The optional trace link is navigation to unchanged Observe code; it makes no eager trace lookup from a RUM row. Other TASK-008 handlers (application/source mutation, ingest, source listing) are not called by any changed UI loader/form and are outside this UI-path audit. The UI adds no artifact administration forms, pagination loops, client-side event sorting, or client-side raw-event aggregation. Client sample-rate dedup in the sessions view operates only over its bounded returned session page; it does not drive requests.

## Already-optimal paths and pieces

- Empty tenant without `app`: exactly one application-list read and zero event reads; no speculative section request (the list's global cardinality defect remains finding 5).
- Sessions standalone read: one grouped Bifrost statement, application/time pruning, exact summary counts, bounded result, zero per-session HTTP/SQL fan-out.
- Error groups standalone read: one exact grouped statement and no eager mapping or detail request per returned group.
- Timeline standalone read: one session-key/Bloom-pruned bounded statement, with no request per timeline event.
- Error event selection before mapping: one event-key/Bloom-pruned LIMIT 1 statement; artifact resolution defects are listed separately.
- Named-app loader scheduling: list, active tab and selected detail run concurrently; no Promise.all remediation is needed at this layer.
- Browser navigation addition in Observe: static link only; no added loader or background read.
- `rum-host.ts` readRum/rumHref/rumWindow and formatting/link helpers: local bounded state/format operations, zero backend calls.
- Correlated trace links: fetched only after navigation; no per-resource trace prefetch is introduced by TASK-008.
- Shared `packages/ui/src/lib/**`, form loaders and BFF `+server.ts` routes: no TASK-008 additions or changes to audit.

Existing journey tests provide real HTTP/Oracle count probes, but currently preserve redundant navigation and three Performance executions. They do not establish artifact SQL plan quality, bound application/rate result cardinality, or count failed storage GETs. Proposed tests above were not run or implemented in this audit.

Final count: **6 blocking, 0 minor**.

Report: `changes/active/wyrd-ui-refresh/review/ui-performance-audit/TASK-008.md`
