---
id: TASK-006
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 2
obligations: [REQ-001, REQ-020, REQ-021, REQ-022, REQ-023, REQ-024, REQ-030]
start_after: []
review_after: [TASK-009]
---

# Platform metrics, private server diagnostics and dashboards

## Outcome and scope

A platform administrator can explain fleet pressure and inspect sampled
wyrd-server-specific traces inside Wyrd without customer content or tenant Observe
access. Own safe collection, reserved-owner/peer extension, platform APIs/client,
Prometheus adapter/configuration, Performance and trace UI as one task.

## Existing owners and connected flow

Reuse existing ServerSampler, OperatorExport/TenantExport, canonical span storage,
ServerSpanSink try-stage pattern, process ScribeOutbox, PlatformCaller/
PlatformAuthorization, Platform client facade and existing trace renderer. Existing
traffic separation remains; extend its operator destination rather than invent a
platform outbox. Historical series come from configured Prometheus-compatible
backend, not a new store or host sampler. Inputs are trusted callsites/closed metrics;
outputs are safe platform DTOs and bounded views. `design/platform-performance.md`
and decision 4 contain the agreed full flow, authority extension and initial limits.

## Ownership and dependencies

Own operator projection/self-collection, safe private writer/peer validation,
SYSTEM_OWNER diagnostic binding, platform telemetry resource/permission/provisioning,
platform read/metrics owners and `/platform/ui/performance` plus private trace view.
Coordinate common tracing/outbox/query/catalog roots, platform shell destination,
boot wiring, migrations and authority sections. No tenant data token/selector or
arbitrary SQL/PromQL request enters this surface.

Each task has one implementer in its own worktree. You are not alone in the
codebase: do not revert another task's work. Coordinate overlap and preserve the
approved spec. `review_after` names real integrated inputs required for complete
review; it does not prevent independent scenarios from starting. Shared-file
coordination and the review/remediation loop are in
[the orchestrator runbook](../implementation-plan.md).

## Ordered acceptance and execution evidence

Follow one RED → GREEN → REFACTOR scenario at a time. Add actual assertion locations,
exact focused commands, observed RED/GREEN results and limitations directly beneath
each entry. Test-owner paths identify runners, not invented test names. Do not
claim missing-behavior RED from setup/compilation errors.

Scenario suffixes divide existing acceptance groups into individual cycles; they
do not add tasks or requirements. Retain existing proof where behavior already
holds rather than manufacturing RED.

### S01a — Native trace

Maps: REQ-021, REQ-023.

Enable native self-collection alone, execute one real SDK/server operation and read its sampled graph via platform API/client/browser without tenant credentials or external OTLP.

Proof owner/tier: Real single/multi-replica server/peer/Bifrost journey and platform browser read;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (PASS, behavioral):
- `crates/wyrd/wyrd-testing/tests/bifrost/server/platform_telemetry.rs::tenant_work_reads_back_as_a_safe_platform_trace` (l.127). A real server with only self-collection enabled serves tenant SDK work and a raw request. The platform client then reads that request's trace (edge span, method, status, missing-parent coverage) with a platform session and no tenant credential or OTLP collector. Run under [C4].
- `crates/wyrd/wyrd-testing/tests/bifrost/server/platform_telemetry.rs::every_replica_delivers_its_own_diagnostics_through_the_scribe_peer`. Uses the `role_separated` cluster (two Oracle-only replicas, Scribe on a third pod). Each replica serves one tenant request under a known trace id. Both replicas then read both traces, every span names the replica that served it, and each trace and span appears once. Run under [C4].
- Browser: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.integration.test.ts` l.5175 opens the slowest trace from Performance, renders the waterfall from the real server, and checks the not-found trace. Run under [C7].
- Pre-fix: the first cluster run failed at an assertion I added on an unfounded premise ("the Scribe pod serves no request"). The Scribe pod's own `request` edge (`replica …0003`) was listed under its own identity, which is correct. I removed that assertion. The second failure was `Io("this deployment is already initialized")`: the journey initialized the platform root once per replica. The fix initializes once and connects on each replica. Neither failure was a product defect.

### S01b — Collector lifecycle

Maps: REQ-021, REQ-023.

Exercise boot/shutdown/peer delivery and disable local collection/operator ratio. Assert tenant/external independence, duplicate-free node identity and seven-day visibility. Read-time visibility remains owned here; TASK-009 owns physical expiry under REQ-031 using deployment configuration. Only the physical-expiry proof waits for its reviewed Forge/policy output.

Proof owner/tier: Real single/multi-replica server/peer/Bifrost journey and platform browser read;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (PASS, behavioral; physical expiry through TASK-009's integrated Forge partition expiry):
- Boot wiring: `crates/wyrd/wyrd-server/src/boot/mod.rs` l.1351 attaches `DiagnosticWriter::new(node_id, role)` only when self-collection is on and the node has an identity. Shutdown settles the same process outbox (journeys end with `shutdown()`).
- Disabled collection: `crates/wyrd/wyrd-testing/tests/bifrost/server/platform_telemetry.rs::a_server_that_does_not_self_collect_stores_no_diagnostics`. Status is `Unconfigured`, staged/dropped are `(0,0)`, no system-owner span rows are in the WAL, the search is empty, and tenant work succeeds [C4]. The operator export ratio is deployment configuration, reported as `traces.sample_ratio`. No route lets a caller change it.
- Peer delivery and duplicate-free node identity: the cluster journey (S01a) [C4]. Admission seam: `crates/wyrd/wyrd-server/src/grpc/capture_peer.rs::tests::system_owner_spans_are_admitted_only_inside_the_projection` [C3].
- Tenant and external independence: the tenant journey's caller `traceparent` is kept as the trace id, but its `tracestate`/`baggage`/`x-service-name` never reach rows or DTOs (l.321–334). Diagnostics use a separate outbox pool from tenant spans (S04a).
- Seven-day visibility: the tenant journey asserts `retention_days == RETENTION_DAYS` and that an 8-to-6-day search is clamped to the seven-day window (l.210–226).
- Physical expiry: the system owner's platform diagnostics are `bifrost.traces.spans` under `SYSTEM_OWNER`. They expire under a deployment-owned seven-day horizon (`RETENTION_DAYS`) through TASK-009's Forge partition expiry. Per the maintainer's proportionality rule this is the smallest change at the existing owners. After the TASK-007 merge there is one resolution function, `vala-bifrost-redux/src/forge/expiration.rs::Forge::declaration(tenant, table)`: query history answers its configured `ForgeConfig::query_profile_horizon`, the system owner's `PLATFORM_DIAGNOSTICS` binding answers `tables::PLATFORM_DIAGNOSTICS_EXPIRATION` (`Deployment { 7 days }`), and everything else answers `table_expiration`, so tenants' spans stay `Retained`. Planning, the claimed commit's revalidation and discovery (which lists the diagnostics name) all resolve through it. A candidate that resolves no horizon is skipped before any read (l.131). The table, the tenant HTTP surface and the SQL owner are unchanged. Known ceiling: discovery also lists every tenant's spans binding, which is skipped at once; this is marked with a `ponytail:` comment (l.77).
  - Journey: `crates/wyrd/wyrd-testing/tests/bifrost/forge/partition_expiry.rs::platform_diagnostics_expire_under_their_deployment_horizon` (l.488) [C9]. One embedded pod leads Forge. Through the process Scribe outbox, the system owner's spans table receives one diagnostic nine days old and one an hour old, and the tenant's own spans table receives a nine-day-old span. The outbox write is `WyrdTestServer::stage_server_spans_for_test`, the same `ScribeWrite::ServerSpans` the diagnostic writer stages. After promotion both diagnostic hours are live. The platform client already answers `WYRD_SPEC_404_NOT_FOUND` for the stored old trace (read-time window, l.557) and reads the recent one. The leader's production maintenance pass, with no policy row anywhere, then leaves only the recent hour live (l.568). The tenant's old span stays live, the expired trace stays not found, and the recent trace stays readable. The tenant admin's `GET …/bifrost.traces/spans/expiration` answers `400 WYRD_VALA_400_EXPIRATION_NOT_SUPPORTED` (l.597).
  - The former unit `tables::tests::only_the_platform_diagnostics_binding_expires` was removed with `binding_expiration` when the TASK-007 merge folded resolution into `Forge::declaration`; the journey above proves both the expiring system binding and the retained tenant binding.
  - Mutation check: with the diagnostics name removed from Forge discovery, the journey fails at l.568 (`left: {498579, 498794}`, `right: {498794}`). Written with the code, so no pre-implementation behavioral failure is claimed.
  - TASK-009's own journeys still pass at this candidate: `tenant_horizon_expires_old_partitions_while_ingest_and_query_continue`, the two `expiration::*` server journeys, and the tier-2 `forge::partition_expiry::*` suite (8 passed) [C9].

### S02a — Projection privacy

Maps: REQ-022, REQ-023.

Inject recognizable tenant values in SQL/prompts/names/paths/errors/baggage/nested attributes and fake service.name. Inspect stored rows/DTOs and assert only trusted allowlisted static/numeric data.

Proof owner/tier: Production storage/API security and peer seam tests plus platform client journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (PASS, behavioral):
- The tenant journey (S01a) injects `TENANT_SECRET` into SQL, a table name, the URL path and query, `tracestate`, `baggage`, and a fake service name. It checks that platform responses do not contain the secret (l.321) and that every acknowledged system-owner span row in the replayed Scribe WAL lacks it and names `wyrd-server` (l.325–334). Every span operation is a catalog operation (l.314) [C4].
- Projection unit seam: `crates/shared/wyrd-telemetry/src/diagnostics.rs::tests::the_projection_keeps_only_closed_fields` and `ineligible_spans_are_not_projected`; `crates/wyrd-spec/src/platform_telemetry.rs::tests::attribute_policy_is_closed` and `operations_match_exactly` [C3].

### S02b — Platform authority

Maps: REQ-022, REQ-023.

Attempt tenant credentials, missing grants, revoked cached reads and caller-selected owner/SQL. Assert current platform checks deny each bypass.

Proof owner/tier: Production storage/API security and peer seam tests plus platform client journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (PASS, behavioral):
- `crates/wyrd/wyrd-testing/tests/bifrost/server/platform_telemetry.rs::fleet_metrics_are_safe_and_reauthorized_on_every_read` (l.546; tenant-token refusal l.620). A tenant token gets 401 `WYRD_AUTH_401_UNAUTHENTICATED` on a platform route. A session whose grant lacks `platform_telemetry_read` gets `PermissionDeniedRbac`. Withdrawing the permission refuses the very query the metrics cache already holds [C4].
- Caller-selected owner or SQL: the request DTOs have no owner, SQL, or PromQL field. Panels are a closed enum and replicas are a bounded vocabulary (`metrics.rs::tests::windows_are_normalized_and_bounded` refuses out-of-vocabulary replicas before any backend call) [C3].
- One page read, one decision: `fleet_metrics_are_safe_and_reauthorized_on_every_read` sends a two-panel metrics query and asserts exactly one new `platform_telemetry` row in `bifrost.system.audit_log` (l.590–606) [C4].
- Every read audits: the tenant journey requires at least 7 `platform_telemetry` decisions in `bifrost.system.audit_log` (l.366) [C4].
- Browser: withdrawn permission renders `perf-denied` with `WYRD_PERMISSION_403_DENIED_RBAC` (`crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.integration.test.ts` l.5286–5291) [C7].

### S02c — Feedback exclusion

Maps: REQ-022, REQ-023.

Read/write diagnostics through real owners. Assert no recursive platform projection while audit/normal metrics remain active.

Proof owner/tier: Production storage/API security and peer seam tests plus platform client journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (PASS, behavioral):
- Tenant journey l.338–357: three rounds of trace search and detail add no `bifrost.*` diagnostic rows, so the Oracle and Scribe work behind a diagnostics read is not projected. The reads' audit decisions still land (l.366) [C4].
- Scribe outbox telemetry stays active: `wyrd-testing::scribe telemetry::scribe_hot_path_telemetry_reconciles` [C4].

### S03a — Metric adapter

Maps: REQ-020.

Query a configured panel through the real server adapter and controlled Prometheus-compatible backend. Assert typed safe results, units and server-only credentials.

Proof owner/tier: Real HTTP adapter seam plus platform API/browser journey; use actual emitted server series for connected panels, not only adapter fixtures.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (PASS, behavioral):
- Adapter seam (wiremock backend, `crates/wyrd/wyrd-server/src/components/platform/telemetry/metrics.rs` tests l.580–870). `a_panel_returns_typed_closed_series` covers the server-held bearer token, typed unit, closed labels, and NaN as a gap. Also run: `every_panel_renders_a_complete_query`, `an_in_range_total_counts_the_whole_window_once`, `an_old_recent_sample_is_stale`, `backend_failures_are_unavailable_without_detail`, and `a_view_reads_every_panel_once_and_a_failure_stays_in_its_panel` (one request answers each panel read in order with one backend call each; a failing panel answers its own problem) [C3].
- Journey: `fleet_metrics_are_safe_and_reauthorized_on_every_read`. It boots a real server against a controlled backend that requires a bearer token. The status reports `available` and the 15s scrape interval, and neither the token nor the backend address appears in any response [C4].
- Browser: Performance against a fake Prometheus (`startFakePrometheus`, `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.integration.test.ts`) renders overview values (3.0/6.0 GiB of 12 GiB) and every section [C7].
- Connected series: `every_panel_renders_a_complete_query` pins each panel to the metric names the server emits (`bifrost_resource_memory_bytes`, `wyrd_verification_*`, `bifrost_gate_requests_total`, `wyrd_gateway_requests_total`, …).
- Limit: no journey scrapes the server's own `/metrics` into a real Prometheus. The coupling is the metric names in the rendered queries.

### S03b — Metric populations

Maps: REQ-020.

Exercise resets, partial replicas, histogram aggregation, absent CPU/RSS and unexpected labels. Assert correct matched populations/units, unknown missing values and closed dimensions; connect panels to actual emitted server series as well as seam fixtures.

Proof owner/tier: Real HTTP adapter seam plus platform API/browser journey; use actual emitted server series for connected panels, not only adapter fixtures.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (PASS, with the limit noted in S03a):
- Resets: counters are read through `rate()`/`increase()` in the rendered queries, and in-range totals are one `increase` over the whole window, evaluated once (`an_in_range_total_counts_the_whole_window_once`) [C3].
- Partial replicas: the journey returns both replicas, and a NaN sample is a gap rather than a zero (`fleet_metrics…` l.584–597) [C4]. The browser shows the per-replica table and the replica selection [C7].
- Histogram aggregation: duration panels render `histogram_quantile` over `sum by (le…)` (`every_panel_renders_a_complete_query`) [C3].
- Absent CPU/RSS: the browser journey renders "Process metrics not collected" for the process panels (capture `perf-performance-section-memory-*`) [C7]. The unit test `ui-pages.test.ts` l.1970 covers it with a failed panel in its own place [C6].
- Unexpected labels: dropped, and series with unbounded label values are left out (`a_panel_returns_typed_closed_series`). The journey reduces an undeclared label to closed dimensions [C3][C4].

### S04a — Sink bounds

Maps: REQ-024.

Fill/fail the diagnostic sink and emit oversized records. Assert counted loss and unchanged customer outcomes without capacity/ACK/remote waits; record bounded projection cost in source/wait audit.

Proof owner/tier: Deterministic owner/seam and real customer-operation journey; source-based wait audit records the bounded projection cost rather than zero-overhead claims.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (PASS):
- `crates/wyrd/wyrd-server/src/scribe_outbox.rs::tests::diagnostics_are_bounded_independently_of_tenant_spans` (l.4068). During a sustained Scribe outage the diagnostic cap holds at 2,048 pending. Overflow and oversized records are dropped and counted immediately, tenant copies still stage in their own pool, and after recovery the diagnostic lands under the system owner with the writer's identity [C3].
- Customer outcome unchanged: the tenant and cluster journeys' tenant operations succeed with self-collection on [C4].
- Source wait audit: `DiagnosticExport::on_start`/`on_end` (`crates/shared/wyrd-telemetry/src/diagnostics.rs` l.80–118) return before reading span data unless the span is sampled, served, and a catalog operation. Otherwise the cost is one mutex insert/remove and one closed projection copy. `DiagnosticWriter::stage` (`…/platform/telemetry/writer.rs` l.82) is synchronous: one `encoded_len` check, then `try_acquire_owned`, otherwise drop and count. There is no `.await`, no capacity wait, no ACK wait, and no remote call on the request path.

### S04b — Read bounds

Maps: REQ-024.

Exercise specified metric/trace response, series, points, concurrency/deadline bounds and cache authorization. Assert retryable overload, stable pagination, partial ancestry and no fabricated completeness.

Proof owner/tier: Deterministic owner/seam and real customer-operation journey; source-based wait audit records the bounded projection cost rather than zero-overhead claims.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (PASS):
- Metrics: `series_are_bounded` (64 series, `truncated`), `windows_are_normalized_and_bounded` (steps raised under 1,440 points, windows over 30 days refused before any backend call), `identical_queries_share_one_backend_call` (cache), `backend_failures_are_unavailable_without_detail` (a backend failure, and a pool that stays full past the deadline, are that panel's retryable unavailable problem while the request answers 200), `a_view_reads_every_panel_once_and_a_failure_stays_in_its_panel` [C3]. Journey: one five-panel metrics query; four panels hold every backend call until the 5s request deadline (`deadline`), the fifth waits for a call that never frees and is `busy` by the same deadline, each as its own `WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE` problem (`fleet_metrics…` l.689–720) [C4]. A query carries 1 to 16 panel reads (`METRICS_MAX_PANELS`); empty, repeating or over-long lists are refused before any backend call (`windows_are_normalized_and_bounded`) [C3]. Cache authorization: S02b.
- Traces: stable newest-first pagination without gaps or repeats, slowest-first as one page, a slowest-first search with a cursor refused as `Validation`, each trace listed once, each span shown once, and partial ancestry reported as `missing_parents >= 1` rather than filled in (tenant journey l.191–318) [C4]. The browser trace page shows the coverage note and the next-page pager (`ui-pages.test.ts` l.2049) [C6].

### S05a — UI refresh and source outage

Maps: REQ-001, REQ-020–024.

Open all sections and native trace view, change range/replica, hide page and fail either source. Assert visible-only refresh/cancellation and independent available sources with explicit unconfigured/stale/missing/partial status.

Proof owner/tier: Production platform browser journey, client/schema tests and visual comparison;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (PASS, behavioral):
- Browser journey `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.integration.test.ts` l.5175 (`withTelemetry`, real server with self-collection plus fake Prometheus) [C7]. It covers nav to Performance, overview values, replica selection, every section and range, memory pools, absent process metrics, and the hidden page. The hidden-page check waits for the `__data.json` response, hides the page, and asserts no read follows (l.5230–5245). It also covers the slowest traces, the trace view, a 404 trace, a backend failure (`WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE` in the failed panel's place while the rest still renders, l.5281), and withdrawn permission.
- Unit (`crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.test.ts`) [C6]:
  - Query plan (regression guard, `each Performance section reads the status, then one metrics read…`): status once first, then exactly one `POST /telemetry/metrics/query` carrying each of the section's panels once over one shared window and step, and at most one trace search (layout load); peak in flight 1 on Overview and 2 elsewhere, because the layout streams the search unawaited and the page's metrics batch runs beside it (r2).
  - l.1970 denied, unconfigured, and failed-panel states.
  - l.1999 per-replica series, the stale flag, and visible-only refresh with fake timers.
  - l.2049 trace page.
- LineChart: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-library.test.ts` l.548 (a null value gives two segments, legend) [C6].
- Pre-fix failure observed and diagnosed:
  - **Symptom:** the hidden-page check counted 35→38 reads after hiding.
  - **Evidence:** the three extra reads were panel POSTs of the refresh already in flight when the page was hidden.
  - **Cause:** the test hid the page before the in-flight `invalidate` finished, so the reads belonged to the visible refresh.
  - **Fix site:** the test now waits for that refresh's `__data.json` response before hiding. The production effect was already correct and is unchanged.
- Page → queries (one load; `+page.server.ts`):

  | Page | Reads (each carries tenant=SYSTEM_OWNER server-side and one shared `from`/`to`) |
  |---|---|
  | any section | 1 `GET /telemetry/status` first; a 403 stops there |
  | Overview | 1 metrics query carrying 8 panel reads (10 with a replica selected); no trace search |
  | Memory | 1 metrics query (7 panel reads) + 1 trace search (all subsystems) |
  | Verification | 1 metrics query (5 panel reads) + 1 trace search (`verification`) |
  | Bifrost | 1 metrics query (6 panel reads) + 1 trace search (`bifrost`) |
  | Gateway | 1 metrics query (4 panel reads) + 1 trace search (`gateway`) |
  | Trace view | 1 `GET /telemetry/traces/{id}[?cursor]` (bounded page) |

  Per the maintainer's batch ruling, a page load is at most 3 platform calls: status, then the one metrics query concurrently with the one trace search. Before the ruling a section issued 4–10 separate panel POSTs, each authorizing and auditing on its own, run two at a time; now each load stages one metrics permission decision (journey proof in S02b). There are no duplicate panel reads: `panelReads` dedupes by panel and scope and the server refuses repeats. Unconfigured metrics issue no metrics query. Server side, the one query fans out to one fixed backend `query_range` per panel read (cached for identical queries) under the four-call bound and one 5s deadline; a failed panel answers its own problem in place. Each search is one SQL statement over entry spans with time-range and system-owner predicates. Interactions (range, replica, section, 15s visible refresh) rerun the same load; a hidden page issues none. The query-count regression test is `ui-pages.test.ts` l.1942.
- Contract additions (ruled by the maintainer's TASK-006 batch ruling or recorded here): `MetricsQueryRequest.panels: Vec<PanelRead>` and `MetricsQueryResponse.panels: Vec<PanelAnswer>` with `PanelOutcome::{Series, Problem}` (`crates/wyrd-spec/src/platform_telemetry.rs`), re-exported by `wyrd_client::platform` and `Platform::query_metrics`; `TraceOrder` (`order: newest|slowest`) on trace search; the harness `withdrawPlatformPermission` control plus the self-collection and metrics-URL options; the `telemetryUnavailable` UI problem example.

### S05b — Visual and authority closure

Maps: REQ-001, REQ-020–024.

Compare actual platform views with approved light/dark responsive mock and inspect owning authority/deployment docs for the agreed extension and safe navigation.

Proof owner/tier: Production platform browser journey, client/schema tests and visual comparison;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (PASS for the views and docs; mock differences listed for ruling):
- Captures from [C7] at 1440 and 390 px, light and dark: Overview, each section, the replica view, the trace view, and denied. They were compared side by side with the mock's `selfcheck.mjs --shots` output (`performance-*-{light,dark}-{1440,390}`). Layout, tabs, range control, replica select, freshness, the Replicas table, chart cards, legends, footers, and empty states match.
- Docs and authority: `architecture/wyrd-security-posture.md` §Platform telemetry, `architecture/bifrost-design.md` §Telemetry, `architecture/wyrd-design.md`, `architecture/operations/reliability-and-recovery.md`, `docs/src/content/docs/operate/deploy-wyrd-for-a-team.md` (deployment variables), and the generated error reference [C8].
- Navigation: platform shell destination "Performance" (`src/routes/platform/ui/+layout.svelte`), with the existing destinations assertion extended.
- Mock differences, by reason (accepted by the maintainer's TASK-006 midpoint ruling: server data gaps and REQ-020 requirements; presentation and other-task items listed for the record):

  **The server does not surface the data:**
  1. Memory pressure shows "refused" only; the server emits no "waited" series.
  2. The Gateway table shows failure class and step, not adapter (no adapter label).
  3. Footers name the real metric selectors, not the mock's placeholders.
  4. The "Sample telemetry" marker is dropped; it is a design-preview label.
  5. Traces are not filtered by replica. A trace's replica is the NodeId UUID while metrics use the `replica` label, so a filter would show nothing. The empty row reads "No slow traces in this range."
  6. Trace replica UUIDs are long; the 390 px table scrolls in its labeled region.

  **Required by the spec or a scenario:**
  7. Process RSS/CPU charts are added (REQ-020), with a "Process metrics not collected" empty state.
  8. When metrics are unconfigured but traces are available, the tabs and traces still show (REQ-020, independent sources).
  9. A real trace view replaces the mock's placeholder, with a coverage note and pager (REQ-021/024).

  **Presentation choices:**
  10. The plan threshold line is drawn only when replica capacities agree.

  **Owned by other tasks:**
  11. Content max-width differs; this is the shell, owned by TASK-004/005.
  12. On the trace page the nav item is not highlighted, because the shell matches by prefix. The title falls back to "Performance".
- Shared files touched: listed in the return report.

## r1 corrections

Review `review/TASK-006-r1/` returned FIX_REQUIRED. Each fix is at the existing owner; no new durable state, protocol or framework.

| Finding | Fix (owner) | Proof |
|---|---|---|
| FIND-1 refresh rereads traces | `routes/platform/ui/performance/+layout.server.ts` reads status and the section's trace search; `+page.server.ts` alone `depends('platform:performance')` and reads the one metrics batch | `ui-pages.test.ts` "the Performance refresh rereads metrics only, and an explicit action reads traces once" (two reruns: metrics 3, search 1; layout rerun: search 2) [C2] |
| FIND-2 coarse views lose freshness | `telemetry/metrics.rs::Window.current` is decided before step alignment; staleness only for current windows | `metrics::tests::coarse_current_views_keep_their_freshness`, `an_old_recent_sample_is_stale` [C3] |
| FIND-3 peak is the largest shown sample | new `MetricPanel::MemoryPoolPeaks` (`wyrd-spec/src/platform_telemetry.rs`), a total `max_over_time((pools)[__W__s:15s])` panel; UI peak cell reads it | `metrics::tests::a_pool_peak_reads_every_scrape_of_the_window_once`, `every_panel_renders_a_complete_query` [C3]; `ui-pages.test.ts` "Memory shows each pool at its latest sample and its served range peak" [C2]; browser asserts the `max_over_time((` query and no empty peak cell [C7] |
| FIND-4 / FIND-7 trace repeated per entry span; subsystem filter on entry name | `telemetry/traces.rs::search` ranks entry spans with `row_number() OVER (PARTITION BY trace_id …)` and keeps position 1 before cursor/limit; the subsystem filter is `trace_id IN (spans named in the subsystem)` | journey `platform_telemetry::tenant_work_reads_back_as_a_safe_platform_trace`: a two-request distributed trace and one-trace cursor pages list each trace once and agree with the full page; a Bifrost search finds the `gate_query` trace, a Gateway search excludes it [C9] |
| FIND-5 PromQL harness | REJECTED by ruling; no harness or test dependency added | — |
| FIND-6 peer admits more than the projection | `grpc/capture_peer.rs::admits_diagnostic_frame` also requires the projection marker, `RECORD_BYTES` row size, the diagnostic scope with no attributes, blank state/status/schema fields, and no events, links or entity refs | `capture_peer` unit test refuses each case with PermissionDenied and admits the safe frame [C3] |
| FIND-8 telemetry reads record themselves | `http/router.rs::request_span` attaches no span sink to `/platform/telemetry/traces*` routes | journey stored-span count is unchanged across 3 searches plus detail, then grows after a `bifrost.list_tables()` [C9] |
| FIND-9 unattached diagnostics dropped silently | `scribe_outbox.rs::stage_diagnostic` counts `wyrd_platform_diagnostics_dropped_total{reason="unattached"}` | `diagnostics_are_bounded_independently_of_tenant_spans` asserts the counter, no write, then delivery after attach [C3] |

Merge composition (TASK-007): `Forge::declaration` is the single resolution function (query history horizon, system diagnostics binding, else `table_expiration`). `expiration::expiration_refusals_leave_the_policy_unchanged` now asserts the outsider sees none of the first tenant's tables instead of an empty list, because TASK-007 lists the deployment-owned query-profile table for every tenant. Both `partition_expiry` journeys pass [C9].

## r2 correction

| Finding | Fix (owner) | Proof |
|---|---|---|
| FIND-TASK-006-10 metrics wait on the trace search | `performance/+layout.server.ts` returns the trace search as an unawaited, streamed promise once the status allows it; `+page.svelte` renders it with `{#await}`. One status check, one metrics batch and at most one search per explicit load; the timer still reruns only the page's metrics. | `ui-pages.test.ts` "the Performance metrics read starts while the trace search is still pending" holds the search, sees the metrics batch issued and answered, then releases it and reads the trace (RED against the r1 layout: a 5 s timeout). The count test now expects a peak of 2 off Overview; the refresh test is unchanged. `mise run ui:check` — 146 passed; `CARGO_BUILD_JOBS=8 mise run lints` — exit 0 (`lints-r2.log`); the Performance browser journey [C7] — 2 passed, 32 captures (`c7-r2.log`). |

## r3 correction

| Finding | Fix (owner) | Proof |
|---|---|---|
| FIND-TASK-006-11 streamed trace promise unhandled on rejection | `performance/+layout.server.ts` attaches `.catch` where the search promise is created, turning a transport failure or abort into `{ ok: false, problem: safeProblem(cause) }`, which the existing trace `ConsoleProblem` renders. | `ui-pages.test.ts` "a failed trace read while metrics are pending is handled and shown safely in its place": with metrics held and the search rejected, no unhandled rejection; the trace read is the safe internal problem with no transport text; once metrics are released the panels render (RED without the catch). `mise run ui:check` — 147 passed; Performance browser journey [C7] — 2 passed, 32 captures (`c7-r3.log`). |

## Verification and handoff

Candidate verification (each command run once; scenario entries cite the IDs):

r1 candidate: the r1 fixes, the merge of `change/wyrd-ui-refresh` with TASK-007 (ba89a3f22) and the commit that follows. Logs are kept in the implementer scratchpad (`lints.log`, `c7.log`, `c9.log`).

- [C1] `mise run fmt` — clean; `CARGO_BUILD_JOBS=8 mise run lints` — exit 0. The first run flagged `clippy::large_futures` at the four `Desk::start_with` calls in `sdks/wyrd-sdk-rust/tests/integration/verifier_orchestration.rs` (the merged server future crossed the limit), now `Box::pin`ned as clippy directs, and three test-only lints in `capture_peer.rs`.
- [C2] `mise run codegen:check` — exit 0; `mise run ui:check` — exit 0, 145 tests passed.
- [C3] `mise exec -- cargo nextest run --locked -p wyrd-server -p wyrd-telemetry -p wyrd-spec -p vala-bifrost-redux -p wyrd-client --lib -E 'test(/platform::telemetry/) | test(/platform_telemetry/) | test(/diagnostic/) | test(/system_owner/) | test(/platform::/) | test(/table_expiration_resolves/) | test(/capture_peer/) | test(/request_span/) | test(/expiration/)'` — 35 passed.
- [C4] covered by [C9].
- [C5] not rerun at r1: no OpenAPI or platform-admin surface changed (only a `MetricPanel` enum value, covered by [C2] codegen).
- [C6] `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test` (inside [C2]).
- [C7] `mise run ts:build:testing` (the `@wyrd/testing` addon must carry the new panel), then `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && env WYRD_UI_INTEGRATION=1 WYRD_UI_CAPTURE_DIR=<dir> pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.integration.test.ts -t "reads Performance and opens a platform trace|signs in to the console with a password"'` — 2 passed, 32 captures.
- [C8] `mise run docs:check` — exit 0 after `docs:generate` added the merged `gateway.get_status` row to `docs/public/llms-full.txt`; `mise run check:tenant-isolation` — passed; `git diff --check change/wyrd-ui-refresh...HEAD` — clean.
- [C9] `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test server --test scribe --test forge -P journey --run-ignored=all -E "test(/platform_telemetry::/) | test(=telemetry::scribe_hot_path_telemetry_reconciles) | test(/partition_expiry::/) | test(/^expiration::/)"'` — 10 passed (four `platform_telemetry::*`, `scribe_hot_path_telemetry_reconciles`, three `partition_expiry::*` including TASK-007's `query_history_expires_after_the_configured_window`, two `expiration::*`).

Surfaces REQ-023 names: HTTP (`/platform/telemetry/{status,metrics/query,traces/search,traces/{trace_id}}`, OpenAPI [C5]), the Rust platform client (`wyrd_client::platform::Platform`, journeys [C4]) and the platform UI (browser [C7]). The spec names no CLI, Python, TypeScript or MCP surface for platform telemetry.

Mechanical deviations: the owning lanes `test:principals:integration` and `test:bifrost:journey:server` were replaced by the exact focused selectors [C4]/[C5] per the revised workflow (no broad lanes per task). Tests written after the code show no behavioral RED; that is recorded honestly rather than manufactured.

Operator telemetry, platform authorization and private peer/Bifrost owners; local Prometheus backend seam and real platform client/browser journeys. No new benchmark gate.

Owning lanes: `mise run ui:check`, `mise run test:principals:integration`, `mise run test:bifrost:journey:server`, `mise run codegen:check`, `mise run check:tenant-isolation`.
Use the focused subset while iterating, plus applicable format/lint/typechecks and
changed storage/SQL/dependency boundaries from the runbook. Full integrated journey
lanes belong to closeout; do not rerun broad aggregates as a checklist per scenario.
For every new test record its exact supported runner/selector before RED, with
repository-managed services. Do not add benchmarks or weaken gates.

Update owning architecture/contracts and consumed generated/client projections
within this task's scope (REQ-030). UI changes use `$wyrd-ui` and compare actual
production against the approved mock where one exists. New durable/client behavior
requires real user journeys on every surface it ships, not disconnected fixtures.

Return IMPLEMENTED with evidence and behavioral/TDD status to the orchestrator;
that is not task PASS. The orchestrator invokes independent Codex `$wyrd-task-review`
on an immutable candidate. On FIX_REQUIRED, the original implementer uses
`$wyrd-implement` with the review-produced remediation, fixes it in the same worktree,
updates evidence and returns for focused re-review. Do not self-review, merge, push,
spawn a reviewer or rewrite approved behavior. A material ambiguity returns
SPEC_REVISION_REQUIRED with the exact missing decision; ordinary private mechanics
remain implementation-owned.

## UI performance remediation

Audit: `review/ui-performance-audit/TASK-006.md` (UIPERF-006-1..5). Pre-fix commit `ea8f60ea1`; fix commit `0003e1212`. No UI loader changed: every fix is in the Rust owner (`crates/wyrd/wyrd-server/src/components/platform/telemetry/`), so the BFF still makes the same HTTP requests and the page keys are unchanged.

| Finding | Fix | Pin |
|---|---|---|
| UIPERF-006-1 (blocking) closed | `traces.rs::search_statement` reads the span window once. A subsystem search computes `bool_or(name IN (...)) OVER (PARTITION BY trace_id)` and ranks only qualifying entries (`row_number() OVER (PARTITION BY trace_id, qualifies ...)`) over the same time-pruned input. The `trace_id IN (SELECT ... FROM spans)` second scan is gone. Operation, replica, outcome and duration filters still apply before representative selection. | Plan pin: the journey `tenant_work_reads_back_as_a_safe_platform_trace` runs `EXPLAIN` on the real subsystem search through Oracle (`telemetry::explain_trace_search`). It asserts one logical `TableScan: bifrost.traces.spans` and one physical `LiveScribeExec: traces.spans`, with at most one `DataSourceExec` under at most one `UnionExec`. The published-plus-live union counts as one source. Dispatch pin, same journey: each slowest Http search (limit 200 and limit 5) records exactly one `bifrost.oracle.query` span. The results hold over the two-remote-entry fixture (see the r1 closure below). `traces::tests::a_search_reads_the_span_window_once` remains as a SQL-text check only. |
| UIPERF-006-2 (blocking) closed | `telemetry::authorized` is now synchronous. It calls the existing `identity::decide`, so the live grant check and the staged allow/deny audit happen with no `set_config`/`BEGIN`/`COMMIT`. `PlatformCaller` still resolves the live session and grant on every request. | Journey `fleet_metrics_are_safe_and_reauthorized_on_every_read` covers status, metrics, search and detail. For each, it counts the sqlx statements recorded under the handler span, after authentication and excluding the `wyrd.diagnostic` backend subtree, and asserts there is no `set_config`, `BEGIN` or `COMMIT`. The live `principal_grants` read still appears in the request trace. The same journey checks one staged decision for an allow and one for a deny, zero backend calls on refused reads, and that a withdrawn grant refuses the cached answer. Browser: a denied page makes zero Prometheus queries. Other `authorize_read` callers (social, credentials, identity) have the same empty transaction. They are out of scope here. |
| UIPERF-006-3 (blocking) closed | `metrics.rs::Projection::plan`. Gate and Gateway rate reads share one family source (`sum by (replica, operation\|outcome)`) with the request's per-replica read and are projected by point-wise sum. Selected-replica `managed_memory`/`verification_work` reads are filtered from the every-replica read; the queue stays fleet-wide. The series bound now applies after projection. | `metrics::tests::the_overview_reads_each_source_family_once`: exactly 6 backend calls for both selection modes, one per family, with no replica selector. Per-replica, summed and selected answers equal what each panel's own query returns (3 replicas × 2 operations/outcomes). |
| UIPERF-006-4 (blocking) closed (minimum form) | `fleet_replicas`, `managed_memory_capacity`, `memory_pools`, `*_requests_by_replica` answer each series' newest served point. Replicas seen earlier in the range stay listed at their own last sample, and freshness comes from the newest point. Charts keep their full history. The backend still returns the range, marked with `ponytail:`. An instant last-in-range query would also cut that transfer. | `metrics::tests::latest_value_panels_answer_one_point_per_series` (1 point per roster series, departed replica kept, chart keeps 37 points). The journey checks the roster gives pod-b's last finite sample while the chart keeps 2 points. |
| UIPERF-006-5 (minor) closed | The `quantiles!` macro takes the scope: a fleet read evaluates only p95, a selected-replica read p50 and p95. No p99 anywhere. `MetricPanel` rustdoc states this. | `metrics::tests::duration_panels_read_only_the_quantiles_drawn`: 30 replicas give 30 p95 series with no truncation, the selected replica gets {0.5, 0.95}, one call per panel. Browser: no Overview query names `"0.99"`; the fake backend answers only the quantiles a query names. |

Managed-column ruling: no change applies. The search filters on time, the entry flag, `name`, `service_instance_id` and status. It no longer joins on `trace_id`, and nothing rebuilds Service, version or Card membership. The table holds only system-owner `wyrd-server` diagnostics, so a constant `service_name` filter would prune nothing.

### Before/after

Counts: H = BFF→Rust telemetry requests, plus the one inherited session hook. P = cold Prometheus calls. B = Bifrost statements (span scan inputs in brackets). PG = PostgreSQL statements, including authentication (2 per request). "Before" P/PG/B come from the audit's source counts. "After" P comes from the new backend-count tests, and after-PG from removing the 3 authorization statements per request. Waves are sequential round trips. HTTP: hook → status → (metrics ∥ search). Prometheus waves are calls ÷ 4 slots.

Latency: Rust HTTP route time only, not browser page-load time, through `wyrd_client::Platform` against `WyrdTestServer` + repository Postgres, median of 5, same seed on both commits. Seed: 200 self-collected request edges plus 50 Bifrost SQL requests (about 250 traces). Fake Prometheus: 3 replicas, 37 points per series, 25 ms per call. Metrics windows are distinct per run so every run is cold. This was a scratch probe and was not committed.

| Page / interaction | HTTP requests | SQL/Bifrost statements | Sequential waves | Measured route latency (Rust route medians, not page load) |
|---|---|---|---|---|
| Overview open/range/reload (all replicas) | H 2+1 → 2+1; P 8 → 6 | PG 12 → 6; B 0 → 0 | HTTP 3 → 3; Prometheus 2 → 2 | metrics route 71.3 → 65.0 ms; status 6.6 → 5.7 ms |
| Overview, replica selected / replica picker | H 2+1 → 2+1 (picker 1+1); P 10 → 6 | PG 12 → 6 (picker 7 → 4) | Prometheus 3 → 2 | metrics route 97.5 → 63.6 ms |
| Bifrost section (all replicas) | H 3+1 → 3+1; P 6 → 6 (quantile branches 6 → 2) | PG 17 → 8; B 1 [2 scans] → 1 [1 scan] | HTTP 3 → 3; Prometheus 2 → 2 | metrics 67.9 → 63.1 ms; subsystem slowest search (7 d) 86.7 → 55.3 ms |
| Verification / Gateway sections | H 3+1 → 3+1; P 5/4 → 5/4 (quantile branches 3 → 1) | PG 17 → 8; B 1 [2] → 1 [1] | unchanged | same search path as Bifrost (86.7 → 55.3 ms) |
| Memory section | H 3+1 → 3+1; P 8 → 8 (3 roster panels → 1 point per series) | PG 17 → 8; B 1 [1] → 1 [1] | unchanged | unsubsystem search 62.9 → 49.8 ms |
| 15-second refresh | H 1+1; P as section | PG 7 → 4 | unchanged | as the section's metrics route |
| Trace detail / pager | H 1+1 → 1+1 | PG 7 → 4; B 1 → 1 | unchanged | 38.7 → 32.2 ms |

### Commands

- `mise run fmt`: clean. `cargo clippy --locked -p wyrd-server -p wyrd-spec -p wyrd-testing --all-targets`: clean (CARGO_BUILD_JOBS=4).
- `cargo nextest run --locked -p wyrd-server --lib -E 'test(/platform::telemetry/)'`: 15 passed.
- `mise run codegen:check`: exit 0. `mise run ui:check`: 168 passed.
- `scripts/postgres/with-test-postgres.sh -- … cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all -E "test(/platform_telemetry::/)"`: 4 passed.
- `mise run ts:build ::: ts:build:testing ::: build:server`, then the browser journeys `-t "reads Performance and opens a platform trace|signs in to the console with a password"`: passed in 5 of 6 runs. One early run failed with `expected 1 to be +0` (an alert count). I could not reproduce it in the next 5 runs and did not find its cause.

### Review r1 closure

Packet: `review/uiperf-006-r1/TASK-006-R1-performance-proof.md` (FIND-TASK-006-12). No production behavior changed. `traces.rs` moves search validation and statement building into `SearchQuery::of` without changing behavior. A test-support `telemetry::explain_trace_search` (`cfg(any(test, feature = "test-support"))`) uses it to plan the exact statement `search` runs, through the same Oracle path. Journey selector J below is `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all -E "test(/platform_telemetry::/)"'`.

| Packet row | Test | Assertions | Selector | Result |
|---|---|---|---|---|
| UIPERF-006-1: one physical source scan for a real planned subsystem query | `platform_telemetry::tenant_work_reads_back_as_a_safe_platform_trace` | `EXPLAIN` of the Bifrost-subsystem slowest search, over the time-pruned 7-day window through Oracle: logical `TableScan: bifrost.traces.spans` == 1; physical `LiveScribeExec: traces.spans` == 1; `DataSourceExec` ≤ 1 and `UnionExec` ≤ 1 (one published-plus-live source). Observed plan: one `UnionExec` over one parquet `DataSourceExec` and one `LiveScribeExec`. | `test(=platform_telemetry::tenant_work_reads_back_as_a_safe_platform_trace)` in J | passed. Mutation: restoring the pre-fix `trace_id IN (SELECT … FROM spans)` failed "the subsystem search reads the span table once". |
| UIPERF-006-1: one Bifrost statement per search whatever it returns; the multi-entry fixture keeps limited representatives and filter semantics | same test | Fixed-window Http slowest search at limit 200 and at limit 5: each records exactly 1 `bifrost.oracle.query` span. Limit 5 equals the first five of limit 200. Durations are non-increasing. The traces found equal the newest-first Http set, each listed once. Each trace's slowest representative is at least as long as its newest-first entry (the longest entry). The distributed two-remote-entry trace is present. Existing assertions kept: it answers once in the Http list; Bifrost membership comes through non-entry children; Gateway excludes it. | same | passed |
| UIPERF-006-2: zero authorization-only transaction statements after live authentication, for status, metrics, search and detail | `platform_telemetry::fleet_metrics_are_safe_and_reauthorized_on_every_read` | For each handler span (`telemetry_status`, `query_metrics`, `search_traces`, `read_trace`), no sqlx statement or summary under it, excluding the `wyrd.diagnostic` backend subtree, contains `set_config`, `BEGIN` or `COMMIT`. | `test(=platform_telemetry::fleet_metrics_are_safe_and_reauthorized_on_every_read)` in J | passed. Mutation: restoring `authorize_read` failed with `telemetry_status runs no authorization transaction: [" COMMIT"]`. |
| UIPERF-006-2: live session/grant checks still run, one allow/deny decision is staged, denied calls reach no backend, a withdrawn grant rejects a cached metrics read | same test | Each of the four requests' traces contains the `platform.principal_grants` read. The existing assertion stages 1 decision for an allowed metrics view. New: 1 decision for the refused cached read. The fake Prometheus server's `received_requests` count is unchanged across the refused cached read, a refused uncached panel and a refused search (Prometheus only; `platform_telemetry.rs:1068`). r2: the refused SDK search returns `PermissionDeniedRbac`, and its request trace (capture checkpoint plus `finished_request`) has exactly 0 `bifrost.oracle.query` spans (`platform_telemetry.rs:1053-1063`). Existing assertions: a withdrawn grant refuses the cached answer and the search; a tenant token gets 401; the restored grant reads again. | `test(=platform_telemetry::fleet_metrics_are_safe_and_reauthorized_on_every_read)` in J | passed (r2 focused run: 1 test run, 1 passed). Mutation: moving `authorized` after `TraceReads::search` in `search_traces` failed "a refused search starts no Bifrost statement" with a `bifrost.oracle.query` span in the trace. Production was then restored. |
| FIND-TASK-006-12: run the selectors and record the evidence | all of the above | Pins above. Before/after latency is labeled as Rust route medians, not page load. | J: 4 tests run, 4 passed. `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(/components::platform::telemetry::/)'`: 15 passed. `mise run fmt` clean. `cargo clippy --locked -p wyrd-server -p wyrd-testing --all-targets --all-features -- -D warnings` clean. | passed. UI and codegen inputs are unchanged, so they were not rerun. |

Review r2 (`review/uiperf-006-r2/TASK-006-R2-denied-search-proof.md`): test-only. The two closure rows are covered by the UIPERF-006-2 grant/deny row above and by this run. `mise run fmt` is clean. `cargo clippy --locked -p wyrd-testing --all-targets --all-features -- -D warnings` is clean. Focused selector `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all -E "test(=platform_telemetry::fleet_metrics_are_safe_and_reauthorized_on_every_read)"'`: 1 test run, 1 passed. Route medians stay qualified as Rust route time and were not remeasured.
