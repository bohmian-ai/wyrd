# TASK-004 UI and query boundary review

Subject: candidate `34e9401cf19acca6fc9cc3745f428a412f081f86`, cumulative base `0fcf7c6daae6c28d482b2894379af68d754213e8`. Inspected the two-dot diff. Approved contract: `spec.md` revision 4; TASK-004's revision-2 metadata does not narrow that contract. S05b's physical expiration remains dependent on unmerged TASK-009 and is not a finding here.

Scope: REQ-001 and REQ-016 UI delivery, S05a/c/d, approved mock fidelity, and the mandatory query audit through Settings Usage, server reads, inventory and live-snapshot storage. Read the revised review skill and workflow/testing documents in the maintainer-designated change worktree, root AGENTS.md, the UI skill, the task, implementation-plan.md rulings, and the owning ingress-accounting and usage architecture sections. CodeGraph was consulted before source tracing; its broad queries did not return most target bodies, so remaining source was inspected directly. No production files or tests changed.

## Boundary trace and independent query count

The new route is `src/routes/t/[tenantKey]/settings/(admin)/usage/`. Its server load calls the existing session-authenticated `read` once for `/usage`, passing the selected UTC month's bounds and daily granularity. The server handler delegates to `UsageReports::read`. Tenant identity comes from the caller, not a browser-selected tenant parameter.

| Trigger | BFF calls attributable to Usage | Oracle statements | Additional read work |
|---|---:|---:|---|
| Normal page load, current or previous supported month | 1 | 2 | Accounting cutoff; freshness; tenant table enumeration; per-table catalog/metadata and manifest reads; authorization/system-principal setup |
| Month change | 1 | 2 | Same storage measurement and ancillary work, despite storage being independent of the selected month |
| Chart/Table switch | 0 expected from tracked load inputs | 0 | The load tracks `period`, not `view`; page switches presentation |
| Legend toggle | 0 | 0 | Local chart visibility |
| CSV export | 0 | 0 | Data URL from loaded report buckets |
| Read refused before execution | 1 | 0 | Permission refusal |
| Range entirely before the served retention bound | API-dependent | 1 | `rows` short-circuits; storage inventory still executes |

The two normal Oracle statements are:

1. `components/usage/service.rs:255-268`: grouped byte/row/object sums over `bifrost.system.usage_hourly`. Bound `hour_start >= $1 AND hour_start < $2`, plus meter version. The caller tenant's SYSTEM read authority resolves only that tenant's physical table. Grouping is SQL; the time range prunes daily partitions. No per-source or per-day statement fan-out.
2. `components/storage/inventory.rs:383-410`: one aggregate statement over `bifrost.storage.objects`. It deduplicates completed paths and excludes deletion paths or deleted Cards. There are three logical references to the same tenant inventory (completed rows and two deletion subqueries). This is a repeated same-table read shape inside one statement, not three Oracle requests. An all-time measure deliberately cannot prune by the selected ingress period; doing so would omit retained older objects. Tenant isolation is provided by SYSTEM authority and the physical binding in `ObjectInventory::query`, not a literal `data_tenant_id` clause in this logical-table SQL.

The explicitly visible non-Oracle reads include one accounting-start statement, one tenant-RLS freshness statement, one tenant-RLS table-list statement, and two independent SYSTEM-principal lookups (usage and inventory each resolve theirs). Transaction setup/commit, permission setup and cold Oracle cut resolution add their own control-plane work; the task's table is not a complete PostgreSQL round-trip count. `BifrostCatalog::stored_bytes` additionally performs one `SqlCatalog::load_table` per registered tenant table, then loads its current manifest list and each manifest. For T tables with snapshots and M total current manifests, the source explicitly requests T catalog/table loads, T manifest-list loads and M manifest loads, after enumeration; tables without snapshots skip their manifest work. Physical object hits can depend on library caching, but this new path bypasses this owner's shared cut, metadata and manifest caches. Eight concurrent tables is a concurrency limit, not an eight-table total bound.

The four report inputs run concurrently (`service.rs:95`); table and object storage measures run concurrently (`:173`). Per-table work is bounded to eight concurrent tables, while manifests within one table are awaited serially (`bifrost_catalog.rs:1905-1907`). The two Oracle statements read different tables and serve different ranges, so there is no same-table pair of Oracle requests to combine.

Aggregation outside SQL is present and must be reported: `service.rs:116-117` sums the already-grouped day/hour buckets into source totals; `:147` sums source totals into the global total. The UI also sums day/source buckets for chart stacking, axis extent and daily table totals (`+page.svelte:71-74,152`). These are bounded sums of grouped integer results, not approximate raw-row aggregation. Exact SQL deltas are retained; this review found no source-proven numerical error in those sums. The manifest file-size sum is necessarily metadata processing under the approved live-snapshot storage ruling, not an alternative ingress estimate.

The query-count regression exists: `wyrd-testing/tests/bifrost/scribe/usage.rs:470-515` checks that `oracle_query_profiles_total` increases by two across three bounded ranges/granularities. It does not count the table catalog or manifest fan-out. `ui-pages.test.ts:1374` checks one mocked session request per direct load call; it does not execute SvelteKit navigation.

## Mock and appearance assessment

Read `design/mock/src/admin/Usage.svelte`, `StackedBars.svelte`, the usage data, and production page/component sources. Visually inspected all four supplied production images and their four matching mock images: light/dark at 1440 and 390 px. Artifacts are present at the scratchpad locations recorded in TASK-004. They show populated production, including real cutoff/freshness and small values, and mock sample data. They establish appearance, not automated browser journey assertions or the candidate identity of the running process.

Composition, labels, actions, table column ordering, token-based colours, chart fill patterns, section spacing and narrow table scroll treatment largely follow the mock. The eight server sources and resulting extra rows/legend wrapping are explicitly ruled. The stored-byte card's two Not measured values are explicitly ruled. Provisional/cutoff/backlog and denied/unavailable states are required by REQ-016; demo tags and SaaS commercial controls are correctly absent. Existing shell differences are assigned to other tasks in the plan. No screenshot shows a page-wide overflow in the supplied 390 px captures. The adaptive axis remains an unruled difference (UI-001).

## Proposed findings

### UI-001 — DRIFT: Usage replaces the approved fixed-GB axis without an allowed exception

Authority: REQ-001; implementation-plan.md Maintainer hard rules 1 and the standing mock-deviation ruling; approved mock `admin/Usage.svelte` defines `gbAxis` and passes `unit="GB"`.

Location: production `settings/(admin)/usage/+page.svelte:72-76,139`; task's mock-difference record item 3.

Starting condition and trigger: a tenant whose daily peak is less than one GB opens Usage. Expected: the approved mock's GB axis, unless a recorded maintainer ruling or spec/server-data exception permits a change. Actual: the implementation switches the axis to bytes, kB or MB. Supplied populated production images show kB, and item 3 explicitly says awaiting ruling. Server data availability does not prevent GB formatting, and no spec requirement calls for adaptive units.

Consequence: the shipped UI differs from the approved visual contract under the mandatory review rule. Smallest correction: restore the fixed GB axis at the page presentation owner, or obtain and record an explicit maintainer ruling before acceptance. No server or metering change is needed. Closure: source/visual comparison for sub-GB data in both modes and the affected chart check proves the approved unit.

### UI-002 — EVIDENCE_GAP: no executable Usage journey through the actual browser/BFF/server path

Authority: AGENTS.md Testing tier 1; REQ-030 connected delivery; S05a/S05c/S05d; revised TESTING.md and implementation-plan.md verification runners explicitly distinguish actual BFF/server browser journeys from fixture-only tests.

Location: `wyrd-ui/src/lib/ui-pages.test.ts:1374-1456`; no Usage case in `ui-pages.integration.test.ts` or sibling integration modules; task S05a/c evidence cites the component test as its UI proof.

Starting condition and trigger: a signed-in tenant opens Usage, changes period/view, exports, or encounters a permission refusal or unavailable accounting. Expected proof: the actual host/BFF uses the real server result and preserves tenant/range/error behavior and the specified interaction read counts. Actual proof: the test directly invokes `loadUsage` with a fabricated `browserSession.api`, returns a fixture `UsageReport`, and renders the component under mocked app state. It asserts useful component/URL/presentation properties but bypasses session authentication, real SvelteKit routing/navigation, and the backend. Real Rust/SDK usage tests cover the backend separately; they do not connect the browser consumer. Manual screenshots establish appearance only; no executable actual host journey or real-browser negative/interaction assertion is supplied.

Consequence: the required connected UI behavior lacks credible executable proof; this does not establish that the UI implementation itself is wrong. Smallest correction: add focused Usage coverage to the existing environment-owned UI integration runner, using real accepted/projected data and actual session/BFF/server consumers. Cover populated totals/export and month/view interactions with query counts, tenant/permission refusal, and unavailable accounting. Reuse existing fixture/service seams; no new production scaffolding or historical RED is required. Run the focused integration selector through the existing identity-UI harness and record candidate-bound results.

### UI-003 — VIOLATION: retained-storage measurement adds table-count fan-out outside the claimed constant query count

Authority: implementation-plan.md Maintainer hard rule 2 requires removing N+1 reads, reusing/combing reads and a query-count regression; the user explicitly requires independent fan-out assessment. Stored-byte correctness must retain the approved current-live-snapshot source.

Location: `vala-bifrost-redux/src/catalog/bifrost_catalog.rs:1868-1915`, called on every Usage load through `components/usage/service.rs:166-180`; regression at `wyrd-testing/tests/bifrost/scribe/usage.rs:470`.

Starting condition and trigger: an ordinary tenant registers multiple custom tables and repeatedly opens Usage or changes the month. Expected: current stored bytes with no avoidable per-table catalog N+1, with read-count protection covering the implemented measure. Actual: after one table enumeration, the new method invokes `SqlCatalog::load_table` once per table and directly reloads manifest state, bypassing existing batched `read_cut`/`read_cut_cached` and the node-wide metadata/manifest caches. It repeats the full measurement even when changing only the ingress period. The implementation's own comment acknowledges reading every table's manifests per call. The existing two-query assertion counts only Oracle statements, so it remains green while this fan-out grows with table count. The task's claim of no N+1 is consequently too broad.

Consequence: the mandatory performance/read-shape gate is unprotected and the page's work scales through avoidable catalog/metadata reads per registered table, including repeat visits to unchanged snapshots. Smallest correction boundary: reuse the existing BifrostCatalog batched cut/current metadata and immutable manifest-cache mechanisms for this exact live-file measure, preserving tenant identity and replacement/deletion semantics. Do not substitute `vala.file_list`, sum old snapshots, or impose a time filter on the all-time stored total. Add a focused multi-table/repeated-read regression covering catalog and metadata/manifest work as well as the two Oracle statements. Per-table immutable file metadata may still need enumeration on a cold snapshot; distinguish necessary cold I/O from avoidable catalog N+1 and repeated unchanged-snapshot I/O.

### UI-004 — DRIFT: legend selection is lost when returning from Table to Chart

Authority: REQ-001 and the mandatory approved-mock interaction rule. The approved `admin/Usage.svelte` owns `shown` in the page, passes it and `ontoggle` into the conditionally rendered chart, and therefore retains selected sources across view changes.

Location: production `packages/ui/src/lib/components/StackedBars.svelte:55-61` and `settings/(admin)/usage/+page.svelte:137-159`.

Starting condition and trigger: hide Traces with its legend button, select Table, then select Chart again. Expected: Traces remains hidden as in the approved mock. Actual: the page conditionally removes StackedBars in Table view; its private `hidden` state is destroyed and the newly mounted chart initializes an empty set, showing all sources again. Neither source availability nor the spec requires this difference; it is absent from the difference/ruling record.

Consequence: the implemented control loses the viewer's comparison selection during an approved view transition. Smallest correction: keep the source visibility selection at the page lifetime, as the mock does, or preserve the chart instance across view changes through the existing presentation owner. No server behavior needs changing. Closure: a focused interaction assertion hides one source, switches to Table and back, and checks its legend remains unpressed while another source stays visible.

## Verification limits and coverage status

Source and supplied screenshot inspection completed. No new browser runtime executed: this checkout has no UI node_modules, and the environment-owned real-server UI harness needs Docker services; the coordinating environment check found Docker socket access denied. pnpm itself is available. These are execution limits, not product findings. Supplied `ui:check` 125-pass evidence supports component checks but that lane excludes integration modules by default. The required backend Oracle-count regression has credible assertions and recorded execution; it does not waive UI-002 or UI-003. No benchmark was requested or run. The candidate remained `34e9401cf19acca6fc9cc3745f428a412f081f86` at the final identity check.

This specialist recommends retaining UI-001, UI-002, UI-003 and UI-004 only after independent validation. Physical expiry proof is deferred to TASK-009 as instructed.
