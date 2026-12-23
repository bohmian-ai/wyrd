# TASK-002 findings validation

Subject: approved SPEC-wyrd-ui-refresh revision 4; original task `changes/active/wyrd-ui-refresh/tasks/TASK-002-observe.md`; cumulative comparison `git diff 7a875f1fb 59e35a34b`.

Base: `7a875f1fb6175e4e5a22abfa48f640a7895b157f`.
Candidate: `59e35a34bc2f88e560a353f49bd48d4a43dc16e4`.

The behavior, query/contract and mock reports were all available and independently checked against requirements, source, consumers and assertions. The revised review skill and TESTING/workflow documents in the maintainer-designated worktree govern behavioral proof. Historical per-scenario RED order does not affect this verdict. The current external implementation plan, its exact-aggregate and mock hard rules, and its proportionality ruling were applied. The invocation's mentioned 2026-11-26 TASK-002 no-mock decision was not present in the supplied current implementation-plan.md inspected; no additional permission or exception is inferred from that absent text. Explicit review criteria remain sufficient to decide the findings below.

## Retained findings

### FIND-TASK-002-1 — INCORRECT — Overview uses approximate percentiles

Proposal Q-1: CONFIRMED.

Authority: implementation-plan.md, Maintainer hard rules — 2026-11-25, rule 2 requires exact aggregates; the invocation explicitly requires reporting inexact aggregates. REQ-005 requires pooling the selected root population.

Location: `crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts:1250-1251,1302,1307,1312-1313`. `overviewDashboard` at `src/lib/observe-host.ts:417-435` persists the same portable latency SQL.

Starting conditions and trigger: open an authorized range with unequal root durations, inspect its aggregate/trend/Service p95, or save and execute its dashboard copy. Expected: exact p50/p95 calculated over the deduplicated selected roots. Actual: `ROOT_P` and the Service query explicitly use `approx_percentile_cont`. Root selection and pooling are correct, but the aggregate is approximate. The real seam at `src/lib/ui-library.integration.test.ts:692-700` checks a mostly constant p50 and accepts `expect.any(Number)` for the unequal bucket's p95. It does not establish exactness.

Consequence: the displayed percentile and its saved or query-console equivalent violate the explicit exact-aggregate rule. Source proves the deliberately selected approximate function; no invented runtime discrepancy is claimed.

Smallest correction and closure: use the existing exact percentile operation at the Overview SQL owner for both pooled roots and Service p95. `src/lib/overview.ts:218` and `src/lib/gateway.ts:71` already use exact percentile SQL. Preserve grouping, retry identity deduplication, matching-child root selection, source authorization and time bounds. Extend the real Bifrost seam with independently calculated exact whole-range, bucket and Service p50/p95 over unequal durations, and verify portable latency SQL returns the corresponding values. No additional storage, runtime abstraction or benchmark is necessary.

### FIND-TASK-002-2 — INCORRECT — Unrelated groups can hide selected log and metric activity

Proposal Q-2: CONFIRMED, with the correction kept within the existing bounded grouped reads.

Authority: REQ-005 selection-driven Service activity and per-signal coverage/freshness, with missing collection distinguished from zero; query correctness hard rule 2.

Location: `packages/ui/src/lib/observe.ts:1289-1295,1321-1322,1387-1399`; consumer `src/routes/t/[tenantKey]/observe/overview/+page@[tenantKey].svelte:42-58,82-93,207-211,320-335`.

Starting conditions and trigger: the authorized range contains at least 202 distinct Service/version/environment log or metric keys; select a Service/environment whose key sorts after the first 201. Expected: its recorded activity participates in Services and signal freshness/coverage. Actual: `perService` applies the selection inside aggregate FILTER clauses, orders the whole row first and the remaining rows by the unrelated key order, then limits the answer to 202. The whole row consumes one slot. Selected groups after the first 201 are lost before `grouped` discards unselected zero-count groups. The selected log's whole count can remain positive while its row and latest timestamp are missing; selected metric activity can render an empty/no-match state. This supported cardinality has no approved 200-key product limit.

Consequence: a real, readable selected signal is described as absent, with incorrect Service membership and freshness. Existing low-cardinality fixtures and five-query count assertions do not exercise this failure.

Smallest correction and closure: retain selected activity ahead of unrelated choice-only groups before the output cap, or preserve it equivalently in the same bounded grouped read. Keep any residual truncation honest when it affects displayed coverage. Do not build an exhaustive selector catalog or unbounded fetch. Add real-source regression proof with more than 201 unrelated groups and a late-sorting selected log and metric key; assert its visible activity and newest timestamp remain present, totals agree, and query fan-out stays bounded.

### FIND-TASK-002-3 — INCORRECT — Current Service descriptions depend on unrelated registry history

Proposal BEH-1: CONFIRMED.

Authority: REQ-001/REQ-005 mock fidelity and the explicit 2026-11-25 TASK-002 ruling requiring the Service description beside its version, obtained from the same Card list-row projection. Architecture/wyrd-design.md, Heavy artifacts, records that projection.

Location: `packages/ui/src/lib/observe.ts:1359-1366`; registry ordering `crates/wyrd/wyrd-sql/src/queries/cards/list.rs:112-118`; consumer `observe/overview/+page@[tenantKey].svelte:269`.

Starting conditions and trigger: more than 200 readable historical Service Card versions exist, and a later described version reports telemetry. Open Overview, including with only that Service selected. Expected: its row displays the available description beside the version. Actual: the loader requests the first unfiltered 200 Service versions, ignores `next_cursor`, and indexes only those descriptions. Registry listing is oldest-first. The current version can therefore show only its version despite its authorized description being present on the server. The loader comment acknowledges this exact loss. The same failure can occur when the visible telemetry table contains only one row.

Consequence: routine versioned registry growth removes the approved human-readable Service identification. This is not an allowed mock datum that the server lacks. SDK projection journeys prove the field exists, but do not prove this consumer resolves the relevant versions.

Smallest correction and closure: reuse the existing Card-list projection/filter owner for a bounded lookup relevant to visible or selected Service identities. Permit necessary dependency ordering to identify those rows; do not require all six original requests to remain independent. Preserve authorization, bounded work, and absence of per-row hydration or whole-catalog page sweeps. Existing metadata-query filters support bounded name/Card UID selection; no new generic lookup framework is required by this finding. Add consumer proof with more than one registry page and a described observed version outside the unrelated first page. Assert the rendered description and the intended bounded read budget; update the count regression to that budget.

### FIND-TASK-002-4 — DRIFT — Overview substitutes unapproved display conventions

Proposal MOCK-1: CONFIRMED as one presentation-boundary cause.

Authority: REQ-001 approved mock composition; implementation-plan.md mock hard rule 1 and the standing deviation rule; wyrd-ui skill Matching an approved mock. The invocation makes every unapproved difference a finding. Existing shared-component spelling is not an exception.

Locations: production `observe/overview/+page@[tenantKey].svelte:106-119,229-237,276,300`; `packages/ui/src/lib/components/Chart.svelte:102-112,196-207,468-484`; `packages/ui/src/lib/observe.ts:1368-1370`. Mock owners: `design/mock/src/observe/Overview.svelte:20-24,98-123,143-150`, `design/mock/src/admin/LineChart.svelte:7-13,71-102`, `design/mock/src/admin/format.js:16-35,44-45`.

Starting conditions and trigger: view populated Overview with at least 10,000 requests/error logs, durations above one second, more than one chart series, and recent signals; choose the seven-day range. Expected: mock labels, numerical spelling, dates and chart styles unless an explicit permitted deviation applies. Actual source establishes:

- Error rate legend displays `error_rate`, while the mock labels the series `Error rate`.
- The first two series use square/circle markers and a `6 3` second-line dash; the mock specifies circle/square and `6 4`.
- Seven-day date labels are `MM-DD`, while the mock uses `D Mon`.
- The Requests and Error logs stats render `12,400` where the mock compact formatter renders `12.4k`.
- Durations render `110ms` / `1.23s` instead of `110 ms` / `1.2 s`; signal/failure ages use floored `5m ago` style rather than rounded `5 min ago` style.

Consequence: the production page does not meet the explicit display contract. The task admits the legend/age substitutions but records no ruling permitting them. Fixture values, additional sampling disclosure, Save as dashboard and GenAI removal are separate permitted differences, not justification for these substitutions.

Smallest correction and closure: match these conventions at the Overview/trend presentation owner while preserving shared non-trend behavior and portable SQL. Use narrowly scoped existing formatter/style mechanisms; no general formatting framework is needed. Assert representative 12,400 counts, 1.23-second duration, five-minute age, Error rate caption, seven-day date spelling and the first two marker/dash styles. Compare actual production and mock populated views at matching light/dark desktop/narrow widths. A concrete explicit maintainer ruling can settle any intentional remaining deviation; this review grants none.

### FIND-TASK-002-5 — MISSING — Store failure omits the approved retry action

Proposal MOCK-2: CONFIRMED.

Authority: REQ-001 functional agreed controls and mock fidelity; approved mock `observe/Overview.svelte:71-76`.

Location: production `observe/overview/+page@[tenantKey].svelte:195-200`.

Starting conditions and trigger: all telemetry sources temporarily fail; open Overview, then restore the source. Expected: the error panel's Try again control repeats the read while preserving investigation context. Actual: the production panel says Try again but renders only text and a problem code. The mock includes a button calling ordinary reload. Neither backend-data absence nor the specification requires removing it.

Consequence: the agreed in-page recovery action is absent. Ordinary browser reload remains possible, but does not implement the required control.

Smallest correction and closure: restore the button using conventional reload/invalidation. Focused component/browser proof should activate the action after unavailable sources recover and show the same selected URL returning results. No retry scheduler, durable state or recovery protocol is needed.

### FIND-TASK-002-6 — VIOLATION — Permanent tests retain task and scenario identifiers

Proposal BEH-2: REVISED to include the same forbidden identifier cause in the changed test comments as well as their names.

Authority: root AGENTS.md Code forbids citing tasks in code; agent_docs/rust.md Permanent code only explicitly forbids plans, tasks, task IDs, reviews and agents in code, comments or test names. Revised TESTING.md Writing a test also forbids task identifiers in tests. This is an explicit bounded repository-rule correction, not subjective naming advice.

Locations: `src/lib/ui-pages.test.ts:1714,1741,1789,1865`; `src/lib/ui-library.integration.test.ts:680,689,692`; `src/lib/ui-pages.integration.test.ts:742,754,763,856,893,907`.

Starting conditions and trigger: read or run the new Overview tests after the transient packet is closed. Expected: permanent behavior-based names and explanations. Actual: all six new test names begin `TASK-002:` and their added comments contain packet scenario markers such as `S01a`, `S03a` and `S04a`. The behavioral descriptions already exist after these prefixes.

Consequence: permanent tests require transient packet context in direct violation of the repository's explicit rule. The correction is mechanical and does not justify restructuring tests or altering assertions.

Smallest correction and closure: remove task/scenario prefixes from these added names/comments while retaining their useful behavioral prose. Update focused evidence selectors to match and run the renamed tests at their existing tiers. Source inspection establishes the naming correction; historical RED evidence and production changes are unnecessary. Unrelated predecessor test comments are outside this finding.

## Coverage reconciliation

REQ-005 root identity, matching-child selection, pooled population, navigation context, source isolation and real saved-copy integration have credible connected proof. The real seam at ui-library.integration.test.ts:680-738 ingests OTLP, counts ten roots despite nested spans and duplicate export, checks two errors/20 percent, child-Service selection, different environments, another tenant's empty result and rerun portable SQL. The percentile assertion and higher-cardinality gaps are limited by FIND-1 and FIND-2, not by a wholesale absence of journey coverage.

Unit URL/read-count/isolation/save assertions are at ui-pages.test.ts:1714-1915. Browser assertions at ui-pages.integration.test.ts:742-924 exercise URL reload/Back, presets, brushing, existing signal destinations, exact failure/Service links, Query Run/Back, actual persisted three-panel dashboard execution and edit revision 2, source-denied sections and both modes at 320/390/768/1000/1440. Save uses the integrated analytics owner, not an isolated transport fixture; no requirement is invented to call a copy endpoint for the built-in Overview.

REQ-001 source navigation removes GenAI and makes Overview the Observe entry. Labeled scroll regions and responsive/mode assertions exist. Mock source and production source establish FIND-4 and FIND-5; the recorded screenshot comparison alone does not waive them. Screenshot files were not available for direct visual inspection in this checkout.

REQ-030 description wire/server/Python/TypeScript projections, Rust re-export and architecture update are connected. The real Rust, Python and TypeScript list journeys assert Service description and non-Service absence. RoleRef validation sits at the existing SQL writer and all affected callers construct the validated type; the public/fixture refusal and valid token-exchange journey cover the reported hyphenated-role root cause. No new auth semantics, durable state, or coordination framework is needed or proposed. Description composition still fails as FIND-3 describes.

The independent query report's page/interaction table is accepted: Overview executes five concurrent Oracle SQL requests plus one registry page; displayed charts add no reads; Save adds zero Bifrost reads; its three distinct saved panel queries execute through one shared dashboard POST; Query handoff runs no SQL until Run, then one query. Existing Traces/Logs/Metrics owners remain in use, with their separately enumerated support/detail/pagination reads. Time predicates are present on every new range scan, including matching-child and join branches. Authenticated Oracle source providers enforce tenant scope; adding ad hoc tenant SQL predicates is not a correction. The six-request/five-query regression assertion exists. SQL owns raw population aggregates; combining already-grouped display rows and freshness timestamps is conventional presentation. Distinct grouped/root/failure shapes do not justify a new cross-shape query protocol.

Coverage spans behavior/proof, SQL/tenancy/contracts and strict mock/shared Chart boundaries. No omitted specialist leaves a material lifecycle/recovery boundary uncovered: this candidate adds no new coordinator, retention owner or persistence protocol. The existing saved analytics server supplies persistence/revision/current-viewer behavior. Corrections above remain within those owners and the conventional UI standard.

## Evidence and execution limits

The task's post-restart execution records are carried forward: `git diff 9b408000b 59e35a34b` changes only task evidence, so their relevant source/assertion inputs remain unchanged. They record all focused TASK-002 tests passing, UI checks, Observe journeys and the larger 69/70 run. The known development-environment lifecycle timeout and passing isolated rerun remain closeout context as instructed. They are not a newly diagnosed TASK-002 defect.

No new runtime pass is claimed. The focused local command could not reach Vitest due to mise/pnpm setup limits recorded in verification-execution.md. The supplied candidate lint log ends `exit 0`. Source/assertion inspection supports the retained implementation and mandatory-rule findings; setup failure is not treated as behavioral failure or evidence that production code is wrong. No benchmark or broad aggregate is demanded.

Six findings remain within settled approved behavior. Recommended verdict: FIX_REQUIRED. No separate product contract revision is required for these bounded corrections.
