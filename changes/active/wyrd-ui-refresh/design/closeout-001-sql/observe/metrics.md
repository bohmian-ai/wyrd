# Observe -> Metrics: page and SQL review

Status: page layout, calculations, controls, timeline resolution and complete
read-budget ceilings approved. Complete numeric/histogram SQL compositions are
assembled; native verification and production wiring remain pending.
No production code changed. Earlier approvals are preserved in
[the decision record](../../observe-metrics-decision-record.md); this page is
the current implementation/review contract, not a transcript of individual SQL
expressions. Draft SQL is reviewable, not automatically approved or runtime-proven.

## Query-language decision — approved 2026-11-29

CLOSE-001 retains plain DataFusion SQL over Bifrost for Metrics, including
custom chart queries. Do not add a PromQL parser, evaluator, external metrics
store or new server metric functions. Follow OpenObserve's approved chart
behavior without importing its query engine. Its PromQL implementation is not
a requirement for Wyrd's built-in or customizable charts.

Keep metric calculations at the existing shared query owner. This decision
does not approve the drafted SQL's complexity or establish runtime correctness:
complete statement composition still requires the native evidence below;
that does not reopen its approved calculation, layout or loading decisions. The
intervening proposal to adopt a PromQL evaluator is withdrawn for CLOSE-001; do not leave evaluator selection as an implementation dependency.

## The page the user operates

```text
Observe / Metrics
+---------------------------------------------------------------------+
| Shared time range / WHERE                                            |
+----------------------+----------------------------------------------+
| Find metric          | Selected metric name / type / unit           |
| Service filter       | Group by / supported aggregation /           |
| Card filter          | each-series-separately controls               |
|                      |                                              |
| Metric names         | For a histogram only:                        |
|                      | [Percentiles | Observation rate | Distribution]|
|                      |                                              |
| Recorded points      | ONE selected chart                           |
|                      | Existing legend / summary                    |
+----------------------+----------------------------------------------+
| Recorded points drawer: only when opened                             |
+---------------------------------------------------------------------+
```

Current implementation: numeric metrics have one main chart; explicit
histograms render a main Mean/percentile chart plus rate and distribution panels.
Approved change: put those EXISTING histogram views behind one selector, with
Percentiles (Mean/p50/p95/p99) default. Only the selected view executes. No new
chart family is added. Keep real SvelteKit links/hover preloading and existing
authenticated load/executor owners. Rendering the page must not preload every
metric or inactive view.

Selecting a metric must preserve name/type/unit identity; current links that
encode only metric_name need to carry the chosen meaning. Existing meaning
separation (temporality/monotonicity) remains part of query/group identity.

## Are these charts conventional?

| View | Actual convention and our relationship to it |
|---|---|
| Gauge level | Gauge samples represent levels. Keep the existing latest-per-series/bucket calculation and default cross-series Mean. This is SQL bucketed display, not a claim of identical PromQL lookback semantics. |
| Non-monotonic cumulative sum | OTLP maps these to gauge-like levels but defines additive spatial aggregation. Keep the original unit; default cross-series Sum. |
| Delta-sum rate | OTLP records increments directly. Sum them per bucket and divide by bucket seconds; this is the data-format adaptation, not cumulative-counter subtraction. |
| Cumulative-counter rate | Follow current local OpenObserve rolling rates, edge calculation, cadence probing/alignment and focused group selection. OTLP start-time/zero-duration reset handling and integer arithmetic preserve information absent from its float-only interface. |
| Histogram Percentiles | Keep Mean/p50/p95/p99, using weighted sums/counts and classic explicit-bucket interpolation. SQL computes them together; no browser statistics pipeline. |
| Histogram Observation rate | OpenObserve has a count-rate view. Use per-series observation rates before summing groups; cumulative counts require histogram-aware resets. |
| Histogram Distribution | Whole-range frequency bars are a Grafana-standard view. Deliberate approved difference from OpenObserve's time heatmap: retain existing bars and avoid adding a heatmap renderer in this closeout. |

Evidence, checked against local OpenObserve HEAD
5af9b9c38a1508d18cadc2cf9563c48d6ed938d7:

- `web/src/plugins/metrics/explorer/MetricDetailView.vue:541`: primary chart.
- `web/src/utils/metrics/metricDefaults.ts:1312`: histogram function alternatives.
- `metricDefaults.ts:1640`: focused range-ranking by kind; `:762`: base step;
  `:778`: cadence probe; `:835`: window calculation.
- `src/config/src/meta/promql/value.rs:873`: current counter extrapolation order.
- [OTel metric semantics](https://opentelemetry.io/docs/specs/otel/metrics/data-model/).
- [Prometheus histogram interpolation](https://prometheus.io/docs/prometheus/latest/querying/functions/#histogram_quantile).
- [Grafana histogram bars](https://grafana.com/docs/grafana/latest/visualizations/panels-visualizations/visualizations/histogram/).

## Actual SQL for the chart and its group selection

These files contain complete statements: real Bifrost tables, all CTE
definitions, bind roles and returned columns. No undefined logical table is
left to the implementor. Chart files show the default with no optional Group-by key selected. Numeric
defaults aggregate across series without an unnecessary group-selection query.
The group-selector files show a concrete Service-grouped variant for when that
control is selected. Histogram files retain required layout/temporality identity
and show a concrete two-bound selected layout; the existing binder expands actual layout tuples/bounds. This example
shape is NOT a restriction to two bounds or one group. Preserve approved
allowlisted aggregation/grouping/apart variants at the same existing owner.

| Selected view | Group-selection SQL | Active chart SQL |
|---|---|---|
| Gauge | [groups](sql/metrics/gauge-groups.sql) | [chart](sql/metrics/gauge-chart.sql) |
| Non-monotonic cumulative sum | [groups](sql/metrics/non-monotonic-sum-groups.sql) | [chart](sql/metrics/non-monotonic-sum-chart.sql) |
| Delta sum | [groups](sql/metrics/delta-sum-groups.sql) | [chart](sql/metrics/delta-sum-chart.sql) |
| Cumulative counter | [groups](sql/metrics/cumulative-counter-groups.sql) | [chart](sql/metrics/cumulative-counter-chart.sql) |
| Histogram Percentiles | [shared groups](sql/metrics/histogram-groups.sql) | [Mean/p50/p95/p99 together](sql/metrics/histogram-percentiles.sql) |
| Histogram Observation rate | Same shared selector | [observation rate](sql/metrics/histogram-rate.sql) |
| Histogram Distribution | Same shared selector | [distribution](sql/metrics/histogram-distribution.sql) |

These are alternatives, not seven simultaneous charts. One selected chart
costs one chart statement for an ungrouped numeric metric. Optional grouping/
apart adds one selection statement; histograms retain their required bounded
layout selector. Selection is not a mandatory extra read for an ungrouped curve.
Unselected chart families/views issue no data query. No per-line/row reads.
Legend Latest/Max/Mean stays in applicable chart statements; formatting and
reshaping rows is permitted, browser recalculation of statistics is not.

Gauges and delta sums need plain per-series/bucket aggregates. Cumulative rates
and explicit-bucket quantiles need window calculations; each SQL stage must
correspond to the approved reset, interval, bucket-rank or legend operation.
Do not describe those statements as a flat SELECT or add unrelated machinery.
The standalone files repeat a prefix for independent review; production must
reuse the existing metric/histogram owner, not copy competing implementations.

## Shared controls and supporting SQL

All sources below are `bifrost.metrics.points` or `bifrost.metrics.series`.

| Actual UI consumer | SQL | Trigger and approval status |
|---|---|---|
| Metric picker/search | [series names/types/units](sql/metrics/metric-picker.sql) | 1 on load/search; foundation approved |
| Service filter | [plain point-facet values](sql/metrics/service-filter.sql) | 1 on opening; approved |
| Card filter | [plain point-facet values](sql/metrics/card-filter.sql) | 1 on opening; approved |
| Group-by key suggestions | [bounded series metadata sample](sql/metrics/group-key-suggestions.sql) | 1 on picker open; retain existing bounded suggestions and manual key entry; approved |
| Labels for separate series | [latest metadata by selected IDs](sql/metrics/series-labels.sql) | 1 batch after selection; approved foundation; grouped mode 0 |
| Cadence-aware cumulative rates | [sample-density probe](sql/metrics/cadence-probe.sql) | 1 or at most 2 background statements; counter foundation approved; histogram reuse must use its own metric-type predicate |
| Recorded points drawer | [first page](sql/metrics/recorded-points.sql), [next page](sql/metrics/recorded-points-next.sql) | 1 on open/page; standard cursor paging read 51/show 50 approved; native identity/tie verification remains pending |

Supporting-control behavior approved 2026-11-29: Service/Card choices load
when opened; selections update both the active chart and Recorded points.
Group-by suggestions reuse bounded metadata and retain manual key entry.
Recorded points retains original stored values, loads only on opening/page,
and replaces the current unpaged preview with standard keyset pagination.
These are behavioral approvals, not native proof of the draft SQL or cursor keys.

Apply typed filters and validated WHERE at the existing source owner before
aggregation. Metadata controls use their own supported series schema; never
discard an unsupported predicate and present unfiltered choices as filtered.
Metric picker excludes its selected metric-name equality so alternatives remain
selectable. Value facets retain their existing selected-filter semantics.

Source facts: observe.ts::metricNamesQuery, groupKeysQuery, seriesLabelsQuery,
listQuery, metricQueries and histogramQuery;
observe/+layout.svelte metric rail, group-key picker and Recorded-points drawer.
`schemas.ts::SIGNALS.metrics.more` retains histogram/exponential/summary fields
for inspection. Current chart owners plot gauge/sum and explicit histogram;
this closeout does not add exponential/Summary chart families.

## Closed decisions and read budgets

- Numeric levels/precision, aggregation controls, reset/edge calculations,
  histogram mean/quantiles/layout transitions, selected views and ranking
  policies are approved. Do not reopen them as separate expression questions.
- Focused selection returns at most 21 identities: retain all up to 20, otherwise
  first 10, stable group-key ties. Preserve null-group handling. No exact total
  group count and no per-series label requests.
- Default numeric curve with no Group-by: 1 chart read. Grouped gauge: 2 reads; apart: 3 including one label batch. Empty
  selection skips chart/labels. Metric picker and opened controls are additional.
- Cumulative counter: fallback chart first, then up to two cadence probes and
  at most one affected-query refresh. Approved worst-case 6 grouped / 8 apart,
  excluding metric picker/facets. Refresh if step OR rate window changes; keep
  current chart displayed and cancel stale work.
- Counter resolution follows OpenObserve: base step max(15,ceil(range/300)),
  align to measured cadence, max 301 evaluations/group, 6020 rows for 20 groups;
  existing byte ceiling remains. Cadence floor 15 seconds;
  window=max(4*cadence,step+cadence). Unknown measurement uses fallback.
- Histogram timeline resolution approved 2026-11-29: reuse that counter
  timeline-resolution policy for Percentiles and Observation rate, at most
  301 timestamps per displayed group with the existing group cap. Reuse the
  measured-cadence alignment where applicable to cumulative data. This
  approval changes timeline resolution, not delta/cumulative calculations or
  the separately approved whole-range Distribution bars. SQL drafts must
  receive the resolved step through their interval bind.
- Distribution: 2 grouped / 3 apart; no inactive-view or cadence probes.
- Histogram timelines are bounded to 6020 rows for 20 displayed groups at
  301 timestamps; preserve the existing byte ceiling. Complete page HTTP,
  validation and histogram-read accounting is approved in the next section. That
  budget approval is not native query correctness proof.

## Approved complete page accounting

### Complete page accounting — approved 2026-11-29

The count below includes the metric-name rail. It excludes controls/drawer that
are closed, the existing tenant shell/authentication, protocol-error cleanup
and a separately requested query profile. A streamed query is one POST
`/v1/query`, not one HTTP call per batch. WHERE validation is a separate
POST `/v1/query/predicate`; it runs no analytical SELECT and is counted
separately rather than hidden in a statement count.

Let P be the selected chart's initial statement cost:

| Active chart | P: analytical statements | Dependent query waves |
|---|---|---|
| Ungrouped gauge, non-monotonic sum or delta sum | 1 | 1 |
| Optional grouped numeric chart | 2: selection, chart | 2 |
| Numeric apart | 3: selection, chart, batch labels | 2: chart/labels follow selection together |
| Histogram, including default layout selection | 2: layout/group selection, selected chart | 2 |
| Histogram apart | 3: selection, chart, batch labels | 2 |

On a nonempty selection, initial page data is P+1 analytical statements:
the rail runs independently beside the chart flow. With no selected metric,
only the rail runs. Empty selections stop before chart/labels. Zero closed
facet, key-suggestion, Recorded-points, inactive-view or inactive-type reads.

Cumulative counters and cumulative histogram timelines additionally allow at
most two background cadence statements and one affected-chart refresh. Worst
case is 2P+3 analytical statements including the rail: 5 for an ungrouped
counter, 7 for grouped counters/histogram timelines, 9 for apart. This is a
ceiling, not mandatory work: reuse valid selection/labels, skip unchanged
step/window, and never reload the rail for cadence-only refinement. Delta
histograms and Distribution perform no cadence probes. Histogram time views
reuse the approved timeline step/cadence policy; only the active view runs.

Use existing host route owners: first HTML can deliver rail/chart in one
browser request; client navigation uses its data load plus existing support
request. Background cadence refinement may use at most one additional request
to the existing `/observe/metrics` handler, internally doing the second probe
only when needed, followed by at most one chart-only request to that same
handler. Extend its internal query modes rather than adding another URL,
SDK capability, cache or separate SQL owner. Thus a complete cumulative load
costs at most 3 browser requests on first HTML, or 4 on client navigation,
including its optional cadence refinement. Ordinary non-cumulative loads cost
1 or 2 respectively. Do not postpone the initial chart to finish probing.

Each authenticated host request with nonblank WHERE validates at most once
per table/expression through the existing request-context memo. Full first
HTML plus both optional cadence requests therefore costs at most 3 validation
calls; client navigation plus its support request costs at most 4. Blank WHERE
costs zero. The existing Apply-WHERE action adds its own one validation before
navigation; never trust normalized URL text without validation in a new load.
An invalid predicate stops dependent analytical reads. No analytical-statement
budget includes validation as though it were a data scan.

Each newly opened Service/Card value control, Group-by suggestion picker,
Recorded-points page, or debounced metric-name search adds at most 1 browser
request, 1 analytical statement and 1 validation for nonblank WHERE. Search
retains the existing 200ms debounce/cancellation. Changing grouping or histogram
view retains the rail when its population did not change. Range/WHERE/facet
changes invalidate affected data; cancel stale loads and refresh already-open
consumers. Counts are independent of displayed row/group count.

With no WHERE, the longest cumulative query path is at most 6 dependent
analytical waves: initial selection/chart (2), two probes (2), refined
selection/chart (2). Request-local validation can add at most one wave for
each of the initial, probe and refinement contexts (9 total on that branch).
The rail/support branch is independent. Apart labels share their chart wave.
This is approved accounting of the intended flow, not measured production
behavior or a claim that the current implementation meets it.

Source inspection: `observe/+layout.server.ts` shares an executor/context for
first HTML; client support is separate. `src/lib/server/support.ts` currently
loads facets eagerly, which must change under the approved lazy-control rule.
`observe/metrics/+server.ts` owns names/keys; no cadence/selected-chart modes
exist yet. `observe.ts::loadMetric` currently executes both numeric/histogram
queries, which must change to the selected meaning/view. `predicateFor`
memoizes within one context, not across requests. `node.ts::nodeExecutor` and
`wyrd-client/src/bifrost/query.rs::QueryClient::query` stream each SELECT over
one request. These facts support the approved accounting; runtime capture
still needs to demonstrate it.

The preceding budget completes the earlier accounting question. Supporting
controls, histogram timeline resolution and selected-view calculations are
approved. Validate their complete statement compositions through existing owners
without another expression-by-expression or mathematical-design approval phase.
Bind/type corrections are implementation-owned; only a material departure from
approved observable behavior requires a new decision. This page's UI work belongs
to the later page task, not a reopening of CLOSE-001's foundations.

## Verification still owed

None of the newly composed SQL files has native runtime/EXPLAIN proof yet.
`git diff --check` is documentation hygiene, not SQL validation. The old counter
comparison pinned another vendor revision and does not prove the corrected
restart-marker/current-edge/cadence/ranking statements. RUM's runtime proof does
not cover Metrics.

Use existing native fixtures/comparison/journey owners for numeric/mixed integer
precision, range/filter/group changes, empty/sparse series, known/unknown resets,
bucket layout changes/overflow/negative bounds, one active histogram view and
fixed statement counts at two sizes. Inspect actual published-file pruning and
scan metrics; output LIMIT alone proves none of that. Record SQL hashes/binds,
output checks and plan evidence. No new benchmark or review framework.
