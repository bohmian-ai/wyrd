# Unowned UI performance audit

Checkout: `c6185ce98fd8d77e5b87d892095487cc3d937009`, detached. Comparison base: `5436d19a20de8a9c8421453ae7faead46fcc2dbf`, from `git merge-base HEAD main`.

Verdict: blocking under implementation-plan.md hard rule 2. Static audit only; no source or tests changed, no load generated, no database execution or EXPLAIN performed. Counts below are source-derived, not measured latency claims. Proposed regression tests are not passing evidence.

## Scope and counting

Paths below use these abbreviations: `UI` = `crates/wyrd/wyrd-server/wyrd-ui`; `LIB` = `UI/packages/ui/src/lib`; `ROUTES` = `UI/src/routes`; `SERVER` = `crates/wyrd/wyrd-server/src`; `SQL` = `crates/wyrd/wyrd-sql/src`; `MIG` = `crates/wyrd/wyrd-sql/migrations`. Tenant routes are under `ROUTES/t/[tenantKey]`.

Ownership was checked with per-file `git log --format=%h\ %s` and, for the shared Card route, line history. Repository loaders/routes, access.server.ts and the Settings count layout have no TASK-001..009 integration owner. Relevant history: repositories.ts/cards.ts/verifier.ts `dae6bace5`; repositories routes `e9af27f60`, `68814a93c`, `1b2034359`; GitHub Settings/count layout `d1cf5b3aa`; access.server.ts `708aec7f6`; execution.ts `bab2b5d9e`; Verify list/support `df44f7296` and `278543e39`; Cards inventory `b9e4f75b7`. These are audited under the remaining-route ruling even where they predate the comparison base.

Excluded TASK-owned work: Service/Model/Data sections and artifact download from TASK-001; Observe Overview from TASK-002; Service Charts and analytics from TASK-003; Usage from TASK-004; Gateway page/helper and its Secrets deployment links from TASK-005 (`2bcf761b2`, `7cd4840a6`, `b7a41d7be`, `2ba9b32e8`, `1dc57f38d`); platform Performance/traces from TASK-006; Query from TASK-007; RUM from TASK-008; expiration from TASK-009. Shared-file exclusion is by behavior: Card detail lines 75–83 and 91–98 still come from the older Verifier/Agent/Prompt implementation; their fan-outs remain in scope. No second audit of the TASK-owned sections is claimed here.

One nodeExecutor operation is one HTTP request. `LIB/node.ts:134–145` uses Promise.all over individual SDK calls, not a server batch. One operation, publication text, actually costs two HTTP requests: download plan then content (`node.ts:114–121`). Independent operations can overlap but still multiply server admissions and database work.

SQL counts distinguish data SELECTs from session configuration. Each Card list is one SELECT plus one `SET LOCAL statement_timeout` (`SQL/queries/cards/list.rs:107–118`). Each successful exact Card read is six sequential SELECTs, not one: row, inbound relationships, manifest, owner binding IDs, baseline status, Repository status (`SERVER/components/cards/service.rs:152–180,599–610`), then blob hydration. Tenant transaction begin/bind and commit are additional protocol work: `SQL/tenant_conn.rs:39–71`; excluded from numeric data-query budgets throughout. Authentication, Oracle catalog/admission and cold metadata resolution are additional work, not silently counted as zero.

## Summary table

| ID | Severity | Journey / defect | Current request or statement budget | Target |
|---|---|---|---|---|
| UIPERF-UNOWNED-1 | blocking | Repository index, Declare, GitHub integration join | `1 + P + F + S` HTTP, maximum 106; maximum 606 SELECTs / 611 SQL statements before transaction overhead | 1–2 HTTP; one bounded Repository projection SELECT |
| UIPERF-UNOWNED-2 | blocking | Prompt UsedBy, Verifier RunsOn, Agent Prompts | Up to 50 related Card HTTP reads per panel; Agent grows with distinct Prompt refs; six SELECTs per Card | One bounded related-row HTTP/SQL read |
| UIPERF-UNOWNED-3 | blocking | Execution input session members | Up to 50 status HTTP requests beyond inspector baseline | One batched, bounded member-summary request |
| UIPERF-UNOWNED-4 | blocking | Inspector repeats accepted-state inspection | Status + invocations + optional publications/details/publication/download each repeat inspection | One composed inspection request; content fetch only when selected |
| UIPERF-UNOWNED-5 | blocking | Pull-request review-set history | 2 Bifrost queries, 3 with a pin, plus Card labels; history/pin lack time pruning | One bounded history/member statement, at most one extra pin read |
| UIPERF-UNOWNED-6 | blocking | Card header / Repository policy version discovery | 1–5 sequential list HTTP calls, up to 500 versions locally sorted | One server-ordered version page; explicit cursor |
| UIPERF-UNOWNED-7 | blocking | Cards Show more replays every preceding page | 1–20 sequential HTTP calls per load; first 20 expansions total 210 list calls | One continuation request per expansion |
| UIPERF-UNOWNED-8 | blocking | Account drawer scans all tenant access | 2 concurrent HTTP; access endpoint alone 4 sequential SELECTs | One principal-targeted access SELECT; keys remain independently paged |
| UIPERF-UNOWNED-9 | blocking | Settings layout duplicates expensive collections | 3 extra HTTP / 5 data SELECTs on initial admin load | Reuse section data; one compact counts read for missing counts |
| UIPERF-UNOWNED-10 | blocking | Registry list lacks order-covering index and overprojects | One SELECT plus SET per page; index does not cover cursor order | One narrow summary SELECT on matching tenant/order index |
| UIPERF-UNOWNED-11 | blocking | Verify / Repository activity / review-set labels overfetch unrelated Cards | One extra 200-Card list per flow; review-set labels serialize after members | One UID-set summary lookup or labels in same read |
| UIPERF-UNOWNED-12 | blocking | Drift inspector joins full output payloads before limiting history | 2 sequential Bifrost SQL/HTTP reads; up to 30 complete output Variants transferred | One bounded server projection for selected requirement/history |
| UIPERF-UNOWNED-13 | blocking | Platform overview aggregates complete workspace directory; directory pages unbounded | Overview 4 HTTP, including all tenants; workspaces/admins 1 unbounded list each | Compact server aggregate; bounded directory pages |
| UIPERF-UNOWNED-14 | blocking | Unowned Settings lists are unbounded and filter configuration client-side | Roles 1 collection call; Secrets 5 concurrent owner calls; no limit on operator/issuer lists | Bounded server-filtered list projections |
| UIPERF-UNOWNED-15 | blocking | Account Settings duplicates layout profile | 2 identical profile HTTP calls / 4 data SELECTs on initial HTML | One request-local profile read |
| UIPERF-UNOWNED-16 | blocking | Verify initial load reads the execution population twice | 2 Bifrost HTTP/SQL plus 1 labels call | One composed list/discovery read; labels per finding 11 |

## Ranked findings

### UIPERF-UNOWNED-1 — Repository join is a bounded N+1, not an approved optimization

Loader: `LIB/repositories.ts:134–192,209–220,337–342,369–373`. Hosts: `repositories/+page.server.ts:15`, `repositories/github/[repositoryId]/+page.server.ts:13`, `settings/(admin)/integrations/github/+page.server.ts:14`. Server: `SERVER/components/cards/routes.rs:379–399,153–189`; `SERVER/components/cards/service.rs:152–180,291–331`; GitHub `SERVER/components/github/routes.rs:168`, `service.rs:341–349`.

For P list pages, F families and S non-newest selected versions, the load makes `1 + P + F + S` requests: one connection, P serial pages, F concurrent exact reads, then S concurrent exact reads dependent on the first round. `P <= 5`, `F <= 50`, `S <= F`; the reachable ceiling is 106. Index starts connection concurrently with listing; Declare and GitHub integration wait for connection first. Refusal can short-circuit, but does not improve the populated journey's budget.

Listing Repository Cards itself is one SELECT. The current UI follows five pages, groups/sorts versions and family names, chooses a version, fetches full Cards, derives binding counts, joins connection rows, then filters search/readiness locally. It transfers up to 500 versions to display 50 families; a popular family can hide other families or its selected release beyond the cutoff. Declare performs the same tenant-wide work to answer existence for one repository ID. Partial warnings do not cure the query defect.

Data SELECT count is `1 + P + 6(F + S)`: 606 at the ceiling, plus P timeout SETs = 611 SQL statements. Each exact read additionally retrieves the immutable blob. `repository_status` at `SQL/queries/cards/repository.rs:399–413` expands the installation's JSON repository array for every Card lookup, and joins the selected version. RLS supplies tenant scope for each alias; exact identity is indexed by `MIG/20261024000000_flat_card_identity.sql:16`; selection by `MIG/20261111000002_repository_cards.sql:31`; installation is one tenant-keyed row in `MIG/20261110000000_github_installations.sql:24`. The JSON full-name lookup has no element lookup index. It should be expanded once, not F+S times. Binding count is the selected spec's authored bindings, not an approximate count of unrelated binding rows.

Conventional fix: a server-owned, cursor-paged Repository family projection joining selected Card, fallback version when unselected, full name, version count and selected binding count in one SQL statement. Expand the tenant's connection JSON once; push search/readiness filtering into that projection before LIMIT. A single combined read, or a Repository read plus the existing connection read, is sufficient. Declare uses a repository-ID predicate and EXISTS, not the list join. Preserve separate Card and connection permission/refusal behavior. No cache or materialized view is needed.

Target: 1–2 HTTP requests independent of family/version count; one Repository SELECT, optionally one connection SELECT. Regression: populated 1/50/500-family fixtures with non-newest selections; assert <=2 actual HTTP calls, exactly one Repository SELECT and zero per-ref reads/blob fetches. Pin exact full name, selected binding count, undeclared existence, filters and continuation beyond the old caps.

### UIPERF-UNOWNED-2 — Related Card panels fan out per row

Loader: `LIB/cards.ts:288–306`; `LIB/verifier.ts:274–289`; Agent host `cards/detail/+page.server.ts:79–83`. Server: `SERVER/components/cards/service.rs:152–180`; relationships `SQL/queries/cards/relationships.rs:114–127`.

UsedBy and RunsOn make one root Card request if not already shared, then `min(N,50)` related Card HTTP requests in parallel. Within Card detail the header shares the root read, so the incremental cost is precisely `min(N,50)`, or up to 300 additional SELECTs and 50 blob reads. Agent overview does the same with each distinct Prompt; context memoization deduplicates an identical ref, not different rows. The 50-row cutoff leaves later rows as errors. Inbound relationships themselves are unpaged and have no LIMIT, so the root can already return an arbitrarily large relation list.

`card_relationships_target_idx` in `MIG/20260601000018_card_relationships.sql:48` supplies tenant/target lookup; source Card joins are tenant-qualified and UID-indexed. The UI needs route/service refs, bindings, or Prompt messages; fetching every related Card's manifest/baseline/repository status and blob is unnecessary for these projections. Parallelism does not remove per-row authorization, pool and storage load.

Conventional fix: one paged related-Card projection at the registry owner, joining relationship sources and selecting only the panel's fields; bound both the relation page and returned payload. Preserve per-resource visibility and denied-row semantics. Target: one related read / one joined SELECT per panel independent of N; Agent Prompt projection likewise one batched read. Regression: 0,1,50,51 and duplicate-edge cases; assert HTTP and SQL counts remain constant and the next page replaces cutoff errors. Test scoped readers and exact version pins.

### UIPERF-UNOWNED-3 — A session-input selection issues 50 full execution inspections

Loader: `LIB/execution.ts:225–231`; host `verify/executions/[executionId]/+page.server.ts:18`. Server: `SERVER/components/verification/routes.rs:320`; `service.rs:279`; `service/inspection.rs:535–649`; `SQL/queries/verifier_executions.rs:3385–3401`.

Selecting an input with a group slot adds `min(member_count,50)` concurrent status HTTP requests. Rows after 50 have no status. Each queued member status reads queue and dispatches (2 SELECTs), SYSTEM identity (1), then retained state and conditional result/input/approval/delivery records. Even the narrow queued path therefore adds 150 PostgreSQL SELECTs at 50 members before Bifrost queries and catalog work. No batch is present in nodeExecutor.

Conventional fix: a bounded member-summary endpoint/projection keyed by the selected group's frozen IDs; authorize trusted parents and query status/result summaries as a set. Do not replace this with a loop hidden behind one HTTP endpoint. Target: one member request with constant statement count, one set-based query per necessary store, explicit member cursor. Regression: inspect groups with 1,50,51 members; assert one member HTTP read, fixed SQL count, retained/missing/denied rows, and continuation. Count DB statements as well as calls to executor.run.

### UIPERF-UNOWNED-4 — Inspector sections repeatedly reconstruct the same accepted execution

Loader: `LIB/execution.ts:123–140,193–245`; server `SERVER/components/verification/service.rs:279–399`; `service/inspection.rs:535–649,794–940`; record reads `SERVER/verification/inputs.rs:295–303,669–680`.

An unjudged root normally costs status + input metadata for Verifier UID + Verifier Card + invocations = 4 HTTP requests. A judged root with steps normally costs status + Verifier Card + invocations = 3. Outputs adds publications; details adds details; an exact selected file adds publication + download-plan + content, i.e. three more HTTP requests. These are in addition to the optional input/PR/drift/member branches. Definition gates invocations even when it ultimately needs them.

Status, invocations, publications, details, publication and download-plan each call retained inspection again. Every queued inspection executes 2 queue/dispatch SELECTs plus 1 SYSTEM principal SELECT, then repeats accepted state recovery, and possibly decisions. On a claimed queued status+invocations+publications+details journey that is 12 PostgreSQL SELECTs and at least 4 latest-checkpoint reads before result reads. Catalog resolution can add more: `SERVER/verification/authority.rs:90–102,150–176` resolves six table identities serially; catalog hits can be cached by the existing catalog, but a pod without that catalog executes six additional FQN SELECTs per inspection. Those are not six extra browser calls, and must not be represented as a zero-cost connect.

For an unfinished PR execution viewing a plain input, VERIFIER_UID, INPUTS and REPOSITORY are three separate SELECTs of the same `execution_inputs` row (`execution.ts:101–103`). Status may also have read that row. These fields should travel together. The SQL uses LIMIT 1 and an execution_id equality; execution_inputs has an execution_id Bloom, but no recorded_at partition bound. A Bloom is useful file pruning, not proof of partition pruning. Result/inputs joins in InputResolver are similarly identity-pruned rather than time-bounded.

Conventional fix: one composed inspector read returning the chosen sections from one authorized retained snapshot; include trusted Verifier identity and requested input/Repository metadata there, rather than separate client Bifrost queries. Batch missing table-identity resolution at its existing owner. Reuse authoritative selected timestamps when present for time predicates; do not invent a recent window that loses old executions. Keep content retrieval separate and only on explicit small-file preview/download. Target: one inspector HTTP request plus optional content request, one queue/status SELECT, one authority SELECT and one accepted-checkpoint read per composed snapshot, with each requested payload read once. A catalog-miss batch must remain one set read, not six serial queries.

Regression: unfinished/judged/PR/input/outputs/details fixtures; assert one inspection admission and exact per-section statement budgets, same selected revision for all sections, no duplicate execution_inputs read, and one checkpoint recovery. Test both warm catalog and catalog-less metadata resolution. Do not weaken per-parent authorization or sensitive-detail checks to meet the budget.

### UIPERF-UNOWNED-5 — Review history scans retained dates through JSON predicates

Loader: `LIB/observe.ts:1724–1733,1759–1786`; host `repositories/[name]/pulls/[number]/+page.server.ts:23–29`. Server: `SERVER/query/routes.rs:458` through Oracle; managed layouts `crates/vala/vala-bifrost-redux/src/tables/verification/execution_inputs.rs:71` and `execution_outputs.rs:55`.

Default: history then members = 2 Bifrost SQL/HTTP requests; pin adds a concurrent history-stage query = 3. Host subsequently adds the unrelated Verifier list (finding 11). REVIEW_SETS scans input records with origin, subject kind/name and `inputs ->> 'number'`; no recorded_at range. REVIEW_SET adds JSON generation and LIMIT 1. Daily recorded_at partitioning cannot prune by those JSON expressions. subject_name Bloom can narrow to the Repository, but no PR-number/generation index exists in the managed layout. LIMIT 201 limits returned member records, not partitions inspected or logical review sets. The UI transfers complete inputs and deduplicates generations in JavaScript, so many members of a recent set can crowd earlier sets out.

Members has a narrow execution population range and ID set, but its LEFT JOIN to outputs is only by result_id, with no explicit output ended_at range. Dynamic join pruning must be proved before claiming the output side is bounded. SQL tenant isolation is supplied by the authorized Oracle table providers, not by a missing UI parameter; this is not a cross-tenant finding.

Conventional fix: group review-set history in SQL before LIMIT, project only header/membership fields, and read member summaries together. Use cursor-held authoritative observation times to page the history. For a pinned generation beyond the range, keep a distinct exact lookup with typed, prunable PR/generation fields if the current Variant predicates cannot support it; this is a narrow storage projection, not a new cache. Preserve old pinned sets. Add explicit output-side bounds from selected result times or prove set-based result-ID pruning in the execution plan.

Target: one bounded history/member query, optionally one pin query; no per-member queries; returned history limit counts sets, not input rows. Regression: >201 members in one set, multiple generations across daily partitions and an old pinned generation; assert statement counts, exact membership, SQL grouping before LIMIT, and partition/file pruning on every joined input. A max_rows cap alone is insufficient.

### UIPERF-UNOWNED-6 — Headers enumerate and sort version history on every tab

Loader: `LIB/cards.ts:73–96,373–386`; `LIB/loaders.ts:246–250`; Repository policy `LIB/repositories.ts:282–295`. Server: `SERVER/components/cards/service.rs:291–331`; `SQL/queries/cards/list.rs:113–118`.

Header performs an exact Card read then 1–5 serial list requests (100 rows each), sorting up to 500 versions in JavaScript. Every YAML/files/overview tab pays this before its panel proceeds. Repository policy does the same after its root, in parallel with connection and optional selected-policy Card. Thus policy alone costs `2 + P + I(nonselected)` HTTP = 3–8, before activity and labels. Prompt compare reuses the context's history but chooses its predecessor from the truncated, registration-ordered prefix; large histories can select the wrong predecessor or miss it.

The list's created_at ordering is not semantic version ordering. The stable-only version index in `MIG/20261024000000_flat_card_identity.sql:20` does not cover include_prerelease=true plus this global registration cursor. A client sort cannot restore rows not fetched.

Conventional fix: use/extend the registry's version-list owner to return one server-ordered version page and an exact adjacent-version selection; expose a continuation on the Versions tab instead of fetching all history for every tab. Target: one version HTTP/SQL request when needed, zero additional history enumeration for tabs that do not display it; no automatic pagination loops. Regression: >500 versions, prereleases, and registration order different from semantic order; assert correct predecessor and one version-page request. Repository policy must not read a second full selected Card just for a count; carry that count in the root's server projection.

### UIPERF-UNOWNED-7 — Cards pagination has quadratic request replay

Loader: `LIB/cards.ts:128–151`; host `cards/+page.server.ts:12`; schema `LIB/schemas.ts:107,122–124`. Server: `SERVER/components/cards/service.rs:291`; `SQL/queries/cards/list.rs:96`.

`pages=N` reloads pages 1..N sequentially from cursor=null. Each Show more discards the continuation as a navigation input and repeats the old reads. At N=20 it costs 20 HTTP, 20 SELECTs and 20 timeout SETs for 1,000 rows; successive expansions 1..20 cost 210 HTTP calls / 420 SQL statements, excluding transactions. Filters correctly reach SQL, but that does not excuse replay.

Conventional fix: cursor-based navigation/continuation. Append one new page in the current view, preserve the cursor/history state needed for Back, and do not reread every prior page for each expansion. A bounded first-N endpoint can support explicit restored views if necessary, but must not make N HTTP requests or execute N list statements. Target: one HTTP/one list SELECT per expansion or restored bounded page. Regression: expand through page 20 and restore a URL; assert one upstream list call per interaction and no cursor=null restart after the first request. Test filter changes reset continuation and keep server order.

### UIPERF-UNOWNED-8 — Account access filters tenant-wide reads in Rust

Loader: `settings/(admin)/access.server.ts:40–47`; consumers People and Service accounts loaders. Server: `SERVER/components/principals/access.rs:714–780`; `SQL/queries/auth/role_bindings.rs:38–45,120–126,243,397,408`.

The drawer starts access and keys concurrently (2 HTTP). Access does four sequential SELECTs: assignable principal, every tenant role binding with role operations, every membership, every group. It then filters by principal and combines/deduplicates permissions in Rust. These three collections have no principal predicate or LIMIT. The access summary in require_assignable already projects role assignments, which are not reused to avoid the broader read.

Credential listing is comparatively bounded: for a Service account, require_principal + page = 2 SELECTs; for a User, service miss + user lookup + page = 3. The access+keys drawer therefore performs 6 or 7 SELECTs before transaction overhead. The credential page uses limit 50 and the created_at/id cursor, supported by `MIG/20261102000000_local_users_personal_keys.sql:160`.

RLS correctly scopes all access collections. `MIG/20261119000000_scoped_authorization.sql:49–53,96–104` already has tenant/user, tenant/service-account and tenant/group indexes. Current broad queries cannot exploit those subject keys. One small drawer scales with every grant and membership in the tenant; SQL row count, memory and permission-vector deduplication grow with unrelated accounts.

Conventional fix: one principal-targeted query joining only direct/provider bindings plus groups that principal belongs to, with role operations and group names. Preserve exact effective-permission union and provenance; page large grant lists if the UI presents them. Keys can remain a separate independently authorized page. Target: one access SELECT and 2 HTTP total for the drawer; no unrelated bindings/memberships transferred. Regression: hold the selected principal's grants fixed while adding thousands of unrelated grants/memberships; assert one access SELECT and invariant returned/read row set, including direct/provider/group duplicates and tenant isolation.

### UIPERF-UNOWNED-9 — Settings shell duplicates lists and counts

Loader: `settings/(admin)/+layout.server.ts:18–24`; People `+page.server.ts:34–39`; Service accounts `+page.server.ts:23–27`; Roles `+page.server.ts:13`. Server: `SERVER/components/principals/routes.rs:800–846`; `access.rs:91`; `SQL/queries/auth/principal_directory.rs:99–116`; `auth/roles.rs:58–70`.

Initial admin load adds 3 concurrent HTTP requests: user limit=1, service limit=1 and roles. Each principals request executes a list SELECT plus a count SELECT; roles executes one SELECT = 5 data SELECTs. People then independently reads principals, roles and invitations (3 more HTTP, 4 SELECTs before optional drawer); Service accounts adds 2 HTTP / 3 SELECTs; Roles adds 1 HTTP / 1 SELECT. Thus Roles initially costs 4 HTTP / 6 SELECTs merely for its list and shell counts. Every GitHub/Gateway Settings load also inherits the 3/5 shell cost. Layout reuse on later navigation is beneficial but does not eliminate first load or invalidated layout reads.

The role list is especially unsuitable as a count endpoint: it computes an exact correlated member count per role over the principal union and role-holder expansion, then JavaScript reads roles.length. The two principal count queries read the same directory separately for each kind and fetch throwaway list rows. Tenant predicates are explicit in directory/roles SQL and RLS-backed; counts are exact, but unnecessarily expensive/repeated. No LIMIT on the count is appropriate; use a grouped aggregate instead of list rows. People's invitation call additionally resolves the tenant directory before reading pending invitations (`SERVER/components/principals/accounts.rs:599–602`): its page's three calls therefore cost 5 data SELECTs, rather than the 4 collection SELECTs alone.

Conventional fix: reuse page data for the active section, obtain other shell totals in one compact counts projection, and group Users/Services by kind/status in one statement. Use count(*) on roles for the rail, not role member counts. Target: no duplicate collection request between layout and page; at most one small counts HTTP/SELECT for missing figures. Regression: initial HTML for People, Service accounts, Roles, GitHub and Gateway with a recording upstream plus SQL counter; pin exact counts and zero duplicate roles/principals list calls. Gateway's own TASK-005 data budget remains separate.

### UIPERF-UNOWNED-10 — Card list LIMIT lacks an index matching its cursor order

Loader: all unowned cards.list consumers above. Server: `SERVER/components/cards/service.rs:291–331,709`; SQL `SQL/queries/cards/list.rs:113–118,249–310`; projection `SQL/row_types/cards.rs:21`.

Each list SELECT filters tenant via RLS, excludes deleted rows, optionally kind/name/prerelease/filter, resumes on `(created_at,card_uid)`, and orders those keys ascending with limit+1. Existing indexes in `MIG/20260601000006_cards.sql:68–99` and `20261024000000_flat_card_identity.sql:16–30` cover identity, kind/status, labels/annotations and stable semantic versions. None covers tenant + registration cursor ordering. A bounded result can therefore still scan/sort a large eligible tenant population on every page. Name regex generated by inventoryFilter (`LIB/cards.ts:116–124`) has no matching trigram index; labels/annotations GIN indexes do not accelerate arbitrary name substring regex.

The query also selects full spec, labels/annotations, blob URI and principal columns through CARD_ROW_COLUMNS. summary_from_row returns summary fields; only Service description needs a narrow spec extraction. Full spec/metadata JSON transfer from Postgres is unnecessary. TASK-002's required description is preserved; its implementation is not separately re-reviewed here.

Conventional fix: a narrow summary SELECT and live-row tenant/created_at/card_uid index, plus the kind-prefixed variant only where the supported filtered workload requires it. Preserve partial-index predicates. For promised substring search, use the conventional matching search index, or an approved indexed search contract; do not silently change contains into prefix matching. Indexes should cover lookup/order; do not INCLUDE large JSON just to claim an index-only scan.

Target: one summary SELECT per page, no total-population sort for ordinary cursor scans; no unused large columns. Regression: statement-count assertion (one list SELECT), projection assertion and representative EXPLAIN for unfiltered/kind-filtered/continuation/search cases, with migration identity named in the eventual evidence. No claim that these plans were measured in this audit.

### UIPERF-UNOWNED-11 — Verifier names come from an unrelated first page

Loader: `UI/src/lib/server/support.ts:40–48`; `repositories/[name]/+page.server.ts:35–47`; `repositories/[name]/pulls/[number]/+page.server.ts:23–29`. Server: Card list handlers/query in finding 10.

Every flow asks for the first 200 Verifier versions regardless of which UIDs occur in its bounded result. Verify first HTML costs list + discovery + labels = 3 HTTP (2 Bifrost SQL plus 1 registry SELECT and SET); client list navigation costs 1, followed by 2 support requests only when population/live requires them. That delayed support discipline is useful. Repository policy activity adds activity + labels concurrently after policy; review-set labels unnecessarily wait until the full set/member read returns.

This is one request, not N+1, but overfetches unrelated versions and fails to name matching Verifiers beyond the first registration page. Returning raw UIDs is an honest fallback on refusal, not a substitute for fetching the matching rows. It pays the broad list/index/projection costs in finding 10 without a population predicate.

Conventional fix: carry names/version from the record's retained identity where available, or one `card_uid = ANY(...)` summary query for distinct UIDs in the returned rows/chart. No per-UID Card hydration. Target: zero extra HTTP if projected, otherwise exactly one bounded UID-set lookup / SELECT; never a scan of the first 200 unrelated registrations. Regression: target Verifier after >200 unrelated versions; pin the correct name and one lookup covering only returned IDs, including duplicate UIDs and denied Cards.

### UIPERF-UNOWNED-12 — Drift history transfers full judgments and leaves join pruning implicit

Loader: `LIB/execution.ts:104–108,143–168`. Server: `SERVER/query/routes.rs:458` / Oracle; tables `crates/vala/vala-bifrost-redux/src/tables/verification/results.rs:64`, `execution_outputs.rs:55`.

Selecting a drift requirement adds two sequential HTTP/SQL reads: one own-result lookup, then up to 30 prior results joined to complete `o.output` Variants. The UI decodes all requirements/steps and selects one requirement's feature scores. `LIMIT 30` bounds returned judgments, not their byte sizes or the amount of work before the join/top-N. Results has binding_id and execution_id Blooms, daily ended_at partitions, and `ended_at <= selected_end`; outputs has result_id/execution_id Blooms but no explicit time predicate in this query. There is no PostgreSQL migration index for these Iceberg tables. Bloom defaults are creation defaults and tenant-overridable; a SQL LIMIT is not proof of bounded file work.

Conventional fix: one server-owned selected-requirement projection, restrict/top-N the result identities before reading outputs, push authoritative ended_at bounds to both sides and project only the selected requirement's feature data. Preserve the existing latest-30 semantics; do not invent a 30-day cutoff that changes the history. A bounded recent-first cursor scan can walk older partitions only when needed to obtain those 30 records. The own-result metadata should be carried by the inspector projection from finding 4.

Target: one history HTTP/SQL read beyond the composed inspector, at most 30 score rows, no full output payloads, explicit/proven pruning for both tables. Regression: large multi-requirement outputs with old and recent windows; assert one history statement, selected-requirement-only projection, exact latest 30 and bounded/pruned input plans. Check tenant scope through the Oracle provider.

### UIPERF-UNOWNED-13 — Platform overview counts a complete directory in JavaScript

Loader: `ROUTES/platform/ui/+page.server.ts:19–30`; directories `platform/ui/workspaces/+page.server.ts:8–10`, `admins/+page.server.ts:6–8`. Server: `SERVER/components/platform/routes.rs:331`; `provisioning.rs:580–594`; `identity.rs:719–745`. SQL: `SQL/queries/platform/tenants.rs:84–95`, `principals.rs:194–207`.

Overview sends 4 concurrent HTTP requests (tenants, providers, mail, login settings). Its tenant response reads every undeleted workspace's identity/plan/timestamps, then JavaScript filters active rows and counts them. Workspaces and Admins each issue one directory HTTP request with one unbounded data SELECT. Tenant directory ORDER BY created_at DESC, data_tenant_id lacks a corresponding live-row ordering index: `MIG/20260601000000_platform.sql:44–58` defines PK, slug and status indexes. Admins orders by principal PK and joins `principal_identities` by its PK (`MIG/20260601000023_platform_identity.sql:86`), but still has no LIMIT. These are authorized global platform reads, intentionally not tenant-RLS queries. Platform authorization adds its own control-plane reads before the data SELECT; the counts here do not claim those disappear.

Conventional fix: a server aggregate for active workspace count (one exact count, projected without directory rows) and cursor-paged workspace/admin lists. Combine independent overview settings summaries in one ordinary overview response where their existing permission boundaries allow it; the social provider set is fixed and small, unlike workspaces. No cache or materialized view needed.

Target: one compact overview request with one workspace count SELECT, one bounded HTTP/SELECT per directory page, indexed cursor order. Regression: grow the directory beyond a page; assert one aggregate statement and constant-size overview payload, one LIMIT+1 page SELECT per directory continuation, exact active total including suspended/deleted cases, and preserved platform authorization. Check the new tenant-order index migration with EXPLAIN when implemented.

### UIPERF-UNOWNED-14 — Settings configuration lists have no page bound

Loaders: `settings/(admin)/roles/+page.server.ts:13`, `secrets/+page.server.ts:127–150`; server `SERVER/components/principals/access.rs:91`, `operators/routes.rs:119`, `operators/service.rs:155–176`, `admin/routes.rs:390–417`. SQL: `SQL/queries/auth/roles.rs:58–70,223`; `operator_connections.rs:49–51,169`; `auth/trusted_issuers.rs:14–21,122`.

Roles sends one collection request, returning every role with permissions and correlated member counts. Secrets starts five owner requests concurrently: provider credentials, deployments (the TASK-005 link projection is excluded), operator connections, OIDC connections and trusted issuers. The unowned operator and issuer branches each execute one full-tenant SELECT with no LIMIT; Secrets then discards non-secret-auth issuers in JavaScript. Issuer SQL retrieves sealed client_secret_enc and claim/group mapping JSON even though the redacted list does not return the sealed secret. Operator list also uses its broad stored-row projection. These are fixed request counts with unbounded rows and bytes, not per-row HTTP fan-outs.

RLS supplies tenant scope. Operator `(data_tenant_id,provider,name)` unique identity in `MIG/20261001000000_operator_connections.sql:30` supports its ordering prefix, but cannot turn an unbounded collection into a bounded page. Issuer identity is tenant/issuer in `MIG/20260601000012_auth_cloud_issuers.sql:54`; it does not index the client_auth filter that is currently applied after fetch. Role tenant/name identity is in the auth foundation. The role SELECT's exact member counts are unnecessary for a grant-choice dropdown; counts needed on Roles should remain exact and server-owned.

Conventional fix: bounded cursor pages at existing list owners, filter issuer authentication in SQL, and narrow redacted list/role-choice projections. Keep the different owner permissions and refusal states. Target: one request/one bounded list SELECT per visible owner page, no full collection traversal and no unused sealed/large mapping columns. Regression: >page-size roles/operators/issuers; assert each owner's SELECT count remains one, LIMIT and server filter exist, continuation reaches every matching row, and a grant selector never invokes per-role member-count work. This does not reassign TASK-005's deployment-link implementation.

### UIPERF-UNOWNED-15 — Personal Settings rereads the shell's profile

Loaders: `ROUTES/t/[tenantKey]/+layout.server.ts:12–18,26–34` and `settings/account/+page.server.ts:35–47`. Server: `SERVER/components/principals/accounts.rs:343–361`; SQL: `SQL/queries/auth/users.rs:240–259`, plus the tenant directory lookup through `accounts.rs:249–256`.

For a User's initial Account Settings HTML, layout and page independently GET `/principals/me`: 2 identical HTTP calls, each one tenant directory SELECT plus one user-profile SELECT = 4 data SELECTs. They overlap, but repeat work and can return inconsistent profile snapshots. Subsequent layout reuse does not remove the initial duplicate. The user-profile predicate is explicit current_tenant + principal ID, indexed by auth User identity (`MIG/20260601000001_auth.sql`); tenant directory is keyed by data_tenant_id (`MIG/20260601000000_platform.sql:44`). Point lookup cost is bounded; duplication is the defect.

Conventional fix: share that single profile promise/result through the current server request or parent load; no cross-request cache. Keep credential-page and methods reads concurrent. Target: one profile HTTP call / two data SELECTs for initial HTML and one profile snapshot. Regression: load Account Settings with layout and page together as a User, assert exactly one `/principals/me` request and one profile SELECT; an API-key principal still gets its distinct refusal/presentation.

### UIPERF-UNOWNED-16 — Verify list and discovery independently read the same population

Loader: `verify/+page.server.ts:49–52`, `UI/src/lib/server/support.ts:40–48`; query owners `LIB/observe.ts:444,1553–1588,1614–1634`; server `SERVER/query/routes.rs:458` / Oracle.

First HTML concurrently issues list SQL and discovery SQL over the same time/filter execution population, plus the labels request in finding 11. The discovery statement correctly combines facets and two charts with exact grouping sets, but the bounded list still starts its own HTTP admission and SQL statement. Thus initial load is 3 HTTP, 2 Bifrost SQL and one registry SELECT+SET before catalog/authorization work. During client navigation, a changed population or Live refresh similarly requires list plus support, with an extra browser BFF hop for support. List-only continuation already avoids unchanged support work and should preserve that behavior.

Both queries retain tenant scope through Oracle and range predicates through Binds; the list has a row LIMIT, discovery caps facet/ranked output and computes exact aggregates. No PostgreSQL migration index applies: this is the managed execution population over daily verification tables and their identity Blooms. This is duplicated population acquisition, not an inexact aggregate finding.

Conventional fix: a composed Verify read using one filtered population and tagged list/facet/chart result branches in one SQL statement, returning the same portable result shapes. Keep pagination-only navigation as one list read and do not repeat support when its population is unchanged. Target: one HTTP/SQL for initial/changed-population list+discovery, plus at most one UID-set labels lookup; no per-panel reads. Regression: initial HTML, filter/range change, Live and list-only continuation; assert exact request/statement counts and the same population/range for every section, including own-filter-removing facet semantics.

## SQL review ledger

This ledger separates justified point lookups from claims that an HTTP or row cap proves bounded SQL work.

| Statement family | Tenant / pruning / LIMIT / index and payload assessment |
|---|---|
| Card exact ref / UID | RLS TenantConn; exact identity or PK, naturally at most one live row; `MIG/20261024000000_flat_card_identity.sql:16`, original Card PK. Full payload is justified for a Card view, not a count/route projection. Six SELECT amplification is documented above. |
| Inbound edges | RLS plus tenant-qualified source join; target equality; target index `MIG/20260601000018_card_relationships.sql:48`; no LIMIT, source-order sort and full relation list. Page at the relation owner, finding 2. |
| Manifest completion | `SQL/queries/cards/lifecycle.rs:401–426`; RLS, card_uid predicate, upload ID join, path order, no LIMIT. Card/path manifest identity in `MIG/20260601000014_card_declaration_operations.sql` supports lookup; upload PK supports join. Required for integrity hydration, unnecessary for summary panels. |
| Binding IDs / baseline | `SQL/queries/verification.rs:53–59,405`; owner equality, owner index `MIG/20260601000027_verification_bindings.sql:94`; no LIMIT on binding IDs. Baseline `drift_baselines.rs:121–128` restricts verifier, ranks readiness with CASE, LIMIT 1; tenant/verifier requirement identity in `MIG/20261016000000_verifier_executions.sql` supports the set, CASE still sorts that Verifier's checks. Unneeded for the related-row summaries in findings 1–2. |
| Repository status | RLS on Card aliases and GitHub slot; selected-family unique index and Card PK; full_name subquery LIMIT 1, JSON array element comparison defeats keyed repository-ID lookup; repeat eliminated by finding 1. |
| GitHub connection | One RLS SELECT of at most one installation row, tenant PK `MIG/20261110000000_github_installations.sql:24`; explicit LIMIT unnecessary under singleton invariant. Full stored repository array is returned; list pagination/filtering belongs in the joined Repository projection when that array grows. No provider network call in get(). |
| Card list | One data SELECT plus timeout SET; RLS and lifecycle/kind/name/cursor predicates; LIMIT <=201; ordering/search index and overprojection defects in finding 10. No exact total query is performed. |
| Principal page and counts | 2 SELECTs, explicit current_tenant predicates; page LIMIT <=101 and principal ID continuation, exact status count over filter without continuation. Name/email filters are exact equalities, not substring search. Role predicates join scoped indexed bindings. Shell duplicates these reads, finding 9. |
| Access summary / keys | Access's four SELECTs and broad collection filtering: finding 8. Keys: tenant-scoped principal lookups plus one `(created_at,id)` keyset page; matching `auth_api_keys_page` index in `MIG/20261102000000_local_users_personal_keys.sql:160`; metadata only, no secret returned. |
| Role list | One exact but unbounded role/member-count SELECT; tenant predicate; correlated role-holder count over Users/Services/Groups; no LIMIT. For grant selectors use a narrow paged role-choice projection; for rail use count(*) (finding 9), not all role permissions/member counts. |
| Queue status / dispatch | `SQL/queries/verifier_executions.rs:657–680`: RLS, execution equality, Card PK joins; execution PK from `MIG/20261016000000_verifier_executions.sql`; dispatch execution lookup uses the tenant/run/operator expression index from `MIG/20260601000029_verifier_runs.sql:206`, with run_id renamed execution_id by `MIG/20261016000000_verifier_executions.sql:84`. It does not cover dispatch_id ordering, so the matching dispatch set still sorts. Two SELECTs; no dispatch LIMIT; repeated by each inspector subsection. Do not describe queue+dispatch as one SQL statement. |
| Accepted checkpoint / result | InputResolver latest_state has execution equality + event + ORDER BY sequence DESC LIMIT 1; result joins results/outputs/inputs and LIMIT 1. SYSTEM caller retains tenant context and trusted-parent authorization. Daily time partition bounds absent; equality Blooms exist on execution/result IDs. Repeated reconstruction and metadata queries: finding 4. |
| Verify list / discovery | `LIB/observe.ts:444,1553–1588,1614–1634`: RecordTable has range/filter/limit; discovery uses the same range and exact SQL grouping sets for facets and bucketed charts. Ranking/tail folding is SQL, not an overfetched raw-event aggregate in JS. No PostgreSQL index migration applies to Bifrost; managed time partition + UID/Bloom definitions apply. These two reads share a population and can be composed in a single response/statement using tagged rows; current discovery already combines three former panel reads. |
| Review sets / drift | SQL/HTTP and pruning defects detailed in findings 5 and 12. `max_rows` constrains collection, not underlying file scans; output-side dynamic pruning needs plan proof. |
| Platform directories | Operator-authorized, intentionally global; one SELECT per directory, no LIMIT; workspace ordering index missing; finding 13. |

## Other route sweep and interaction accounting

- `repositories/[name]/+page.server.ts` totals policy's 3–8 calls plus 2 activity/label calls = 5–10. Activity is a bounded 25-row execution query over ACTIVITY_LAST with Repository predicate; no per-execution detail calls. The range guard is useful; version enumeration and names remain findings 6 and 11.
- Review-set route totals 3 HTTP normally or 4 pinned including labels, with history/pin stage then members then labels. No extra Repository Card/connection lookup is made there. Findings 5 and 11 cover its defects.
- Tenant layout adds browser session enumeration and `/principals/me` independently on initial load (`ROUTES/t/[tenantKey]/+layout.server.ts:26–34`); layout dependencies permit reuse across tenant-local navigation. Account Settings also reads `/principals/me`, duplicating the initial identity read; route through one per-request shared profile result when fixing layout/page composition. Account Settings's profile, credential page and methods reads are concurrent, not a per-key fan-out.
- Access mutations in access.server.ts send one mutation request each (bulk invitations are one POST, not one request per address). Framework invalidation can reload the page/layout afterward; the budgets above apply again. No speculative background refresh or extra mutation-confirmation fetch was found in that helper. Account selection is encoded in the page URL, so it reruns the page's collection reads alongside the drawer; isolate the drawer read or compose/reuse the same request when fixing finding 8.
- Settings Integrations index reads the GitHub connection once; entering its GitHub child then executes finding 1. The child connection BFF is an intentional cookie-authentication boundary, not an additional backend join. Settings root redirects to People with no business-data read; make navigation links point at the destination to avoid that redirect on ordinary entry.
- Tenant Settings Roles, Sign-in and Secrets are unowned except the TASK-005 Secrets deployment links. Roles uses the member-counting collection noted above. Sign-in starts methods and connection/policy reads concurrently. Secrets starts its owner reads concurrently; operator connections and trusted issuers are whole tenant lists (`SQL/queries/operator_connections.rs:49–51`, `auth/trusted_issuers.rs:60,122`), then Secrets filters issuer client_auth in JS. These configuration lists have no UI paging/SQL LIMIT; extend the existing list owners with server filter + cursor rather than claiming they are bounded by Promise.all. This is the same list-bound defect as findings 9/13, not a separate fan-out. RLS remains in force. No extra TASK-005 Gateway finding is assigned here.
- Platform provider/mail pages read their fixed provider set / singleton configuration in one request each. Platform root currently downloads the directory for counts (finding 13). Platform Secrets maintenance is an explicit maintenance operation, not a page-load list or a performance sampling loop. Authentication/callback/reauth/logout routes perform their required credential transitions/redirects, not data-panel fan-outs; protocol redirects are not removed to meet a dashboard request budget.
- Execution cancel and approval interactions each send one mutation; subsequent inspector reload repeats findings 3–4/12 as applicable. Download BFF obtains a plan then redirects/serves authorized content; count the plan and actual content transfer separately. Small-file preview refuses files larger than 65,536 bytes before requesting content (`execution.ts:175–179`); buffering that already bounded file is not reported as an unbounded-download defect.

## Already-optimal loaders / read portions

These are local read budgets, excluding the shared layout/inspection costs explicitly listed above; this list does not approve a whole page carrying another finding.

- CardFacts, PromptMessages, PromptVariables and VerifierDefinition share the root exact Card within one context: zero extra HTTP/SQL after that root; presentation/definition projection only.
- RelationshipList reuses the root relationships: zero extra HTTP/SQL; root relation pagination remains finding 2.
- A refused/missing Card gates dependent Card panels: no dependent HTTP/SQL.
- GitHub connection read / Settings Integrations index: one HTTP, one tenant-PK singleton SELECT, no provider fetch or per-repository request.
- Repository activity list: one time-filtered, Repository-filtered, LIMIT 25 Bifrost query; no row status requests.
- Verify discovery alone: one Bifrost SQL/HTTP for exact facets and both charts through grouping sets, range predicates and SQL ranking; no per-panel requests.
- Verify list-only navigation: one bounded population query; unchanged support is not reread on every list pagination event.
- Credential page portion of account drawers: one bounded metadata SELECT after principal validation, matching tenant/principal/time/ID index; zero per-key reads.
- Platform mail and fixed social-provider page loaders: one request each to the owning configuration surface; no variable row fan-out.
- Settings root redirect: zero domain HTTP/SQL; direct destination navigation avoids the routing hop.

## Verification required before closing

Pin actual HTTP requests and SQL statements, not executor.run invocations or Promise.all groups. Use fixed functional fixtures whose row counts cross old caps and confirm tenant/permission refusals. SQL counters must include hidden hydration/inspection reads and explicitly classify SET/transaction overhead; Bifrost tests must assert predicates and narrow projections on both sides of joins, plus pruning evidence where static shape is insufficient. Exact aggregates stay in SQL; sums/formatting over already grouped chart buckets are conventional and are not an additional defect.

No benchmarks, caches, materialized views, new coordination protocols or generic query framework are required by these findings. Migration/index changes and any typed PR projection must be handled through the approved contract workflow; none was implemented during this audit.

Severity totals: **16 blocking, 0 minor**.
