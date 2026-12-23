# TASK-005 Gateway performance audit

Audited checkout: c6185ce98fd8d77e5b87d892095487cc3d937009.
Ownership diff: 28ea4cf1ee928092321dd65002906810c8a837c6 → d2b87ea153f82be189d8532e2d4bd497cbc58010 (`d2b87ea153^1 d2b87ea153`).

Result: optimization is incomplete. Eight blocking findings; zero minor findings.
This is a source audit, not an implementation or an acceptance review of other tasks.
No source/test changes or runtime tests were made. Counts below follow the production
call paths; they are not measured latency claims. CodeGraph was used before tracing
the loaders, executor, handlers and query owners. Raw line reads filled omissions in
its results.

## Accounting and summary

“Calls” means UI-server → Rust HTTP requests, counting each executor operation
separately. `nodeExecutor.run` uses `Promise.all`, not a server batch. “Statements”
means domain SQL executions, including Bifrost queries, excluding transaction binding,
BEGIN/COMMIT, authentication/session infrastructure and asynchronous audit delivery.
Each ordinary Gateway SQL transaction additionally pays its tenant-binding/open and
commit round trips. None of the listed reads waits for an audit insert.

All page reads start concurrently. A governance save first GETs governance, then
PUTs it, then refreshes the page. Successful enhanced form updates also invalidate
layouts. `P` is retained tenant price versions, including inactive history; `K` is
managed credentials needing preparation on a cold snapshot.

| Loader/interaction | Calls now | Target | SQL issues | Finding ids |
|---|---:|---:|---|---|
| Gateway Overview; range/deployment change | 4: 2 REST + 2 query | 2: bounded administration view + one aggregate | 3 statements warm; two evidence scans; deployment not layout-covered | UIPERF-005-1, UIPERF-005-2, UIPERF-005-5, UIPERF-005-6 |
| Gateway Deployments | 4 REST | 1 bounded joined administration view | 3 statements warm; unbounded deployments/credentials; policy documents over-read | UIPERF-005-3, UIPERF-005-5, UIPERF-005-6 |
| Gateway Controls | 8: 7 REST + 1 query | 3 page calls: administration view, principal choices, monthly count; roles reused from layout | 8 PostgreSQL + 1 Bifrost warm; repeated policy row, discarded directory counts and role member counts | UIPERF-005-3, UIPERF-005-5, UIPERF-005-6, UIPERF-005-8 |
| Gateway Pricing | 3 REST | 1 bounded administration view; one bounded history read when requested | 3 statements warm; all retained history fetched and sorted locally | UIPERF-005-3, UIPERF-005-5, UIPERF-005-6 |
| Limits/budgets save | 2 sequential REST, then Controls' 8 | 1 section mutation, then Controls' 3 | GET 2 + PUT `P+6`, then warm refresh and page reads | UIPERF-005-3, UIPERF-005-4, UIPERF-005-6 |
| Add/remove price override | 2 sequential REST, then Pricing's 3 | 1 model mutation, then one bounded Pricing view | Same `P+8` before warm refresh; all historical versions rewritten | UIPERF-005-3, UIPERF-005-4 |
| Fallback/capture save | 1 REST, then Controls' 8 | 1 REST, then Controls' 3 | 3 mutation statements (2 if capture unchanged), then warm refresh and page reads | UIPERF-005-5, UIPERF-005-6 |
| Secrets load, including Gateway credential return journey | 5 REST (2 Gateway + 3 other owners) | 4 REST (1 Gateway + same 3 owners) | Gateway slice: 2 unbounded statements and application-side join | UIPERF-005-7 |
| Admin layout during full load/invalidation, unchanged dependency | 3 REST | 3 retained for this audit; share its roles result with Controls | 5 statements: two directory list/count pairs + role listing | UIPERF-005-6 addresses the new duplicate only |

Targets are combined remediation budgets, not independent savings to add together.
Paging/search and explicit history requests each get one bounded read; do not fetch
every page to reconstruct an unbounded list. No target changes the exact aggregate
or retained-history requirements.

For a full Settings render, add the unchanged admin layout's three calls to each
page count: Overview 7, Deployments 7, Controls 11, Pricing 6, Secrets 8. Its five
domain statements make the Gateway totals 8, 8, 14 and 8 respectively with warm
status. The unchanged tenant layout also calls `/auth/browser/session` and
`/principals/me` for a browser session; hook-level session resolution is outside these
page counts. These shared identity calls are not attributed to TASK-005. Within-tenant
navigation can retain layouts; full loads and successful form invalidation cannot
be assessed using the isolated page test alone.

## Ranked findings

### UIPERF-005-1 — blocking — Overview scans the same evidence twice

Locations: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/gateway.ts:61`, `:72`, `:79`,
`:194`; Gateway `+page.server.ts:72`; server query ingress
`crates/wyrd/wyrd-server/src/query/routes.rs:458` and `query/service.rs:212`.

Every Overview load submits two independent `bifrost.query` operations against the
same tenant, time range and optional deployment: one grouped call aggregate and
one usage aggregate. Both scan the `usage` column. That is **2 HTTP requests / 2
Bifrost statements / 2 logical source scans**, even though they start concurrently.
At high call volume, the second query repeats evidence reads, tail discovery and
admission work. `max_rows=5000` bounds collected output, not the evidence examined
by either aggregate.

Use one SQL aggregate path: derive the three token totals per original call, keeping
exactly one row per call, then aggregate that relation into the required grouping
sets. Keep exact DECIMAL sums and exact percentiles; a raw usage expansion must not
multiply call counts, costs or percentile inputs. Compute percentiles only for the
groups actually displayed: current SQL also calculates both percentiles for currency
groups whose latency fields `shapeOverview` discards (`gateway.ts:153`, `:177`).

Target: **1 query request / 1 Bifrost statement / 1 logical calls scan**, reducing
the current whole-page four calls to three before UIPERF-005-6, or two after it.
Pin this with the loader request count and an executed-plan scan-count assertion,
plus rows with empty/multiple usage dimensions, multiple currencies, refusals and
known interpolated p50/p95. The current `gateway.test.ts:82` explicitly expects two
operations; one executor invocation is not the target.

### UIPERF-005-2 — blocking — Deployment filtering lacks physical pruning coverage

Locations: `src/lib/gateway.ts:63` relative to the UI root;
`crates/vala/vala-bifrost-redux/src/tables/gateway/calls.rs:204`;
`crates/vala/vala-bifrost-redux/src/tables/mod.rs:154`, `:241`, `:257`.

Selecting one deployment adds `requested_model['deployment'] = $3` to both scans.
The table declares hourly `started_at` partitions; sort keys are environment,
Service name/version, then descending time. Blooms cover Service name, subject
name, workload/subject UID, Run ID and call ID. **None covers requested deployment.**
Thus two current statements can inspect all deployments' files in the selected
hours to show one deployment. Ordinary file statistics may help opportunistically;
there is no declared deployment clustering/Bloom guarantee. Time predicates are
direct and partition-compatible; this finding concerns the extra selective filter.

Declare physical coverage for the exact deployment key used by the query: a scalar
deployment sort/Bloom key, with the query targeting that same field. If nested fields
are not supported by the layout owner, expose the canonical scalar at the table owner
rather than claiming that a Bloom on the struct covers this expression. Preserve
the global Overview, which legitimately reads all deployments. No Service/Card filter
should be invented for a tenant-wide Gateway screen.

Calls/statements remain **2/2 → 2/2** for this fix alone, **1/1** with finding 1;
target selected-deployment files/row groups only after time pruning. Test with mixed
deployments in the same hours, assert the request count stays constant, and inspect
the executed scan/pruning counters and retained file layout. A SQL-string assertion
that `$3` is bound does not prove pruning. Existing retained files keep their original
layout and need the owner's normal rewrite lifecycle before this benefit applies.

### UIPERF-005-3 — blocking — New pages fetch unbounded configuration and price history

Locations: Gateway `+page.server.ts:61`, `:85`, `:110`; `Pricing.svelte:27`, `:33`,
`:38`; server `components/gateway/service.rs:416`, `:642`, `:780`, `:1381`;
SQL owner `crates/wyrd/wyrd-sql/src/queries/gateway.rs:122`, `:165`, `:184`.

The new UI lists every deployment and, for Controls/Pricing, fetches every retained
pricing version. Pricing repeatedly filters and sorts the full history per model
to draw an override marker and an opened model's history. Controls only needs a
currency and its policy, yet receives the same price history. Status also enumerates
models from all pricing history and selects analytics/enforcement prices for each.
There is no SQL LIMIT or key restriction on those lists; inactive versions are
deliberately retained indefinitely. These are fixed request counts with unbounded
row, JSON, memory and sorting costs, not bounded reads.

Current Pricing: **3 HTTP / 3 SQL warm**, including one all-history SELECT; Controls:
**8 HTTP / 9 statements warm**. A cold status adds the complete snapshot SELECT,
including another aggregation of pricing history. The pricing primary key is
`(data_tenant_id, deployment, model, version)` in migration
`20260924000000_gateway_administration.sql:117`; it scopes tenant/model lookups but
does not satisfy `ORDER BY deployment, model, effective_at`. Deployment/credential
primary keys in that migration (`:39`, `:74`) support tenant/name order but do not
bound the amount returned.

Serve bounded, ordered listing projections with current price/override summaries;
request one model's bounded version history only when needed. Keep history durable,
without transmitting it to change a budget or limit. Use keyset pagination and an
index matching the history predicate/order, e.g. tenant, deployment, model,
effective_at plus version as a tie-breaker. Status projections for these pages must
also be bounded or limited to required fields, preserving the existing full machine
status contract. Do not simply put LIMIT on history and silently lose active prices.

Target with finding 6: **1 HTTP / 1 listing statement** for Pricing or Deployments;
one extra **1 HTTP / 1 indexed statement** for an explicitly requested history page.
Controls reads no historical price entries. Test fixed request/statement counts and
bounded returned rows with many inactive versions and more than one listing page;
assert model filters, stable cursors and server ordering. No fetch-all-pages loop.

### UIPERF-005-4 — blocking — A section save performs one sequential upsert per retained price

Locations: Gateway `+page.server.ts:126`, `:155`, `:162`, `:201`, `:216`;
server `components/gateway/service.rs:610`, `:1311`, `:1352`;
SQL owner `queries/gateway.rs:173`, `:465`, `:509`.

The UI GETs all governance/pricing, edits one section, then PUTs the whole document.
`replace_governance` awaits `upsert_gateway_pricing` for **every retained version**,
including unchanged ones. This unchanged loop is in scope because the new forms
invoke it and the task changed `put_governance`. Saving an RPM limit therefore
rewrites pricing history while holding the single tenant policy lock.

Exact domain count before post-commit warming: GET = **2 statements**; PUT = ensure
policy row + lock policy + read pricing + **P upserts** + update policy + reload
policy/pricing = **P+6 statements**. Total **2 sequential HTTP / P+8 statements**,
before the page reload. At P=1000, that is 1008 statements before warming or rendering.
The conflict lookup is already indexed by the pricing primary key; the defect is
the statement-per-entry loop and whole-document mutation, not a missing conflict
index. Every upsert also fires snapshot notification triggers declared in
`20261023000000_gateway_snapshot_notify.sql:31`.

Use server-owned section/model mutations so a limit/budget save changes only that
section and a price save changes only the named model/version. For full-policy
replacement, validate/merge once and use one bulk `INSERT ... SELECT` from a bound
recordset/UNNEST with `ON CONFLICT`, updating only changed rows. Preserve immutable
version content, omitted-version retirement, locking and atomicity. Reuse the
mutation result instead of re-reading the same policy/pricing for its response.

Target: **1 mutation HTTP**, a constant domain-statement budget: at most **3** for
limits/budgets (ensure, lock/read required policy, update), at most **5** for a price
mutation (including required version validation and one set-based write). Full
replacement must also have constant statement count. Post-commit warming is separate
below. Test saves with P=0, 1 and 1000, pin the same statement budget and zero price
writes for a limit-only edit; assert retained history and immutability still hold.

### UIPERF-005-5 — blocking — Cold status prepares every inference secret on the UI path

Locations: Gateway `+page.server.ts:62`, `:72`, `:80`, `:92`, `:110`;
server `components/gateway/service.rs:789`, `:1189`, `:1201`, `:1262`;
`components/gateway/catalog.rs:121`.

Every Gateway tab calls the new status handler. A warm snapshot is memory-only.
A cold snapshot calls `load_snapshot`, reads the complete runtime configuration,
then awaits `credential_snapshot` in a loop. Each managed credential opens its
envelope through KMS. With a remote backend, a status read can therefore add **K
serial remote operations** just to display health, prices or budgets. A pinned
catalog miss adds one indexed catalog SELECT; the public catalog source is not
fetched by this request. This is not an assertion that warm status always hits KMS.

Current status request: **1 HTTP**, **0 SQL warm**, or **1 snapshot SELECT + 0/1
catalog SELECT + K credential preparations cold**. KMS operations may themselves
have backend-specific costs; they are additional to the UI HTTP counts. It makes
a quiet tenant's first admin visit dependent on the number and availability of
inference keys. Post-write `warm` also reaches this path, so writes pay it again.

Serve the administrative projection without preparing inference credentials:
read bounded configuration/current prices and use the existing health/usage owners
for facts already held, retaining unknown states where facts are unavailable.
Inference snapshot preparation remains with its runtime owner. Do not resolve
secrets for an admin display and do not mask unavailable values as healthy.

Target: **1 status/admin-view request, 0 KMS operations**, at most **1 bounded
configuration statement plus 1 indexed pinned-catalog lookup cold**, zero
configuration SQL when an adequate snapshot is already held. Pin outbound KMS
count at zero for UI status with 1 and many managed keys, including an unavailable
KMS; separately assert recording, cooldown, price and unknown quota facts.

### UIPERF-005-6 — blocking — Gateway loads duplicate policy/configuration and layout reads

Locations: Gateway `+page.server.ts:61`, `:76`, `:85`, `:91`, `:110`;
unchanged admin `+layout.server.ts:16`; server `service.rs:553`, `:642`, `:730`,
`:1381`; SQL `queries/gateway.rs:150`; roles handler
`components/principals/access.rs:86`, SQL `queries/auth/roles.rs:58`.

Controls separately GETs governance, fallback and capture. All three read the same
`gateway_policies` row and all three columns; governance additionally reads pricing.
Controls also repeats the layout's identical `GET /access/roles`. That endpoint
computes exact member counts for every role, but Controls keeps only role names.
The layout's copy keeps only the number of roles. Parallel execution does not
remove duplicate pool acquisition, statements, member aggregation or serialization.

Controls currently costs **8 page HTTP / 9 statements**, or **11 HTTP / 14 statements
with admin layout**. Two policy SELECTs and one role SELECT are redundant even before
consolidating the other Gateway reads. Cold status can duplicate configuration yet
again. Overview fetches full status but returns only recording health; Deployments
discards status prices/quotas and Pricing discards its quota/recording details.

Use one bounded, server-owned administration projection per tab, assembling the
required configuration in **one SQL statement** and attaching only needed in-memory
health facts. Do not call existing leaf HTTP handlers internally to assemble it.
Expose/reuse the layout's roles result for Controls instead of requesting it twice;
the directory choices need a names-only projection, not role member counts. Keep
the layout dependency within its current permission/error boundaries.

Target: Overview **2 calls / 2 statements** with finding 1; Deployments and Pricing
**1 call / 1 listing statement** warm; Controls **3 page calls / 3 statements**
(administration, principal choices, monthly count). With the existing layout this
is **6 calls**, and roles requested once across the render. These budgets exclude
separately requested history pages and cold pinned-catalog lookup. Extend tests to
execute layout plus page, count actual HTTP/SQL calls, and pin one policy read and
one roles request. Current isolated-page mocks cannot catch layout duplication.

### UIPERF-005-7 — blocking — Secrets downloads deployments to join credential usage locally

Locations: Secrets `+page.server.ts:139`, `:145`;
server `components/gateway/service.rs:165`, `:416`;
SQL `queries/gateway.rs:58`, `:122`.

The task adds a complete deployment GET alongside the existing credential GET,
then filters every deployment for every credential. The UI only needs deployment
names attached to each key, but receives complete deployment documents and performs
O(credentials × deployments) matching. This is **2 Gateway HTTP / 2 statements**,
five total page calls; both Gateway lists are unbounded. It is not a per-row HTTP
fan-out, but it still violates the joined-listing target.

Return a bounded credential inventory with deployment-name usage from one tenant
LEFT JOIN/aggregation. The existing deployment index
`(data_tenant_id, credential_name, credential_provider)` in migration
`20260924000000_gateway_administration.sql:81` covers that join; credential PK is
tenant/name (`:39`). Select redacted credential metadata and deployment names only,
and preserve the existing key visibility/error behavior.

Target: **1 Gateway HTTP / 1 SQL statement**, four total page calls; no per-key
requests or deployment-document download. Test the real joined listing's statement
count with multiple credentials, shared credentials, unused keys and tenant
neighbors; pin one Gateway HTTP call in the Secrets loader and bounded page size.
The other three Secrets owners and their pre-existing mutations belong to their
own scope and are not new findings here.

### UIPERF-005-8 — blocking — Controls uses the full principal directory for names only

Locations: Gateway `+page.server.ts:43`, `:90`;
server `components/principals/routes.rs:800`, `:842`, `:845`;
SQL `queries/auth/principal_directory.rs:50`, `:100`, `:110`.

The new choice loader requests `/principals?limit=200` and retains only ID/label.
The existing endpoint issues a list statement with per-principal role aggregation
and identity enrichment, followed by an exact status-count statement over all
matching tenant principals. Counts, roles, authentication and restrictions are
discarded. The 200-row bound does not bound the count scan. The returned next cursor
is ignored, so loading more pages would add costs while still being the wrong
pattern for choosing a principal.

Current: **1 HTTP / 2 sequential statements** on every Controls load; no per-row
HTTP, but correlated work inside the list statement. Tenant predicates are present.
Migration `20260601000001_auth.sql:17`, `:78` provides tenant/id unique indexes and
tenant-active indexes (`:35`, `:105`); these do not make an exact count of every
active/suspended principal constant-time.

Use one bounded ID/label choice query, with server search/keyset paging and batch
resolution of already-selected IDs by indexed key (`id = ANY($1)` under the tenant
boundary). Do not compute counts or roles for this use. Keep a single page request
per user search/page interaction, not a startup pagination loop.

Target: **1 HTTP / 1 statement per choices page**, no directory-count statement;
selected-ID resolution, if needed, is one batch rather than one call per row.
Pin request and statement counts with more than 200 principals, a selected ID beyond
the first page, suspended entries and a tenant neighbor. Assert the response contains
only choice fields and the next cursor.

## Statement and coverage ledger

UI paths below are relative to `crates/wyrd/wyrd-server/wyrd-ui/`. Server paths are
relative to `crates/wyrd/wyrd-server/src/`; SQL paths to `crates/wyrd/wyrd-sql/`.

| Statement/path | Tenant, bounds, projection and physical coverage |
|---|---|
| Overview call aggregate, `src/lib/gateway.ts:66` | Tenant supplied by authenticated query context, not a caller-supplied SQL tenant literal. Direct `started_at >= from AND started_at < to`, 24h/7d/30d, at most 720 hourly partitions. No SQL LIMIT; SDK collector ceiling 5000 output rows. Counts and exact `percentile_cont`; costs DECIMAL(38,12). Only analytical columns selected. Group cardinality can exceed the collector ceiling; this yields a refusal, not valid pagination. Hour pruning declared at `tables/gateway/calls.rs:207`; deployment expression uncovered as finding 2. |
| Overview token aggregate, `gateway.ts:78` | Same tenant/time/deployment predicates; UNNEST then exact DECIMAL(38,0) SUM, three token dimensions and unit filter. Those post-UNNEST predicates cannot prune source files. No SQL LIMIT; 5000 collected rows. Repeated source scan covered by finding 1. |
| Monthly unpriced count, `gateway.ts:97` | One statement, one output row, current UTC month start to now, at most 744 hourly partitions. Count FILTER intentionally retains the `usage IS NOT NULL` test above the scan, avoiding the documented list pushdown failure. No deployment filter because the budget fact is tenant-wide. No LIMIT needed for a scalar count; max_rows=1 is an output bound. Exact count necessarily examines matching call evidence; not a missing-index finding. |
| Deployments/credentials, `queries/gateway.rs:58`, `:122` | One SELECT each, RLS through TenantConn; tenant/name PKs support order. No LIMIT; credential response excludes ciphertext. Full deployment documents excessive for Secrets. Findings 3/7. |
| Policies, `queries/gateway.rs:150` | One tenant row, no LIMIT needed; PK tenant at migration `20260924000000_gateway_administration.sql:95`, forced RLS at `:106`. Reads all three documents even when caller needs one. Controls executes it three times. |
| Governance read, `service.rs:1381` | Two sequential SELECTs: policy and all retained pricing. Tenant RLS; no price LIMIT/model filter. Pricing ordering not fully covered by PK. Findings 3/6. |
| Status cold snapshot, `queries/gateway.rs:184` | One statement with JSON aggregates over all deployments, credentials and pricing, plus three scalar policy subqueries. Tenant RLS applies to every subquery. No list bounds; ciphertext required for runtime snapshot but unnecessary for an administration-only read. Findings 3/5. |
| Pinned catalog, `queries/platform/gateway_prices.rs:75` | One optional cold SELECT by `revision=$1`, unique PK, one row maximum; all four columns used for parsing. Deployment-wide public data deliberately uses operator pool, not tenant predicate. Migration `20261125005000_gateway_price_catalogs.sql:11` defines PK; `:18` fetched_at index is for background latest-revision selection. Refresh INSERT/latest SELECT are background, not additional page requests. |
| Governance mutation, `queries/gateway.rs:135`, `:143`, `:156`, `:173` | TenantConn/RLS; insert supplies tenant, upsert conflict uses full tenant/model/version PK. Ensure + lock + pricing read + P writes + policy update + two reload reads. No index-defeating concatenated key expression. Finding 4. |
| Fallback/capture mutation, `service.rs:522`, `:685` | Ensure row + SELECT FOR UPDATE + UPDATE = three statements; unchanged capture skips UPDATE. Tenant PK/RLS, one row. Shared owner, no per-rule write loop. Subsequent warm/reload work remains separate. |
| Post-write warm, `service.rs:855`, `:941` | Normally one snapshot SELECT; retries up to three times if installation races, then usage sync. Sync owner `components/gateway/usage.rs:650` → `queries/gateway_admission.rs:215`: five mandatory statements (two prunes, three reads), plus up to three bulk writes when windows/concurrency/entries exist. Thus normal successful warm adds 6–9 domain statements, plus optional pinned-catalog SELECT and KMS work. This pre-existing refresh SQL is not independently blamed as a TASK-005 query rewrite; its contribution to the new forms' total is not hidden. |
| Controls principals, `queries/auth/principal_directory.rs:100`, `:110` | Tenant filters; list `id > cursor ORDER BY id LIMIT 201`; count ignores cursor/limit. UI drops count, enrichments and cursor. Finding 8. |
| Controls/layout roles, `queries/auth/roles.rs:58` | Explicit tenant predicate, tenant/name unique index from auth migration `:59`, ORDER BY name, no LIMIT. Exact correlated member counts and permissions/description returned although new caller keeps names only; identical endpoint called by layout. Finding 6. |

Trace: `loadOverview/loadUnpricedMonth` → `nodeExecutor` (`packages/ui/src/lib/node.ts:62`,
`:134`) → SDK Bifrost stream → `POST /v1/query` (`wyrd-client/src/bifrost/query.rs:217`)
→ `query/routes.rs:458` → `query/service.rs:212` → authenticated Gate/Oracle tenant
query context → the three SQL texts above. REST reads go through `server/admin.ts:13`
→ session API → Gateway routes (`routes.rs:348`, `:578`, `:719`, `:782`, `:817`,
`:849`, `:912`, `:944`) → GatewayAdministration → named SQL owners. No new `+server.ts`
BFF relay or extra browser-to-BFF fetch layer was introduced by this task.

Changed UI coverage: all Gateway loader branches and six actions; `Overview.svelte`,
`Deployments.svelte`, `Controls.svelte`, `Pricing.svelte`, page composition;
Secrets loader delta, credential links/highlight; Settings layout navigation delta;
all `gateway.ts` functions and `LineChart.svelte`; CSS/icon deltas and the two test
files. No `packages/ui/src/lib/**` file, layout loader or BFF route was changed in
this task's diff. The shared executor/layouts were inspected as dependencies, not
assigned other tasks' defects. No new loop calls Card registry APIs or pages through
Bifrost results. Pure shaping in `shapeOverview` combines already-grouped answers;
it does not recompute exact percentiles from buckets. Pricing's history filtering
and sorting and Secrets' usage join are the over-fetching exceptions identified above.

## Already-optimal paths and aspects

- Monthly unpriced-count loader: one concurrent query, one scalar answer, tenant/time scoped, exact aggregate; no per-budget requests.
- Fallback/capture form submission: one mutation HTTP call independent of number of rules; the write itself uses the shared tenant policy lock. Post-save reload defects are listed separately.
- Gateway client-side draft editing, validation and discard: zero backend calls; Save is explicit.
- Deployment and price detail selection: existing loaded data plus URL state; the server loader tracks tab/range/deployment, not the `d`/`model` detail parameter, so no separate detail-fetch loop is introduced.
- Shared formatting, model/credential conversion and `LineChart`: zero backend calls; Gateway timelines have 24, 28 or 30 points per series.
- Pinned price revision lookup: one unique indexed key read on miss, zero while held; no catalog-source HTTP fetch on page load.

Final count: **8 blocking, 0 minor**.
Report: changes/active/wyrd-ui-refresh/review/ui-performance-audit/TASK-005.md
