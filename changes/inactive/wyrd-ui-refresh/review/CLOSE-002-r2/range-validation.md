# Focused independent validation: Metrics group-key range changes

**Disposition: CONFIRMED, incomplete closure of FIND-CLOSE-002-4.**

Subject: candidate `ceb4e81c1b9ad2c0a7813bbe2cd133aaf441307c`, prior candidate `5b08e84fad77b85e1f6bfbb6f7706fdcbedd5691`; approved SPEC-wyrd-ui-refresh revision 7, REQ-032. Scope is the validator-proposed range-change path only; no implementation changes or unrelated discovery.

## Authority and actual path

REQ-032 incorporates `design/closeout-001-sql/observe/metrics.md`. Its lines 241–245 require range/WHERE/facet changes to invalidate affected data, cancel stale loads and refresh already-open consumers. This is settled behavior, not a new requirement inferred from cancellation terminology.

1. In `src/lib/observe-host.ts:231–237`, `listInputs` builds the selected series input from metric meaning, WHERE, grouping and histogram view. It excludes the selected range.
2. `observe/+layout.server.ts:36–50` resolves the selected range, places it in `LoadContext`, and passes `inputs.series` unchanged to `loadMetric`. The loader returns that original input in its outer `MetricProps` (`packages/ui/src/lib/observe.ts:1226,1257,1271,1281,1285`); resolved range is attached to the nested chart input, not the outer input.
3. `observe/+layout.svelte:337` computes `seriesKey` solely from the outer series input. The newly added group-key cleanup effect at lines 377–380 tracks only that key. The range is absent from its dependencies.
4. Range changes use `apply`/`zoom` → `go` → same-route SvelteKit `goto` (`:164–165,214–224`), updating data while retaining the Observe layout. Root and tenant layouts render their children without range-keyed remounts. The metrics branch and key input remain present for the selected metric.
5. `offerKeys` stores/accepts answers by the same range-free key (`:382–392`). A range-only change therefore does not abort the held key sample, and an answer from the old range is accepted. The datalist at `:685` displays it; subsequent focus/input calls return early at `:383` because the stored key still matches.
6. This data actually depends on range: `groupKeysQuery` → `metricSeriesBinds` uses `Binds.hours(range)` (`observe.ts:1043–1049,1073–1078`). `loadMetricKeys` resolves the requested range and runs that sampled series query (`:1088–1095`).

Paths above are relative to `crates/wyrd/wyrd-server/wyrd-ui/`.

## Concrete supported scenario and consequence

Select a metric present in two different hourly ranges whose series record different dynamic attribute keys. Focus “Add a group key” during the first range and hold its sample response. Apply the second absolute range without changing metric, filters or grouping. The old request remains live and its late answer populates suggestions for the second range; focusing again does not request the second range. The same stale reuse occurs if the first answer settled before changing range.

The engineer receives group suggestions for an unrelated time population and misses the newly recorded keys in the selected range. The upstream read also continues after it became stale. Typing an arbitrary key remains possible, so this does not claim a data-query correctness or authorization failure. It directly violates the existing suggestion-population and stale-load contract at the same owner covered by FIND-CLOSE-002-4.

## Smallest correction boundary and proof

Keep the correction in the Observe host's existing group-key read lifecycle. Its identity and cancellation/invalidation must include the resolved range as well as the existing relevant series inputs; stale responses must not populate the current picker, and the current range must be sampled on its next supported opening (or refresh while already open as required by the owner). Reuse existing AbortController and loader/route, preserving the existing per-opening request/statement budget. No query or cancellation framework redesign is needed.

Add a focused range-only browser scenario using the existing held key-read hook: choose a newer absolute range for the same metric, verify old upstream read abandonment, release or settle an old answer without showing its unique key, and verify suggestions for the new range. Existing metric-change and departure tests remain valid but do not exercise this unchanged-key case.

## Verification limits

Independent CodeGraph/source tracing and direct remediation diff inspection establish the dependency and state mismatch; no runtime test was added or executed in this focused validation. Candidate HEAD remained the stated commit. No nested AGENTS.md governs the UI tree. Read the review/UI skills, relevant SDD/testing/style guidance and approved owner text; this report adds no product scope.
