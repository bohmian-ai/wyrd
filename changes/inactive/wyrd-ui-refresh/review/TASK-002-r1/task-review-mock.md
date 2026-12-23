# TASK-002 UI mock review

Subject: cumulative `git diff 7a875f1fb 59e35a34b`; candidate `59e35a34bc2f88e560a353f49bd48d4a43dc16e4`. Source and tests were not changed.

## Boundary and authority

This report covers the Overview composition and display/interaction fidelity, shared Chart trend mode and its effects on existing signal charts, navigation, and visual proof. Behavioral and query-boundary reports own their separate scopes.

Applied approved spec revision 4 REQ-001/REQ-005, the approved mock source, root AGENTS.md, the local wyrd-ui skill, the revised task-review skill and revised TESTING.md/workflow documents from the maintainer-designated worktree, and that worktree's current implementation-plan.md. Its hard rules require matching mock wording, controls and drawing conventions; reuse of an existing component is not an exception. The current plan includes Service description, GenAI removal, and proportionality rulings. A search and end-of-file inspection did not find the invocation's mentioned 2026-11-26 TASK-002 no-mock decision. No missing decision is inferred.

Owner map: mock observe/Overview.svelte and admin/LineChart.svelte specify presentation; production observe/overview/+page@[tenantKey].svelte composes it; packages/ui/src/lib/components/Chart.svelte supplies trend drawing; observe.ts supplies chart mappings; ui-pages.test.ts and ui-pages.integration.test.ts supply component/browser assertions. No nested AGENTS.md was found under the server/UI paths. The architecture authority map and saved-analytics/telemetry owner sections were consulted; this report proposes no server contract changes.

## Covered behavior and proof

The production page preserves the pagehead, signal tabs, range presets, selectors, five stats, population label, three chart cards, Services columns/order, Recent failures and Signal coverage composition. The tables retain labeled horizontal scroll regions. The grid uses min(320px,100%) and min(440px,100%) sizing and theme tokens. All these are source-backed structural observations, not claims of newly executed browser proof.

Permitted differences: Save as dashboard implements explicit REQ-005; Dashboards navigation implements the integrated analytics capability; GenAI is removed under REQ-001; omission of the mock's Sample telemetry badge is correct for real telemetry while the actual sampled-population explanation implements REQ-005. Explicit denied/unavailable source text and current-source coverage implement spec-required honest independent states. Actual Card descriptions flow from the shared summary read as the maintainer required. Fixture names, counts, dates and illustrative SQL names are not backend facts.

The task records connected browser execution for S04a and matching 1440/390 light/dark screenshots, but the screenshot files are not present in this checkout. The actual integration assertions at ui-pages.integration.test.ts:906-919 check both modes and 320/390/768/1000/1440 document width and Services/Signal coverage visibility. Component assertions at ui-pages.test.ts:1741-1787 check trend height, unit, gridline count, latest key, query navigation and partial/stopped text. They do not assert the specific formatting/style fidelity gaps below. Browser partial/stopped screenshots are recorded in task prose; the checked-in TASK-002 journey's screenshot loop captures its populated absolute-range state.

Shared Chart defaults preserve existing non-trend layout, axes and footer. The line runs function returns the original single run unless trend mode is set, so existing signal charts do not inherit gap behavior accidentally. The new trend layout is opt-in at the Overview. No separate framework, durable state or coordination machinery is warranted for corrections.

## Proposed findings

### MOCK-1 — DRIFT — unapproved Overview display substitutions

Authority: spec REQ-001/REQ-005 and implementation-plan.md Maintainer hard rules, rule 1; wyrd-ui skill Matching an approved mock.

Locations: production overview/+page@[tenantKey].svelte:106-119, 229-237, 276, 300; Chart.svelte:102-112, 196-200, 468-484; observe.ts:1368-1370. Mock owners: observe/Overview.svelte:24, 103-106, 133-142; admin/format.js:16-35, 44-45; admin/LineChart.svelte:8-13, 71-102; observe/observe-data.js:125.

Starting conditions and trigger: open a populated Overview with unequal root latencies, at least 10,000 requests/error logs, multiple series, then choose 7d and inspect the chart key and Last signal cells.

Expected: the approved mock's display spelling and line conventions, except approved/necessary deviations. Actual source proves these substitutions:

- The Error rate legend is `error_rate`, because Chart uses its y-column caption; the mock captions it `Error rate`. This difference is explicitly admitted in the task without a corresponding ruling.
- Overview inherits shared Chart's square then circle markers and `6 3` dash, whereas the mock uses circle then square and `6 4` for the first two lines. All Overview trend legends and their lines inherit these mismatches.
- The 7d chart axis spells dates `MM-DD`; the mock uses `D Mon`.
- Requests and error-log stats render grouped full counts via fmtNumber, whereas the mock uses compact counts at 10,000 and above. For 12,400 the candidate prints `12,400`; the mock prints `12.4k`.
- Duration labels/keys use shared fmtDuration (`110ms`, `1.23s`) rather than the mock's spacing and rounding (`110 ms`, `1.2 s`). Last-signal/failure ages use `5m ago`, floored, rather than the mock's `5 min ago`, rounded. The task acknowledges the shared age spelling but contains no approval for it.

Consequence: implemented page wording, chart keys/markers and dense numerical display do not match the required mock despite the claimed visual match. These are static presentation facts and do not require manufacturing a runtime failure.

Smallest testable correction: restore the approved display formatting and labels in the Overview/trend presentation boundary. Keep portable SQL and shared non-trend defaults intact. Reuse the existing formatter/style mechanisms with a narrowly scoped trend/Overview adjustment; no new generic framework. Assert representative 12,400 counts, 1.23-second durations, five-minute age, Error rate caption, 7d date spelling and first two marker/dash styles, and compare matching populated screenshots in light/dark desktop/narrow layouts. Alternatively obtain an explicit maintainer ruling for a concrete remaining difference; this report does not supply one.

### MOCK-2 — MISSING — store failure drops the mock's retry control

Authority: REQ-001 functional agreed controls, REQ-005; mock fidelity hard rule 1.

Location: production overview/+page@[tenantKey].svelte:195-200. Mock observe/Overview.svelte:71-76.

Starting conditions and trigger: every telemetry source is temporarily unavailable; open Overview, then restore the store.

Expected: the approved error panel's Try again button lets the reader repeat the read while preserving the investigation URL. Actual: the panel retains prose saying Try again but has no button or other retry action. The mock explicitly renders a functioning reload button. This is unrelated to unavailable backend data and no ruling permits its removal.

Consequence: the intended recovery action is absent from the shipped error state.

Smallest testable correction: restore the mock's retry control using ordinary page reload/invalidation. A component/browser test should begin with unavailable sources, activate Try again after recovery, and assert that the same selected URL can show results. No retry scheduler or new state owner is needed.

## Execution limits

No new runtime or screenshot execution is claimed. UI node_modules are absent in this checkout; the root reviewer is checking the available mise/pnpm environment and supplied candidate lint evidence. Existing task execution records were checked against actual assertions and source. Lack of a local setup alone is not proposed as a product finding. Proposed findings require independent source validation before retention.
