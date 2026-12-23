# TASK-006 r2 findings validation

Subject: cumulative base 1472212fb521b9ac645996e34f8772d2721c8af9; prior candidate d5bb1b09e8b74f15b00c51a439487c638a3e88ea; candidate 27c03e72c44d4c2c993ef80c79be7dc8352d5adf. Approved spec revision 4 governs. This is a focused independent remediation review of the prior validated findings and affected callers, consumers, assertions and merge seams. The reconciled requirement/scenario matrix is in verdict.md only.

The revised task-review skill and workflow/testing documents were read from the maintainer-designated wyrd-ui-refresh worktree. Required behavioral proof governs; historical RED/GREEN ordering is not an acceptance condition. No benchmark, new PromQL evaluator, additional public surface or stronger delivery guarantee is required.

## Prior finding closure

- FIND-TASK-006-1: CLOSED. The layout owns explicit section/range trace reads; only the page depends on platform:performance. ui-pages.test.ts:2311 checks three metric batches versus one trace search after two metric refreshes, then one further search on explicit layout reload. Existing visible/hidden timer assertions and the connected Performance browser journey remain. The new scheduling regression below does not invalidate the metrics-only refresh correction.
- FIND-TASK-006-2: CLOSED. metrics.rs Window::of retains current before alignment, and closed uses that flag when classifying old points. coarse_current_views_keep_their_freshness asserts current coarse-step stale/live and historical behavior; an_old_recent_sample_is_stale and the served stale UI test remain. This corrects the prior case where alignment classified the entire current view as historical.
- FIND-TASK-006-3: CLOSED. MetricPanel::MemoryPoolPeaks is a typed existing-batch panel. The existing pool expression is evaluated by max_over_time over a 15-second subquery across the served range; total=true makes one backend evaluation at the end. The UI displays its served per-pool answer and removes the substitute-semantics footer. a_pool_peak_reads_every_scrape_of_the_window_once checks the query/range/single evaluation at three display steps; the UI test at ui-pages.test.ts:2332 distinguishes 7 GiB served peak from the displayed 1/2/1 GiB points. The real browser journey checks the max_over_time read and populated peak cells. Conventional adapter and fixture-backed journey proof is sufficient under the maintainer ruling.
- FIND-TASK-006-4 and FIND-TASK-006-7: CLOSED. traces.rs:173-265 ranks one deterministic entry per trace before cursor/limit; subsystem membership is a same-window subquery over any catalog-matching span of the trace. Both scans retain time predicates and the same fixed system-owner capability. The real platform journey creates two genuine HTTP requests sharing a distributed trace, finds actual gate_query work through Bifrost, excludes it from Gateway, opens a found trace, and traverses fixed-window one-trace pages without repeats while preserving reachability. There is one SQL statement per search, with two table scans when subsystem filtering is requested, not a per-result query.
- FIND-TASK-006-5: REJECTED by the maintainer's proportionality ruling. It is not reopened or included in remediation.
- FIND-TASK-006-6: CLOSED. admits_diagnostic_frame requires the projection marker, the fixed bare diagnostic scope, empty scope attributes/schema/version and resource schema/entity metadata, blank trace/status text, no events/links, and a per-row size no greater than RECORD_BYTES. decode still checks registered operation, identity and closed span/resource maps. Canonical table validation independently refuses forged promoted columns. capture_peer's focused test admits the safe frame and refuses scope/resource metadata, missing marker, oversized and invalid frames before Scribe admission. Tenant canonical storage is unchanged.
- FIND-TASK-006-8: CLOSED. http/router.rs::request_span uses the matched internal route to withhold the span sink from platform trace reads; inner Oracle work remains diagnostic_work. Public headers cannot select the exclusion. The real platform journey now asserts the complete stored system-span row count is unchanged after three search/detail cycles, then grows after unrelated tenant work. Existing permission audit assertions remain.
- FIND-TASK-006-9: CLOSED. ServerSpanSink::stage_diagnostic immediately increments the existing dropped counter with reason=unattached when no writer is attached. Its owner test asserts that exact count and no staged write, then retains independent cap/oversize, tenant-copy and post-attachment delivery assertions. Disabled collection still does not offer diagnostic copies.

These closures use the updated assertions and supplied C2/C3/C7/C9 execution records, together with relevant unchanged r1 proof. The review attempted focused execution but mise failed before starting any runner because its trusted-config symlink is outside writable roots. This is an environment limitation, not a finding.

## Retained finding

### FIND-TASK-006-10 — Trace completion now delays independent metrics

Classification: REGRESSION. Independent disposition: CONFIRMED by the separate focused source check in concurrency-validation.md.

Authority: implementation-plan.md, Maintainer hard rules — 2026-11-25, rule 2 explicitly requires independent reads to run concurrently; REQ-024 requires independent source failure behavior. Original scenarios S05a and S04b cover the affected Performance load and bounds.

Locations: crates/wyrd/wyrd-server/wyrd-ui/src/routes/platform/ui/performance/+layout.server.ts:31-38 and +page.server.ts:22-31; ui-pages.test.ts:2227.

Starting conditions and trigger: an authorized administrator opens or changes the section/range of Memory, Verification, Bifrost or Gateway, with metrics configured and traces available. The trace read is slow or reaches its five-second deadline while Prometheus is healthy.

Expected: once status permits the reads, the independent metrics batch and trace search start concurrently. The existing metrics-only automatic refresh and explicit trace refresh remain distinct.

Actual: the layout awaits the complete trace request and JSON body before returning. The page awaits parent() before issuing its metrics batch, so trace completion is a prerequisite for starting metrics. The prior candidate started both in Promise.all after status. Every such full load is now serial, and a trace timeout adds up to five seconds before the healthy metrics request even starts. The query-count regression test explicitly asserts peak active reads equals one, protecting the regression instead of concurrent work. This is an ordinary supported page load and an explicit performance rule, not a speculative optimization.

Smallest testable correction: remove this completion dependency within the existing Performance load owners while retaining one status check, one metrics batch and at most one trace search per explicit load; retain current authorization and metrics-only invalidation. Use a controlled pending trace response to assert the metrics batch has started before that response is released. Preserve no trace reads on timer ticks, hidden-page pause, independent failure rendering and request cancellation. No new durable state, generic scheduler or server endpoint is required.

No other blocking finding was established within the focused scope. No production source or tests were edited.
