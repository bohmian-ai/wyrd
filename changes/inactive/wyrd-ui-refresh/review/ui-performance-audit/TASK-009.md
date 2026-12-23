# TASK-009 UI performance audit

Audit target: detached integrated checkout `c6185ce98fd8d77e5b87d892095487cc3d937009`. Ownership determined by `git diff 6f13dfc333^1 6f13dfc333`. Source inspection only; no application, database, benchmark or test execution. CodeGraph was used before following the loader, HTTP and query owners; direct source inspection filled its TypeScript coverage gaps. All locations below are current checkout locations. No implementation changes were made.

Result: **3 blocking findings, 0 minor findings** under implementation-plan.md:392–399 and the maintainer's bounded-query requirement. There is no HTTP N+1. The defects are an unbounded catalog listing, avoidable reads after each form submission, and redundant statements inside each mutation.

## Summary

Counts in the table are TASK-009 backend HTTP calls and domain SQL statements, excluding unchanged authentication and shared layouts. A call to `BrowserSession.api` is one HTTP request; this page uses no nodeExecutor operation. “Target” combines the findings, without removing authorization or tenant binding.

| Loader/interaction | Calls now | Target | SQL issues | Finding ids |
| --- | --- | --- | --- | --- |
| Expiration page load, cold or warm | 1 GET; 1 SELECT | 1 GET; 1 bounded joined SELECT per page | No LIMIT/cursor; active tenant registry fetched in full before eligibility filtering | UIPERF-009-1 |
| Set horizon, successful HTML form submission including render | 2 sequential calls: PUT then list GET; 3 domain statements | 1 PUT; 1 atomic mutation statement; update returned row | Registration/policy SELECT then INSERT SELECT revisits registration; subsequent unbounded listing | UIPERF-009-1, UIPERF-009-2, UIPERF-009-3 |
| Clear horizon, successful HTML form submission including render | 2 sequential calls: DELETE then list GET; 3 domain statements | 1 DELETE; 1 atomic mutation statement; update returned row | Registration/policy SELECT then DELETE; subsequent unbounded listing | UIPERF-009-1, UIPERF-009-2, UIPERF-009-3 |
| Form validation failure in BFF | 0 mutation calls, then 1 list GET for HTML render; 1 domain statement | 0 backend calls for enhanced form validation | Full listing despite no mutation | UIPERF-009-2 |
| Server-refused set/clear | 1 mutation call, then 1 list GET; 1–2 domain statements depending on refusal | 1 mutation call, no list GET; 0–1 domain statement | RBAC denies before policy SQL; missing/unsupported/invalid horizon may perform registration SELECT | UIPERF-009-2 |
| Admin Settings navigation addition | 0 incremental calls | 0 | Existing layout calls remain other owners' work | — |
| Shared UI library change | 0 | 0 | Only generated problem examples changed; no shared function added or changed | — |

### Complete request flow and shared costs

`settings/(admin)/expiration/+page.server.ts:21–25` → `src/lib/server/admin.ts:19,12–15` → `BrowserSession.api` (`src/lib/server/auth/browser-sessions.ts:171–177`) → its direct server fetch (`:48–64`) → `/v1/bifrost/expiration` → `bifrost/expiration.rs:104–140` → `policies::list_registered` → `vala-sql/src/queries/table_expiration.rs:29–46`. The router is registered through `bifrost/routes.rs:24` and `bifrost/expiration.rs:34–37`.

Set and clear use the same helper and direct server fetch with `/v1/bifrost/tables/{namespace}/{name}/expiration`: page actions `:44–57` → handlers `expiration.rs:263–302` / `:350–383` → `get_registered` followed by `put` / `clear`. No BFF proxy calls another BFF route. Browser → SvelteKit → Rust is the required credential boundary, with one backend hop per call.

For a production browser session, a full page document additionally incurs **6 unchanged backend calls**: hook session resolution (1), tenant layout session enumeration and identity (2), admin layout directory/role counts (3). Thus cold load totals **7 backend calls**; a successful native form POST rendering the whole document totals **8**, including the mutation. A warm navigation with reusable layouts costs **2** (hook + page GET). An enhanced mutation retaining layouts and consuming its response can cost **2** (hook + mutation).

Sources: `src/hooks.server.ts:45–55`; `browser-sessions.ts:330–348,382–404`; tenant `+layout.server.ts:25–32`; admin `+layout.server.ts:16–20`. The hook finishes first. Tenant layout's two reads are concurrent; admin layout's three reads are concurrent. The page does not await `parent()`, so it introduces no layout-to-page waterfall. The mutation must finish before HTML load functions rerun. Shared layout/query defects are not attributed to TASK-009, and their server SQL is outside this task's changed owners. The hook's tenant-specific session read and layout's all-session enumeration overlap in information but have distinct purposes; they are recorded, not filed here.

SQL counts above count application statements. Each policy request also uses the unchanged TenantConn boundary: `vala-sql/src/postgres.rs:161–168` → `wyrd-sql/src/tenant_conn.rs:51–53,103–107`. Its begin exchange contains tenant `set_config` plus BEGIN; writes COMMIT (`:71–72`), and dropped read transactions roll back. Including these, a list request executes **4 statements** (binding, BEGIN, SELECT, ROLLBACK), and a successful current mutation **5** (binding, BEGIN, SELECT, DML, COMMIT). A successful form's expiration work therefore totals **9 statements**, targeting **4** after findings 2 and 3. These exclude shared authentication SQL, pool health checks, and asynchronous audit persistence; they are source-derived budgets, not wire measurements.

## Ranked findings

### UIPERF-009-1 — blocking — Expiration listing and DOM grow with the entire tenant registry

**Locations:** loader `src/routes/t/[tenantKey]/settings/(admin)/expiration/+page.server.ts:21–25`; renderer `+page.svelte:47–78`; server `crates/wyrd/wyrd-server/src/bifrost/expiration.rs:122–139`; query `crates/vala/vala-sql/src/queries/table_expiration.rs:34–43`.

**Current cost:** 1 HTTP request / 1 SELECT per page load, with no row bound. The query fetches every active registered table and policy, then the handler drops retained/unrecognized tables in Rust. The UI renders every eligible table, including inputs and potentially two forms per row. No pagination contract, SQL LIMIT or UI continuation exists. Every successful set/clear repeats this full listing.

**Scale consequence:** database work, decoding, response size, SSR work and browser DOM grow with all active tenant tables. The join avoids N+1 but does not satisfy bounded reads. The list also visits inactive registration entries when using the tenant/FQN index because status is a residual predicate. No arbitrary tenant table cap is established by this task.

**Conventional fix:** keep the joined listing, add bounded keyset pagination by FQN and a server maximum page size, and render only that page with a next cursor. Apply eligibility before the page limit using the canonical declaration owner's dataset range and finite eligible built-in names; do not fetch all rows or walk pages to filter/sort in the UI. Preserve the deployment declaration projection. Use the existing tenant/FQN index for seeks and add an active-row partial index on `(data_tenant_id, fqn) WHERE status = 'active'` if needed to bound scanning across inactive registrations. Keep eligibility predicates indexable, using FQN key ranges or indexed exact names rather than a computed identity expression. The owning response contract currently promises all tables (`wyrd-spec/src/vala/expiration.rs:343–350`), so pagination requires a corresponding contract change.

**Target:** 1 HTTP request / 1 joined SELECT per displayed page, at most page size + 1 rows fetched, independent of total registrations; no count query and no automatic page-draining loop.

**Regression test:** extend the browser test at `src/lib/ui-pages.integration.test.ts:6451` and the real SQL/HTTP expiration tests with more than two pages of active tables plus retained, inactive and other-tenant tables. Pin exactly one listing request and one domain statement per page, the maximum returned rows, stable cursor traversal, and absence of per-row GETs. Assert eligibility before paging, without a full-list fallback. Inspect the query plan against the migration indexes for a cursor seek and active-row pruning.

### UIPERF-009-2 — blocking — Set/clear discard the authoritative response and reload the whole Settings document

**Locations:** `expiration/+page.svelte:60–74` (native POST forms, no enhancement); `expiration/+page.server.ts:49–56` (response discarded); server `bifrost/expiration.rs:302,383` (already returns TableExpirationView); list handler `:122` and list SQL `table_expiration.rs:34–43` are reached again during rendering.

**Current cost:** 2 sequential expiration HTTP calls / 3 domain statements on successful set or clear: mutation (2 statements), then list GET (1 statement). Full-document rendering also reruns the unchanged shared layout reads: 8 backend calls total including hook session resolution. Even a locally rejected form reruns the list when rendered as HTML. The existing page test counts initial listing requests at `ui-pages.integration.test.ts:6470–6486` but does not pin submission traffic at `:6489–6494,6531–6535`.

**Scale consequence:** changing one horizon repeatedly transfers and renders every table and refreshes unrelated directory/role/session information. The unnecessary list read sits after the write, adding serial latency and the unbounded work in finding 1 to each interaction.

**Conventional fix:** read and return the mutation's existing TableExpirationView from the SvelteKit action, enhance the forms, and replace that row from the authoritative response without `invalidateAll`. Render a failure against the existing page data. Keep server authorization and the non-JavaScript form fallback; no client-side re-derivation of effective horizons is needed.

**Target:** ordinary enhanced interaction uses 1 expiration HTTP call, no listing/layout reload, and 2 domain statements with the current server implementation, reduced to 1 by finding 3. Full backend count is 2 including unchanged hook session validation. Locally invalid enhanced forms make no backend call; server refusals make only the mutation call. The native HTML fallback may retain its bounded reload after finding 1.

**Regression test:** wrap actual Set and Clear clicks in the existing recordingHop fixture. Assert exactly one PUT or DELETE, zero expiration GETs, zero directory/role/layout reload calls, and the correct updated row, timestamp, default/effective horizon and notice. Assert failure retains existing rows and makes no subsequent list read. Retain a separate non-JavaScript fallback scenario.

### UIPERF-009-3 — blocking — Each policy mutation uses a redundant registration/policy SELECT

**Locations:** page actions `expiration/+page.server.ts:49,55`; server `bifrost/expiration.rs:288–298,370–379`; SQL `table_expiration.rs:63–68,94–103,129–130`.

**Current cost:** 1 HTTP request / 2 sequential domain statements per successful mutation, before the form's reload. `get_registered` joins and decodes the current policy and locks the registration row. Both write handlers discard that policy. PUT then looks up the same registration again in INSERT SELECT. DELETE first reads the registration and existing policy, then deletes by the same tenant/FQN. The lock protects a real invariant; removing it without preserving coordination is not a fix.

**Scale consequence:** every edit adds a database round trip and holds the registration lock across an application scheduling boundary. Concurrent administrators editing the same table serialize for longer than the atomic write requires. Cost is constant per edit, but avoidable under the explicit fewest-statements rule.

**Conventional fix:** combine the registration lookup/lock and mutation into one SQL statement using a locked registration CTE and INSERT ON CONFLICT / DELETE with RETURNING. Return an existence marker and resulting policy so a registered table with no policy still clears successfully, while an unregistered/cross-tenant table remains not found. Gate the DML on declaration validation; preserve missing-table error precedence, refusal behavior and the existing registration lock through commit. No cache or extra endpoint is required.

**Target:** 1 HTTP request / 1 domain statement per set or clear; 4 statements including tenant binding and transaction control, down from 5. With finding 2, no following list statement.

**Regression test:** count domain statements at the real HTTP → SQL seam for set, overwrite, clear, and repeated clear: exactly one each, no preliminary policy SELECT. Keep restart persistence, forced-RLS/cross-tenant refusals, declared minimum/deployment ownership and not-found cases. Exercise concurrent registration-state changes and policy writes to prove the combined statement preserves locking and cannot create a policy for an inactive/unregistered table.

## SQL and storage coverage

All synchronous TASK-009 UI data access is PostgreSQL catalog/policy access. No Oracle/DataFusion/Iceberg data query, Bifrost analytical statement, exact aggregate, Service/Card scan, pagination loop or per-row server query is reached. Forge expiration runs later on its existing maintenance path; setting a horizon does not synchronously select partitions or delete evidence. It is not part of a UI request's statement count.

| Statement owner | Tenant/pruning/bounds | Index coverage and projection |
| --- | --- | --- |
| `table_expiration.rs:34–39`, listing SELECT | Explicit `t.data_tenant_id = $1`; join includes tenant and FQN; active predicate; ORDER BY FQN; no LIMIT | Registration UNIQUE `(data_tenant_id, fqn)` supports tenant scope/order; policy PK supports join. Status has no dedicated active-row index. Fetches only FQN/horizon/unit/update timestamp; retained rows filtered after SQL. Finding 1. |
| `table_expiration.rs:63–68`, registration/policy SELECT | Explicit tenant + exact FQN + active; `FOR UPDATE OF t`; unique lookup inherently at most one row | Both tenant/FQN indexes apply without expressions. Policy columns are needed for single-table GET but unused by the UI's write handlers. No LIMIT needed on a unique point lookup. Finding 3. |
| `table_expiration.rs:94–103`, policy UPSERT | Registration constrained by tenant + exact FQN + active; conflict target tenant/FQN; at most one row | Registration unique index and policy PK; returns only updated_at, constructs response horizon from validated input. Finding 3 concerns the preceding read, not this DML's key access. |
| `table_expiration.rs:129–130`, policy DELETE | Explicit tenant + exact FQN; at most one policy row | Policy PK supports point deletion; no unnecessary returned columns or aggregates. Finding 3 concerns combining its registration guard. |

Index/tenancy evidence: `crates/vala/vala-sql/migrations/20260619000001_olap_minimal.sql:24–34` defines registration PK, tenant/FQN UNIQUE and forced RLS; `:36–37` adds only the tenant/fingerprint index. `20261125009000_table_expiration_policies.sql:15–26` defines policy tenant/FQN PK, registration FK and forced RLS. Migration inspection found no additional status/active registration index. No predicate computes a concatenated identity or casts an indexed key. Time windows, Iceberg partitions and bloom filters are inapplicable to these catalog point/list queries; the horizon is policy metadata, not a request-time data filter.

The task-added single-table GET handler at `bifrost/expiration.rs:185–211` uses one `get_registered` statement but is not called by these UI loaders/forms; it is not an additional per-row request. Audit authorization stages on the existing Scribe outbox (`src/audit/mod.rs:121–132`), adding no synchronous audit SQL/Bifrost query. Other TASK-009 Forge/operator/background SQL is not reachable from these request paths and is outside this UI audit.

## Already-optimal paths and functions

- Expiration list's request topology: one joined server read, no per-table HTTP/SQL fan-out; boundedness remains finding 1.
- Settings admin layout change at `settings/(admin)/+layout.svelte:29–34`: navigation entry only, zero incremental requests or data work.
- Horizon/row/bounds formatting in `expiration/+page.svelte:16–19`: presentation only, no client aggregation, sorting, over-fetching or requests.
- `field`/`policyPath` in `expiration/+page.server.ts:33–40`: local validation and encoding, no backend reads.
- Shared `packages/ui/src/lib/problems.json`: static problem examples only; no changed shared library function or executor operation.
- Exact-key policy UPSERT/DELETE access: tenant-qualified and unique-index-backed; no unbounded mutation or expression-index defect.

No added/changed layout loader or `+server.ts` BFF route exists in the task diff. The sole page loader and both form actions are covered above. `src/lib/access.ts` adds permission metadata and `src/lib/icons.ts` adds an icon; neither introduces data access. Existing browser assertions prove the intended initial one-call topology in source, but were not run and do not establish row bounds or mutation statement counts.

**Final count: 3 blocking, 0 minor.**

Report: changes/active/wyrd-ui-refresh/review/ui-performance-audit/TASK-009.md
