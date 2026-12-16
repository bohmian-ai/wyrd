# TASK-002 r2 findings validation

Recommended verdict: FIX_REQUIRED.

## Subject and scope

Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-002-r2`.
Candidate: `c7cdcc3b736893402069b4e5d5ef276c9de4fc17`.
Prior candidate: `59e35a34bc2f88e560a353f49bd48d4a43dc16e4`.
Original base: `7a875f1fb6175e4e5a22abfa48f640a7895b157f`.
Approved contract: SPEC-wyrd-ui-refresh revision 4.
Original task: `changes/active/wyrd-ui-refresh/tasks/TASK-002-observe.md`.
Prior remediation: `review/TASK-002-r1/TASK-002-R1-observe-correctness-and-fidelity.md` within the change packet.

This is a focused closure audit of FIND-TASK-002-1 through FIND-TASK-002-6 and the affected consumers of the remediation. The comparison is `git diff 59e35a34b c7cdcc3b7`; unrelated Query-task changes and other review records merged into that range are excluded. The cumulative candidate and prior source-backed acceptance evidence remain context. No task-wide discovery was restarted.

Authority: current user instructions; root AGENTS.md and the applicable SQL rules; approved spec REQ-001, REQ-005 and REQ-030; approved mock source; the maintainer-designated revised task-review skill and current implementation-plan.md in the `wyrd-ui-refresh` worktree; spec-driven development, TESTING.md, maintainer-style guidance and the wyrd-ui skill. In particular, the current plan retains the Service-description ruling, exact-aggregate rule, mock rule and conventional-UI proportionality rule. It grants no exception for the remaining description or fifth-series differences. Older task metadata and execution-order prose do not override approved revision 4 or revised behavioral-proof rules.

CodeGraph was consulted before tracing source. The affected flow is `overviewQueries` → `loadObserveOverview` → Overview server load/page; `overviewQueries` also supplies portable Query and saved-dashboard SQL. Shared Chart renders Overview's trend mode and existing non-trend Query, Service and dashboard consumers. Focused proof owners are `src/lib/ui-pages.test.ts`, `src/lib/ui-library.integration.test.ts` and `src/lib/ui-pages.integration.test.ts` under `crates/wyrd/wyrd-server/wyrd-ui`.

## Closed findings

**FIND-TASK-002-1 — CLOSED.** `packages/ui/src/lib/observe.ts:1253,1305,1309-1316` uses `percentile_cont` for whole-range, bucket and Service latency over the same deduplicated root population. The real-source test at `src/lib/ui-library.integration.test.ts:741-841` ingests unequal 12/30/47/95/160 and 210/333/870 ms populations, checks whole-range and bucket p50/p95 and both Service p95 values, reruns portable latency SQL and checks saved Latency uses that SQL. The independent expected interpolation accounts for the installed engine's six-decimal interpolation weight; it does not average quantiles or restore an approximate aggregate. The earlier root-population test now also asserts explicit p95 values. Unit Query-handoff assertions reject `approx_`. Recorded execution is two focused real-source tests passing. Existing root deduplication, matching-child selection and tenant separation proof remains applicable.

**FIND-TASK-002-2 — CLOSED.** `observe.ts:1292-1298` orders the grouping-set whole row first and selected keys next before LIMIT. `grouped` caps visible keys at 200, and the new `truncated` result and page footer disclose bounded coverage. The real-source regression at `ui-library.integration.test.ts:741` supplies 202 unrelated log/metric keys plus the late-sorting selected key, checks the selected records, error count and latest timestamp, and confirms unselected truncation. These assertions exercise the actual SQL/server boundary. The bound remains a conventional display/choice limit, not a promise of exhaustive inventory; no whole-catalog sweep or per-Service query was added. The selected key no longer disappears because unrelated groups consume the cap.

**FIND-TASK-002-5 — CLOSED.** Overview's store-failure panel now renders Try again and calls SvelteKit `invalidateAll()`. The focused component test at `ui-pages.test.ts:1823` opens the selected investigation with all telemetry unavailable, restores the executor, activates the actual button, reruns the actual load for the same investigation and asserts populated results, disappearance of the error and retained Service selection. The existing real browser journey still exercises the page/load/URL path. This is sufficient for the conventional invalidation control: the prior remediation explicitly allowed focused component/browser proof. It does not claim a real-store outage browser test, and no fault-injection framework or recovery protocol is warranted for this button.

**FIND-TASK-002-6 — CLOSED.** The six affected Overview test titles and their scenario-tagged comments now describe behavior without task/scenario prefixes. Source comparison verifies the mechanical change; assertions remain intact and the task records updated selectors and focused passing runs. Unrelated predecessor comments are outside this finding.

## Retained findings

### FIND-TASK-002-3 — INCORRECT — Available descriptions still depend on release history

Closure claim: REVISED; partially corrected, remains open.

Authority: REQ-001/REQ-005 approved mock fidelity and the current plan's explicit TASK-002 Service-description ruling. `architecture/wyrd-design.md`, Heavy artifacts, requires Service descriptions in the same list-row projection. The mock's Service row shows its description beside the version. No approved bound says a visible Service loses its available description after a particular number of declarations.

Location: `packages/ui/src/lib/observe.ts:1403-1411`, especially the name-only filter and one `limit: 200` page. Registry ordering is `crates/wyrd/wyrd-sql/src/queries/cards/list.rs:112-126`, oldest registration first. The Overview page consumes the `name@version` description map for the visible row.

Starting conditions and trigger: a readable Service has 201 registered versions, only its newest described version reports in the selected telemetry range, and the viewer opens Overview for that Service. This is ordinary versioned deployment history, not a need for an exhaustive telemetry table. Alternatively, 200 historical versions of one visible family can crowd out a second visible family's description in the combined page.

Expected: the visible observed version displays its available authorized description. Actual: filtering by names removes unrelated families, but still retrieves the oldest 200 versions across all selected names and ignores continuation. The current observed version is absent from the map, so its row silently falls back to the version alone. The implementation comment and evidence explicitly acknowledge the single-family case. The new real-source test proves only exclusion of 201 unrelated names, with one version of the described observed name; it does not exercise this remaining history-dependent path.

Consequence: the original visible-row identification defect persists under normal repeated releases. The new telemetry truncation disclosure does not describe registry-description loss and need not appear at all for these one-row or two-row telemetry cases; limiting displayed telemetry rows does not justify losing the description of a row already displayed. The declared 200-version limit is therefore not an accepted closure exception.

Smallest correction boundary: keep lookup at the existing bounded Card-list projection/filter owner and select the relevant visible versions rather than their entire family histories. Preserve authorization, the same-row description projection and bounded work; do not introduce per-row hydration, an unbounded page sweep, caching or durable state. Existing Card UID filters are usable when the observed identity has a resolved UID; do not assume that every generic OTLP row has one. If that identity is unavailable, extend only the owning list filter as needed to express the already-required exact visible identity, rather than adding a generic lookup framework. This finding does not mandate a new endpoint or public contract redesign.

Observable closure: extend the existing real-source Overview seam with more than 200 versions of one observed name and a described currently observed version beyond the old cap. Assert that exact version's description and bounded request count. Include two visible names whose combined histories exceed a page, so one family's history cannot hide the other's visible description. Retain the existing unrelated-history, denied-Card and empty-load behavior and adjust the query-count guard to the intended bounded plan. A component assertion can confirm the already-tested description map reaches the visible row; rerun the focused existing browser Overview journey.

### FIND-TASK-002-4 — DRIFT — Fifth trend series loses the approved distinct style

Closure claim: REVISED; all previously identified spelling/first-two-series differences corrected, fifth-series styling remains open.

Authority: REQ-001 approved mock; current plan's mock rule and standing exceptions; wyrd-ui's color-independent series convention. `design/mock/src/admin/LineChart.svelte:7-13` defines five styles, including fifth-series cross marker and `1 3` dash. There is no ruling permitting the fifth style to be discarded because the existing renderer has four shapes.

Location: `packages/ui/src/lib/components/Chart.svelte:105-120`, `marker` at line 288 and its trend plot/legend consumers. Overview passes trend mode for Requests, whose series are the actual observed environments.

Starting conditions and trigger: open a range with requests from five environments. Five environments are supported by the SQL/result/chart path; no four-series product bound exists. Expected: the fifth Requests series and its legend use the mock's fifth cross/`1 3` style. Actual: `TREND` has four entries and cycles the entire pair, so the fifth series repeats the first circle/solid style. The difference exceeds the stated "reusing the circle marker": its dash also repeats. Readers distinguishing series without color lose the first/fifth distinction that the mock supplies.

Evidence: direct source comparison establishes the style table and modulo selection. The new test at `ui-pages.test.ts:1742` asserts only the first two Latency styles; the recorded captures do not establish five-series fidelity. The evidence explicitly lists the missing fifth mock style without an approving ruling.

Consequence: an explicitly required, straightforward chart convention remains unimplemented on a supported population. The remaining limit is not acceptable under the strict mock rule; adding one style and marker shape is conventional renderer work, not disproportionate machinery.

Smallest correction and closure: complete the existing trend style/marker owner with the mock's fifth cross/`1 3` pair and preserve non-trend behavior. Add a focused component assertion using at least five trend series, checking plot and legend fifth style and first/fifth distinction. Retain the existing first-two-series and non-trend chart assertions. Reuse the existing Overview mode/width captures for a targeted five-environment comparison if recording visual fidelity; no renderer framework, backend change or broad journey suite is required.

## Affected behavior and proof

The Overview SQL still performs five independent Bifrost requests in one executor batch: pooled roots/trends/totals, Services, logs, metrics and failures. The existing node executor runs batch entries concurrently. The dependent description lookup is zero registry reads for no listed rows and one registry read otherwise, after the visible identities are available. No chart issues an additional read. The unit test at `ui-pages.test.ts:1823` asserts batch sizes `[5, 1]`, five Bifrost operations, the actual name filter, bound range and empty-load `[5]`; the real-source seam independently asserts `[5, 1]`.

Range preset, brush and Service/environment changes rerun those five Bifrost reads. Save itself executes zero Bifrost queries and one analytics creation request; the saved three-panel copy executes three distinct queries through the existing shared dashboard executor. Open in Query transfers SQL and binds; SQL runs on Run. Existing Traces/Logs/Metrics support/detail/selection counts and their prior audited owners are unchanged by TASK-002 remediation and are carried forward from r1 rather than rediscovered.

All new SQL scan branches retain bound time predicates: the grouped signal scans, root selection including matching-child scans, Services' span producer and joined root producer, and failures. Selection literals remain bound, and authenticated client/Oracle providers preserve tenant authority; Cards use the existing tenant-bound registry owner. The changes add no new SQL permission capability, lifecycle coordinator or durable state. Exact aggregates and bounded selected-first grouped reads are appropriate at these existing owners. Source-based query wait coverage requires no benchmark for this UI task.

Shared Chart's new markers/dashes and date formatter are gated by `trend`; the existing non-trend marker/dash tables and date spelling are preserved. Overview count/duration/age formatting matches the referenced mock helpers, and the Error rate display caption changes the shaped display column without changing portable SQL. Query handoff continues to use `chart.executed` SQL/params. No additional material regression was found in the touched paths.

REQ-005 unique roots, error alignment, matching-child selection, contextual links, source isolation and editable-dashboard copy retain prior connected evidence; the changed exact SQL is covered by the new real-source proof and recorded focused browser reruns. REQ-030 Service description wire/SDK projection and the validated role-name writer are unchanged and retain r1's source-backed Rust/Python/TypeScript, codegen and sign-in evidence. The remaining description problem is at the consumer lookup, not the wire projection. No new specialist boundary was introduced; the focused remediation audit covers SQL, presentation and proof together without a missing material lifecycle or cross-tier review.

## Verification limits and convergence

The task's r1 remediation section records five focused Overview unit tests, two real-source seam tests and two focused browser tests passing; it also records all 166 UI unit tests, ui:check, codegen:check, 23 Observe journeys and seven targeted Observe browser journeys passing. Assertions were inspected rather than treating those test counts as proof of the unexercised limits. The supplied candidate lint log ends `exit 0`; `git diff --check 59e35a34b c7cdcc3b7` passed.

Local execution did not reach assertions: normal mise trust-state writes were denied outside writable roots; temporary mise state allowed startup, but pnpm failed with `ERR_SQLITE_ERROR` while opening its database. No new runtime pass or product failure is inferred. Screenshot files named in evidence are unavailable in this checkout, so visual closure uses source/assertion inspection and the recorded captures rather than a claim of independent screenshot inspection.

Candidate HEAD and tracked source remained unchanged at inspection. Reports are the only writes. Four findings close and two remain incomplete corrections within settled behavior; no new finding, specification ambiguity or additional machinery is required. This is the first remediation attempt, so the two-unsuccessful-round convergence condition does not apply. The next scope is only visible-version description resolution and the fifth trend style.
