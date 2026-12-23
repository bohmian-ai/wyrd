# TASK-003 UI performance audit

Verdict: blocking performance defects remain. 7 blocking findings, 1 minor finding.

Audited checkout: c6185ce98. Attribution boundary: `git diff ae30bcd896^1 ae30bcd896`, including unchanged queries newly invoked in loops by this task. This is a source audit; no services, tests, benchmarks, EXPLAIN ANALYZE, or synthetic load were run. Only this report was written. Counts below are derived from call sites, not runtime measurements. Recommendations are proposed changes, not implemented behavior.

## Counting conventions and scope

Paths below use these prefixes: `UI` = `crates/wyrd/wyrd-server/wyrd-ui`; `SERVER` = `crates/wyrd/wyrd-server/src`; `SQL` = `crates/wyrd/wyrd-sql`; `BIFROST` = `crates/vala/vala-bifrost-redux/src`. These are plain path abbreviations, not links.

HTTP counts are BFF/SDK → Rust backend requests. Each nodeExecutor operation counts as one request; passing several operations to `run` does not batch them on the server. Browser → BFF requests are identified separately. PostgreSQL counts are domain SELECT/DML statements, excluding transaction begin/tenant binding/commit and shared authentication/Oracle catalog, admission, and settlement work. Each Analytics transaction also incurs its tenant binding and transaction boundary; multiplying transactions multiplies that overhead too. Bifrost statements and physical table scans are counted separately. No universal total for shared infrastructure SQL is asserted: it depends on catalog/control state. The explicit formulas are the statements in the traced domain owners.

Symbols: `V` = header version-list requests (1–5); `B = ceil((4 + declared charts)/24)`; `F` = 1 when a family dashboard exists, otherwise 0; `C` = distinct saved chart pins; `Q` = distinct saved query pins; `U` = distinct executed SQL/bind/population tuples; `R` = reference placements visited during save; `E` = 1 when references are inserted, otherwise 0; `S` = distinct service-account subjects in an access list. Successful readable paths are counted; early refusals issue fewer statements.

The existing root and tenant layouts add no analytics reads. On a fresh browser-session tenant mount, the unchanged tenant layout adds two concurrent requests: session enumeration and `/principals/me` (`UI/src/routes/t/[tenantKey]/+layout.server.ts:25`). They do not duplicate page analytics reads and are excluded from page-specific counts below. The dashboards layout resets to `[tenantKey]`, bypassing Observe's signal loader. Its new Svelte layout and the modified Observe layout are navigation/rendering only.

## Summary

| Loader/interaction | Calls now | Target | SQL issues | Finding ids |
|---|---|---|---|---|
| Dashboard library; Active/With archived | 1 backend request | 1 per bounded visible page | 1 SELECT fetches up to 2,000 candidates, filters to 500 readable summaries; missing listing/order index | UIPERF-003-4 |
| Open dashboard | 3, normally concurrent; execute waits for asset when `var.*` needs typing | 1 composed definition + execution request; picker lazy | `5 + 2C + 2Q` PG reads, plus `U` Bifrost statements | UIPERF-003-1, UIPERF-003-2, UIPERF-003-4, UIPERF-003-5 |
| Dashboard range/environment/Service/variable change | 1 browser BFF request → 1 execute | Same HTTP count | `2 + 2C + 2Q` PG reads; `U` Bifrost statements, up to 4 concurrent | UIPERF-003-1, UIPERF-003-2 |
| Service Charts load/range navigation | `2 + V + B + F`: header get + versions, family list, B unsaved executions, optional family execution; normally 4 without family / 5 with family | Existing `1 + V` header baseline + 1 composed charts request | `2 + B + 3F + 2C + 2Q` analytics PG reads; builtin-only execution = 4 Bifrost statements / 5 table scans | UIPERF-003-2, UIPERF-003-4, UIPERF-003-7 |
| Open editor, move/resize/add a loaded chart, Duplicate/New chart drawers | 0 | 0 | None until save/preview | — |
| Dashboard or Service chart Preview | 1 browser BFF request → 1 `/analytics/execute` | Same | Inline definition: 0 analytics PG reads, or 1 Service Card read when scoped; 1 Bifrost statement | UIPERF-003-1 |
| Open Share | 1 browser BFF request → 1 access GET | Same | `2 + S` PG reads, including whole-tenant binding fetch | UIPERF-003-3 |
| Grant/revoke | 2 sequential backend requests: mutation then access GET | 1: use mutation's returned access list | Grant dependency traversal and account-kind N+1; revoke reads grants twice; GET repeats result | UIPERF-003-3 |
| Create empty dashboard → redirect | 1 write + 3 destination reads = 4 | 1 write + 1 destination read = 2 | Create: 4 PG statements; destination: 5 PG reads, no Bifrost reads for empty dashboard | UIPERF-003-4, UIPERF-003-5, UIPERF-003-6 |
| Save dashboard | 1 PUT + 3 reload reads = 4 | 1 mutation returning updated definition; 1 execution refresh = 2 | PUT: `6 + E + 2R` PG statements, plus reload | UIPERF-003-2, UIPERF-003-5, UIPERF-003-6 |
| Duplicate dashboard → redirect | 1 copy + 3 destination reads = 4 | 1 copy + 1 destination read = 2 | Copy: `6 + E + 2R` PG statements, plus destination execution | UIPERF-003-2, UIPERF-003-5, UIPERF-003-6 |
| Archive dashboard | 1 archive + default enhanced-form reload (3 reads) | 1 mutation + at most 1 execution refresh | Archive: 3 PG statements including redundant post-write read | UIPERF-003-5, UIPERF-003-6 |
| Create chart in dashboard draft | 1 POST; no page reload | 1 | Inline, unassociated chart: 4 PG statements | UIPERF-003-6 |
| Save chart to Service family | 3 sequential calls if dashboard exists (create chart, GET dashboard, PUT); 2 if first chart; then Charts reload | 1 server-owned create-and-place operation + 1 composed charts reload, beyond existing header | Reference validation grows with existing placements; associated chart adds one EXPLAIN | UIPERF-003-6, UIPERF-003-7 |
| Save declared Service edit | Card GET then declaration submission, then new version load | Same logical Card operations; asynchronous local file IO | Task introduces synchronous temp-file creation/write/removal on BFF event loop | UIPERF-003-8 |
| Open in Query | 0 until navigation; Query metadata load normally 2 ops (+1 profile if named) | Same task-owned handoff count | No SQL execution on opening; existing metadata reads belong to TASK-007 | — |
| Run handed-off scoped Query | 1 POST `/analytics/execute` | 1 | 1 indexed Service Card read + 1 authored Bifrost statement | UIPERF-003-1 (same analytics execution boundary) |

## Ranked findings

### UIPERF-003-1 — blocking — Range selection does not bound saved analytics scans

Loader/BFF: `UI/src/routes/t/[tenantKey]/observe/dashboards/[id]/+page.server.ts:29`, `[id]/run/+server.ts:15`, `dashboards/preview/+server.ts:16`; scoped Query branch `UI/src/routes/t/[tenantKey]/query/+page.server.ts:80`. Server: `SERVER/components/analytics/service.rs:1383`, `:1406`, `:1477`, `:1648`; Oracle population rewrite `BIFROST/oracle/mod.rs:4189`.

The selected range becomes binding context only. `prepare` copies authored SQL unchanged and binds whichever parameters the definition declares. `QueryArguments` carries population, but carries no resolved range to enforce at scans. Oracle's new rewrite enforces workload/subject membership, not time. A valid chart such as `SELECT count(*) AS n FROM bifrost.traces.spans` with no parameters therefore scans all retained history even when the dashboard shows 15 minutes. Environment and Service selections likewise affect scans only if the authored SQL consumes the corresponding binds. Tenant/table authorization remains enforced; the defect is missing scan bounds, not a tenant escape.

Current: 1 execute request, `U` Bifrost statements per dashboard (1 for preview/scoped Run); each statement can scan all retained partitions. The 5,000-result-row ceiling and 30-second deadline bound output/runtime, not input scanned. An exact count returns one row after potentially reading the entire table. It receives no time-partition pruning, and an unscoped dashboard also has no population Bloom predicate. Existing built-in SQL has explicit time windows and is not defective on this point.

Conventional fix: at the analytics dashboard/chart execution boundary, validate useful time predicates against each scan's declared time column and resolved range, or apply typed scan bounds there. Refuse a chart that cannot meet that bound rather than silently widening its range. Preserve the general Query workbench's explicit SQL semantics; a free-form workbench query is not evidence that dashboard scans are bounded. Respect the population union rather than replacing it with an incorrect Service-name restriction. No cache or rollup is needed.

Target: same 1 HTTP execute and `U` semantic statements, with every chart scan time-pruned; only explicitly chosen partitions are eligible. Test: populate old and in-range partitions, execute the parameterless chart under 15m, and assert either the explicit refusal with zero data statements or the enforced range with one statement and no old-partition scan. Pin statement count and scan/partition selection for joins, CTEs and the signals UNION too.

### UIPERF-003-2 — blocking — Dashboard pin resolution is a sequential SQL N+1

Loader: `UI/src/routes/t/[tenantKey]/observe/dashboards/[id]/+page.server.ts:31`, `[id]/run/+server.ts:15`; Service Charts `UI/src/routes/t/[tenantKey]/cards/detail/+page.server.ts:133`. Handler: `SERVER/components/analytics/routes.rs:491`. Owner: `SERVER/components/analytics/service.rs:1538`, `:1675`, `:1687`, `:1713`, `:1358`; SQL: `SQL/src/queries/analytics.rs:72`, `:92`.

Each distinct saved chart pin runs `load` then `revision_of`, and every distinct saved query pin repeats that pair, sequentially on one transaction before any Bifrost read starts. Request-local maps eliminate duplicate exact pins, not the per-distinct-pin SQL fan-out. The asset SELECT already joins the current revision for text; a second SELECT gets the pinned definition.

Current saved dashboard execution: `2 + 2C + 2Q` PG SELECTs, plus 1 Service Card SELECT if scoped, then `U` Bifrost statements. A 24-panel dashboard with distinct charts each referencing a distinct query performs 98 PG SELECTs before execution; opening it adds asset GET (2) and chart list (1), totaling 101 domain PG SELECTs. Both lookups are individually indexed: analytics migration `20261125003000_analytics_assets.sql:24` and `:50`. The defect is their multiplication and serialization, not an absent point index.

Conventional fix: load the dashboard definition once, fetch all exact chart pins in one joined batch using typed `(id, revision)` keys (parallel arrays/unnest or equivalent indexed key join), then fetch all saved query pins in one batch. Continue individual access decisions and per-panel failures from those rows. Combine same-table/range chart data reads when semantically equivalent; unrelated chart SQL can remain distinct.

Target: at most 3 PG read statements per saved-dashboard execution (dashboard, charts, queries), plus 1 scoped Service lookup; 1 HTTP request; no SELECT per pin. Deduplicate pins before fetching and preserve revision identity. Test: 1 versus 24 distinct charts/queries must keep PG counts ≤3 (≤4 scoped), while repeated placements add no SQL; separate Bifrost counts must equal unique semantic reads, not panel count.

### UIPERF-003-3 — blocking — Sharing scans all tenant bindings and looks up subjects/dependencies one at a time

Loader/actions: `UI/src/routes/t/[tenantKey]/observe/dashboards/[id]/access/+server.ts:8`, `[id]/+page.server.ts:91`, `:96`, `:101`, `:102`. Handler: `SERVER/components/analytics/routes.rs:329`, `:362`, `:394`. Owner: `SERVER/components/analytics/service.rs:1068`, `:1153`, `:1213`, `:1252`. Unchanged loop target: `SERVER/components/principals/access.rs:853` → `SQL/src/queries/auth/service_accounts.rs:270`; binding query `SQL/src/queries/auth/role_bindings.rs:38`.

`grants` fetches every binding and its role's permission JSON in the tenant, then filters scope/analytics roles in Rust. `account_kinds` issues one sequential service-account SELECT per distinct machine subject. Grant traversal repeats asset/revision reads and `grants` for each dependency, even though its question is only whether this recipient already has access. Role lookup + binding INSERT is repeated per dependency granted. Revoke calls `grants` both before and after deletion. Both mutation endpoints already return the updated access list, but the UI discards it and makes another GET.

Current Open Share: 1 backend request, `2 + S` SELECTs. With 50 distinct machine subjects this is 52, despite a single HTTP request. Revoke plus the UI GET costs `7 + S_before + 2*S_after` domain statements. Grant alone has `6 + A + S_root` fixed statements, where `A` is subject-validation work, plus `3 + S_dependency` for each traversed dependency that needs a grant check and 2 statements per inserted dependency grant; then the UI adds another `2 + S_root_after` SELECTs. Short-circuit shared/maintainer cases reduce those terms. Large tenants pay whole-tenant binding fetch/decoding repeatedly.

Index evidence: scoped authorization migration `20261119000000_scoped_authorization.sql:79`, `:85`, `:96–104` provides tenant/id, subject and role indexes, but no leading tenant/scope index. Service-account id has a PK in `20260601000001_auth.sql:79`, so each individual lookup is indexed but still N+1. Binding RLS is forced at scoped authorization migration `:106–110`.

Conventional fix: one tenant-scoped, scope-filtered listing JOIN to roles and service accounts, projecting subject kind directly; add `(data_tenant_id, scope)` for exact JSONB scope equality. Page grants when necessary. For sharing dependencies, batch pins and recipient-access checks by indexed ids/scopes, resolve each role once, and insert grants with one set-based INSERT. Use the access list the mutation already returns. Revoke by indexed binding id with scope/source validation and return the resulting scoped list.

Target: Open Share = 1 HTTP / 2 PG reads (asset + joined paged grants), independent of S; mutation = 1 HTTP with returned access, no follow-up GET; dependency checks/writes have constant statement count per dependency layer, never per row. Test: 1 and 50 machine subjects must produce the same access-list statement count; adding unrelated tenant bindings must not increase returned/fetched scope rows; 24 dependencies must produce batch statements and one grant INSERT. Pin grant/revoke HTTP counts at 1 and verify the existing response updates the drawer without page execution.

### UIPERF-003-4 — blocking — Asset lists filter after LIMIT and lack indexes for the requested listing order

Loaders: `UI/src/routes/t/[tenantKey]/observe/dashboards/+page.server.ts:15`, `[id]/+page.server.ts:36`, `cards/detail/+page.server.ts:125`. Handler: `SERVER/components/analytics/routes.rs:60`; owner `SERVER/components/analytics/service.rs:554`; SQL `SQL/src/queries/analytics.rs:19`, `:80`.

One SELECT reads at most 2,000 candidates, joins revision titles/descriptions, and sorts by updated_at/id. Rust evaluates access and returns at most 500. There is no cursor. A reader with access only to older assets can get an empty library despite having accessible assets beyond the first 2,000. Dashboard view eagerly fetches a whole chart picker list; Service Charts fetches the family dashboard list only to choose its first active result. The UI's extra archived filter is redundant because list already excludes archived rows by default.

Current: 1 HTTP / 1 listing SELECT (plus a Card SELECT when service_uid is provided); up to 2,000 candidate rows for a 500-row response or one chosen family dashboard. No per-row SQL in `Analytics::list`: access checks are in memory. However, LIMIT does not bound the tenant rows scanned/sorted. Migration `20261125003000_analytics_assets.sql:24–29` has only tenant/id PK and partial tenant/service_family index, neither covering kind + active status + updated_at/id order. No concatenation expression is used; the nullable OR filters additionally complicate useful generic plans.

Conventional fix: express caller-visible maintainer/explicit-grant/Service-family scope constraints before LIMIT, retaining exact access semantics; keyset-page visible summaries. Use concrete filter branches and tenant-leading `(kind, updated_at DESC, id)` ordering indexes, with a partial active index and a family-leading variant for family listings as required by the actual query shapes. Do not add speculative indexes for unused filters. Give the family selection its own LIMIT 1 query and fetch chart-picker pages when editing.

Target: 1 backend request and 1 index-ordered bounded listing SELECT per visible page; family selection ≤1 returned summary, no candidate-window truncation; view mode fetches no picker list. Test: readable asset beyond 2,000 unreadable newer assets must appear on the correct visible page. Pin 1 listing statement, page size and cursor progression; verify plans against many unrelated kinds/families using the new migration's index and no tenant-wide sort.

### UIPERF-003-5 — blocking — Dashboard view repeats the definition read and always preloads editing data

Loader: `UI/src/routes/t/[tenantKey]/observe/dashboards/[id]/+page.server.ts:28–43`, save `:66`, duplicate `:77`, archive `:83`; owner `SERVER/components/analytics/service.rs:794`, `:1538`. Handler: `SERVER/components/analytics/routes.rs:113`, `:491`.

GET asset and POST execute independently read the same current dashboard asset and revision. The execute response contains a pin, range and panel runs, but no dashboard definition for the page, so both requests are needed by the current response shape. Chart-list request runs even for readers who cannot edit and empty dashboards. Concurrency hides part of latency but does not eliminate duplicate work; typed URL variables serialize execute behind GET. Saving ignores PUT's returned asset and invalidates all, repeating all three requests and listing the picker again.

Current open: 3 backend requests / `5 + 2C + 2Q` PG reads. Base dashboard metadata alone costs four SELECTs across GET and execute, and chart list adds one. Save is 4 requests including reload; duplicate similarly adds a 3-read destination load. Empty-dashboard open still costs all 3 requests and 5 domain SELECTs.

Conventional fix: extend the existing dashboard execution response/read operation to return its authorized definition/summary alongside execution, resolving typed variable selections server-side. Load the saved-chart picker only for an editing interaction, with pagination. After save, retain the returned asset and refresh execution once. This is ordinary response composition in the existing owner, not a cache.

Target: open = 1 backend request, a single dashboard definition read plus the batched dependencies in UIPERF-003-2; editor picker = 1 separate request only when needed; save = 1 mutation + 1 execution refresh. Test: empty and 24-panel dashboard opens each make exactly 1 backend request and read their root definition once; view mode issues no chart-list request; typed variables do not introduce an extra GET; save issues one mutation and one execution.

### UIPERF-003-6 — blocking — Save/copy reference validation performs two sequential reads per placement

Actions: `UI/src/routes/t/[tenantKey]/observe/dashboards/[id]/+page.server.ts:66`, `:77`, `:113`; family save `UI/src/routes/t/[tenantKey]/cards/detail/+page.server.ts:169`. Handler: `SERVER/components/analytics/routes.rs:88`, `:146`, `:239`. Owner: `SERVER/components/analytics/service.rs:408`, `:619`, `:820`, `:915`; SQL writes `SQL/src/queries/analytics.rs:224`, `:257`, `:278`.

`check_references` visits every placement before deduplicating pins into its final BTreeSet. Every placement loads the asset then fetches a complete revision definition just to test existence/type. Twenty-four placements of the same chart still cause 48 reads. Updating also reads the base revision, writes it, then reloads asset and revision; creating a plain inline chart writes two rows then rereads both. Archive similarly rereads after writing. Service family chart placement adds a GET of the existing dashboard before PUT, which itself rereads that definition.

Current domain PG counts: create `4 + E + 2R`; successful update/copy `6 + E + 2R`; archive 3. Thus a 24-placement dashboard PUT performs 55 statements before the page reload. Associated definitions additionally run one EXPLAIN per bindable inline query in `check_population_support` (`service.rs:524`), sequentially while retaining the Analytics transaction. Those are planning statements, not evidence row reads. Reference insertion itself correctly uses one `unnest` INSERT.

Conventional fix: preserve placement multiplicity separately for archived-placement validation, but batch-read distinct pins once using an indexed key join. Use EXISTS/minimal fields where the full definition is unnecessary. Build mutation responses from `RETURNING` and known submitted content; compose multi-table revision writes in a data-modifying CTE when that reduces round trips without changing optimistic concurrency. Put family chart creation/placement in one owning-server transaction instead of three UI-controlled requests. Retain the required associated-query population planning check, but deduplicate identical planning inputs before running it.

Target: 1 batch reference SELECT plus ≤2 set-based mutation statements for save/create, independent of placements; copy can add one source read; archive 1 UPDATE RETURNING after its authorization read (2 total). Family save = 1 backend operation before refresh. Test: 1, 24 identical, and 24 distinct placements have constant domain statement counts (≤3 save, ≤4 copy), retain archived-placement multiplicity and conflict behavior, and execute exactly one reference INSERT. An associated definition with identical inline SQL must plan it once. Pin the family-save request count separately from the subsequent reload.

### UIPERF-003-7 — blocking — Service Charts splits one read journey into independent executions with repeated scope reads

Loader: `UI/src/routes/t/[tenantKey]/cards/detail/+page.server.ts:120–135`; definition chunks `UI/src/lib/service-charts.ts:118`. Owner: `SERVER/components/analytics/service.rs:559`, `:1323`, `:1538`, `:1592`, `:1738`.

After the unchanged header has completed, the UI starts B unsaved executions alongside a family dashboard listing; the saved execution must wait for that list. Every execution and the list independently selects and parses the same exact Service Card. Each execution has its own dedup map and four-read concurrency cap. Identical queries in a declared chunk and a saved family placement execute again; chunking can also run multiple independent four-read groups at once. Promise.all is already used where possible, so adding Promise.all does not fix this duplication or the list→execute dependency.

Current analytics requests = `1 + B + F`; domain PG = `2 + B + 3F + 2C + 2Q`; exact Service row read `1 + B + F` times. Common case B=1,F=1: 3 analytics requests and 6 PG reads before dependency pins, on top of the header. The list contributes two SELECTs (Service + assets), each draft execution one (Service), and the saved execution three (Service + asset + revision) before dependencies. Built-in-only data execution has 4 statements and 5 scans. If the family dashboard repeats a built-in query, it adds a data statement and scan despite identical population/range. Dedup keys cannot cross executions; independently resolved relative ranges also prevent exact bind equality.

The unchanged scope lookup `SQL/src/queries/cards/get.rs:12` is one indexed UID SELECT, with status predicate and RLS; Cards PK `SQL/migrations/20260601000006_cards.sql:13` covers UID. It selects broad registry metadata even though this path needs identity plus Service spec. There is no per-component lookup: component UIDs are read from the stored spec, which is good.

Conventional fix: one server-owned Service Charts read combining family selection, built-in/declared definitions and family dashboard execution. Resolve scope and range once, select the latest readable family dashboard with one ordered LIMIT 1 query, batch-load pins, and deduplicate exact queries across the combined read under one concurrency limit. Preserve the 24-panel dashboard contract; combine request orchestration rather than silently raising its panel limit.

Target: 1 analytics HTTP request after the existing header; 1 scoped Service SELECT + 1 family selection + ≤2 dependency batch SELECTs; one data execution per distinct semantic read, with shared range values. Test: 21 declared charts spanning chunks plus a saved family chart repeating an inline query must still use 1 analytics request, one Service lookup, one family selection, and one Bifrost execution for the duplicate. Pin peak read concurrency at four across the whole composition. Existing five/six Bifrost-read evidence pins current work, not optimal deduplication across requests.

### UIPERF-003-8 — minor — Declared chart save blocks the BFF event loop on temporary-file IO

Action: `UI/src/routes/t/[tenantKey]/cards/detail/+page.server.ts:192–223`, imports `:31`; backend declaration uses the existing Cards owner rather than a new SQL query in this task.

Current: `mkdtempSync`, `writeFileSync`, and recursive `rmSync` execute on the Node event loop during an interactive save. File size follows the complete Service declaration. The subsequent Card GET/declaration and redirect are network work; their count does not eliminate local synchronous blocking. Concurrent readers of unrelated pages share that BFF event loop and can be delayed by filesystem latency.

Conventional fix: use `node:fs/promises` equivalents, preserving try/finally cleanup, or the existing declaration API if it accepts the in-memory declaration without filesystem staging. No new worker framework is necessary. Target: same Card operation count and new-version load, zero synchronous filesystem operations in the action. Pin one initial Card GET and one logical declaration submission in the action test, and ensure the temporary-file seam uses awaited asynchronous operations. This report does not assign underlying unchanged declaration-protocol internals to TASK-003.

## Statement and pruning ledger

All new Analytics SQL executes on TenantConn. Absence of handwritten tenant WHERE clauses is deliberate: forced RLS in `SQL/migrations/20261125003000_analytics_assets.sql:31–37`, `:55–61`, `:82–88` injects `data_tenant_id = wyrd.current_tenant()` on all three tables. Operator policies are separate. The PKs lead with tenant; joins additionally equate tenant keys. No changed Analytics statement uses `(name || '@' || version)` or another index-defeating derived identity expression.

| Statement/owner | Predicate, bound and projection | Index/pruning evidence and assessment |
|---|---|---|
| ASSET_SQL (`SQL/src/queries/analytics.rs:72`) | Tenant RLS + asset id; joins current revision; unique result, no LIMIT needed | Tenant/id PK and tenant/asset/revision PK, migration `:24`, `:50`; good point access, repeated by findings 2/5/6 |
| REVISION_SQL (`:92`) | Tenant + asset/revision; unique result; selects full definition and audit metadata | Revision PK covers it. Full definition is needed to execute; over-wide for save reference-existence checks |
| LIST_SQL (`:80`) | Tenant, optional kind/family/archive; ORDER updated_at DESC,id; LIMIT 2,000 before visibility | Family partial index only; ordering/kind not covered; finding 4 |
| INSERT_ASSET / INSERT_REVISION (`:41`, `:48`) | One tenant-owned row each; only authored definitions, no results | PK/FK bounded writes; extra reads/writes addressed in finding 6 |
| INSERT_REFERENCES (`:55`) | One unnest statement for all pins; deduplicated pins, ON CONFLICT | Composite PK/FKs, migration `:71–76`; already set-based |
| ADVANCE (`:64`) | Tenant/id/current_revision and nonarchived; RETURNING revision | Tenant/id PK narrows to one row; optimistic compare retained by proposed fix |
| ARCHIVE (`:120`) | Tenant/id; one row; no RETURNING | PK covers lookup; post-write reread unnecessary |
| Role binding listing (`SQL/src/queries/auth/role_bindings.rs:38`) | Tenant RLS; no scope/role bound and no LIMIT; all roles' permission JSON | Tenant-leading PK covers tenant but cannot narrow scope; scope index absent; finding 3 |
| Service-account kind lookup (`SQL/src/queries/auth/service_accounts.rs:274`) | Explicit tenant/id and excludes system; one row; includes restriction/status columns unused by account_kinds | Auth bootstrap `20260601000001_auth.sql:79` id PK; indexed, but per-subject and over-wide for kind lookup |
| Role lookup / grant INSERT / revoke DELETE / authorization revision | Existing indexed role name/id, direct binding id, or one tenant revision row; invoked from `service.rs:1213`, `:1262`, `:1198` | Scoped authorization migration `20261119000000_scoped_authorization.sql:18`, `:79`, `:124`; independent of evidence storage; repeated per dependency grant is finding 3 |
| Service scope lookup (`SQL/src/queries/cards/get.rs:12`) | Tenant RLS, card_uid, status != deleted; unique; broad Card row projection | Cards migration `20260601000006_cards.sql:13` PK; finding 7 concerns repeated reads, not UID indexing |
| Associated population-support EXPLAIN (`service.rs:524`) | Authored SQL and binds; dummy Service population for schema capability; no data execution | One planning statement per bindable query; no evidence aggregate; deduplicate repeated inputs, finding 6 |

Revision-history listing, reverse-reference listing and set-maintainer statements are added by the task but are not called by these UI routes. They were inspected: `REVISIONS_SQL` and `REFERENCING_SQL` (`analytics.rs:99`, `:107`) have no LIMIT; their indexes are revision PK and target index (migration `:79`). They need bounded contracts before any future UI starts loading them wholesale. They are not counted as present UI load defects. SET_MAINTAINER and EXISTS are tenant/id point operations.

### Bifrost data statements reached by Service Charts

Flow: `loadCharts` → `/v1/analytics/dashboards/execute` → `routes.rs:525` → `Analytics::execute_dashboard_definition` → `run_panels` → `run` → `BoundedQuery::run` (`SERVER/query/collect.rs:238`) → `stream_scoped_query` → Oracle plan → `restrict_service_population` (`BIFROST/oracle/mod.rs:4189`) → tenant-bound table providers. This is an internal function call, not another `/v1/query` HTTP hop. Tenant physical identity is isolated by `BIFROST/catalog/tenant_table.rs:171–195`; population predicates are an additional restriction, not the tenant boundary.

Built-ins are in `UI/src/lib/service-charts.ts:54–104`. Every scan gets `workload_card_uid = selected_uid OR subject_card_uid IN (direct components)`, using available columns. Default attribution Bloom columns cover both keys (`BIFROST/tables/mod.rs:239–247`); sorting is environment, Service name/version, then descending time (`:257–272`). These queries omit environment/Service-name predicates, so those sort-prefix keys do not further narrow their scans. That omission preserves the specified component population union. UID OR pruning must retain files matching either branch. Defaults are replaceable, so source proves the declared layout, not deployed effectiveness under every customized layout.

| Built-in SQL | Data statements / scans | Bounds, exact work and columns | Physical pruning declaration |
|---|---|---|---|
| Verification (`service-charts.ts:60`) | 1 / 1 | ended_at >= from AND < to, GROUP BY bucket/verdict, exact count(*), order by bucket; only time/verdict plus injected population needed | `BIFROST/tables/verification/results.rs:64–78`: daily ended_at partitions; attribution Blooms/sort |
| Usage (`:72–75`) | 1 / 1 | started_at bounds; unnest usage (keeps empty usage), inner group per call prevents cost multiplication, outer bucket/currency SUM; required call_id/time/currency/cost/usage | `BIFROST/tables/gateway/calls.rs:204–207`: hourly started_at; attribution + call_id Blooms |
| Signals (`:85–86`) | 1 / 2 | Separate exact count per bucket for spans and logs, UNION ALL, direct bounds on each table's time column | `BIFROST/tables/traces/spans.rs:161–166`, `logs/records.rs:109–114`: hourly start_time_unix_nano / time_unix_nano; attribution + trace_id Blooms |
| Metrics (`:100–101`) | 1 / 1 | time bounds + metric_type IN gauge,sum; exact AVG grouped bucket/metric_name; time/name/type/double_value/int_value | `BIFROST/tables/metrics/points.rs:200–209`: hourly time_unix_nano; attribution + metric_name/series_id Blooms; metric_type has no dedicated index/Bloom, residual within pruned files |
| Saved/declared chart SQL and Preview | 1 per unique prepared tuple | Arbitrary projection, aggregates, WHERE and LIMIT; no blanket pruning guarantee; finding 1 | Depends on authored source's declared layout; cannot certify an arbitrary user table or query from the execution wrapper |

Built-in aggregation is already server-side and exact; SQL has no output LIMIT. `MAX_RESULT_ROWS = 5,000` (`crates/wyrd-spec/src/analytics.rs:49`) and byte ceiling are fail-on-overflow, not pagination or silent truncation. Bucketing bounds time points, but metric-name/currency cardinality can still exceed the result ceiling. A LIMIT on raw evidence before aggregation would corrupt these totals and is not an acceptable fix. Custom-metric row splitting (`service-charts.ts:148`) is presentation of an already aggregated result; costTotal (`:162`) sums those already grouped cost buckets, with a recorded maintainer acceptance in TASK-003. No new finding overrides that ruling. There are no client pagination loops over these Bifrost results.

### Remaining UI/shared-function coverage

- `UI/packages/ui/src/lib/components/Chart.svelte:77` adds the mark-derived stacked-bar choice: no fetch, SQL, or new loader. `schemas.ts:88` adds a mark enum; catalog/problem JSON changes add no executable loading. No portable shared loader/executor function changed in this task.
- New host helpers in `UI/src/lib/dashboards-host.ts` shape panel inputs/results and view documents, share one execution across WyrdView panels, and build URL selections/layout changes. They do not issue per-panel network reads. `dashboardLoader:122` uses a seeded execution on first render, so it does not repeat the server page execution. Per-panel local searches are bounded by the 24-panel contract.
- `UI/src/lib/service-charts.ts` generates built-in/declared definitions, formats existing results, and preserves typed bindings. Data-generating SQL and chunking were audited above; there are no component-UID HTTP lookups. `ServiceCharts.svelte:75` previews through the single BFF preview route; saving uses the two actions audited above. The changed Card detail Svelte composition adds no other fetches.
- `UI/src/routes/t/[tenantKey]/observe/dashboards/+page.svelte` renders one library result and create form. `[id]/+page.svelte` uses the seed, one shared `/run`, one `/access` on Share, and one preview request; local layout/editor changes do not reload. Share actions explicitly suppress full invalidation. Dashboard save invalidates once; archive uses default enhanced-form invalidation.
- The Query page's TASK-003 changes are the service_uid handoff and scoped Run branch. At task integration it did not add saved-asset reopen/save loaders. Those now present at checkout belong to TASK-007 and are excluded from findings. Normal metadata load is table list + optional describe + optional profile, concurrent, with each op one HTTP request. Scoped Run is one analytics request and one Service lookup; it does not call `/v1/query` over HTTP a second time.
- Existing CardHeader is one Card GET followed by 1–5 sequential version pages of 100, then client semantic-version sorting (`UI/packages/ui/src/lib/cards.ts:74`). That pagination/sorting predates TASK-003; it is included as V in the Service journey rather than assigned a new TASK-003 finding. The new Charts branch skips the unrelated facts/relationships/Service overview loaders. It does not fetch Cards once per chart/component.
- New BFF `/run`, `/preview`, `/access` forward once to Rust with cookie credentials. This is the required browser-session boundary, not a redundant intermediary service. `relayAnswer` and the modified safe-problem/admin helpers add no backend fetch of their own. `browser-sessions.ts` changes add analytics to the existing permission vocabulary, not new enumerations.

## Already-optimal loaders/interactions

- Dashboards reset layout and modified Observe navigation: zero additional requests and no signal-data layout load for dashboards.
- Seeded dashboard rendering and local Edit/move/resize/add-loaded-chart interactions: zero additional backend calls.
- Dashboard range/selection dispatch: one browser request and one Rust execution, independent of panel count; SQL pin resolution still needs finding 2 fixed.
- Inline chart Preview dispatch: one BFF hop and one execution, no definition persistence; scan bounds still need finding 1 fixed.
- Open in Query handoff: URL construction performs zero data requests and retains the exact Service scope.
- Built-in Service chart data shapes: four statements over five time-pruned scans, server GROUP BY rather than row-by-row fetching or browser aggregation of raw evidence.
- Reference-row persistence: one unnest INSERT for all distinct pins; no per-pin INSERT loop.

Final count: 7 blocking, 1 minor. Report: `changes/active/wyrd-ui-refresh/review/ui-performance-audit/TASK-003.md`.
