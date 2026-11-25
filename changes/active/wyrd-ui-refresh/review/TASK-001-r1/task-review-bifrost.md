# TASK-001 Bifrost boundary review

## Subject and method

Candidate: a997f3a5a6e539013739f8e8c362852c005b801f. Cumulative comparison: git diff 5539f1bc5 a997f3a5a. Original base: e262ec5d7. No integrated predecessor or prior review. Approved spec revision 3 governs TASK-001 despite its revision-2 metadata.

Scope: production Home and exact Service/Model/Data load paths, their SDK executor and query interactions; query cardinality, attribution, source authorization, pruning, aggregation and regression proof. Authority: AGENTS.md; spec REQ-001–004 and REQ-030; implementation-plan.md, Maintainer hard rules item 2; TASK-001 S01b, S02b, S03a/b, S04a; wyrd-ui skill Product boundary and Frontend rules; architecture/bifrost-design.md, Physical table identity and Query: Oracle; architecture/wyrd-security-posture.md tenant/query authority. CodeGraph was consulted before source tracing; source not returned by its capped output was inspected directly. No production files or tests were changed.

## Independent query enumeration

A query here means one executed bifrost.query operation, through nodeExecutor at packages/ui/src/lib/node.ts:62–78, Bifrost.stream and its collected result. Connecting the SDK or reading Card inventory is not counted as SQL execution. The executor uses the browser session client; no browser credential or direct browser-to-backend query was introduced.

| Route and state | Bifrost executions per load | Actual scans and other reads |
|---|---:|---|
| /t/[tenantKey], normal signed-in session with at least one listed Service | 3 | readObserved: traces.spans, 1h; readVerification: verification.results, 6h; readActivity: traces.spans, 6h, selected workload UIDs. Also inventory and one Service listing; one Verifier listing when failed groups exist, plus conditional per-UID fallback below. |
| Home, empty/denied Service listing | 2 | readActivity returns without executing when uids is empty. Observe and verification still execute; this preserves independently authorized action work. |
| Home, no browserSession | 0 | Early return; no executor operation. |
| Exact Service overview, readable Card with UID | 5 | verification.results once; traces.spans once; logs.records once; gateway.calls twice, all 6h. Header: exact Card and bounded version listing; facts/relationships reuse the Card memo. Naming adds at most one Verifier listing and conditional UID reads. |
| Exact Model overview, readable Card with UID | 2 | One drift query joins verification.results and execution_outputs, both 30d; one UNION ALL query scans traces.spans, logs.records and metrics.points, 6h. Artifact listing is a Card operation. Naming may add one Verifier listing and conditional UID reads. |
| Exact Data overview with at least one inbound Verifier UID | 1 | Drift join, 30d, restricted by Verifier UIDs. No telemetry query. |
| Exact Data overview with no inbound Verifier UID | 0 | readDrift returns explicit empty before executing. |
| Detail missing/denied/invalid Card or invalid reference | 0 | Header/reference gate returns before overview evidence reads. |
| Detail Versions, YAML or Files tab | 0 | These selected-tab early returns do not call loadServiceSections/loadSubjectSections. Card/YAML/artifact operations remain. |
| Other Card kinds on the touched detail route | 0 new overview queries | Existing kind-specific loaders remain responsible; no new Home/Service/subject helper is invoked. |

The counts follow Home +page.server.ts:36–81, detail +page.server.ts:33–75, service-host.ts:124–151, subject-host.ts:34–48 and overview.ts. They are not copied from the task table.

Interaction accounting:

- Copy digest, hover/focus, horizontal scrolling, responsive layout and the Home relative-time timer issue zero queries.
- Switching to Versions/YAML/Files issues zero Bifrost executions; returning to overview or choosing another exact Service/Model/Data version runs that target's load count above. Reload and navigation back to a non-reused server load have the same count.
- Clicking a component or related exact Model/Data/Service navigates to its target detail load and runs that target's count. Navigating to another Card kind does not run these overview reads.
- Open in Query is a URL navigation carrying SQL and typed binds, not an immediate query from the source page. The existing Query page has no load query; submitting its run action at query/+page.server.ts:20–40 executes one bounded bifrost.query with the supplied SQL. Re-running repeats one execution. This destination is owned by TASK-007 and unchanged here.
- Needs attention and verification-rate links navigate to the existing Verify route; they issue zero additional queries on the originating page. The destination's existing load is separate; the attribution carried to that destination is assessed in BQ-1.
- Open Traces, All Services/Cards, Open Repositories/New Change Request and relationship links leave the page; there is no background query, polling BFF, or extra source-page interaction read. Existing destination capability loads are not added by this task.

Naming fan-out is data-dependent: overview.ts:443 caps distinct UIDs at 20, lists 200 Verifiers, then lines 450–454 execute one cards.get_by_uid for each unresolved UID if the listing is truncated or fails. Thus Home/Service/Model can add one listing plus up to 20 UID reads; the normal table's one listing is not the worst case. Bound Service Verifiers and directly related subject Verifiers avoid naming reads. nodeExecutor batches operations concurrently; these are still N additional backend reads.

## Pruning, tenant binding and aggregate audit

Every introduced SQL scan carries its table's event-time lower and upper bound: verification ended_at, Gateway started_at, spans start_time_unix_nano, logs time_unix_nano and metrics time_unix_nano. readDrift predicates both r.ended_at and o.ended_at at overview.ts:393. The fixed SQL and typed bind list avoid interpolating input values. There is no missing per-row tenant predicate: Bifrost's tenant is a property of the authenticated physical table, not a row column (bifrost-design.md:200–211, 274–286). Oracle installs authenticated source authority before plan/source IO (1205–1214); nodeExecutor receives session.client(). No new mechanism weakens that binding.

Verification counts use SQL FILTER/GROUPING SETS, span counts use SQL aggregates, drift values are retained engine reports rather than recomputed drift, and currency amounts use decimal SUM in SQL without adding currencies. There is no average-of-quantiles path. However p95 is approximate, Gateway call totals are summed again outside SQL, duplicate same-range Gateway reads remain, and Service result grouping loses exact binding/workload context. Findings below distinguish these.

Four telemetry queries within Service and the verification-vs-telemetry pair run concurrently. Model drift-vs-telemetry runs concurrently. Home waits for the complete first Promise.all (inventory, Service listing, Observe) before starting verification/activity, even though the latter only require the Service listing; a slow independent Observe/inventory read serially delays them. Subject/Service evidence also starts after the header's version listing, although the selected Card already determines the evidence population. These are observable waits, not unproved throughput claims; no benchmark is requested or required.

## Proposed findings

### BQ-1 — INCORRECT: Service verification population and binding rates mix contexts

Authority: REQ-003 exact Service version, each component's own evidence; TASK-001 S02b; service-host.ts's declared exact population; UI skill prohibition on re-deriving server meaning.

Locations: service-host.ts:129–147; overview.ts:116–129, 152–159; ServiceOverview.svelte:169–180.

Starting conditions and trigger: exact Service A and B reuse the same exact Agent/Model component; run the same bound Verifier under B, then open A. Additionally, bind one exact Verifier to two components of A, with differing verdicts.

Expected: A's Service-context evidence does not claim B's workload results, and each binding row's rate and drilldown identify its own subject and workload population.

Actual: Service passes only subjects to readVerification; SQL restricts subject_card_uid but never workload_card_uid. B's results judge a UID present in A, so A's attention/component badges include B's verdicts. Verification summary groups by verifier_card_uid alone, then every binding row uses that single pooled map entry. Its link filters only verifier_card_uid, dropping even the displayed subject population and Service. Failed-item links do preserve the item's own workload, exposing the mismatch rather than fixing it.

Consequence: an engineer can diagnose the wrong Service release/component and see the same pass percentage on distinct bindings that actually differ.

Smallest correction: preserve selected Service/workload plus exact bound subject in the server query aggregation and all drilldowns; keep true independent component evidence explicitly distinguished if required rather than presenting it as the selected binding's results. Retain one consolidated verification read. Closure: focused real-server/browser scenario with two Services reusing a component and one Verifier bound to two components; assert distinct correct populations and destination filters. Primary behavior coverage references this shared attribution cause.

### BQ-2 — INCORRECT: non-drift results exhaust the drift history limit

Authority: REQ-004 applicable drift from actual evidence, absence explicit; TASK-001 S03a/b.

Location: overview.ts:390–403; subject-host.ts:43; SubjectOverview.svelte:119–143.

Starting conditions and trigger: a Model has a real drift result within 30d, followed by at least 30 ordinary verification results with execution outputs for that Model. Open its detail page.

Expected: show the retained applicable drift window; an absence message is appropriate only when no applicable drift evidence is found in the declared read window.

Actual: SQL orders and LIMITs all matching verification execution outputs to 30 before code filters for judged.detail.drift. Thirty newer non-drift outputs leave data empty, and the page says No drift reported despite a qualifying drift window in the selected range.

Consequence: normal high-frequency verification hides slower scheduled drift, precisely the reason the loader declares a 30d drift window.

Smallest correction: select actual drift reports before applying the bounded drift-history limit at the owning query/read boundary. Do not solve this by fetching unbounded results or manufacturing a verdict. Closure: real-server/browser test with a drift window followed by more than DRIFT_RESULTS non-drift outputs still shows the earlier applicable window and recorded score/verdict.

### BQ-3 — VIOLATION: conditional Verifier naming still performs N+1 reads

Authority: implementation-plan Maintainer hard rules item 2 explicitly removes N+1; REQ-002–004 names/evidence; TASK-001 S01b query audit.

Location: overview.ts:435–454; ui-pages.test.ts:1630–1646, 1660–1692.

Starting conditions and trigger: tenant has over 200 readable Verifier versions, and failed action groups or Model drift name several Verifiers beyond the first listing page. Alternatively, a listing fails while individual reads remain possible. Load Home/Service/Model.

Expected: bounded page evidence naming without one remote Card read per row.

Actual: one 200-item listing is followed by one cards.get_by_uid per unresolved distinct UID, up to 20. The source comment and task evidence acknowledge this fallback; it remains an N+1 path. Existing query-count test supplies a successful, non-truncated empty Verifier listing (next_cursor: null), so it never protects this branch.

Consequence: populated tenants incur data-dependent fan-out absent from the normal evidence table, violating the explicit acceptance rule even though individual operations are concurrent.

Smallest correction: resolve the bounded requested names through a set-oriented existing/extended server owner, preserving current Card-read permissions and unnamed denied UIDs. Add a truncated-listing/many-distinct-Verifiers count assertion that exercises the production caller; do not replace it with unrestricted all-pages loading.

### BQ-4 — VIOLATION: Service repeats same-table/range reads and aggregates calls outside SQL

Authority: implementation-plan Maintainer hard rules item 2 combines same-table/range reads, requires SQL aggregation and independent concurrency; wyrd-ui Product boundary.

Location: overview.ts:293–306, 325–329; Home +page.server.ts:44–64.

Starting conditions and trigger: open a Service with Gateway usage in multiple currencies and per-call usage entries.

Expected: one combined Gateway read computes call count, currency-separated cost and token totals without multiplying calls by usage entries. Aggregate totals remain SQL-owned. Independent Home evidence reads begin as soon as their actual dependencies settle.

Actual: calls and tokens separately scan gateway.calls with identical time/workload predicates. Currency-grouped call counts are added in TypeScript at line 327. Keeping tokens separate avoids row multiplication but does not prove combination is impossible; it leaves the explicitly prohibited repeated read. Home's verification/activity also wait for independent inventory/Observe completion.

Consequence: Service makes two analytical admissions/scans for the same Gateway population, and call-total ownership is split between SQL and host code. Slow Home summary reads delay unrelated action/activity work.

Smallest correction: combine Gateway population aggregation at the existing query owner while preserving one count per call, decimal token/cost accuracy and currency separation; return complete SQL totals. Start Home follow-on reads from their actual Service-list dependency. Closure: query-count/SQL tests plus a focused fixture containing multiple usage entries and currencies demonstrate exact non-multiplied call/token/cost totals and concurrent independent reads.

### BQ-5 — VIOLATION: p95 remains approximate under an explicit exact-aggregate rule

Authority: implementation-plan Maintainer hard rules item 2, exact aggregates; user's mandatory review criterion 2.

Locations: overview.ts:191, 224, 284–285, 352; consumers Home, Service and Model vitals.

Starting conditions and trigger: a populated latency distribution whose approximate percentile differs from its exact percentile; load an affected page.

Expected: the page aggregate meets the packet's explicit exactness rule, or a contradicting approved requirement authorizes an estimate.

Actual: every new p95 uses approx_percentile_cont. This is an approximate algorithm; grouping the whole range avoids averaged quantiles but does not make it exact. The displayed p95 is not marked as an estimate. No task evidence cites an approved exception. This proposal is tied specifically to the packet hard rule, not an invented general prohibition on approximate analytical functions.

Smallest correction: use an exact SQL percentile supported by the owning analytical stack and preserve existing population/pruning, with focused numerical assertions; if exactness is intentionally unwanted, obtain a maintainer/spec ruling instead of claiming the present query proves exactness.

### BQ-6 — INCORRECT: one source refusal masks independently readable telemetry

Authority: REQ-001 safe denied/unavailable states; REQ-003/004 observed evidence with current permissions; TASK-001 S04a explicitly preserves independently available sections; overview.ts:6–7 and subject-host.ts:5–6 declare the same isolation.

Locations: overview.ts:306–309, 349–357; ServiceOverview.svelte:36–63, 91–97, 125–153; SubjectOverview.svelte:105–117.

Starting conditions and trigger: a viewer can query traces.spans but cannot query gateway.calls or logs.records, or a single Gateway/log source is unavailable while spans succeeds. Open Service or Model.

Expected: available span evidence stays visible, while refused/unavailable sources have explicit local states; no fabricated zeros.

Actual: Service issues four independent queries but takes the first non-populated result and discards all successful results. Both Signals and By component disappear behind that one problem. Model's single UNION ALL query requires authority/availability for all three sources and similarly cannot return otherwise readable spans if logs or metrics is refused.

Consequence: the user loses authorized evidence because an independent source is unavailable; the current tests' all-Bifrost-denied key does not exercise this partial-source case.

Smallest correction: retain per-source outcomes and display independently authorized/readable telemetry; combine only sources whose failure/permission boundary can remain correct. Closure: a focused production-route/browser scenario with one source denied/unavailable and another populated asserts both retained values and the local refusal. Query-count expectations must cover this deliberate boundary, rather than forcing one UNION to erase it.

## Evidence assessment and limits

A query-count regression test exists at ui-pages.test.ts:1625–1693. It exercises the actual Home loader and the Service/subject helpers with an executor spy, asserts normal counts (3/5/2/1), and checks a regex for a time predicate. It does not cover a truncated/failed name listing, a Data Card without baseline readers, selected-tab detail loads, per-source permission boundaries, SQL aggregate accuracy, or all joined/UNION scan predicates. Its single regex cannot prove every scan is pruned; the independent source audit above did that inspection. Absence of these assertions does not itself establish all corresponding implementation failures; BQ-1–6 provide concrete paths.

The task records focused query-count and production-browser GREEN results and names SQL oracles for several small fixture counts. Those are implementer evidence, not independent executions. No test/build was run by this boundary review. The caller reported that candidate dependencies are absent and offline dependency setup hits a read-only global store; the repository-managed Postgres wrapper cannot access the Docker socket. These are execution limits, not assertions that the source is wrong. Existing test bodies and source were inspected; affected multi-workload, non-drift crowding, large naming inventory, partial-source and exact-percentile cases lack credible current proof.

No benchmark gate was imposed. No new PostgreSQL/Scribe/object-store/Vault waits were introduced inside Oracle, Scribe ingest, direct verification or Gateway execution by these UI query callers; the new waits are UI reads through existing sanctioned owners. Physical tenant isolation and time-pruning inspection passed; acceptance remains subject to independent validation of the proposed findings.
