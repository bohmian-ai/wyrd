# Cumulative counter rate: concrete implementation proposal

Status: ready for maintainer review before implementation. This is the M1
counter-chart proposal, not approval of the other Observe page queries.
The maintainer agreed the original reset/difference behavior and requested
OpenObserve comparison; adopting rolling-window extrapolation is presented
here explicitly. No production code has changed for this proposal.

## Superseding selection/window decisions — 2026-11-29

The canonical Metrics page now records approved OpenObserve-focused group
selection and cadence-aware rate windows. Those decisions supersede this
handoff's sum-of-plotted-rates ranking, unconditional top-20 retention and
fixed-60-second/no-probe window rule. The two SQL artifacts below remain
historical proposed statements until reconciled; do not implement them unchanged.
The existing 63-case comparison proves the tested rate calculation, not these
new selection/probe mechanics. See
[Metrics](observe-metrics-decision-record.md#agreed-cadence-aware-counter-windows)
for the current decision and pending concrete SQL. Other counter-algorithm
proposal details are not newly approved by this annotation.

Reset-standard correction approved (maintainer: "agree", 2026-11-29): OTel zero-duration restart
markers (start timestamp equals observation timestamp) establish a baseline and
contribute zero. The old changed-start CASE below does not distinguish them.
Do not claim the 63-case proof covers this case or that the old SQL is complete
OTel reset handling. The canonical Metrics page records the approved correction;
no production code or historical SQL artifact was changed by this annotation.

Current edge-order approval (2026-11-29): follow the current local
extrapolate_from_delta implementation: shorten long edge gaps to half-spacing
before clipping the start extension to the counter zero point. The old SQL
bounds-then-threshold order is superseded where different. The old 63-case
comparison pinned an earlier vendor revision and must be rerun/extended for the
current ordering and approved zero-duration reset behavior. Use the canonical
Metrics page's current approvals when composing the final statements.

## User journey and storage

On Observe → Metrics, the user selects a cumulative monotonic sum, such as
`support_desk.asks`, and sees requests/second. Selecting range, Service,
environment, facets or WHERE refreshes group selection and the chart together.
The chart counts increases per recorded series before combining series.
Overview and Traces continue counting spans; this calculation does not affect
them or verification execution charts.

Wyrd already records standard OTLP metric points in `bifrost.metrics.points`:
value, time, start time, type, unit, temporality, monotonicity and attributes.
The data model and series identity stay unchanged. Rates are query results,
not a new stored metric kind. This calculation applies only to
`metric_type = 'sum' AND is_monotonic AND aggregation_temporality = 2`.
Delta sums and gauges retain their separate calculations. Explicit histogram
rates/quantiles are separate work; this does not approve their earlier sketch.

## Exact SQL and inputs

- [Group selection SQL](observe-counter-rate-groups.sql): returns the 20
  highest-measure groups plus a 21st identity indicating that more exist.
- [Chart SQL](observe-counter-rate.sql): reads only those retained groups and
  returns their complete rate timelines, including Latest/Max/Mean columns.
- Both files are valid concrete SQL for grouping by Service name. Their shared
  calculation must be rendered once at the existing metricQueries owner;
  the files duplicate it only to make both statements independently reviewable.
  Do not maintain two production implementations.

| Bind | Meaning |
|---|---|
| $1 | Resolved visible chart start, RFC 3339 |
| $2 | Resolved visible chart end, RFC 3339 |
| $3 | Positive chart step, interval text in whole seconds |
| $4 | Positive rolling rate window, interval text in whole seconds |
| $5 | Exact metric name from the selected metric |
| $6 | Exact recorded unit; different meanings cannot be combined |
| $7 | Selected environment, or NULL for no environment predicate |
| $8 | Selected Service, or NULL for no Service predicate |
| $9 onward, chart only | Retained Service identities from statement 1 |

The concrete chart file shows two retained identities. Emit exactly K VALUES
rows for K retained groups, 1 ≤ K ≤ 20. No duplicate identities or padding rows:
statement 1 GROUP BY already supplies unique groups, including a possible NULL
group. The join uses IS NOT DISTINCT FROM so NULL remains a valid group.
If K = 0, return an empty rate panel without a second SQL read.

In production, existing metricBinds supplies the full typed selection and
validated predicate.sql inside the points CTE's WHERE, in both statements.
The nullable $7/$8 predicates illustrate Service/environment selection; do
not add a second competing filter builder. Additional typed filters and WHERE
are applied to source points before window calculations. They are not applied
only to chart output. Use the same resolved values for both statements.

### Chart step and rolling window

Use the proposal's 48-point chart bound, explicitly anchored at visible start:

- `step_seconds = max(1, ceil((to - from).seconds / 47))`.
- Evaluate at `from + n × step`, while `at <= to`; at most 48 evaluations.
  The last evaluation need not equal `to` when the step does not divide the
  range. Do not add an extra end point or silently truncate chart rows.
- `rate_window_seconds = max(240, step_seconds + 60)`.

The last rule follows OpenObserve's `max(4 × cadence, step + cadence)` window
shape, using 60 seconds as the baseline for standard OTLP periodic export.
OpenObserve defaults its configured scrape cadence to 15 seconds; Wyrd is not
copying that assumed cadence. OpenTelemetry's standard periodic export default
is 60 seconds. This baseline is not a guarantee about a customer's export
interval and does not change their exporter. No new cadence configuration,
adaptive retries or inferred-cadence query is introduced. If a series has fewer
than two samples in its window, show a gap/insufficient-samples state rather
than a false zero. Selecting a longer range increases the step/window.

Example, one-hour selection: step 77 seconds, rate window 240 seconds, 47
chart evaluations. Each rate is a four-minute estimate at its evaluation time;
it is not activity confined to the corresponding 77-second chart interval.
Expose the window in the existing chart caption/tooltip, e.g. "requests/s ·
4-minute rate window". No new interactive control is proposed.

Sources:
[OpenTelemetry periodic export defaults](https://opentelemetry.io/docs/specs/otel/configuration/sdk-environment-variables/#periodic-exporting-metricreader),
OpenObserve `web/src/utils/metrics/metricDefaults.ts::rateWindowSeconds`.

### Source time bounds and sample membership

- Source read: `[visible_from - rate_window, visible_to]`, on the points
  table's `time_unix_nano` partition column, in each statement.
- At each evaluation: samples in `[at - rate_window, at]`, inclusive.
  This matches the pinned OpenObserve implementation's advance_sample_window;
  do not conflate it with another Prometheus version's endpoint convention.
- Reading before visible start is intentional: the first displayed rate needs
  preceding samples. This replaces the original proposal's no-lookback rule;
  the exact added bound is the rate window, not arbitrary hour padding.
- Explicit user WHERE conditions still apply, including a time predicate that
  narrows those samples. Do not silently remove their conditions to obtain a rate.
- A first sample's accumulated value alone does not produce a rate, even if
  its start time is inside the visible range. Two distinct sample times are
  required. This supersedes the former bucket-increase proposal's treatment
  of the first value, not stored data or engine behavior.

## Calculation and why each SQL stage exists

1. **evaluations / points:** bounded chart times and filtered OTLP points.
2. **samples:** associate each point with the rolling windows it participates
   in and read its predecessor within each series/window/group. This is why a
   range join and lag are needed; a plain per-bucket GROUP BY cannot recover
   rolling-window rates or resets.
3. **observed:** sum observed increases, handling resets; retain first/last
   sample time and first value. Integer-only windows subtract and sum as
   DECIMAL(38,0), converting to double only for rate/extrapolation. Mixed or
   floating windows use the floating values.
4. **intervals / bounds:** derive sample spacing and distances to window edges.
   Limit backward extrapolation so the estimated counter cannot be negative.
5. **rates:** apply the OpenObserve edge rule per series, then aggregate rates
   across the requested group. If an edge distance is below 1.1 × mean sample
   spacing, extend to that edge; otherwise extend half a mean spacing. Divide
   the corrected increase by the window's seconds.
6. **final chart projection:** retain the existing server-derived Latest, Max
   and Mean over the displayed rates. No chart aggregate is computed in the
   browser. These windows serve the existing legend; they are not included in
   the group-selection result.

Numeric CASE expressions implement resets and edge estimation, not alternate
result shapes. The nesting/windows are specifically required by this agreed
style of rate and the retained legend. They are not a claim that rates can be
reduced to a single flat aggregate without changing their meaning.

### Relationship to OpenObserve: two deliberate OTLP-aware differences

For ordinary samples, the extrapolation matches its pinned Rust function.
Preserve two existing Wyrd behaviors that its floating-point sample interface
cannot express:

- A changed recorded start time signals a reset even if the new counter value
  exceeds the preceding value. Example `100 → 150 → 180`, with a new start
  before 150: count 150 + 30, not 50 + 30.
- Integer-only windows retain exact subtraction/summation before conversion.
  `9007199254740992 → 9007199254740993` contributes 1, rather than rounding
  both stored values to the same double first.

These are explicit differences, not a claim of bit-for-bit PromQL compatibility
or a new recording convention. Resets not observable from values/start times
cannot be reconstructed. No UI span or metric deduplication is added.

## Existing modes, output and bounded group selection

The concrete SQL is requests/second grouped by Service, using the default sum
across series. Keep the current input controls through the same SQL renderer:

- **No group-by:** omit group-key columns; aggregate the individual series'
  rates into the one selected metric meaning. Group selection is unnecessary;
  one chart statement suffices and retains its server-derived summaries.
- **Group-by, up to the existing three keys:** existing groupKey expressions
  produce g1…gN in points. Carry them through lag partitions, grouped summaries,
  the selected-groups tuple and output identity. This includes nullable groups;
  compare selection tuples with IS NOT DISTINCT FROM. Do not convert typed
  keys into concatenated string identities. The fixed Service example is the
  one-key case of this rendering.
- **apart:** the group key is encoded series_id; keep each rate separate and
  use the existing bounded seriesLabelsQuery for the retained IDs. Decode IDs
  with the existing binder where needed, preserving the series_id Bloom path.
- **aggregation:** existing whitelist sum/mean/min/max chooses the across-series
  aggregate in rates, after each series' reset handling, not before it.
- **meaning:** metric name/unit/type/temporality/monotonicity are fixed for this
  query and returned in the chart identity. Different recorded meanings are
  separate queries/charts, not silently averaged together. Names/meaning
  discovery remains at its current owner.

Rank groups by sum of the displayed rates over the range, as existing counter
ranking does. Preserve their complete time grids; never use LIMIT 961 to
approximate a group limit. Statement 1 returns at most 21 groups; statement 2
at most 20 × 48 rows. Keep max_bytes at the existing PLOT_BYTES bound and set
transport max_rows to 21 and 960 respectively. Do not ask for exact total group
cardinality just to build a title. The 21st group means "20 largest groups;
more groups available", not "20 of 21". Wire this information from selection
into the existing title, replacing loadMetric's reliance on a groups column.
The loader's existing identity, chart and summary props remain in place.

**Read budget, excluding the page's existing names/meaning discovery:**

| Mode | Statements / dependent waves |
|---|---|
| Ungrouped counter | 1 chart / 1 wave |
| Grouped counter with rates | 1 selection + 1 chart / 2 waves |
| Apart counter with rates | 1 selection + 1 chart + 1 bounded labels read / at most 2 waves; chart and labels start after selection |
| Selection has no rateable groups | 1 selection / 1 wave |

All visible charts can proceed independently. A refused group selection stops
that counter panel without speculative chart reads; other panels keep loading.
An old selection cannot overwrite newer results. Neither UI paging nor closed
facets changes a chart's full selected population. Do not also query the
histogram path when the selected meaning is known to be this cumulative sum.

## Cost and verified evidence

The range join associates points with at most 48 evaluation windows. Physical
execution still sorts for lag and groups per series/window. Group selection
computes rates across all candidate groups; its LIMIT does not bound that work.
The chart repeats the calculation for retained groups. This trades a second
scan for explicit bounded group selection; there is no cache or rollup hiding
that cost. We do not claim constant memory or interactive terabyte-scale latency.

Executed read-only against the running Wyrd server's DataFusion through the
normal CLI query path. Fixtures are VALUES rows plus an empty schema-checked
Bifrost branch; no metric data was appended. The reference executable compiles
the exact extrapolated_rate function extracted from local OpenObserve revision
`69bd367d9bb18a0b45e1878019bba178fd6380ae`, with its Sample/enum/Duration types.
It is not a handwritten Python recreation and does not run the full OpenObserve
PromQL API or its loader.

[Reproducer](observe-counter-rate-check.py),
[full results](observe-counter-rate-results.json):

- 63 case/evaluation comparisons: 61 match OpenObserve within 1e-12 absolute
  or relative tolerance; the two OTLP-aware differences above meet their
  explicit expected values.
- Cases cover resets, repeated resets, jitter, fractional seconds, empty/single
  samples, sparse windows, zero-point clipping, exact/near 1.1 thresholds,
  inclusive boundaries, rolling windows, reset-before-sum and 60-second exports
  under a 240-second window.
- Varying rolling rates 3, 7, 11 preserve Latest=11, Max=11, Mean=7.
- 50 available groups with 2 and 50 points per series: selection returns 21
  identities, chart keeps 20 complete timelines, exactly two query statements
  in either fixture size.
- Both full source queries also executed on existing support_desk.asks data:
  one Service group and 47 chart rows for the one-hour/77-second-step example.
- EXPLAIN of the final chart confirms source time/metric predicates, Parquet
  pruning predicates, a range NestedLoopJoin, sorting and window aggregation.
  This is plan inspection, not measured Bloom/file skipping or a scale test.

Reproduce from repository root:

```bash
mise exec -- python3 changes/active/wyrd-ui-refresh/design/observe-counter-rate-check.py \
  --openobserve /home/thorrester/Documents/GitHub/openobserve \
  > changes/active/wyrd-ui-refresh/design/observe-counter-rate-results.json
```

## Implementation handoff for M1

On approval, replace only the cumulative monotonic-sum branch at metricQueries
and connect its group selection at loadMetric. Reuse metricBinds, groupKey,
existing identity/label handling, the predicate validator and panel states.
Keep the SQL calculation in one owner. Preserve other metric types while their
queries await approval; no generic metric-function framework or new public
parameter is introduced.

Move the earned cases into the owning native integration coverage using the
real points source, including combined filters, ungrouped/grouped/apart modes,
aggregation controls and bounded labels. Capture statement counts at 1 and 50
series, preserving the per-mode budget above. Exercise one filter change while
an older rate request is held. Check real seeded partition/file pruning using
existing scan evidence; do not treat the EXPLAIN string as proof of file skipping.
Run mise run ui:check plus the focused metric integration and Metrics journey.
No production tests were changed or claimed run by this design-only proof.
