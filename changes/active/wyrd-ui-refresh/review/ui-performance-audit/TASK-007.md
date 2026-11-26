# TASK-007 UI performance audit

Verdict: BLOCKED — 3 blocking findings, 0 minor findings.

Source inspection at c6185ce98fd8d77e5b87d892095487cc3d937009. Ownership was determined from the three supplied commit diffs: 6dbe0c0e26, 7a875f1fb6 and 600822bad7, each against its first parent. No implementation, tests, builds, benchmarks or services were run. Counts below are source-derived, not measured latency or EXPLAIN results.

## Summary

Paths use these abbreviations throughout:

- `UI` = `crates/wyrd/wyrd-server/wyrd-ui`
- `SERVER` = `crates/wyrd/wyrd-server/src`
- `BIFROST` = `crates/vala/vala-bifrost-redux/src`
- `VSQL` = `crates/vala/vala-sql`
- `SQL` = `crates/wyrd/wyrd-sql`
- `PAGE` = `UI/src/routes/t/[tenantKey]/query/+page.server.ts`

Calls mean BFF-to-backend HTTP requests; an executor batch is concurrent HTTP, not one batched server request. Browser-to-BFF requests are additional: one document/data request for load, one POST for each form interaction. SQL counts mean application data/control statements; BEGIN, tenant binding, COMMIT, authentication middleware, pool health checks and optional distributed peer transport are excluded. Cold Oracle catalog/cut reads are identified separately.

`D` is 1 when the SQL's first FROM names a recognized Bifrost table, otherwise 0. `P` is 1 when the URL names a valid request ID, otherwise 0. Default load has D=1 and P=0. Metadata costs are one listing SELECT plus three SELECTs for each describe. `H` is one SYSTEM-principal SELECT plus one Bifrost history statement, with cold catalog/cut reads additional.

| Loader / interaction | Calls now | Target | SQL issues | Finding ids |
|---|---:|---:|---|---|
| Query load, including default example | 1+D (default 2), concurrent | Same count; bounded table-list page | 1+3D SELECTs; listing has no LIMIT and overprojects | UIPERF-007-2 |
| Query load with request history | 1+D+P (usually 3), concurrent | Same count; bounded table-list page | Metadata plus H; history SQL itself is pruned and LIMIT 1 | UIPERF-007-2 |
| Reopen saved query / inline chart | 2+D+P (usually 3) | Same count; bounded metadata | Metadata plus 2 asset SELECTs plus optional H | UIPERF-007-2 |
| Reopen chart with saved-query reference | 3+D+P (usually 4) | 2+D+P (usually 3) | 4 serial asset SELECTs; target 1 resolved-definition SELECT | UIPERF-007-3, UIPERF-007-2 |
| Refused asset reopen | 2+D+P, unless malformed input refuses before dispatch | Same count; bounded metadata | Missing asset uses 1 asset SELECT; forbidden existing asset also stops before revision read | UIPERF-007-2 |
| Run, unscoped | 1 | 1 | 1 authored Bifrost statement; selected row limit never reaches its plan | UIPERF-007-1 |
| Run, Service-scoped | 1 | 1 | Existing analytics executor: population resolution plus 1 Bifrost statement; fixed 5,000-row collector ceiling | Inherited TASK-003 branch; see boundary note |
| Save new query / inline chart | 1 | 1 | 4 asset statements; no Bifrost execution for unassociated definitions | — |
| Save revision | 1 | 1 | 6 asset statements on successful ordinary save; stale conflict stops after 3 | — |
| Describe newly expanded table | 1; no request on re-expand | 1; no request on re-expand | 3 SELECTs plus one metadata-object read; exact keys | — |
| Results / Chart / Details / Profile tabs; chart settings; range, bind and limit edits | 0 | 0 | No query | — |
| Example selection | 0 for already-described table, otherwise 1 describe | Same | All bundled examples use spans, described on default load | — |
| Cancel active Run | 0 new backend calls; abort existing stream | Same | No cancel polling or rerun | — |
| CSV, local grid sort, profile selection/pan/zoom, schema text filter | 0 | 0 | In-memory presentation; schema filter operates on the unbounded listing | UIPERF-007-2 for schema input |

## Ranked findings

### UIPERF-007-1 — blocking — Run's Limit does not limit server result production

**Loader / shared owner:** `PAGE:94`; `UI/src/lib/query-host.ts:64`, `:305`, `:360`; `UI/packages/ui/src/lib/node.ts:64` and `:71`.

**Server path:** `SERVER/query/routes.rs:458` → `SERVER/query/service.rs:212` → `BIFROST/oracle/mod.rs:1886` and `:2051`. The transport conversion at `sdks/wyrd-sdk-ts/native/src/lib.rs:1077` constructs a request containing SQL, parameters, deadline and profile only. The row ceiling is applied later by its collector at `:1499`, not by Oracle.

**Current cost:** one HTTP request and one Bifrost statement per Run, but no server row bound from the selected 100/1,000/10,000 Limit. All three supplied example statements lack LIMIT. The SDK detects an oversized result after consuming batches and returns a failure rather than a bounded successful preview. This is not infinite buffering: the collector has row/byte bounds and drops the stream on failure. It nevertheless cannot prevent work performed before those batches arrive.

**Consequence at scale:** the over-time example can produce buckets × Services beyond the selected limit. Aggregation and ordering can finish substantial work before the collector rejects the result. An authored ordered raw-row query can sort and stream far more candidates than the user intended. The user waits for work that ends as a result-too-large error. A deadline bounds duration, not result cardinality or scan size.

**Predicate evidence:** examples project only needed scalar fields and use `start_time_unix_nano >= CAST($1 AS TIMESTAMP)` and `< CAST($2 AS TIMESTAMP)`. The casts are on constants, not the table column. `BIFROST/tables/traces/spans.rs:165` declares hourly partitioning on that column; `BIFROST/tables/mod.rs:257` declares sorting by environment, Service name/version, then descending time. Thus time partition pruning is available; a tenant-wide example has no leading environment/Service predicate. No Service/model/operation Bloom can be assumed: token usage's `gen_ai_operation_name IS NOT NULL` is a residual condition, not an equality Bloom probe. `count(*)`, filtered error count and token sums are exact aggregates; percentile is approximate. They must process qualifying input even with an output LIMIT. Oracle tenant-qualified physical bindings isolate tenants independently of the authored WHERE.

**Conventional fix:** execute one SQL statement with an explicit selected output LIMIT applied before execution, using the server's parsed SELECT/logical-plan owner to preserve binds, ordering, authorization and any smaller authored limit. Bound the supplied examples too. Expose the effective executed SQL/limit so a profiled run remains truthful; do not silently truncate a complete-result protocol. Keep the existing collector byte/row safeguards. This removes avoidable result production and permits top-k planning; it does not make exact aggregates constant-cost or justify injecting arbitrary Service filters into user SQL.

**Target:** still one HTTP request and one Bifrost statement; server output at most the chosen limit, one actual execution/profile, no hidden count or EXPLAIN ANALYZE rerun.

**Count test:** extend the Run source-owner test at `UI/src/lib/ui-pages.test.ts:2230` beyond asserting `max_rows`. For a time-pruned fixture returning more than 100 rows, select Limit 100 and assert one backend query, one Oracle execution and at most 100 successful rows. Assert a smaller authored limit remains smaller. Cover an ordered query and a grouped example. The current mock assertion at `:2248` proves only a collector option, not a bounded server plan.

**Ownership boundary:** the current Service-scoped branch at `PAGE:78`–`:92` was supplied by TASK-003 and preserved through the supplied TASK-007 diffs. It ignores the UI limit and uses `MAX_RESULT_ROWS = 5_000` (`crates/wyrd-spec/src/analytics.rs:49`; `SERVER/components/analytics/service.rs:1406`). That inherited branch is recorded for complete interaction accounting, not raised as a separate TASK-007 server finding. Its remediation belongs with the TASK-003 auditor; both paths should ultimately agree on the visible limit.

### UIPERF-007-2 — blocking — Schema discovery fetches every tenant table for local filtering

**Loader:** `PAGE:50`; `UI/src/lib/query-host.ts:305`–`:310`, `:386`; `UI/src/lib/query/SchemaBrowser.svelte:40`–`:54`; executor `UI/packages/ui/src/lib/node.ts:81`.

**Server path:** GET `/v1/bifrost/tables` → `SERVER/bifrost/service.rs:118` → `BIFROST/catalog/bifrost_catalog.rs:1864` → `VSQL/src/queries/olap_catalog.rs:199`.

**Current cost:** one list HTTP request and one SELECT on every Query page load, transferring every registered tenant table. Default page total is two concurrent HTTP requests / four SELECTs including describe. The listing SELECT has no WHERE beyond tenant RLS, no LIMIT, no cursor and no stable ORDER BY. It fetches fingerprint, physical layout JSON, timestamps and attribution that the Node executor discards before forwarding namespace/name/status. SchemaBrowser filters the complete returned list on every search edit. There is no pagination loop and no per-table describe fan-out on load; the defect is an unbounded single fetch.

**Consequence at scale:** payload, database row decoding, SSR serialization and browser filter/render work grow with all tenant datasets, including tables the reader never opens. The grouping helper also copies a namespace's existing array on every append (`query-host.ts:388`), adding quadratic copying within a large namespace. A one-request implementation is not bounded merely because it avoids N+1.

**Index evidence:** `VSQL/migrations/20260619000001_olap_minimal.sql:24`–`:32` provides primary key `(data_tenant_id, table_uid)`, unique `(data_tenant_id, fqn)` and forced tenant RLS using `wyrd.current_tenant()`. These support tenant/FQN keyset traversal. They cannot bound a request with no LIMIT. There is no expression-based name/version predicate on this path.

**Conventional fix:** have the schema browser request a bounded, compact, server-filtered table page, ordered by FQN with a tenant/FQN cursor. Use the existing composite unique index for keyset/prefix search. Keep column descriptions lazy and request another page only on an explicit reader action. Define a supported search matching rule; arbitrary substring matching would require a suitable search index rather than claiming the FQN B-tree covers it. Reuse the metadata owner and avoid fetching physical-layout JSON for a compact listing. Group returned entries by appending to the existing array.

**Target:** one listing HTTP request / one narrow bounded SELECT per initial page, search submission or explicit next-page interaction; default page remains two concurrent metadata requests. No client-side fetch-all pagination loop and no per-row describe.

**Count test:** with more registered tables than the page size, assert one listing SELECT, bounded returned rows, a cursor, and no describes except the selected table. Search and next-page actions each issue exactly one listing request and one SELECT, with tenant isolation and no auto-pagination. Existing `UI/src/lib/ui-pages.test.ts:2235` pins two executor operations but cannot detect an unbounded result behind the list operation.

**Ownership boundary:** the pre-existing catalog SQL is evidence of the cost of TASK-007's newly added whole-list load. The finding is against that new unbounded loading/filtering strategy, not a claim that TASK-007 authored the catalog SQL or a demand to audit unrelated catalog callers.

### UIPERF-007-3 — blocking — Reopening a referenced chart performs a dependent asset request

**Loader:** `PAGE:19`–`:29`, especially `:27`; the initial table describe also waits for this chain through `UI/src/lib/query-host.ts:321`–`:325`.

**Server path:** GET `/v1/analytics/assets/{chart}` then GET `/v1/analytics/assets/{query}/revisions/{n}` → `SERVER/components/analytics/routes.rs:113` and `:206` → `SERVER/components/analytics/service.rs:794`, `:241`, `:358` → `SQL/src/queries/analytics.rs:72` and `:92`.

**Current cost:** two dependent asset HTTP requests and four dependent asset SELECTs. With the ordinary spans describe and no history, the page totals four HTTP requests / eight SELECTs: listing (1), chart asset/current revision (2), pinned query asset/exact revision (2), selected-table describe (3). The list starts concurrently with the chart GET; query-revision GET waits for chart; describe waits for restored SQL. With history, add one HTTP request and H. Even if the URL already has edited SQL, `reopen` still resolves the pinned query to construct the returned saved state.

**Consequence at scale:** every referenced chart reopen pays a second full HTTP authentication/serialization path and a second asset transaction before SQL/schema can be restored. This is a fixed one-reference waterfall, not an unbounded loop, but it still violates the maintainer's prohibition on per-item follow-up requests. `Promise.all` cannot remove a dependency whose ID is learned from the first response.

**Index / statement evidence:** the asset read already joins current revision metadata; a separate revision read then obtains its definition. Both reads use tenant RLS. `SQL/migrations/20261125003000_analytics_assets.sql:24`, `:50`, `:55`–`:59` provide `(data_tenant_id, id)` and `(data_tenant_id, asset_id, revision)` primary keys plus forced RLS. A resolved read can join the exact pinned query revision by those keys; no new expression index is needed. The query must retain independent access checks for both chart and referenced query. No Bifrost query is needed to reopen either definition.

**Conventional fix:** return the chart and its authorized resolved query definition in one server read, joining the chart's current revision to the exact referenced query revision. Have the BFF request that resolved representation once. Preserve the chart revision used for saving, the pinned query revision, missing/forbidden behavior and current source/asset rights. Do not use a cache or execute the saved query to resolve its definition.

**Target:** one asset HTTP request / one joined asset SELECT. Whole ordinary page: three HTTP requests / five SELECTs, retaining the inherited three-SELECT describe path; add optional history separately. The SQL count reduction is achieved in the analytics owner, with TASK-003 coordination, while the TASK-007 consumer stops making the second request.

**Count test:** change the referenced-chart scenario at `UI/src/lib/ui-pages.test.ts:2196` to assert exactly one resolved-asset HTTP request, no revision follow-up, one selected-table describe and zero `bifrost.query` operations. Pin the server statement count to one for the resolved read, including cross-tenant, forbidden-reference and exact-old-revision cases. The current assertion at `:2203` explicitly enshrines the two-request waterfall.

## Remaining statement and path coverage

### Metadata and layouts

The two metadata requests on ordinary load run concurrently through `nodeExecutor.run`'s `Promise.all` (`UI/packages/ui/src/lib/node.ts:133`). They are separate endpoints. Describe is not called once per listed table: only the SQL's first recognized table is initially described; `Workbench.svelte:136` prevents repeated requests while a table is loading or already described. Choosing another example only asks for a missing description.

Describe uses `BIFROST/catalog/bifrost_catalog.rs:1980` to read one FQN control row, then loads its Iceberg table at `:1992`. The locked Iceberg dependency (Cargo.lock revision e849bc4fa46430e6278a4c201106cdd68dc5b244), `crates/catalog/sql/src/catalog.rs:1112`, first runs `table_exists` (`:1051`), then `load_metadata_location` (`:435`), then reads one metadata object. Therefore describe is three SQL SELECTs, not one. Both catalog SELECTs use exact catalog/physical namespace/table predicates; that namespace carries the tenant binding. The dependency's table definition at `:377`–`:384` provides their composite primary key. The control-row FQN query uses the tenant/FQN unique key cited above. Each returns at most one row by key without needing LIMIT. The existence probe is redundant work, but TASK-007 changed the description projection, not that pre-existing lookup sequence; no separate finding is assigned here.

TASK-007 changes no layout loader and adds no `+server.ts` route. Root layout reads cookies only. Tenant layout (`UI/src/routes/t/[tenantKey]/+layout.server.ts:25`) performs browser-session enumeration and `/principals/me` concurrently on browser-session entry; neither repeats Query metadata/profile/asset reads. These two inherited layout requests are additional to the summary counts, and layout reuse can avoid repeating them on navigation. Session validation in hooks is outside the task counts. Query's forms go browser → SvelteKit action → backend once; they do not detour through `/ui/load`. That generic BFF route is unchanged and is not used by the workbench's rendered Chart/RecordTable props.

### Retained profiles and execution

Profile reopen follows `UI/packages/ui/src/lib/node.ts:79` → client `GET /v1/query/profiles/{request_id}` → `SERVER/query/routes.rs:340` → `SERVER/query/service.rs:342`. `retained_profile` at `:399` reads the active tenant SYSTEM principal once. `SystemReadAuthority::resolve` (`SERVER/verification/authority.rs:90`) handles exactly one table here; its table UID comes from the registration owner, warm in memory, with a cold registration SELECT or a SELECT fallback on a pod without a catalog. There is no source-permission SQL loop: the retained document's required permissions are checked against the caller's in-memory effective permissions (`query/service.rs:357`).

The history statement at `query/service.rs:435` projects only profile JSON, recorded time and creator, filters exact `wyrd_request_id` and a retention lower bound, orders newest first and uses LIMIT 1. `BIFROST/tables/audit/query_profiles.rs:75` supplies daily recorded-at partitions, descending recorded-at order and a request-ID Bloom. The lower-bound conversion is on the bind; no column expression defeats pruning. Tenant isolation is the SYSTEM query context's tenant-qualified table binding. No Service/Card filter is required: this is an exact request lookup followed by current source-right checks. It contains no exact aggregate and never reruns the original SQL. The SYSTEM-principal SELECT is tenant-RLS scoped; `SQL/migrations/20260601000001_auth.sql:106` supplies the active-account tenant index (principal kind is a residual filter), so it is not an exact system-kind composite lookup.

Oracle planner `BIFROST/oracle/planner.rs:154` reads all referenced tables' cuts together via `read_cut_cached`; warm connected-cache queries add no catalog SELECT, a cold read adds one batch statement, and a missing selected metadata object permits one reread. Materialization runs concurrently across tables. TASK-007's source-permission capture and balanced authorization-expression tree add no per-row SQL or HTTP lookup. Exact-version verification predicates use subject UID equality; changing OR tree shape does not introduce a concatenated name/version predicate. Arbitrary authored SQL has arbitrary projections, joins and predicates; no universal index/pruning claim is possible from a workbench audit. The supplied examples and history statement are enumerated above.

Profile snapshotting uses the actual execution, bounded to 256 nodes, 128 stages and 24 metrics per node (`crates/wyrd-spec/src/vala/query_profile.rs:20`–`:30`). `BIFROST/oracle/profile.rs:223` finishes once; `SERVER/query/service.rs:261` stages the JSON on the process Scribe outbox without awaiting persistence. It adds no synchronous PostgreSQL write or object-storage write. `BIFROST/oracle/query_stream.rs:651` attaches the snapshot after existing execution settlement; it does not start a second metrics query. The Analytical partial-profile drop path snapshots the already-held coordinator plan. Forge expiry is background work, not a page-load statement or profile-reopen fan-out.

### Saves and shared functions

TASK-007's save action creates an unassociated query or inline chart, so no saved-query-reference fan-out is introduced by saving. Ordinary create reaches `SERVER/components/analytics/service.rs:619`: asset INSERT, revision INSERT, asset read and revision read (4 statements). Ordinary successful revision save at `:820` uses asset/base reads, revision advance and insert, then asset/revision reloads (6). Conflict stops after asset/base reads and failed advance (3). Each is one BFF-to-backend request, with no client read-after-save. Tenant RLS and asset/revision primary keys are in the analytics migration cited above. A reopened Service-associated asset can trigger the inherited planning-only population check at `:474`; no such check is added for new unassociated UI saves. These server mutation mechanics belong to TASK-003, not new TASK-007 findings.

Covered all five touched shared UI library files: `contract.ts` adds profile types/options only; `node.ts` forwards profiling and collects one stream; `mcp.ts:46` dispatches one tool per operation concurrently; `observe.ts:1707` exports CSV with precomputed column positions and no IO; `components/RecordTable.svelte` formats returned authored rows, supplies local sorting and reuses CSV; no extra read is hidden in these presentation changes. Local authored-result sorting reorders the returned bounded result, not fetched pages or a reconstructed dataset. No fetch-all loop or local analytics aggregate was added. CSV generation and grid rendering remain proportional to returned cells and can be substantial at 10,000 rows, but no separate load-impact finding is asserted without measurements.

Host helpers `query-host.ts`, `query-profile.ts`, `ChartBuilder.svelte`, `ProfileView.svelte`, `SchemaBrowser.svelte`, `SqlEditor.svelte`, `Workbench.svelte` and the Query page composition were inspected. Chart/profile/editor actions use supplied results and bounded profile documents; only Workbench's explicit Run, Save and missing-table Describe submit IO. Saved-asset mapping and URL `replaceState` introduce no navigation reload. Run uses `invalidateAll:false` (`Workbench.svelte:312`); Save handles its response directly (`:267`), so neither automatically repeats the page's metadata reads. Cancellation aborts the existing request and, after 7a875f1fb6, observes the adapter socket close; it adds no polling request.

## Already-optimal loaders / interactions

- `loadWorkbench`: independent list/selected-describe/history requests start concurrently; no per-table schema fan-out, no original SQL execution on load (listing bound tracked separately).
- Profile reopen: one exact, time-pruned, Bloom-backed LIMIT 1 history statement; zero original-query reruns.
- Schema expansion: one explicit describe for a newly opened table; zero on repeat expansion within the page.
- Run/Profile tabs: one execution supplies both results and profile; switching views adds zero requests (Run bound tracked separately).
- Save: one mutation request, no browser read-after-write and no metadata invalidation.
- Cancel: aborts the active stream; zero new backend requests or polling.
- Chart settings, grid sorting/CSV, profile graph interaction, range/bind/limit editing: zero backend requests.
- Root/tenant layout relationship to Query: no duplicate Query table/profile/asset read; layouts were unchanged by this task.

Final count: **3 blocking, 0 minor**. Report: `changes/active/wyrd-ui-refresh/review/ui-performance-audit/TASK-007.md`.
