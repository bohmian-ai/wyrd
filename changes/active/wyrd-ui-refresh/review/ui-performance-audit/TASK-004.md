# TASK-004 Usage performance audit

Audited checkout: detached `c6185ce98`. Ownership boundary: `git diff bcf54e2bcf^1 bcf54e2bcf`. Verdict: changes required under implementation-plan.md hard rule 2.

Source inspection only. No builds, services, benchmarks or tests were run. Existing test assertions described below were inspected, not independently executed. Only this report was written. Findings attach to TASK-004's new callers and implementations; unchanged query owners are included where those callers invoke them repeatedly.

## Summary

Counts distinguish browser-to-BFF requests, BFF-to-backend HTTP requests, PostgreSQL round trips, database-internal statements, and Bifrost statements. A single HTTP request is not evidence of constant database work.

| Loader/interaction | Calls now | Target | SQL issues | Finding ids |
| --- | --- | --- | --- | --- |
| Usage initial page, page-specific work | 1 backend GET; 7 direct PG reads + C cut reads + cold identity/Oracle metadata work; 2 Bifrost statements | 1 backend GET; 4 direct PG reads + Oracle-only cold metadata work; 2 Bifrost statements | Storage cut performs per-table nested pointer SQL and fetches unused hot rows; objects referenced 3 times; duplicate principal read; serial state reads | UIPERF-004-1, UIPERF-004-2, UIPERF-004-3, UIPERF-004-4, UIPERF-004-5 |
| Pick another month | 1 browser page-data request; same backend/database work as initial page | 1 page-data request; same optimized backend work | Repeats current-storage measurement even for a historical month; same findings apply | UIPERF-004-1 through UIPERF-004-5 |
| Chart/Table URL change | 0 additional page-data/backend requests | 0 | None; loader tracks `period`, not `view` | — |
| Hide/show chart series | 0 | 0 | None | — |
| Export CSV | 0; data URI from loaded grouped buckets | 0 | None | — |
| Settings navigation addition | 0 added by the changed layout component; inherited Settings loader makes 3 concurrent backend reads | 0 added | Existing directory/role counts belong to the unchanged loader's owner | — |
| Gallery chart example | 0 added backend calls | 0 | Static fixture | — |
| Shared StackedBars / niceTop / index export | 0 backend calls | 0 | No loader, executor or BFF route added | — |

`C` is 0–3 application-issued cut statements: one all-table storage cut and at most one for each of the two analytical statements, depending on cache state and execution path. A storage cut miss contains T nested pointer SELECTs for T registered tables. These are database-local statements, not T network round trips. The two query tables can also need cold registration/definition reads. Seven is the directly enumerated read count, not a claim about all authentication, distributed query-control or cold-start SQL.

The normal warm local path has 7 direct PG SELECTs and 2 Bifrost statements. Four tenant transactions around those reads each add an opening round trip and COMMIT: state, registry SYSTEM for ingress, registry SYSTEM for objects, and table listing. Thus that path has 15 PG wire round trips before cold/query-infrastructure additions. The opening message contains tenant binding and BEGIN together; see `crates/wyrd/wyrd-sql/src/tenant_conn.rs:42` and `:103`. The proposed four-read path removes one of those transactions as well as three reads: 10 corresponding PG wire round trips, before any further consolidation. Transaction-control statements are excluded from the seven/four data-read counts.

Full navigation also runs unchanged shell work: the tenant layout reads session enumeration and `/principals/me` concurrently, and the Settings loader reads two directory counts and roles concurrently. The hook first resolves the tenant browser session. This means 7 BFF-to-backend HTTP calls on a normal full browser-session load: 1 hook + 2 tenant layout + 3 Settings layout + 1 Usage page. A period-only navigation with reusable layouts has 2: hook + Usage. No layout reads `/usage`; there is no layout/page duplicate of the Usage report. Shell costs and any defects in their implementations are outside TASK-004 ownership.

## Traced execution and statement inventory

Paths in the findings use these prefixes solely to shorten source references:

- `UI` = `crates/wyrd/wyrd-server/wyrd-ui`.
- `SERVER` = `crates/wyrd/wyrd-server/src`.
- `BIFROST` = `crates/vala/vala-bifrost-redux/src`.
- `SQL` = `crates/vala/vala-sql`.

`UI/src/routes/t/[tenantKey]/settings/(admin)/usage/+page.server.ts:42` → `read(session, /usage?...):50` → `UI/src/lib/server/admin.ts:16` → `BrowserSession.api` at `UI/src/lib/server/auth/browser-sessions.ts:172` → `GET /v1/usage` → `SERVER/components/usage/routes.rs:47` → `UsageReports::read` at `SERVER/components/usage/service.rs:74`.

There are no nodeExecutor operations in this flow. It calls Rust directly from the server loader, without an intermediate browser `/ui/load` request or a second BFF route. ScheduledQueryCaller dispatches through the server's ordinary query plane; it does not turn each source or bucket into a public HTTP request. Deployments with a remote Oracle add normal query-plane transport; the count of analytical statements remains two.

`UsageReports::read:94` concurrently starts accounting start, state-then-ingress, and storage. Storage concurrently starts table measurement and object measurement (`:177`). The state branch performs three sequential SELECTs before ingress can start. The two SYSTEM principal SELECTs run in separate branches/transactions. Snapshot work uses at most eight table futures; each snapshot's manifest loop is sequential.

| Statement / owner | Per report | Tenant and pruning/index evidence | Bounds / projection / assessment |
| --- | --- | --- | --- |
| `UsageCustody::accounting_start`, `SQL/src/queries/usage.rs:398` | 1 PG | Deployment singleton, intentionally no tenant predicate. `SQL/migrations/20261125004000_usage_accounting.sql:16` defines boolean PK with CHECK(singleton). Operator-only RLS. | One timestamp; no LIMIT needed for the singleton. |
| `UsageCustody::freshness`, same file `:411` | 1 PG; includes scalar projection-state subquery | Both tables explicitly restrict `data_tenant_id = $1`, also FORCE RLS. Migration above: contribution PK leads with tenant (`:55`); projection-state tenant PK (`:67`). | Exact `count(*)` and `min(published_at)`, one returned row. Work scales with unresolved contributions, including assigned deliveries. Pending `(tenant,published_at)` partial index excludes assigned rows, so it does not cover this entire aggregate; tenant PK still bounds the scan. No LIMIT is appropriate for an exact backlog. |
| `stored_horizon`, `SQL/src/queries/table_expiration.rs:174` | 1 PG | Explicit tenant + FQN equality; `(data_tenant_id,fqn)` PK, `SQL/migrations/20261125009000_table_expiration_policies.sql:15`. | At most one row, two columns. Called by TASK-004; helper itself is TASK-009 code. |
| `earliest_cutoff_on`, same file `:225` | 1 PG | Reads no persistent table; evaluates supplied horizon arrays and `statement_timestamp()`. | Single scalar aggregate; preserve UTC calendar-month semantics when combining it with policy read. |
| `system_principal_id`, `crates/wyrd/wyrd-sql/src/queries/auth/service_accounts.rs:318` | 2 identical PG reads | Tenant supplied by TenantConn RLS; equality on principal_kind/system and status/active. Unique partial tenant index `auth_service_accounts_one_system`, `crates/wyrd/wyrd-sql/migrations/20260601000028_system_principal.sql:40`. | At most one id; no LIMIT needed. Duplicate use introduced by report composition. |
| Ingress grouped query, `SERVER/components/usage/service.rs:286` | 1 Bifrost statement | Tenant-scoped physical table binding, not a literal tenant column in authored SQL. `meter_version = 1`, raw `hour_start >= $1 AND hour_start < $2`, lower bound clamped to retention. `BIFROST/tables/audit/usage_hourly.rs:69`: daily hour_start partitioning, sort hour_start then source, delivery_id Bloom. | Exact sums after delivery deduplication. At most 31 × 8 daily UI buckets; general API day range ≤400 days/hour range ≤31 days (`crates/wyrd-spec/src/usage.rs:31`, `:151`). No LIMIT needed on bounded grouped output. DISTINCT must remain for the approved replay semantics. date_trunc is in projection/grouping, not wrapped around the pruning predicate. All sources requested, so no source/Card/Service filter is missing. |
| Object stored-byte query, `SERVER/components/storage/inventory.rs:416` | 1 Bifrost statement, 3 logical references to objects | Tenant-scoped physical binding. Completion/deletion state predicates; no time/path/Card equality restricting scan. `BIFROST/tables/storage/objects.rs:141` partitions daily on recorded_at, sorts by attribution, Blooms attribution/storage_path/sha256. | One exact scalar after path deduplication and deletion exclusion. None of those layouts bounds an all-history state scan. All-time scope is required for current storage: adding the selected month as a filter would be incorrect. See UIPERF-004-2. |
| Table registrations, `BIFROST/catalog/bifrost_catalog.rs:1864` → `SQL/src/queries/olap_catalog.rs:199` | 1 PG | Tenant via FORCE RLS; tenant-leading PK and tenant/FQN unique key in `SQL/migrations/20260619000001_olap_minimal.sql:24`. | No LIMIT; all registered tables needed for exact tenant storage. Selects full registry rows including physical_layout JSON, fingerprints and attribution that this caller discards. |
| Storage cut, `BIFROST/catalog/bifrost_catalog.rs:1916` → `SQL/src/queries/oracle_reader_authority.rs:475` | 0–1 PG wire calls, T pointer SELECTs on a miss | `SQL/migrations/20261021000000_bifrost_publication_revision.sql:65` binds tenant then joins tenant-RLS authority rows. Authority PK `(tenant,catalog,namespace,table)` in `20260910000025_oracle_reader_authority.sql:26`. Hot files use partial `file_list_unpublished_idx`, `20260930000000_file_list_unpublished_idx.sql:3`; revisions use `(tenant,namespace,table,node)` PK in `20261021000000_bifrost_publication_revision.sql:28`. | Returns every unpublished hot-file candidate and revision map, although storage only consumes identity and metadata_location. No time filter or LIMIT on hot files. See UIPERF-004-1. |
| Nested catalog pointer lookup, `SQL/migrations/20261027000000_bifrost_catalog.sql:37` | T on storage-cut miss; also ordinary query-cut work | Physical namespace embeds verified tenant. Equality on catalog_name/table_namespace/table_name; TABLE-or-null type check. Concatenation constructs the parameter side, not an indexed column expression. | Each invocation returns max(pointer)/count for one table. Runtime Iceberg catalog creates the table; `SQL/migrations/20260619000000_iceberg_catalog.sql:1` only creates its schema. No repository-authored index definition proves its lookup key. Index coverage cannot be certified from these migrations; inspect the dependency/runtime DDL during remediation. The per-table function call is independently confirmed. |

Cold `SystemReadAuthority::resolve` calls, at `SERVER/verification/authority.rs:111`, resolve one table per query, not one per result row. They use the catalog registration cache or tenant/FQN lookup (`SQL/src/queries/olap_catalog.rs:90`); tenant/FQN unique index above covers that lookup. No user-row N+1 was found. Bifrost data-file reads and snapshot metadata reads vary with files/cache state and are not represented as extra SQL statements.

## Ranked findings

### UIPERF-004-1 — blocking — Storage reuses a full Oracle cut for a pointer-only listing

Loader: `UI/src/routes/t/[tenantKey]/settings/(admin)/usage/+page.server.ts:50`. Handler/service: `SERVER/components/usage/routes.rs:47`, `SERVER/components/usage/service.rs:180`. New owner: `BIFROST/catalog/bifrost_catalog.rs:1893`, `:1916`.

Current: one Usage HTTP request; storage performs one registry SELECT, then 0–1 cut SELECTs. On a cut miss, the array aggregation calls `vala.oracle_catalog_metadata_location` for each of T tables (`SQL/migrations/20261021000000_bifrost_publication_revision.sql:130`). The PL/pgSQL function executes an actual SELECT per invocation (`SQL/migrations/20261027000000_bifrost_catalog.sql:37`). The return query also reads all unpublished file_list rows and publication revisions (`20261021000000_bifrost_publication_revision.sql:154`). `live_file_bytes` consumes neither hot_files nor publication_revisions.

Consequence: table count drives nested SQL execution; publication backlog drives returned rows, sorting, decoding and allocation, even though the card measures only committed snapshot files. These costs recur after cut invalidation. Eight concurrent snapshot futures do not remove the database fan-out. Existing caches can hide it on unchanged tables but are not a fix.

Conventional fix: one tenant-scoped joined listing of registered table identity and current metadata pointer, using the existing catalog security boundary. Join the requested tenant-qualified keys as a set; do not invoke a scalar pointer-reading function once per row. Project only fields used for snapshot storage measurement. Keep ordinary Oracle cut behavior intact for queries that need it; this storage caller does not. Preserve live-snapshot accounting and tenant path validation; do not substitute file_list totals or drop tables with a LIMIT.

Target: storage's 1 registry + 1 cold cut wire reads become 1 joined listing read; T nested pointer SELECTs become 0; storage reads 0 hot-file rows/revision maps. One Usage HTTP request and two analytical statements remain. Reading the actual current snapshot manifests is separate required metadata work, not eliminated by this join.

Pin with a real statement-count test at the storage owner: several registered tables plus many unpublished hot files, both warm and invalidated cuts. Assert exactly one listing statement, no storage call to oracle_read_table_cut, and no nested scalar pointer SELECTs as T grows. Count nested statements or assert the joined query shape; counting only outer SQLx calls is insufficient. Preserve exact stored-byte assertions after rewrite/deletion.

### UIPERF-004-2 — blocking — Object total repeats unprunable history scans

Loader: `UI/src/routes/t/[tenantKey]/settings/(admin)/usage/+page.server.ts:50`. Service: `SERVER/components/usage/service.rs:184`. Query owner: `SERVER/components/storage/inventory.rs:416`, SQL at `:422`.

Current: one of the report's two Bifrost statements references the same objects table three times: completed paths, deleted paths, and deleted Card ids. It also builds anti-membership sets and a per-path aggregate. There is no recorded_at predicate, literal path set or selected Card filter. The table's daily partition and attribution/path Blooms cannot prune the all-history scan by state. This is three logical scans; physical scan reuse is not proven by source and must not be assumed.

Consequence: each month selection rereads object history for the current-storage card, potentially scanning old completion and tombstone records multiple times. The fact that one scalar comes back does not bound scanned rows or hash state.

Conventional fix: use one scan with server-side grouping/window evaluation. Derive path completion size and path-deleted flags, propagate Card-deleted flags across that Card's objects, then sum each eligible path once. A one-reference CTE plus explicit grouping/window stages can express this without fetching history into Rust or the browser. Preserve null Card ids, Card-wide deletion, path deletion, replay deduplication and deletion precedence. Do not add a month cutoff: old live objects must count.

Target: same 1 HTTP report request and 1 object-total Bifrost statement, but exactly 1 objects scan instead of 3 logical references. All-history processing remains necessary for this append-only exact current-inventory model; this fix reduces repeated work rather than claiming a time-pruned result. No cache, materialized view or additional durable accounting owner is justified by this finding.

Pin with one query-count assertion and a physical-plan scan-count assertion: exactly one object-total statement and one objects source scan. Use completions in old partitions, repeated paths, path tombstones, Card-wide tombstones and unowned objects; assert the exact total. Also prove that changing the selected month does not change current storage semantics.

### UIPERF-004-3 — blocking — The report reads the same SYSTEM principal twice

Loader: `UI/src/routes/t/[tenantKey]/settings/(admin)/usage/+page.server.ts:50`. Service: `SERVER/components/usage/service.rs:257`, `:176`. Reached query owner: `SERVER/components/storage/inventory.rs:494`; shared SQL at `crates/wyrd/wyrd-sql/src/queries/auth/service_accounts.rs:318`.

Current: ingress and object aggregation each open a registry tenant transaction and select the same SYSTEM id. Two identical indexed SELECTs and two transaction open/commit pairs per report. Parallel execution reduces wall time but does not remove duplication.

Consequence: every Usage load spends an avoidable registry read and transaction, consuming pool capacity under concurrent dashboard navigation.

Conventional fix: resolve the SYSTEM principal once per report and pass it to both reads. `ObjectInventory::executed_by` already exists at `SERVER/components/storage/inventory.rs:229`; use that existing owner boundary. Keep each query's table-specific authority and audit semantics. No cross-request cache is needed.

Target: 2 principal SELECTs → 1, saving one transaction open and commit; total directly enumerated PG reads 7 → 6 from this fix alone. HTTP and Bifrost counts unchanged. Resolve early enough that both analytical branches can proceed when their other inputs are ready.

Pin with a real per-report statement-count assertion for the SYSTEM query: exactly one for initial and period-change loads, regardless of bucket/source/table counts. Keep permission refusal and tenant-isolation scenarios. Existing two-Oracle-query assertions do not count this duplication.

### UIPERF-004-4 — blocking — Three sequential state reads delay the ingress query

Loader: `UI/src/routes/t/[tenantKey]/settings/(admin)/usage/+page.server.ts:50`. Service: `SERVER/components/usage/service.rs:205`, calls at `:216`, `:219`, `:223`. SQL owners: `SQL/src/queries/usage.rs:411` and `SQL/src/queries/table_expiration.rs:174`, `:225`.

Current: freshness → stored policy → cutoff evaluation are three sequential SELECTs inside one tenant transaction. Only after all three and COMMIT does the ingress query start. Freshness is independent of policy; cutoff needs the policy, but SQL can derive it in the same statement.

Consequence: three database round trips sit on the ingress query's critical path, even for empty tenants and warm metadata. try_join at the report's top level does not parallelize these reads.

Conventional fix: one tenant-state SELECT containing the existing freshness aggregate and a left join/scalar policy read, deriving the effective horizon and UTC cutoff in SQL with the server's declared default/minimum passed as parameters. Keep exact count/min, tenant qualification and PostgreSQL-owned time. Leave the separately authorized deployment accounting-start read separate; it is not necessary to expand tenant access to combine these three reads.

Target: 3 sequential state SELECTs → 1; the state transaction remains one open/commit pair. Directly enumerated PG reads 7 → 5 from this fix alone, or 4 with UIPERF-004-3. HTTP remains 1 and Bifrost remains 2. No speculative index is required for singleton policy access; the existing tenant/FQN PK suffices.

Pin with one tenant-state statement-count assertion, covering absent policy, custom months, UTC month-end clamping and backlog. Assert the same retained_from and exact totals. A test that merely observes two analytical queries cannot protect this path.

### UIPERF-004-5 — minor — Matching each cut to its binding is quadratic

Loader: `UI/src/routes/t/[tenantKey]/settings/(admin)/usage/+page.server.ts:50`. Service: `SERVER/components/usage/service.rs:180`. New owner: `BIFROST/catalog/bifrost_catalog.rs:1919`.

Current: for each returned cut, `bindings.iter().find(...)` starts at the beginning. With T distinct bindings this can perform about T(T+1)/2 comparisons per report. This loop runs even when cuts and manifests are warm. HTTP/SQL counts do not change.

Consequence: avoidable CPU grows quadratically with tenant table count before file measurement. It is smaller than the scan and round-trip defects above.

Conventional fix: carry each binding with its joined pointer result in UIPERF-004-1, eliminating the lookup. If the old cut representation remains, use the owner's guaranteed ordering only after validating it, or a keyed lookup built once. Do not add a generic resolver abstraction.

Target: T binding matches, linear total work; zero additional requests or statements. Keep the request-count regression at one listing and zero per-table reads. Add a focused invariant check that every requested identity is matched exactly once; request-count testing alone cannot detect quadratic CPU work. No benchmark is required.

## Coverage and already-optimal paths

- Usage loader, `UI/src/routes/t/[tenantKey]/settings/(admin)/usage/+page.server.ts:42`: already optimal at the HTTP boundary, one direct read for a month and no per-day/source fan-out; backend defects are listed above.
- Ingress query, `SERVER/components/usage/service.rs:286`: one exact grouped, deduplicated, tenant-bound, time-prunable read; totals fold only bounded grouped rows, not raw over-fetched history.
- Chart/Table switch, `UI/src/routes/t/[tenantKey]/settings/(admin)/usage/+page.svelte:63`: zero rereads; existing real-browser test at `UI/src/lib/server/usage.integration.test.ts:76` checks zero page-data loads across the switch.
- Legend interaction and CSV export, same page `:65`, `:87`: local presentation of the loaded month; no pagination, extra BFF endpoint or requests.
- StackedBars and niceTop, `UI/packages/ui/src/lib/components/StackedBars.svelte:25`, `:66`: data-only rendering; the Usage input is at most 31 slots × 8 series. Repeated prefix sums are small at that fixed size; no separate finding.
- Shared library export, `UI/packages/ui/src/lib/index.ts:38`: export only, no runtime fetching behavior.
- Gallery, `UI/src/routes/_gallery/+page.svelte:405`: static fixture chart, no added loader/backend read.
- Settings layout, `UI/src/routes/t/[tenantKey]/settings/(admin)/+layout.svelte:34`: navigation entry only, no added fetch; its unchanged three-read count loader is recorded as inherited work, not a TASK-004 finding.

No forms/actions, +server.ts BFF routes, portable loaders or executor functions were added or changed by this task. The six scoped route/library files in the task diff are all covered above. No client-side fetching-all-pages, filtering raw paginated results, per-row HTTP requests or polling was introduced. Formatting, summing already grouped daily buckets for chart axes, and exporting those buckets are bounded presentation work.

Existing regression coverage: `UI/src/lib/ui-pages.test.ts:1374` checks one page read; `UI/src/lib/server/usage.integration.test.ts:56` checks real navigation behavior; `crates/wyrd/wyrd-testing/tests/bifrost/scribe/usage.rs:609` checks exactly two Oracle queries, at most three cut reads and zero metadata rereads after warming three tables. That last test does not count nested SQL, duplicate SYSTEM SELECTs, serial state SELECTs, unused hot-file rows, object scan multiplicity or cold manifest work. Extend those existing owners with the focused count assertions above; do not infer those properties from its current PASS record.

Counts by severity: **4 blocking, 1 minor**.

Report path: `changes/active/wyrd-ui-refresh/review/ui-performance-audit/TASK-004.md`.
