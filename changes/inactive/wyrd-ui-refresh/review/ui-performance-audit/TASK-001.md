# TASK-001 UI performance audit

Audited checkout: `c6185ce98fd8d77e5b87d892095487cc3d937009`.
Ownership boundary: `git diff ab1e5339cb^1 ab1e5339cb`, TASK-001 core pages. Source inspection only; no services, tests, benchmarks, or implementation changes were run. Findings apply the throughput rule in `implementation-plan.md:392–399`. Result: **not optimized; 6 blocking findings and 1 minor finding**.

Path abbreviations used below:

- `UI` = `crates/wyrd/wyrd-server/wyrd-ui`
- `SERVER` = `crates/wyrd/wyrd-server/src`
- `SQL` = `crates/wyrd/wyrd-sql`
- `BIFROST` = `crates/vala/vala-bifrost-redux/src`
- `CLIENT` = `crates/shared/wyrd-client/src`

All references are to the integrated checkout. Charts code subsequently integrated into the detail route belongs to TASK-003 and is excluded. Existing Agent/Prompt/Verifier branches are not charged to this task. Existing shared reads are included where these new page compositions consume them, particularly pagination loops and the artifact SDK's hidden reread.

## Summary

Counts below are backend application requests, excluding the browser's request to SvelteKit. Each executor operation counts as one request; the artifact operation is also expanded to its **proven two actual HTTP requests**. An executor batch is concurrent dispatch, not a server batch. `P` = version-list pages, 1–5; `N` = one optional Verifier-name batch, 0–1; `D` = Data drift query, 0–1, omitted when there are no baseline-reader Verifiers. Counts describe successful populated paths, not early authorization failures.

| Loader/interaction | Calls now | Target | SQL issues | Finding ids |
|---|---:|---:|---|---|
| Home, Services present | `5 + N` = 5–6 | `5 + N`, bounded server-selected families | 2 inventory SELECTs; no recent-registration order index; 200-version client reduction; UUID cast in optional naming query | UIPERF-001-2, UIPERF-001-3, UIPERF-001-4 |
| Home, no Services | `4 + N` = 4–5 | same | Activity correctly skips empty UID set; attention remains tenant-wide | UIPERF-001-2, UIPERF-001-4 |
| Service Overview | `5 + P + N` = 6–11 | `6 + N` = 6–7 | Unbounded subject groups; version pagination barrier; optional naming scan | UIPERF-001-1, UIPERF-001-2, UIPERF-001-5, UIPERF-001-7 |
| Model Overview | `5 + P + N` = 6–11 actual HTTP; `4 + P + N` executor ops | `4 + N` = 4–5 | Duplicate exact-Card/manifest reads; version barrier; optional naming scan | UIPERF-001-2, UIPERF-001-5, UIPERF-001-6, UIPERF-001-7 |
| Data Overview | `3 + P + D` = 4–9 actual HTTP; `2 + P + D` executor ops | `2 + D` = 2–3 | Duplicate exact-Card/manifest reads; version barrier | UIPERF-001-5, UIPERF-001-6 |
| Service/Model/Data Versions or version selector | `1 + P` = 2–6 | 2 for one bounded server-ordered page | Up to 500 summaries fetched and sorted by the UI | UIPERF-001-5 |
| Service/Model/Data YAML | `1 + P` = 2–6 | 2 including bounded selector | CardFacts reuses the header Card; inherited version loop is the excess | UIPERF-001-5 |
| Model/Data artifact panel | Included in Overview above | No additional request beyond exact read | Files are embedded in Overview; these kinds do not offer a separate Files tab | UIPERF-001-6 |
| Download one artifact | 1 plan request, then 1 byte request | same | Plan: 2 SELECTs; local byte GET: 0 additional domain SELECTs for unscoped reader, 2 for scoped reader | none |
| Exact component/version/relationship navigation | 0 until destination load | same | Destination counts above; no per-row prefetch loop in task code | none |
| Copy identity/YAML/correlation, local display controls | 0 | 0 | No query | none |

Targets retain separate Bifrost source requests where that preserves the page's independent denied/error states. They remove excessive pagination and duplicate reads without introducing caches or materialized views. Cold tenant layout execution adds two existing concurrent requests (`/auth/browser/session`, `/v1/principals/me`); root layout adds zero. Neither repeats an inventory, Card, or evidence read. Layouts were not changed by TASK-001. Session resolution/authentication and Bifrost catalog/admission work are existing transport/control-plane overhead, not included in the domain-statement totals below; these totals are not claims about all PostgreSQL traffic emitted by a request.

## Ranked findings

### UIPERF-001-1 — blocking — Service telemetry groups and renders every observed subject

**Loader:** `UI/src/routes/t/[tenantKey]/cards/detail/+page.server.ts:85`, `UI/src/lib/service-host.ts:139`.
**Query owner:** `UI/src/lib/overview.ts:315–336`; served through `SERVER/query/routes.rs:458`, `SERVER/query/service.rs:232–245`.
**Consumer:** `UI/src/routes/t/[tenantKey]/cards/detail/ServiceOverview.svelte:39–40,151–152`.

The spans aggregate groups all subjects recorded under the workload. Gateway groups every subject and subject/currency pair, after grouping every call to recover its tokens. Neither statement limits subject groups or has a cursor. The UI unions the returned keys and renders every “other subject” row. A six-hour time bound limits elapsed time, not distinct subject identities. Grouping does not make the answer bounded: a high-throughput Service can touch many exact subject versions in that interval. `node.ts:71` collects the entire response; an SDK result ceiling would fail the section rather than provide bounded pagination.

Current: 2 telemetry requests / 2 statements for these sources per Overview, inside `5 + P + N` total requests. Output and UI work grow with distinct subjects and currencies; the exact percentiles and per-call Gateway aggregation also grow with matching event volume. Workload equality is Bloom-backed, but it does not bound this group cardinality.

**Conventional fix:** keep exact whole-Service aggregates, return declared-component groups explicitly, and paginate the additional subjects in SQL with a deterministic key and a fixed page limit. Bound the subject/currency answer for that same selected population. Preserve the whole-Service totals independently of the paginated details; do not simply LIMIT away aggregate rows. No new storage layer is required.

Target: still 2 requests / 2 statements for these sources, with a bounded detail page plus whole/declared totals; a next-page interaction issues only the bounded detail read it needs. Pin counts at 2 with more than one page of distinct subjects and multiple currencies, assert that returned/rendered additional subjects stay within the page size, and assert that exact whole-Service totals include records outside that page. Keep the existing exact-p95 and multicurrency assertions.

### UIPERF-001-2 — blocking — the new batch-name filter defeats the Card UID indexes

**Loaders:** `UI/src/lib/overview.ts:500–506`; Home `+page.server.ts:90`; `UI/src/lib/service-host.ts:149–150`; `UI/src/lib/subject-host.ts:47–48`.
**Server:** `SERVER/components/cards/routes.rs:393–399`, `SERVER/components/cards/service.rs:322–328`.
**SQL:** `SQL/src/queries/cards/field_resolver.rs:56–59`, `SQL/src/queries/cards/list.rs:107–118,273–275`.

The new `card_uid` field compiles to `card_uid::text = ANY($1)`; its new test explicitly pins that expression. The physical key is UUID. `20260601000006_cards.sql:13` defines the UUID primary key, and `20260601000014_card_declaration_operations.sql:84–85` adds `(data_tenant_id, card_uid)` uniqueness. No migration defines a `card_uid::text` expression index. PostgreSQL may use a tenant/kind index to narrow candidates, but it cannot use either UUID key to perform these requested UID probes through this text expression. LIMIT bounds returned names, not candidate Cards examined.

Current: 0–1 request, 0–1 SELECT, plus one `SET LOCAL statement_timeout` when called. It is correctly one batch rather than up to 20 requests, but its work can grow with the tenant's Verifier history. Home and unknown-name cases on Service/Model are affected.

**Conventional fix:** validate and bind the supplied values as UUIDs and generate `card_uid = ANY($1::uuid[])`, keeping the tenant/RLS, kind, lifecycle, and object-visibility restrictions. Reuse the existing UUID index; do not add an expression index to preserve an unnecessary cast.

Target: the same 0–1 request / 0–1 SELECT, with indexed key probes. Pin a single name request and a single SELECT for 1 and 20 names; assert typed UUID SQL with no cast on the column. An index-plan check against the real migrated table should confirm UID index conditions with a large unrelated Verifier population. The existing string-compilation test should stop approving the index-defeating shape.

### UIPERF-001-3 — blocking — Home over-fetches versions to derive its family listing

**Loader:** `UI/src/routes/t/[tenantKey]/+page.server.ts:47–59`.
**Server/query:** `SERVER/components/cards/service.rs:291–331`; `SQL/src/queries/cards/list.rs:112–118`.

Home requests the first 200 stable Service versions in ascending registration order, reduces them by name using client semver comparison, sorts the survivors by creation time, then keeps 12. It is not a query for the newest readable version of the newest 12 families. Once a family/history crosses the first page, later versions and later families are unavailable to this reduction. Fetching more pages would compound the performance defect rather than repair it.

Current: 1 request / 1 SELECT plus `SET LOCAL`, transferring up to 200 summaries to display 12. The underlying SELECT projects `CARD_ROW_COLUMNS`, including full `spec`, labels, annotations and principals (`SQL/src/row_types/cards.rs:21–23`), although `summary_from_row` needs only summary fields and a Service description. Server read/decode costs can therefore be much larger than the response suggests.

The existing `(data_tenant_id, kind, status)` index narrows the kind (`20260601000006_cards.sql:69–70`), but no Card index orders by `(created_at, card_uid)`. The semver index in `20261024000000_flat_card_identity.sql:20–25` is partial for active stable Cards; it does not cover the current all-nondeleted family-selection contract by itself.

**Conventional fix:** one tenant-scoped server listing statement selects the newest readable version per family, orders the selected families, and returns at most 12 summaries plus a continuation/truncation indicator. Use SQL per-family selection with the correct semantic-version order and matching tenant/kind/name/version index predicates. Include the required lifecycle/visibility semantics in the index design. Project just summary columns and `spec->>'description'`, not complete declarations. Do not page through the version registry in the loader.

Target: still 1 request / 1 listing SELECT, at most 12 displayed-family summaries plus one continuation sentinel. Pin that request and statement count with more than 200 historical versions, a new family beyond the old first page, and a new release of an old family. Assert the correct families and versions, bounded row count, and absence of follow-up pages or per-family reads.

### UIPERF-001-4 — blocking — inventory's top-five read has no order index and adds a second statement

**Loader:** `UI/src/routes/t/[tenantKey]/+page.server.ts:45`.
**Handler/service:** `SERVER/components/cards/routes.rs:431–438`; `SERVER/components/cards/service.rs:346–368`.
**SQL:** `SQL/src/queries/cards/list.rs:167–190`.

Inventory executes `GROUP BY kind` and then a second SELECT ordered by `created_at DESC, card_uid DESC LIMIT 5`, sequentially on one transaction. A transaction is not one SQL statement. The second query has no matching tenant/registration-order index: the Card index definitions in `20260601000006_cards.sql:60–98`, `20260601000014_card_declaration_operations.sql:60–92`, `20261024000000_flat_card_identity.sql:16–29`, and `20261111000002_repository_cards.sql:31–33` contain no `created_at` ordering key. LIMIT 5 does not avoid examining/sorting the eligible history. It also reads the full `CARD_ROW_COLUMNS` to emit five summaries.

Current: 1 request / 2 SELECTs, two dependent database executions and repeated lifecycle/visibility filtering. Home totals are `6 + N` domain statements when Services are present: 2 inventory, 1 Service listing, 3 Bifrost, and optional naming. An exact inventory count necessarily visits the readable population; that required count is not itself a defect or a justification for a cache.

**Conventional fix:** one statement returns the grouped counts and an independently indexed, narrow top-five subquery. Add a tenant-leading `(data_tenant_id, created_at DESC, card_uid DESC)` index with a lifecycle predicate that matches the read; preserve scoped-reader filtering. Keep the count branch narrow and avoid materializing every full spec merely to share a CTE. Project descriptions as scalar summary data.

Target: 1 request / 1 statement; Home becomes `5 + N` domain statements, with bounded recent-row retrieval. Pin exactly one inventory statement and one HTTP request, exact counts, five ordered registrations, scoped-reader behavior, and an indexed top-five plan. Do not claim the exact count becomes constant-time. The architecture requires one tenant transaction (`architecture/wyrd-design.md:3338–3349`), not two statements.

### UIPERF-001-5 — blocking — new overview reads wait behind eager version pagination

**Task-owned call sites:** `UI/src/routes/t/[tenantKey]/cards/detail/+page.server.ts:62,68–74,85–89`; new `VersionList.svelte:18–34` consumes the result.
**Shared owners:** `UI/packages/ui/src/lib/loaders.ts:246–251`; `UI/packages/ui/src/lib/cards.ts:52–94`.
**Server/query:** `SERVER/components/cards/service.rs:291–331`; `SQL/src/queries/cards/list.rs:107–118`.

The existing header awaits the exact Card, then follows up to five 100-row `cards.list` pages and sorts up to 500 summaries in the UI. The new Service/Model/Data overview reads are placed after that entire awaited header. Thus a Service's first evidence request starts only after 2–6 sequential registry HTTP calls. Versions and YAML use the same eager history fetch. This finding concerns the task's new compositions and Versions consumer relying on this loop; it does not assign unrelated pre-existing Prompt/Agent consumers to TASK-001.

Current header: `1 + P` requests, `6 + P` domain SELECTs, and `P` additional `SET LOCAL` statements. The six exact-Card SELECTs are itemized below. At `P=5`, evidence is delayed by five version-list round trips even though the exact identity is already known after the first call. Ascending registration order followed by UI semantic sorting also means the cap can omit the most recent semantic releases. The current created-at keyset lacks an ordering index; the existing active-stable semver index does not cover this listing's prerelease/all-nondeleted semantics.

**Conventional fix:** request one bounded server-ordered version page, with a cursor for explicit further browsing. Start task-owned overview reads as soon as the exact Card is authorized, concurrently with that first version page. Keep the dropdown bounded and let Versions continue explicitly. Add the composite tenant/family/order index matching the chosen version-page contract; do not replace this with an unbounded “all versions” endpoint.

Target header: 2 requests and `6 + 1` SELECTs regardless of family history, plus the existing listing configuration command if retained. The evidence queries must start after the exact read, without waiting for the version answer. Pin the full route, not just `loadServiceSections`: one exact read, one version page, no automatic second cursor request for a family with more than 500 versions. Hold the version response pending and assert that all task-owned independent evidence requests have already issued. Verify explicit next-page navigation issues one listing read only.

### UIPERF-001-6 — blocking — Model/Data artifact loading repeats an expensive exact read

**Task-owned caller:** `UI/src/routes/t/[tenantKey]/cards/detail/+page.server.ts:87–89`.
**Executor:** `UI/packages/ui/src/lib/node.ts:60–61`.
**SDK proof:** `CLIENT/cards/handle.rs:423–434`.
**Server:** `SERVER/components/cards/service.rs:152–181,377–385,426–440`.

`cards.list_artifacts` is not one wire read: `Cards::list_artifacts` calls `self.get(selector)` before GET `/v1/cards/{uid}/artifacts`. The first call repeats the page header's exact Card read, its immutable blob download and its six domain SELECTs. The second fetches the Card row and completed manifest again (2 SELECTs). The first exact read already loaded and verified that manifest; `get_card_objects_by_ref` even retains it internally as `CardFiles`.

Current artifact contribution: 1 executor op, **2 sequential HTTP requests / 8 SELECTs**, after the page has already loaded the Card. Model Overview therefore has `5 + P + N` actual backend calls and `16 + P + N` domain statements; Data has `3 + P + D` calls and `14 + P + D` statements. Mock executor counts do not observe the hidden SDK request pair.

**Conventional fix:** return the completed artifact inventory alongside the already-authorized exact Card read for these page projections, using the manifest already read during hydration. Pass that result to the embedded Overview artifact panel. No second hydration, manifest query or object fetch is needed. A UID-based artifact operation is a useful smaller intermediate improvement (1 request / 2 SELECTs), but still repeats a manifest already loaded and is not the final minimum.

Target artifact contribution: **0 extra requests / 0 extra statements**. After fixing version pagination, Model is `4 + N` requests / `9 + N` domain statements; Data is `2 + D` requests / `7 + D` statements. Pin actual SDK transport calls for the complete route: one exact Card request, no second by-ref GET and no artifact GET, one completed-manifest statement total, and one blob fetch. Cover an empty manifest, completed files, denied files and exact-version identity so the optimization preserves authorization and integrity checks.

### UIPERF-001-7 — minor — optional names wait for unrelated slow telemetry

**Loaders:** `UI/src/lib/service-host.ts:139–150`; `UI/src/lib/subject-host.ts:42–48`.
**Name query/server:** `UI/src/lib/overview.ts:500–506`; `SERVER/components/cards/service.rs:322–328`.

Service waits for all telemetry as well as verification before issuing the optional name batch. Model waits for telemetry as well as drift before doing so. Names depend only on verification/drift and already-loaded relationships. A slow span percentile or Gateway aggregate therefore adds its full wait before the name request can start. Home already chains its name request directly from verification and demonstrates the intended schedule.

Current and target counts are identical: Service 4 Bifrost plus 0–1 name batch; Model 2 Bifrost plus 0–1 name batch. Current critical path is `max(evidence, telemetry) + names`; target is `max(evidence + names, telemetry)`.

**Conventional fix:** chain the single naming batch from the verification/drift promise and join its result with the independent telemetry promises at the end. Keep UID deduplication and do not add per-row reads. Pin a single name request with telemetry held pending; after resolving verification/drift, assert that naming has issued while telemetry is still blocked. This is a scheduling test, not a latency benchmark.

## Request and statement trace

### Shared transport and exact-Card work

- `nodeExecutor.run` uses `Promise.all` over requests (`UI/packages/ui/src/lib/node.ts:133–145`). Each op is independently transported; there is no batch HTTP endpoint.
- `cards.get_by_ref` → SDK GET `/v1/cards/by-ref` → `SERVER/components/cards/routes.rs:153–204` → `service::get_card_objects_by_ref:152–181`. Its six domain SELECTs are: exact Card row; inbound relationships; completed artifact manifest joined to uploads; owned binding IDs; drift-baseline status; Repository status. The last lookup returns no Repository for these kinds but still executes. It then reads and validates one immutable Card blob. Those unchanged server mechanics are counted, not independently reported as TASK-001 defects.
- Exact-row UUID/identity access is supported by the Card indexes above; inbound edges use `(data_tenant_id, target_uid)` in `20260601000018_card_relationships.sql:48–49`; artifact inventory has `(data_tenant_id, card_uid)` in `20260601000014_card_declaration_operations.sql:121–122` and joins uploads by their primary key; binding IDs use the owner index in `20260601000027_verification_bindings.sql:94–95`. Inbound edges and manifests enumerate one Card's collections without LIMIT. They are not newly introduced per-row calls. `verification_status` invokes one owner-ID query and one baseline query, not one per binding (`SERVER/components/cards/service.rs:599–610`).
- `cards.list` → GET `/v1/cards` → `routes.rs:379–399` → `service.rs:291–331` → `SQL/src/queries/cards/list.rs:96–126`: 1 SELECT plus 1 `SET LOCAL statement_timeout`, per page. Keyset predicate is `(created_at, card_uid) > (...)`; `LIMIT` is requested size + 1. Summary construction is a pure row map, not server N+1. New naming and Home family uses have the index/projection problems above.
- `cards.inventory` → GET `/v1/cards/inventory` → `routes.rs:431–438` → `service.rs:346–368` → `SQL/.../list.rs:152–191`: 2 SELECTs, no per-recent-Card reads.
- `bifrost.query` → SDK stream → `/v1/query` → `SERVER/query/routes.rs:458–467` → `SERVER/query/service.rs:212–245` → `state.bifrost.query_sql` → Oracle retained execution. One SQL statement per op, including statements containing UNION ALL or a JOIN. Existing distributed execution can have internal peer traffic; it is not a page-generated N+1 and is not counted as extra loader ops.

PostgreSQL tenant isolation is supplied by `TenantConn` and FORCE RLS, not omitted accidentally from the generated SQL: `20260601000006_cards.sql:104–109`, manifest and relationship migrations enable the same pattern. `push_visible` adds family or exact UUID object grants (`SQL/.../list.rs:286–298`). Do not “fix” these reads by adding a parallel manual tenant contract. Bifrost context binds the authenticated data tenant (`SERVER/query/service.rs:178–187`); UI SQL intentionally carries no caller-supplied tenant value.

Domain-statement totals, excluding transaction controls, connection/auth/catalog SQL and the separately identified listing `SET LOCAL` commands:

| Successful route | Domain SELECT/Bifrost statements now | Extra listing SET commands |
|---|---:|---:|
| Home with Services | `6 + N` | `1 + N` |
| Service Overview | `10 + P + N` | `P + N` |
| Model Overview | `16 + P + N` | `P + N` |
| Data Overview | `14 + P + D` | `P` |
| Versions/YAML | `6 + P` | `P` |

The same-context WeakMap in `UI/packages/ui/src/lib/cards.ts:61–71,160–175` means CardHeader, CardFacts and RelationshipList share one Card request. Do not count these panels as three requests. The SDK artifact reread is outside that memo. Parent layouts do not reread these data.

### Every task-owned Bifrost statement

All predicates use typed range binds with raw time columns (`>= from AND < to`), so time partition pruning remains available. These are creation-default physical layouts; tenant overrides and actual retained-file definitions must be checked through describe/profile before claiming measured pruning. No EXPLAIN/profile or scan-byte measurement was obtained in this read-only audit.

Physical definitions:

- `BIFROST/tables/traces/spans.rs:161–166`: hourly `start_time_unix_nano`.
- `BIFROST/tables/logs/records.rs:110–114`: hourly `time_unix_nano`.
- `BIFROST/tables/metrics/points.rs:200–210`: hourly `time_unix_nano`, additional metric-name/series lookup Blooms.
- `BIFROST/tables/gateway/calls.rs:204–207`: hourly `started_at`, additional `call_id` Bloom.
- `BIFROST/tables/verification/results.rs:67–84`: daily `ended_at`, additional result/execution/Verifier/binding/group Blooms.
- `BIFROST/tables/verification/execution_outputs.rs:55–58`: daily `ended_at`, additional result/execution Blooms.
- `BIFROST/tables/mod.rs:241–271`: all these attributed defaults Bloom Service name, subject name, workload UID, subject UID and Run ID; sort by environment, Service name, Service version, then descending time. UID predicates use Blooms, not an identity partition or a leading UID sort key. Verdict, status code, parent-span-null, severity and JSON substring predicates are residual predicates, not Bloom keys.

| Read and owner in `UI/src/lib/overview.ts` | Use / statements | Pruning, bound, exactness and projection assessment |
|---|---|---|
| `readVerification:125–189` | Home 1; Service 1 | Home uses 6h tenant-wide results deliberately: attention covers all failures, while workload summary rows are selected after grouping. Putting only the 12 Home Service UIDs in the base WHERE would incorrectly narrow attention. Service uses workload equality AND population subject IN before grouping. Daily ended-at pruning; Service UID/subject Blooms. Exact verdict FILTER counts and max timestamps. LIMIT is `20 + requested workload/subject/occurrence counts`; detail attention is limited after those summary rows. No pagination loop or per-binding read. SELECT * is over a fixed aggregate projection, not the raw payload table. |
| `readActivity:207–233` | Home 1, or 0 with no UIDs | 6h spans, raw time range, root-span predicate and workload IN. Hour pruning and workload Blooms; parent-null/status are residual. Exact request/error counts and percentile. Finite 12-Service population and finite date buckets bound output without LIMIT. Inner * is subject to relational projection pruning; no evidence that raw span payloads are returned. |
| `readObserved:247–260` | Home 1 | 1h spans across the tenant intentionally; hourly pruning, no identity filter because this is a tenant-wide summary. Finite time buckets plus whole range bound output. Exact count/error count/p95; no event rows transferred. |
| `readServiceTelemetry:315–322`, spans | Service 1 | 6h, workload equality, hour pruning and workload Bloom. Exact all-span and root-span percentiles, with root FILTER rather than a percentile derived from buckets. No LIMIT; subject groups are unbounded (UIPERF-001-1). Narrow aggregate result. |
| `readServiceTelemetry:323–326`, logs | Service 1 | 6h, workload equality, hour pruning and workload Bloom. Two exact counts in one row, distinguishing no logs from zero ERROR logs. Severity FILTER is residual. Bounded scalar output, no LIMIT needed. |
| `readServiceTelemetry:328–338`, Gateway | Service 1 | 6h started-at/workload predicates before UNNEST, hour pruning and workload Bloom. Per-call aggregation prevents one call/cost per usage entry; DECIMAL token/currency sums remain exact. Empty-usage calls survive. No LIMIT; subject/currency output is unbounded (UIPERF-001-1). |
| `readSubjectTelemetry:401–412` | Model 1 | Three table scans in **one statement**, not three requests. Each UNION branch has its own 6h raw time bound and subject UID equality, supporting hourly pruning plus subject Bloom. Three aggregate rows. Exact counts and span p95; no event over-fetch. |
| `readDrift:440–482` | Model 1; Data 0–1 | Both JOIN inputs have the 30d ended-at bounds. Model filters result subject UID; Data filters result Verifier UIDs, both Bloom-backed on results. Output joins by result_id, whose default Bloom exists. LIMIT 30 is after drift-text filtering and ordering. `to_json(o.output) LIKE '%"drift":%'` has no usable substring Bloom or sort key, serializes payloads for its residual test, and is broader than the subsequent requirements/detail/drift parse. It must not be described as an indexed drift predicate or as a 30-row scan. A selective output-side join/runtime filter may reduce work; the retained engine explicitly supports join dynamic filters (`BIFROST/oracle/live.rs:438,617–645,728`). Without an execution plan this audit does not assert a full tenant-month output scan or assign that hypothetical scan as a confirmed defect. Returned full outputs can include unrelated steps and requirements; a future narrow projection should be justified against actual scan/profile evidence rather than an invented JSON index. |

Home's two spans reads have different horizons/populations (1h all spans versus 6h selected workload roots), so they are not identical reads. Service telemetry's sources are distinct tables. Model telemetry uses UNION ALL already. No task-owned loader follows Bifrost result pages, fetches a Card per binding, or fetches an owner Service per drift window. Bounded record shaping in `keyed`, verdict maps, trend arrays and presentation formatters adds no requests. Drift's final JSON parsing is recorded-payload extraction, not browser judging; its residual filter caveat is documented above.

### Forms, BFF, navigation and shared library coverage

- Home has no task-owned write form after revision 4. Actions navigate to exact Verify filters or Query SQL/binds; this task does not execute either destination's loader. No automatic action-row requests occur.
- Service/Model/Data overview components, ServiceDeclared, VersionList and Vitals render supplied data. Exact-version/component/relationship links and tab changes issue only their destination route load. SubjectOverview reverses up to 30 drift outputs and groups feature series for display, without fetching pages. Service's unbounded additional-subject rendering is covered by UIPERF-001-1.
- `UI/src/routes/t/[tenantKey]/cards/artifact/+server.ts:14–29` plans one exact UID/path download through `SERVER/components/storage/routes.rs:518–537`. Planning authorizes, reads the Card row and manifest (2 SELECTs), and returns a download plan. External storage gets a redirect; local storage is streamed from one subsequent GET, not buffered into a complete file. For a scoped reader, `download_local_blob:614–634` rechecks completed-file visibility (2 SELECTs); that is authorization at a second request boundary, not a redundant page enumeration. It does not loop over artifacts. No avoidable BFF-to-BFF hop was found.
- `UI/packages/ui/src/lib/contract.ts` adds only the inventory operation type. `node.ts:99–100` sends it once; `mcp.ts` adds it to the existing forwarded operation mapping and does not expand it per kind. The task's shared CardFacts, CardHeader, Panel and RelationshipList changes add presentation/labels/description only, with no new fetching, pagination, subscriptions or browser aggregation over remote pages. `cards-host.ts` adds tab definitions; its URL helper is pure. The executor still dispatches each op separately.
- No layout loader was added or changed by TASK-001. Existing root and tenant layouts are covered in the count convention above. TASK-003 Charts forms/actions and TASK-007 Query execution are intentionally excluded even though the integrated file contains them.

## Already-optimal paths

- Home scheduling starts inventory, Observe and Services together; verification/activity start when Services arrive, and names start when verification arrives.
- Home activity batches all shown workload UIDs in one query and skips that query when the UID set is empty.
- Home verification combines attention and Service verdict summaries with one grouping-set statement.
- CardFacts, RelationshipList and YAML reuse the exact Card read within a load context; no duplicate panel read.
- Service verification combines subject and binding-occurrence verdicts with attention in one population-scoped query.
- Service logs read exact total/error counts in one bounded aggregate row.
- Service Gateway retains exact call/token/currency semantics in one source scan; its result cardinality still needs UIPERF-001-1.
- Model telemetry combines spans/logs/metrics into one UNION ALL request with a separate time/subject predicate on every branch.
- Data skips telemetry entirely and skips drift when no baseline-reader Verifier exists.
- Verifier naming deduplicates UIDs and issues one listing, with no retries/page chasing after refused or truncated naming; its index expression still needs UIPERF-001-2.
- Artifact bytes stream or redirect through the standard authorized download plan, with no per-file enumeration during page load.
- Exact navigation, copy controls and the changed shared presentation components add no backend requests.

## Verification needed to close findings

The existing overview-count test at `UI/src/lib/ui-pages.test.ts:2394` calls the Home route but invokes Service/Model/Data section helpers directly (`:2471` for Service). It proves the fixed Bifrost/name operation counts, not whole-detail-route request counts, eager version pages, actual artifact SDK transport, PostgreSQL statement counts, result cardinality or index use. The exact-p95/multicurrency integration evidence remains valuable; no benchmark is required or proposed.

Close with full-route request recording, actual SDK HTTP recording for artifacts, statement recording for inventory/listing, bounded high-cardinality functional cases, and focused real-database index-plan checks. Pin counts and request start order as specified for each finding; a new helper-only fixed-count assertion cannot close the hidden SDK or header-loop defects.

**Severity totals: blocking 6; minor 1.**
Report: `changes/active/wyrd-ui-refresh/review/ui-performance-audit/TASK-001.md`.
