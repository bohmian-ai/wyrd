# TASK-006 r1 behavior review

Subject: base `6f13dfc333fef02caa3157d30239e40314bf4974`, candidate `d5bb1b09e8b74f15b00c51a439487c638a3e88ea`, spec revision 4. Reviewed cumulative two-commit-range diff directly. Source and tests were not changed.

Scope: primary requirement/scenario/proof review, Performance and trace UI, approved mock comparison, metrics adapter, HTTP/Rust contracts and consumer seams, query audit, generated projections and documentation. Collector lifecycle, recording/backpressure/expiry and sensitive authorization/private-peer boundaries are assigned separately. Findings below are proposals for independent validation, not retained finding IDs.

Authority read: root AGENTS.md; applicable SQL, TypeScript and docs directory instructions; revised task-review skill and TESTING.md, implementation-execution.md and spec-driven-development.md from the maintainer-designated worktree; current task/spec/implementation-plan including hard rules and midpoint rulings; wyrd-ui skill; maintainer-style and agent-docs map; approved Performance/LineChart mock sources and platform-performance design; affected architecture telemetry/deployment sections. Historical per-scenario RED requirements are superseded. No benchmark is requested or required.

## Navigation and proof

Performance URL state and `panelReads` in `src/lib/performance.ts` feed `src/routes/platform/ui/performance/+page.server.ts`. It reads platform status, then one batched metrics query concurrently with at most one trace search. `components/platform/telemetry/mod.rs` checks platform authorization for each HTTP request; `metrics.rs` owns fixed Prometheus expressions, normalization, cache and bounds; `traces.rs` owns fixed-owner diagnostic SQL. `src/routes/platform/ui/traces/[traceId]/+page.server.ts` obtains one detail page, and its Svelte page adapts typed spans to the existing TraceWaterfall.

The typed wire owner is `wyrd-spec/src/platform_telemetry.rs`; Rust's Platform facade projects status, metrics query, trace search and detail. REQ-023 names these HTTP/client surfaces, not new Python, TypeScript, CLI or MCP telemetry facades. TypeScript native-testing changes provide the actual browser journey's real server rather than a production telemetry SDK.

Inspected assertions in `ui-pages.test.ts:1942-2086`, the connected browser journey at `ui-pages.integration.test.ts:5175-5298`, the fake backend at `:5105-5154`, adapter owner tests, and `wyrd-testing/tests/bifrost/server/platform_telemetry.rs`. C1-C9 remain supplied execution evidence after inspecting the actual assertions; the later evidence candidate does not change runtime/test source. The supplied candidate lint log ends `exit 0`. A local `mise exec -- which pnpm` probe cannot proceed because mise tries to write its trusted-config symlink outside writable roots. No local test rerun or screenshot recapture is claimed; this is an execution limit, not a product finding.

## Independently counted query audit

Counts below are data reads, excluding authorization/catalog metadata and nonblocking audit writes. Every platform API request still checks its own current authority. The batch ruling means one metrics authorization/audit per load, not one authorization for the entire status/metrics/traces sequence.

| Route/section, configured available sources | Platform calls/load | Prometheus evaluations on cold cache | Bifrost data SQL/load |
| --- | --- | --- | --- |
| Performance Overview, fleet | status + metrics batch | 8 | 0 |
| Performance Overview, selected replica | status + metrics batch | 10 | 0 |
| Performance Memory | status + metrics batch + trace search | 7 | 1 |
| Performance Verification | status + metrics batch + trace search | 5 | 1 |
| Performance Bifrost | status + metrics batch + trace search | 6 | 1 |
| Performance Gateway | status + metrics batch + trace search | 4 | 1 |
| Platform trace detail or cursor page | trace detail | 0 | 1 |

Status is intentionally first: a denied read stops subsequent requests, and unconfigured sources suppress their reads. Metrics and trace search then run concurrently. Within one batch, panel futures run concurrently under the shared four-call semaphore and five-second request deadline. Cache hits reduce backend evaluations. `panelReads` deduplicates panel/scope pairs and `Window::of` rejects duplicate wire reads. The selected-replica Overview keeps fleet reads for its table and separate scoped reads for charts; these are distinct populations. No per-row/per-replica N+1 Bifrost query exists.

Range, replica and section navigation rerun the corresponding load with those same counts. The current 15-second timer and becoming-visible event also rerun that entire load, including its one trace SQL; this is B1 below. Hidden pages do not initiate the timer's read. Trace detail first/next-page interactions issue exactly one new detail call/SQL each and do not have an automatic timer.

`TraceReads::search` runs one SELECT on `bifrost.traces.spans`, with lower/upper start-time predicates, bounded LIMIT and server-side order. Its capability resolves SYSTEM_OWNER and that one table; no browser owner/SQL enters the statement. Detail has trace-ID equality and the seven-day start-time lower bound, start/span cursor and bounded LIMIT. The time range prunes expired partitions. There is no UI SQL fan-out or UI sort of an unbounded trace result. Parent/missing-node reconstruction is rendering, not a fabricated tenant join. Search's subsystem predicate defect is B4. Potential cross-page duplicate-trace behavior was referred to the domain boundary for assessment.

The query-count regression at `ui-pages.test.ts:1942` asserts the status-first shape, exactly one batch carrying every panel/scope once, at most one search, one shared window, and at most two in-flight platform reads; the trace test asserts the exact single detail call. `metrics.rs::a_view_reads_every_panel_once_and_a_failure_stays_in_its_panel` asserts one backend call per requested panel. These are existing useful guards, but they currently accept the trace timer behavior and do not supply connected metric-semantic proof. Browser aggregation and inexact range peak are B3; there is no other discovered Bifrost aggregate performed outside SQL on these routes.

## Requirement coverage assessment for reconciliation

| Requirements/scenarios | Implementation/assertions examined | Assessment |
| --- | --- | --- |
| REQ-001, S05a/S05b | Platform shell destination; Performance sections/ranges/replica, LineChart mock-derived geometry/styles; browser navigation and both-mode captures recorded in C7 | Generally implemented; B3 is an unauthorized mock/meaning difference. New trace page legitimately replaces the mock placeholder. |
| REQ-020, S03a/S03b | Fixed `PanelQuery::of` expressions; counter rate/increase, histogram bucket aggregation, scoped populations, missing process charts; typed/closed adapter and browser assertions | B2/B3 implementation defects and B5 connected-proof gap remain. |
| REQ-021/022, S01a/S01b/S02a/S02c | Native real-operation platform trace journey and browser Memory trace opening; independent collector/privacy evidence assigned to specialists | Caller-to-consumer exists. B4 prevents the filtered section's common local request trace from reaching that consumer. Specialist results needed for recording/privacy remainder. |
| REQ-023, S02b | Platform HTTP/Rust DTOs and facade; current permission denial before cache, tenant-token denial, one batch decision, revoked browser permission; safe trace waterfall | Named surfaces present with journey assertions. Sensitive authority validation assigned separately. B4 affects filtered trace read behavior. |
| REQ-024, S04a/S04b/S05a | Metrics concurrency/deadline/cache/series/point bounds; partial-panel problem; trace page sizes/cursors; UI visibility/fetch-signal forwarding | B1/B2 remain. Recording/read-bound lifecycle proof assigned separately. Signal forwarding is present; browser hidden test waits for an already-started load to settle, so it proves no new hidden refresh rather than cancellation of an in-flight read. |
| REQ-030, S05b | Owning telemetry/security/Bifrost/deployment docs and typed HTTP/Rust consumers; generated error reference/TS catalog and native-testing consumers; C2/C5/C8 | Required named surfaces and authority extension delivered; sensitive invariants assigned separately. No extra SDK/CLI/MCP surface is inferred. |
| REQ-031 physical-expiry seam, S01b | Integrated TASK-009 mechanism and task C9 evidence | Assigned to lifecycle/expiry specialist; no new policy or coordination machinery is requested by this report. |

## Proposed findings

### B1 — INCORRECT: automatic metric refresh also refreshes trace search

Authority: spec REQ-024 UI row, “Visible metric refresh 15s; trace refresh explicit”; task S05a.

Location: `crates/wyrd/wyrd-server/wyrd-ui/src/routes/platform/ui/performance/+page.svelte:19-24`; `+page.server.ts:39-40,61-78`; `components/platform/telemetry/traces.rs::search`.

Starting state/trigger: an authorized viewer leaves Memory, Verification, Bifrost or Gateway visible with native traces available, then 15 seconds elapse (or the page becomes visible again).

Expected: metrics refresh; diagnostic trace search refreshes only on an explicit viewer action. Actual: the timer invalidates the one dependency that reruns the combined server load, so it issues another traces/search and one Oracle SQL every 15 seconds. This remains true when metrics are unconfigured and only traces are available. The unit timer assertion expects that combined invalidation, and the browser test counts only metric-backend calls, so neither prevents it.

Consequence: every idle open section performs four unrequested diagnostic queries per minute against a two-read server pool, and the trace list changes contrary to its explicit-refresh contract.

Smallest correction: keep the existing bounded page/API owners, but make timer-driven metric refresh leave trace results alone; retain explicit navigation/reload/filter actions as trace refresh triggers. Add a focused timer/browser regression that records both metric and trace reads, verifies metrics advance while trace count does not, and checks an explicit action updates traces. No new persistent state or coordination protocol is needed.

### B2 — INCORRECT: coarse step alignment disables recent-view stale detection

Authority: REQ-024 metric-backend row, recent samples older than 60 seconds must be stale; REQ-020 honest historical metric meaning; S03b/S05a.

Location: `crates/wyrd/wyrd-server/src/components/platform/telemetry/metrics.rs::Window::of` (alignment of `to` to `step`) and `closed:591-598`; UI default six-hour range requests step 600 in `src/lib/performance.ts::RANGES`.

Starting state/trigger: the viewer requests the ordinary six-hour view ending now at 12:09, with the backend's last returned sample at 11:40. The adapter aligns the end to 12:00. Expected: this is a current view whose samples are stale. Actual: `recent = now - window.to <= 60s` is false after alignment; the guarded stale arm cannot run, so the answer says `Live` despite a 29-minute sample gap. Seven-day steps make this window much larger. This is not an intentionally historical request: the BFF originally supplied `to = new Date()`.

Evidence: direct data flow from `Window::of` to `closed`, with the `Some(_) => Freshness::Live` fallback. `an_old_recent_sample_is_stale` exercises the default 15-second step and misses coarse alignment; UI tests inject the stale flag instead of obtaining it from this calculation.

Consequence: the operator sees a Live badge during an actual history/scrape interruption on normal supported ranges.

Smallest correction: preserve whether the requested window is current before resolution alignment and use that meaning for freshness. Keep actual served bounds/step explicit. Add a deterministic coarse-step current-window regression with old points plus a genuinely historical-window control; prove the stale result reaches the UI. No host sampler is needed.

### B3 — INCORRECT: memory “Peak in range” is a browser maximum of decimated samples

Authority: REQ-001 approved mock composition; implementation-plan maintainer hard rule 2 exact aggregates; wyrd-ui product boundary forbids browser-owned aggregation. Mock `design/mock/src/admin/Performance.svelte` names “Peak in range”.

Location: `crates/wyrd/wyrd-server/wyrd-ui/src/routes/platform/ui/performance/+page.svelte:251-271`; `components/platform/telemetry/metrics.rs::PanelQuery::of(MemoryPools)`; six-hour/7-day output steps in `src/lib/performance.ts`.

Starting state/trigger: a retained 15-second scrape records a memory-pool spike between two displayed ten-minute samples; an administrator opens Memory's default six-hour range.

Expected: the server-owned aggregate reports the peak of the retained measurements in the requested range. Actual: the adapter returns ordinary decimated instantaneous pool samples; the browser uses `Math.max(...s.points.map(p => p.v))`. A spike absent from those displayed times is lost. The new footer changes the promise to “largest sample shown at this range's resolution”; the mock has no such footer and no maintainer ruling accepts this change. This is an implemented aggregate, not a missing server-data exception.

Consequence: the operator can miss the pressure spike while reading a column explicitly labelled as the range peak; changing the chart resolution changes the reported peak.

Smallest correction: compute the retained-measurement peak at the existing metrics adapter/backend owner, return a typed value beside the current value, and render it without a browser aggregate. Remove the unauthorized substitute-semantics footer. A focused metric seam/journey should include a narrow spike between display steps and show a stable peak across supported resolutions and the intended replica population. Reuse the existing batch; do not add per-row calls or a new framework.

### B4 — INCORRECT: entry-only search excludes normal subsystem child spans

Authority: REQ-001 approved Performance sections and their slow-trace panels; REQ-021/023 sampled server work and bounded safe subsystem filters; task S01a/S05a.

Location: `crates/wyrd/wyrd-server/src/components/platform/telemetry/traces.rs:159-162,186-195`; `wyrd-spec/src/platform_telemetry.rs::OPERATIONS`; Performance `+page.server.ts:60,70-77` and `src/lib/performance.ts::TRACE_SUBSYSTEM`.

Starting state/trigger: a normal single-replica SDK Bifrost SQL request is sampled and retained. Its HTTP `request` edge has subsystem `http`; the local `bifrost.gate.query` child has an ordinary local parent. The administrator opens the Bifrost section.

Expected: that section can show its retained slow Bifrost work and open the associated platform graph. Actual: search requires a parentless or remote-parent entry span AND a Bifrost catalog operation on the same row. The HTTP edge fails the subsystem predicate and its local Bifrost child fails the entry predicate. The analogous local Gateway/Verification request children have the same problem. The Memory section works because it does not specify a subsystem.

Evidence: `diagnostics.rs::diagnostic_copy` preserves `parent_span_id`/`parent_span_is_remote`; catalog maps `request` to Http and the child to Bifrost; search composes the contradictory row predicates. The real tenant journey explicitly locates `bifrost.gate.query` through an unfiltered search/detail path, but never searches with `subsystem=Bifrost`. The real browser journey opens its trace only from Memory, so it does not cover the broken section seam.

Consequence: ordinary supported local work is retained and inspectable yet the relevant section reports “No slow traces in this range.”

Smallest correction: make the existing one bounded server query select traces containing the requested safe subsystem (or the corresponding subsystem entry within the retained graph), with server-owned ordering/deduplication and the existing time/owner/limit bounds. Keep tenant joins forbidden. Extend the existing real-operation journey to search the relevant subsystem and open that trace; do not fix the symptom by dropping the UI filter or adding a query per trace.

### B5 — EVIDENCE_GAP: metric semantics never consume actual emitted server series

Authority: REQ-020 emitted metric meaning/populations/reset and histogram behavior; AGENTS.md connected user-journey contract; task S03a/S03b explicitly require actual emitted server series as well as adapter fixtures.

Location: `crates/wyrd/wyrd-testing/tests/bifrost/server/platform_telemetry.rs::fleet_metrics_are_safe_and_reauthorized_on_every_read`; `wyrd-ui/src/lib/ui-pages.integration.test.ts::startFakePrometheus`; `components/platform/telemetry/metrics.rs::tests::every_panel_renders_a_complete_query`; task S03a/S03b proof claims.

Expected proof: connected emitted server measurements reach the registered fixed expressions and the platform result with correct counts, units, populations and histogram/reset behavior. Actual proof: the Rust journey's wiremock returns one predetermined matrix for every query; the browser backend branches on query strings and manufactures final values. Neither reads `/metrics` or evaluates emitted measurements. The syntax test checks placeholders, balanced delimiters and replica matcher counts; it does not pin outputs to producer data or test reset/histogram numeric correctness. Task evidence explicitly records that no journey consumes a real scrape.

Consequence: names/labels, producer boundaries and query math can drift while all supplied tests still pass; static presence of `rate` or `histogram_quantile` does not demonstrate the promised connected semantics. This finding does not claim a further production bug.

Smallest correction: add bounded connected proof using actual emitted server series through the existing Prometheus-compatible adapter path, asserting representative gauge/population, resettable counter and histogram outputs from known work. A conventional controlled Prometheus test dependency is sufficient; no production metrics store, generic query framework, new host sampler or benchmark gate is requested. Record the focused execution at the candidate. Production changes are needed only if this proof exposes a defect.

## Mock/proportionality conclusions

Compared production Performance and LineChart sources with the approved mock. The component's marker/dash/color/legend/axis geometry follows the mock. The listed missing waited series, absent adapter label, real selector names, preview-only sample marker, unsupported metrics-to-trace replica mapping, explicit missing process charts and independent-source states fall within the recorded server-data/REQ-020 rulings. A scalar capacity threshold is appropriately omitted when unequal per-replica capacities cannot truthfully share one line; this follows REQ-020 matching-population constraints. Trace-view rendering/coverage/pager follow the spec's required real viewer. The shell max-width belongs to its separate owner. The newly added pool sampled-peak footer is not among the accepted differences and is covered by B3.

No proposed correction requires new durable state, exact-once delivery machinery, a general framework or a coordination protocol. Existing API batching, fixed metric panels, current platform authorization, canonical tracing and existing expiry owners remain the correction boundaries.

## Focused validation addendum: Gate request duration versus terminal duration

Independently checked the proposed concern that `BifrostDuration` uses request-open rather than terminal stream latency. The producer distinction is real: `vala-bifrost-redux/src/gate/mod.rs:824-869` begins the request lifecycle and completes it after dispatch returns its stream. `oracle/query_stream.rs:177-196` separately observes the terminal frame, and the callback at `gate/mod.rs:838-844` records `bifrost_gate_query_stream_duration_seconds`. A stream that opens quickly and fails much later therefore has short request-opening duration and a longer failed terminal duration.

REJECT as an implementation finding on the present evidence. The narrow owning authority `architecture/bifrost-design.md:2127-2135` expressly defines the selected `bifrost_gate_request_duration_seconds` as request opening. Production Performance `+page.svelte:301-302` labels this “Gate requests” and “Gate request duration”, shows that exact metric family, and makes no completion-success or complete-query-time claim. The approved mock `design/mock/src/admin/Performance.svelte:157` specifies the same title and family. REQ-020's prohibition against treating stream-open as query completion does not prohibit correctly labelled opening metrics or itself mandate an additional terminal panel absent from the approved mock. No supported observer is promised a terminal duration by this chart's actual contract. Replacing its selector or requiring a new chart would change the approved presentation rather than correct an established misrepresentation. No remediation is proposed for this rejected concern.
