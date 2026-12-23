# TASK-003 UI boundary review

Subject: base d2b87ea153f82be189d8532e2d4bd497cbc58010; candidate f5aef60f6f2b62f9100d371046f2615957550040. Approved specification revision 4. Full cumulative range inspected for this boundary. Source and tests remain unchanged.

Scope: Service Charts, Observe Dashboards, minimal Query handoff, approved mock parity, actual query fan-out and required UI proof. Governing sources: root AGENTS.md; revised task-review skill and workflow/testing documents in the maintainer-designated worktree; specification REQ-007–011; implementation-plan Orchestrator decisions and Maintainer hard rules; UI skill. Historical per-scenario RED ordering is not assessed. Accepted Service Charts differences 1–7 and the inherited header ruling are respected. There is no approved Dashboard mock; lack of one alone is not a finding.

## Navigation and source-backed coverage

- Service load: cards/detail/+page.server.ts load → loadCharts → inline dashboard execution and optional family dashboard execution. Definitions: lib/service-charts.ts. Rendering/editor: cards/detail/ServiceCharts.svelte. Server run_panels owns SQL execution and deduplication.
- Dashboard load: observe/dashboards/[id]/+page.server.ts → asset, chart picker and saved execute. Browser WyrdView → dashboardLoader → BFF /run → saved execute. Preview uses /preview → analytics/execute. Sharing uses /access and form actions.
- Query handoff: ServiceCharts onaction carries SQL, parameter values and exact service_uid; query/+page.server.ts runs draft analytics with scope for Service handoffs and existing bounded query for unscoped queries.
- Existing production browser journeys assert actual persisted layout, stale-save draft retention, family save refusal for a version-only editor, exact Service populations, declared new-version edit and SQL/bind/scope URL handoff. Pure host tests assert one browser execution per range and cancellation of a mocked Execute. Server journeys assert Bifrost deduplication by actual decision count.

## Independent query audit

Counts below distinguish HTTP requests, Bifrost queries and table scans. D is the number of declared charts included by chartsDefinition, currently min(declared count, 20). U(X) is the number of distinct successfully prepared SQL/parameter/population triples in X. Denied/invalid panels may stop before a Bifrost execution. A user-authored query can have zero, one or several scans. A single POST is not a single query.

| Page/action | HTTP analytics/query operations | Actual Bifrost queries | Metadata data reads, excluding transaction setup/auth middleware |
|---|---|---|---|
| Service Charts, no family dashboard | one dashboard list plus one unsaved execute | U(3 built-ins + metrics + D declared); normally 4 + D | exact Service read plus asset-list SELECT for the list; one exact Service read for scoped execution |
| Service Charts, family dashboard | above plus one saved execute | above plus U(family panel reads), deduped only within that second request | above plus Service read, dashboard asset SELECT and revision SELECT, then repeated per-placement lookups described below |
| Service range change | full Charts reload | same as opening | same as opening |
| Open New/Edit Service editor | none | 0 | 0 |
| Save family chart | create chart, get/update dashboard or create first dashboard, then reload | population-support EXPLAIN planning for associated definitions, then normal reload queries; EXPLAIN reads no result rows | normal mutation/reference checks; existing dashboard is read again by its BFF GET before server update checks |
| Save declared edit | Card get/declaration, then new-version load | 0 before reload; then normal load | Card operation reads/checks |
| Open in Query | navigation, no execution | 0 | 0 query-specific reads |
| Query Run, scoped | one analytics execute | one submitted SQL query | one exact Service read plus any referenced definition lookups (draft handoff has none) |
| Query Run, unscoped | existing query operation | one submitted SQL query | existing query admission metadata |
| Dashboard library | one list | 0 | one list SELECT |
| Open saved dashboard | asset GET, chart list GET, saved execute POST | U(all prepared panel queries), up to four concurrently | asset GET uses two SELECTs; chart list uses one SELECT; execute uses two dashboard SELECTs plus per-placement reads |
| Dashboard range/selection change | one BFF /run, one saved execute | U(prepared panel queries) | two dashboard SELECTs plus per-placement reads |
| Edit/move/resize/add/open drawers | none, except Share access GET | 0 | Share grant list only |
| Save dashboard | PUT plus reload | reload's U(panel queries) | save validation/reference reads plus normal load |
| Preview chart | one analytics execute | one SQL query | inline definition needs no saved-asset SELECT |
| Grant/revoke | mutation plus access GET | 0 | access-binding reads/writes |

The three built-ins execute verification.results once, gateway.calls once, and a signals UNION ALL over traces.spans plus logs.records. Metrics executes metrics.points once. Thus without declarations there are four Bifrost queries and five table-scan occurrences. Every fixed query has a lower/upper predicate on its owning time column. Oracle restricts tenant and structured Service population before aggregation; bound viewer authority remains independent. Fixed aggregates are in SQL, except the cost grand total noted below. Declared/user-authored SQL controls its own range bindings; the real journey's declared count deliberately has no time predicate, so its scan covers the exact Service population over all retained time. This is distinct from the fixed time-bounded panels.

Identical SQL reads are deduplicated per execution and capped at four by run_bounded. Different authored queries are not treated as equivalent. No result cache crosses callers. Metric names are split from one result, without one query per discovered metric. Family saved execution starts only after both list and built-in execution finish, despite only depending on the list. Saved chart/query pins are repeatedly resolved serially before queries start.

The production browser tests at ui-pages.integration.test.ts:4578 and :5296 count backend HTTP operations. They cannot catch an extra Bifrost query inside an execute handler. The pg_analytics decision-count tests at :590–627 and :698–727 prove server deduplication for their isolated fixtures, not the Service page's fixed four-query/five-scan plan or actual per-page-load query count.

## Proposed findings for independent validation

### UI-1 — INCORRECT: a title edit replaces declared parameter semantics

Authority: REQ-007 typed definitions; REQ-010 declared-chart editing through a new version; S03b/S05a.

Location: ServiceCharts.svelte:44–57, :60–63, :179–185; service-charts.ts:176–190; cards/detail/+page.server.ts chartOf and declare action.

Starting condition: a valid declared chart uses `$1` bound to an integer variable with default 10, for example an integer threshold in a WHERE predicate. Trigger: open Edit, change only its title and save.

Expected: the new Card version retains the existing query's typed bindings while applying the requested edit. Actual: edit seeds only SQL and visualization; editedChart always rebuilds parameters with bindsOf, mapping `$1` to range_start. The title-only edit replaces integer 10 with an RFC3339 timestamp, breaking or changing the query. ServiceSpec.validate_charts allows all ParameterBinding forms; it does not restrict declarations to the three page bindings. The current journey uses a no-parameter stat and cannot detect this.

Smallest correction: preserve the existing declared query's typed parameter declarations when editing fields that do not change them, and expose a supported way to retain/edit those declarations when SQL changes. Reuse the shared query-definition contract. Prove a title-only edit of a non-page binding through the real declaration/reopen/run journey; do not introduce another query engine.

### UI-2 — MISSING: valid declared charts beyond twenty silently disappear

Authority: REQ-010 ServiceSpec.charts support; S03b. REQ-011 caps each Dashboard execution at 24 panels, not the Service declaration's chart count.

Location: service-charts.ts:110–120; ServiceCharts.svelte:151–160; wyrd-spec/src/card/service.rs:75–91.

Starting condition: a valid Service declares 21 uniquely named structurally valid charts. Trigger: open Charts. Expected: each supported declaration is rendered or accessible through a bounded page. Actual: chartsDefinition slices to 20, while the UI iterates all 21 and displays an Edit button for the last one with no chart, outcome or explanation. Service validation accepts this Card. No approved chart-count limit authorizes silent data loss.

Smallest correction: make every accepted declaration accessible with ordinary bounded pagination/batching that preserves the existing per-execution 24-panel limit; do not silently truncate or invent a new public restriction. Add focused boundary proof around the twentieth/twenty-first chart.

### UI-3 — VIOLATION: saved pins are resolved repeatedly in a serial metadata N+1 loop

Authority: REQ-011 resolve pinned references once per request; Maintainer hard rule 2 repeated reads.

Location: server components/analytics/service.rs:1568–1600, :1266–1280, :229–265, :332–340; SQL queries/analytics.rs ASSET_SQL and REVISION_SQL.

Starting condition: a dashboard places the same saved chart twice, and that chart pins a saved query. Trigger: execute dashboard. Expected: resolve each exact pin once for this request and caller. Actual: each placement performs chart asset SELECT, chart revision SELECT, query asset SELECT and query revision SELECT. With P repeated placements there are 2 + 4P analytics metadata SELECTs, including the dashboard asset/revision pair; two such panels issue 10 rather than 6 unique definition reads. Inline-query saved charts use 2 + 2P SELECTs. Scoped execution adds its Service read. All run serially before Bifrost starts. Later SQL deduplication does not eliminate these reads.

Smallest correction: keep request-local resolved-pin reuse under the same caller/version context, reusing existing load/revision owners and preserving per-decision audit obligations. No cross-request cache or durable state is needed. Assert repeated chart/query pins are resolved once alongside the existing actual-query dedup test.

### UI-4 — VIOLATION: independent family execution waits for built-ins to finish

Authority: Maintainer hard rule 2 independent reads run concurrently.

Location: cards/detail/+page.server.ts loadCharts: the Promise.all of defined/list is awaited before starting the family execution.

Starting condition: an existing family dashboard and a slow built-in/declared chart. Trigger: open Charts or change range. Expected: family execute can begin when its list resolves. Actual: it waits for every built-in/declared execution to settle, adding their complete latency ahead of family charts despite no data dependency.

Smallest correction: chain family selection/execution from the list promise while the unsaved execution runs. Prove the family request starts before a held built-in execution settles, without changing per-execution concurrency rules.

### UI-5 — VIOLATION: cost grand total is aggregated in the browser

Authority: Maintainer hard rule 2 aggregation outside SQL; UI skill server-owned aggregation; TASK-003 ruling single-currency cost total from the same grouped read.

Location: service-charts.ts:153–165 and usage SQL at :70–77.

Starting condition: multiple costed usage buckets share one currency. Trigger: load Model usage. Expected: SQL derives the exact same-currency total, UI formats it. Actual: browser sums converted Number bucket costs with reduce; the query first casts source cost to DOUBLE. This violates the mandated aggregation boundary even though it yields the expected $18.40 fixture. The ruling permits a total from the same read, not browser-owned aggregation.

Smallest correction: return the single-currency grand total from the same SQL read, with source precision retained until display formatting; leave currency formatting in the UI. A window/aggregate in the existing query suffices. Test multiple buckets and mixed currencies against real query results.

### UI-6 — DRIFT: remaining declared-chart layout differs from the approved mock

Authority: Maintainer hard rule 1; UI skill mock source priority; S05a.

Location: mock pages/ServiceCharts.svelte:283–284 and its second declared panel; production ServiceCharts.svelte:151–160, :284–288; task evidence difference 9.

Starting condition: two declared charts, a timeseries followed by a stat, at desktop width. Trigger: open their Charts view/editor. Expected: mock's flex 2:1 declared-chart proportions and wrapping (first min 320px, second min 200px). Actual: both occupy equal shared-grid columns using a 300px minimum; task difference 9 explicitly records this remaining deviation without a ruling. This is available presentation data, not a server gap or spec conflict. The selected outline itself is implemented, so its absence is not alleged.

Smallest correction: match the mock's declared-panel proportions/wrapping while retaining shared Chart rendering. Verify same-width light/dark views with the same two chart types. No new layout engine is needed.

### UI-7 — MISSING: Service editor has no preview promised by the ruling

Authority: implementation-plan TASK-003 Service Charts ruling: edit Shape checks from structural validation plus one preview. Accepted omission of the original mock's static shape checklist does not remove this replacement.

Location: ServiceCharts.svelte:170–210; cards/detail/+page.server.ts actions.chart and actions.declare.

Starting condition: edit a declared chart's SQL or column mappings. Trigger: inspect/save the edit. Expected: structural validation plus one preview exposes schema mismatch. Actual: the editor contains fields, YAML preview text, binds and Save, but no query preview action/result; neither action calls analytics execution before storing. The existing Dashboard editor has a real runPreview and /preview owner, showing an existing mechanism. The read-only YAML string is not a schema preview.

Smallest correction: reuse shared analytics preview for the Service editor, including exact Service population and current viewer authority, and show its schema outcome. Keep saving structurally validated definitions independent of preview success unless authority explicitly says otherwise. Prove a schema-mismatched edit is exposed in preview without mutating the old Card.

### UI-8 — EVIDENCE_GAP: actual page query counts and obsolete backend reads lack required regression proof

Authority: hard rule 2 query-count regression; REQ-011 cancel obsolete reads; S04c/S04d.

Locations: ui-pages.integration.test.ts:4539–4646, :5233–5381; dashboards-host.test.ts mocked counting helper and range-abort test; task S04d; server service.rs run_panels cancellation token; BFF /run request.signal.

Expected proof: production page path asserts actual Bifrost query count per load/interaction, and a superseded execution stops the obsolete real server reads while a new range and independent panels work. Available proof counts HTTP requests, asserts mocked AbortSignal cancellation, and separately asserts server deduplication in non-page fixtures. The production range-change journey waits for the old execution to settle before changing range. No real held analytics request or query settlement is asserted. Forwarding request.signal and constructing a drop guard do not establish runtime disconnect propagation through SvelteKit/fetch/Axum.

Smallest correction: extend focused production browser/BFF/server journeys using existing query-count and deterministic hold/settlement support. Assert four fixed Service queries plus declared/family unique reads, no reads for editor/layout-only interactions, and obsolete real reads settle after supersession/navigation. Production changes are required only if those tests expose a defect; no new cancellation protocol is prescribed.

## Scope limits

Query cancellation beyond the mock and backend gap above is not asserted defective from source alone. The BFF forwards request.signal and the server shares a drop-guard token across bounded panel reads. Execution requests do not share a result cache across authorization contexts. No exotic coordination, durable cancellation state, benchmark or generic framework is requested.

## Verification limits

Source, actual assertion bodies and recorded execution results were inspected. Supplied lint log is reported by orchestration as exit 0. The availability command `MISE_STATE_DIR=/tmp/wyrd-review-task003-mise-state MISE_TRUSTED_CONFIG_PATHS=/home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-003-r1 mise exec -- sh -c 'command -v pnpm; command -v docker'` exited 0 and located both executables in the mise install tree. No Docker service access, pnpm test execution or browser run was attempted by this boundary review; no such setup is claimed unavailable. This boundary review did not mutate source, build artifacts or tests or rerun production browser infrastructure. The immutable subject and limited write boundary were preserved. Missing runtime proof above concerns the supplied assertions themselves, not an environmental setup failure.
