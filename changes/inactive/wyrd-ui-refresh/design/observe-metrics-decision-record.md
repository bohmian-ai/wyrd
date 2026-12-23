# Historical Metrics decision record

Historical approval/research evidence, archived 2026-11-29. This is NOT the
implementation contract; superseded statements must not be implemented. Read
[the current Metrics page](closeout-001-sql/observe/metrics.md) for the layout,
complete SQL review files, current decisions and exact outstanding work.

# Metrics

Settled direction: follow the agreed OpenObserve approach. Concrete SQL approval is preserved below; migration does not reopen decisions or approve sketches.

SQL notation inherited from the research: `F` means the same resolved time
range, typed filters and validated WHERE expression before pagination. Angle
brackets are unresolved sketch placeholders, not executable or approved SQL.
An implementor must not fill these gaps with an invented query.


## Current UI -> query map

This is the page-level implementation/review index. Internal CTEs, decimal
branches, reset cases and legend windows are parts of these reads, not extra
UI panels or independent statement approvals. The detailed approvals below
remain evidence; current revisions override their explicitly superseded forms.
No production implementation or complete native proof is claimed.

Baseline: the implemented Observe Metrics page, the approved one-primary-chart/
histogram-view-selector revision, local OpenObserve's comparable metric views,
and OTLP data semantics. Do not expand this closeout into a new metrics product.

| ID | Existing UI / approved change | Bifrost source and SQL responsibility | Statements / trigger | Status |
|---|---|---|---|---|
| M1 | Left metric picker + search | metrics.series: distinct name/type/unit over overlapping hours, bound search, LIMIT 51 | 1 on picker load/search | SQL approved |
| M2 | Service and Card filter controls | metrics.points: one field's values under selection; replace packed facets with plain per-field read | 1 per opened field | Existing consumers; final query contract still to review |
| M3 | Group-by key picker | metrics.series: existing bounded attribute/resource/scope sample, LIMIT 100; add promoted keys | 1 only when picker opens | Existing consumer; final query contract still to review |
| M4 | Which groups/series appear in chart/legend | metrics.points: metric-type-specific whole-range ranking; LIMIT 21, retain all up to 20 else first 10 | 1 before selected chart | Ranking/selection approved; full executable composition pending |
| M5 | The ONE selected chart | metrics.points: calculation selected from table below | 1 per selected view; no per-line reads | View/calculation approvals recorded; full executable composition pending |
| M6 | Labels in each-series-separately mode | metrics.series: latest-hour metadata for selected IDs | 1 batch after selection, parallel with chart; grouped mode 0 | SQL approved |
| M7 | Counter cadence/step/window | metrics.points: max per-series count over 10 minutes, then 1 hour if unmeasurable | 1-2 background probes; at most one parameter-driven refresh | Counter probe/loading approved; histogram reuse/accounting must be composed explicitly |
| M8 | Recorded points drawer | metrics.points: bounded stored point rows with exact integer/nested fields | 1 only on open/read interaction | Existing consumer; final read/paging contract still to review |

Sources above use the bifrost namespace: bifrost.metrics.points and
bifrost.metrics.series. Predicate-validation and browser/server HTTP requests
must be counted separately; this table is Bifrost DATA-statement accounting.

### M5: chart choices, not additional panels

| Selected metric/view | UI purpose | Chart SQL responsibility | Status |
|---|---|---|---|
| Gauge | Recorded level over time | Latest point per series/bucket, then selected cross-series aggregate; Mean default | Approved |
| Non-monotonic cumulative sum | Additive level over time | Gauge foundation, Sum default; preserve unit | Approved |
| Delta sum | Activity per second | Sum recorded deltas per series/bucket, selected aggregate, divide by bucket seconds | Approved |
| Cumulative monotonic sum | Activity per second | Approved reset-aware rolling rate and edge rules before cross-series aggregation | Approved |
| Explicit histogram: Percentiles (default) | Mean and p50/p95/p99 over time | ONE statement returns weighted mean, bucket-based quantiles and lower-bound flags | Calculations/layout approved; final time-view parameter/budget accounting pending |
| Explicit histogram: Observation rate | Observations per second | ONE statement aggregates per-series observation rates | Calculation/layout approved; final time-view parameter/budget accounting pending |
| Explicit histogram: Distribution | Whole-range bucket frequencies | ONE statement aggregates compatible bucket increments, propagating unavailable contributions | View/query contract approved; final executable composition pending |

Latest/Max/Mean legend values are included in M5 as approved; they introduce no
extra read. Only one histogram view is displayed/queried at a time. Layout
changes and known metric meanings do not authorize new chart families.

Current code plots numeric gauge/sum points (PLOTTED in observe.ts) and explicit
histograms (histogramQuery). It does NOT supply exponential-histogram or Summary
chart calculations. Those stored types remain inspectable through Recorded
points; do not invent extra charts from a generic "preserve existing support"
phrase. No existing stored-type inspection is removed.

### Remaining Metrics work

No new chart inventory or mathematical design decision is needed. Finish:

1. ONE combined review of the three existing auxiliary UI contracts M2/M3/M8:
   concrete source, SQL, triggers, pagination/bounds and filter behavior.
2. Record final time-view parameter/output/request accounting, reusing approved
   owners/policies. Do not turn copied expressions into another design round.
3. Assemble the approved pieces into complete executable M4/M5 statements with
   all CTE definitions, bind roles and outputs. A SELECT from an unexplained
   logical CTE is not an implementation-ready query. This is agent work; only
   actual new behavior or necessary departures return to the maintainer.
4. Native SQL/EXPLAIN plus existing owner/journey statement-count verification;
   include published-file scan evidence rather than infer it from output LIMIT.
   Rerun the older counter comparator against the current vendor revision and
   approved zero-duration reset/edge behavior. Do not claim old proof covers
   changed SQL, add a new test framework or commission a benchmark.

The pending histogram time-view composition was not presented before the
interruption; the maintainer's following "Agree" is not approval of unseen SQL
or a guessed budget. This index closes neither those gaps nor native evidence.

## Agreed metric-selector SQL

The maintainer approved retaining the existing query over hourly metric-series
records ("Agree", 2026-11-29):

```sql
SELECT metric_name, metric_type, unit
FROM bifrost.metrics.series
WHERE hour_unix_nano >=
        date_bin(INTERVAL '1 hour', $1::timestamptz)
  AND hour_unix_nano < $2::timestamptz
GROUP BY metric_name, metric_type, unit
ORDER BY metric_name, metric_type, unit
LIMIT 51;
```

$1/$2 are the selected absolute range; round the start down because series
records represent whole hours. Show 50 choices; the extra row indicates more.
Apply supported series filters and validated WHERE; exclude the selected
metric_name filter so alternatives remain selectable. Search adds the existing
bound case-insensitive predicate:

```sql
AND strpos(lower(metric_name), lower($3)) > 0
```

$3 is the trimmed search string in this otherwise unfiltered example; actual
placeholder positions follow the existing binder. Preserve metric name, type
and unit together; name alone is insufficient to determine metric meaning.
Reuse metricNamesQuery/Binds.hours; do not scan metric points merely to list
names. One Bifrost statement per selector load/search, independent of the
number of choices. No production code changed; native SQL/EXPLAIN verification
and production integration remain pending.

## Agreed double-valued gauge calculation

The maintainer approved this two-stage calculation ("Agree", 2026-11-29):
take each series' latest value per bucket, then average across series. This
prevents frequently exporting series from receiving extra weight. Concrete
Service-grouped double-valued gauge form:

```sql
WITH per_series AS (
    SELECT date_bin($3::interval, time_unix_nano) AS at,
           service_name, series_id,
           last_value(double_value ORDER BY time_unix_nano) AS value
    FROM bifrost.metrics.points
    WHERE time_unix_nano >= $1::timestamptz
      AND time_unix_nano < $2::timestamptz
      AND metric_name = $4
      AND metric_type = 'gauge'
      AND unit = $5
    GROUP BY 1, service_name, series_id
)
SELECT at, service_name, avg(value) AS value
FROM per_series
GROUP BY at, service_name
ORDER BY at, service_name;
```

$1/$2 are the selected absolute range; $3 is the existing chart interval;
$4/$5 are the selected metric name and unit. Apply active bound filters and
validated WHERE inside per_series. Preserve selected metric name/type/unit
identity. This approves the double-valued gauge calculation only, not a complete
replacement for metricQueries: integer precision, bounded group selection,
selectable aggregation and legend summaries remain required. Do not run this
form unchanged for gauges recorded with int_value. Reuse the existing metric
owner rather than add a parallel query framework. No production code changed;
native SQL/EXPLAIN verification remains pending.

## Agreed gauge integer precision

The maintainer approved preserving the existing decimal path alongside the
floating plotting value ("Agree", 2026-11-29). Extend the approved per_series
projection by replacing its single value expression with:

```sql
last_value(
    coalesce(CAST(int_value AS DOUBLE), double_value)
    ORDER BY time_unix_nano
) AS value,
last_value(
    CAST(int_value AS DECIMAL(38, 0))
    ORDER BY time_unix_nano
) AS exact_value
```

Keep the same source, range, metric identity, active filters, validated WHERE
and per-series grouping. The resulting outer default-mean calculation is:

```sql
SELECT at, service_name,
       avg(value) AS value,
       CASE WHEN count(exact_value) = count(*)
            THEN CAST(avg(exact_value) AS VARCHAR)
       END AS exact_value
FROM per_series
GROUP BY at, service_name
ORDER BY at, service_name;
```

Plot value; numeric displays use the decimal string when every contributing
series has an integer value, otherwise the floating result. Support integer,
double and mixed gauges without averaging raw samples or converting the exact
display path through JavaScript numbers. Reuse the existing decimal handling
owner; do not add another precision/serialization subsystem. This extends the
approved gauge calculation and does not by itself finalize bounded group
selection, aggregation controls or legend output. No production code changed;
native SQL/EXPLAIN verification remains pending.

## Agreed gauge aggregation controls

The maintainer approved retaining the existing controls and SQL mappings
("Agree", 2026-11-29), applied after each series' latest bucket value:

| UI choice | Floating calculation | Decimal calculation |
|---|---|---|
| Mean (default) | avg(value) | avg(exact_value) |
| Sum | sum(value) | sum(exact_value) |
| Min | min(value) | min(exact_value) |
| Max | max(value) | max(exact_value) |

Keep the approved decimal-string output only when every contributing series
is integer-valued. Reuse the existing AGGREGATE allowlist, never interpolate
an arbitrary function name. Preserve grouping by up to three supported keys.
In each-series-separately (apart) mode return per-series bucket values directly,
without cross-series aggregation. Grouping/aggregation changes refresh group
selection and chart data together under the same selected range and filters.
This preserves controls; bounded selection and legend output are specified
separately. No production code changed; native verification remains pending.

## Earlier gauge group selection — superseded where noted

The approved OpenObserve focused-chart revision below supersedes this section's
unconditional top-20 retention and chart-bucket-average ranking. Historical SQL
is retained only as evidence; do not implement those superseded details.

The maintainer approved selecting the top 20 groups by mean plotted value over
the selected range ("Agree", 2026-11-29). Append this to the approved per_series
CTE for the concrete Service-grouped form:

```sql
, bucket_values AS (
    SELECT at, service_name, avg(value) AS value
    FROM per_series
    GROUP BY at, service_name
)
SELECT service_name, avg(value) AS measure
FROM bucket_values
GROUP BY service_name
ORDER BY measure DESC NULLS LAST, service_name
LIMIT 21;
```

The inner avg(value) follows the approved selected Mean/Sum/Min/Max mapping;
the outer average ranks each group's plotted bucket values across time. Keep
20 identities; the 21st indicates more groups, without claiming an exact
omitted-group count. Restrict chart source rows to retained identities before
aggregation and return their complete timelines; preserve null-valued groups.
An empty selection skips the chart statement. Cost: one group-selection read,
then one chart read. Generalize only through existing supported group keys;
reuse one authoritative per-series/bucket calculation for selection and chart.
The displayed Service form is SQL composition with the previously approved
per_series CTE, not a physical table. Native SQL/EXPLAIN and integration proof
remain pending. No production code changed.

## Agreed gauge legend summaries

The maintainer approved retaining Latest/Max/Mean in the chart statement
("Agree", 2026-11-29). Over selected groups' plotted bucket values:

```sql
last_value(value) OVER (
    PARTITION BY service_name
    ORDER BY at
    ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING
) AS latest,
max(value) OVER (
    PARTITION BY service_name
) AS max,
avg(value) OVER (
    PARTITION BY service_name
) AS mean
```

Latest is the final returned bucket's value; Max is the highest plotted bucket
value; Mean averages returned bucket values, without treating missing buckets
as zero. Preserve the approved decimal-string path for integer-valued summaries;
keep decimal columns numeric until final projection. Partition by the full
selected group identity (service_name in this concrete form; existing meaning/
other group keys as applicable), or series identity in apart mode. These windows
operate on the bounded chart result. They introduce no extra source scan,
Bifrost statement or HTTP request. Reuse the existing metric owner/legend shape;
do not recompute summaries through a competing browser path. No production
code changed; native SQL/EXPLAIN and integration proof remain pending.

## Agreed selected-series label SQL

The maintainer approved replacing the nested newest-row read with one grouped
label query ("Agree", 2026-11-29):

```sql
SELECT encode(series_id, 'hex') AS series,
       last_value(to_json(resource_attributes)
                  ORDER BY hour_unix_nano) AS resource,
       last_value(scope_name ORDER BY hour_unix_nano) AS scope_name,
       last_value(scope_version ORDER BY hour_unix_nano) AS scope_version,
       last_value(to_json(scope_attributes)
                  ORDER BY hour_unix_nano) AS scope,
       last_value(to_json(attributes)
                  ORDER BY hour_unix_nano) AS attributes
FROM bifrost.metrics.series
WHERE hour_unix_nano >=
        date_bin(INTERVAL '1 hour', $1::timestamptz)
  AND hour_unix_nano < $2::timestamptz
  AND metric_name = $3
  AND series_id IN (decode($4, 'hex'), decode($5, 'hex'))
GROUP BY series_id;
```

Expand bound ID placeholders to the selected set only, at most 20 series.
Selection already applied chart filters; this read resolves those identities'
labels, not a second point-filter/count calculation. Use selected range hours
and metric name. One batch runs alongside the chart after selection in apart
mode. Grouped mode labels use returned group keys and issue no label read.
An empty selection issues neither chart nor labels read. Native verification
must confirm latest-hour fields match the existing labels. Reuse the existing
seriesLabelsQuery/label-consumer owner, not a new endpoint or per-series calls.
No production code changed; native SQL/EXPLAIN/integration proof remains pending.

## Agreed gauge loading budget

The maintainer approved executing only needed gauge reads, removing the eager
histogram read for gauge selections ("Agree", 2026-11-29):

| Selected gauge mode | Bifrost statements |
|---|---:|
| Grouped | 1 group selection + 1 chart = 2 |
| Apart | 1 series selection + 1 chart + 1 label batch = 3 |
| No matching groups | 1 selection, then stop |

Metric selector adds its separately approved statement; opened facets add their
own reads. Selection runs first, then chart and labels run together. Legend
Latest/Max/Mean remain in the chart statement. Changes to metric, range, filters,
grouping or aggregation refresh affected reads and cancel stale work. Raw points
load only when the inspector opens. Preserve existing chart result-size limits.
This is the gauge Bifrost budget; HTTP/predicate-validation accounting remains
separate. Reuse existing loaders/executor; no new query dispatch framework.
No production code changed; native/integrated verification remains pending.

## Agreed default delta-sum rate calculation

The maintainer approved retaining the default delta calculation ("Agree",
2026-11-29): sum recorded increments per series/bucket, aggregate across series,
and divide by positive bucket seconds.

```sql
WITH per_series AS (
    SELECT date_bin($3::interval, time_unix_nano) AS at,
           service_name, series_id, is_monotonic,
           sum(CAST(int_value AS DECIMAL(38, 0))) AS integer_increase,
           sum(coalesce(CAST(int_value AS DOUBLE), double_value))
             AS increase,
           count(int_value) = count(*) AS integer_only
    FROM bifrost.metrics.points
    WHERE time_unix_nano >= $1::timestamptz
      AND time_unix_nano < $2::timestamptz
      AND metric_name = $4
      AND metric_type = 'sum'
      AND aggregation_temporality = 1
      AND unit = $5
    GROUP BY 1, service_name, series_id, is_monotonic
)
SELECT at, service_name, is_monotonic,
       CASE WHEN bool_and(integer_only)
            THEN CAST(sum(integer_increase) AS DOUBLE)
            ELSE sum(increase)
       END / $6 AS value
FROM per_series
GROUP BY at, service_name, is_monotonic
ORDER BY at, service_name, is_monotonic;
```

$1/$2 are the selected range, $3 is the existing interval, $4/$5 are selected
metric name/unit, and $6 is its positive bucket width in seconds. Apply active
bound filters and validated WHERE inside per_series. Keep different monotonicity
meanings separate. Integer increments remain decimal through summation; the
per-second rate is floating point. No lag, reset correction or lookback is
needed for recorded deltas. This approves the default calculation; bounded
group selection, aggregation controls and legend composition are specified
separately. Reuse the existing metric owner. No production code changed; native
SQL/EXPLAIN and integrated verification remain pending.

## Agreed delta-rate aggregation controls

The maintainer approved retaining the existing choices across per-series bucket
increments ("Agree", 2026-11-29):

| Choice | Floating branch | Integer branch |
|---|---|---|
| Sum (default) | sum(increase) | sum(integer_increase) |
| Mean | avg(increase) | avg(integer_increase) |
| Min | min(increase) | min(integer_increase) |
| Max | max(increase) | max(integer_increase) |

Substitute the selected aggregate into the approved outer calculation, retaining
the all-integer branch condition; divide by the same positive bucket seconds.
In apart mode return each series' increment divided by bucket seconds without
cross-series aggregation. Change only aggregate/grouping, not the source scan
or statement count. Rate outputs remain floating point. Reuse the existing
function allowlist; no arbitrary SQL function interpolation. No production code
changed; native SQL/EXPLAIN and integrated verification remain pending.

## Earlier delta-rate group selection — selection policy under revision

The approved focused-chart alignment below replaces the unconditional top-20
cap. Its approved raw-increase counterpart is recorded below;
do not call summed chart-bucket rates literal OpenObserve behavior.

The maintainer approved retaining ranking by the sum of plotted bucket rates
("Agree", 2026-11-29). Using the approved delta-rate calculation as the
bucket_values CTE:

```sql
SELECT service_name, is_monotonic,
       sum(value) AS measure
FROM bucket_values
GROUP BY service_name, is_monotonic
ORDER BY measure DESC NULLS LAST,
         service_name, is_monotonic
LIMIT 21;
```

bucket_values is the composed query stage, not a physical table. Keep 20
identities and use the 21st only to indicate more. Restrict chart source rows
to retained identities before aggregation, retaining complete timelines and
null-valued groups. In apart mode rank by series identity instead. Empty
selection skips chart/labels. Cost: one selection statement then one chart
statement; apart adds one batched label read. The ranking measure orders groups;
it is not displayed as a request total. Reuse existing metric calculation and
label owners. No production code changed; native/integrated proof is pending.

## Agreed non-monotonic cumulative sums

The maintainer explicitly approved this calculation ("Approve", 2026-11-29).

Purpose/UI role: supply the Metrics chart's bucketed recorded levels for a
selected non-monotonic cumulative sum, in its original unit.

Reuse the approved gauge latest-per-series/bucket foundation and integer
precision with these source predicates:

```sql
AND metric_name = $4
AND metric_type = 'sum'
AND aggregation_temporality = 2
AND is_monotonic = false
AND unit = $5
```

The default outer calculation becomes:

```sql
SELECT at, service_name,
       sum(value) AS value,
       CASE WHEN count(exact_value) = count(*)
            THEN CAST(sum(exact_value) AS VARCHAR)
       END AS exact_value
FROM per_series
GROUP BY at, service_name
ORDER BY at, service_name;
```

per_series is the approved gauge CTE extended with its approved integer path,
not a physical table. Preserve Mean/Min/Max overrides and apart mode. Keep the
original recorded unit: no automatic rate conversion, reset correction or
lookback. Latest values may legitimately rise or fall. Group selection and
remaining final query composition are specified separately.

Convention evidence: OpenTelemetry's data model maps non-monotonic sums to
gauge-like timeseries and defines addition as their natural spatial aggregation.
It does not mandate latest-per-display-bucket SQL; that is reuse of Wyrd's
existing chart foundation, not an OTel requirement. Source:
[OpenTelemetry point kinds](https://opentelemetry.io/docs/specs/otel/metrics/data-model/#point-kinds)
and [sums](https://opentelemetry.io/docs/specs/otel/metrics/data-model/#sums),
checked 2026-11-29. No production change or native proof claimed.

## Approved revision: OpenObserve focused-chart group selection

The maintainer approved aligning selection with the local OpenObserve focused
chart ("Agree", 2026-11-29), superseding the earlier unconditional top-20 and
chart-bucket-average selection recommendations where they conflict:

- Retain all groups when there are at most 20. For more than 20, retain the
  top 10. A bounded 21-row selection result distinguishes these cases; it does
  not supply an exact omitted count.
- Keep the selected identities fixed across the displayed range and return
  their complete chart timelines.
- For gauge-like levels, rank from raw samples over the selected range:
  per-series time-range average followed by cross-series aggregation. Do not
  rank by averages of the already bucketed display values.
- Preserve required OTLP distinctions: non-monotonic sums are additive across
  series, unlike an ordinary gauge's default mean. Present concrete SQL for
  these mappings; the alignment approval is not approval of unshown SQL.

Previous calculation/precision/legend approvals remain intact. Update their
selection identity ceilings to 20 when uncapped, 10 for a high-cardinality
selection. Previously explicit null-group handling remains recorded; do not
silently change it as part of numerical ranking/cap alignment. Native proof
must cover 0/1/20/21 groups, stable identities and complete timelines. These are
focused functional cases, not a benchmark or new harness. No production code
changed. The non-monotonic-sum statement is approved below; other concrete revised
selection statements must be recorded individually.

## Local-vendor group-selection comparison — correction

The maintainer rejected generic top-K justification as insufficient evidence
for a particular ranking/cap. Checked local OpenObserve HEAD
5af9b9c38a1508d18cadc2cf9563c48d6ed938d7 on 2026-11-29:

- MetricBreakdown.vue:570-573 fetches 21 label values to detect more than 20;
  high-cardinality breakdowns then keep 10, not an unconditional top 20.
- MetricBreakdown.vue:979-1025 distinguishes per-step overview tiles from the
  focused chart; focusedQueries requests a stable whole-window rank.
- metricDefaults.ts:1640-1684 ranks gauges by per-series avg_over_time over the
  selected window, then avg by label, evaluated at range end. This is not an
  average of previously bucketed chart values.

Paths are under /home/thorrester/Documents/GitHub/openobserve/web/src/;
components are plugins/metrics/explorer/MetricBreakdown.vue and
utils/metrics/metricDefaults.ts. Earlier Wyrd gauge/delta rules remain historical approvals, with the conflicting
parts superseded by the focused-chart revision above. The concrete revised
non-monotonic-sum selection SQL is approved below. Each revised statement
must show the actual vendor baseline and justify any departure,
including OTel sums' additive semantics versus ordinary gauges' default mean.
No query approval, production code change or native proof is created by this
comparison.

## Agreed non-monotonic cumulative-sum group selection

The maintainer approved this concrete revision ("Agree", 2026-11-29).

Purpose/UI role: rank non-monotonic cumulative-sum groups to choose which lines
appear on the Metrics chart.

Convention and justification: follow local OpenObserve focused-chart raw-sample
range-average ranking; default cross-series Sum instead of its ordinary gauge
Mean because OTLP sums are additive. This is the required metric-semantic
difference, not a different cap or chart-bucket ranking algorithm. Evidence:
OpenObserve metricDefaults.ts::buildBreakdownRank (gauge case),
MetricBreakdown.vue::focusedQueries, and
[OTel point kinds](https://opentelemetry.io/docs/specs/otel/metrics/data-model/#point-kinds).

```sql
WITH series_mean AS (
    SELECT service_name, series_id,
           avg(coalesce(CAST(int_value AS DOUBLE), double_value))
             AS mean_value
    FROM bifrost.metrics.points
    WHERE time_unix_nano >= $1::timestamptz
      AND time_unix_nano < $2::timestamptz
      AND metric_name = $3
      AND metric_type = 'sum'
      AND aggregation_temporality = 2
      AND is_monotonic = false
      AND unit = $4
    GROUP BY service_name, series_id
)
SELECT service_name, sum(mean_value) AS measure
FROM series_mean
GROUP BY service_name
ORDER BY measure DESC NULLS LAST, service_name
LIMIT 21;
```

Apply active bound filters and validated WHERE inside series_mean. Honor an
explicit cross-series aggregation override through the existing allowlist.
If at most 20 rows return, retain all; if 21 return, retain the first 10. The
chart loads selected identities' complete timelines, including existing null
handling. This is ranking SQL, not a replacement for the approved precision-
preserving plotted-value calculation. Apart mode uses series identities.
No production code changed; native SQL/EXPLAIN/integration proof is pending.

## Agreed revised gauge group-selection SQL

The maintainer approved the concrete focused-chart gauge selection query
("Agree", 2026-11-29).

Purpose/UI role: select gauge groups shown as Metrics-chart lines by their
raw-sample averages over the selected range.

Convention: matches local OpenObserve metricDefaults.ts::buildBreakdownRank's
gauge case (per-series avg_over_time then avg by label), with the approved
focused-chart all-up-to-20/otherwise-top-10 policy. Explicit aggregate overrides
preserve Wyrd's existing control; substitute only the allowlisted outer function.

```sql
WITH series_mean AS (
    SELECT service_name, series_id,
           avg(coalesce(CAST(int_value AS DOUBLE), double_value))
             AS mean_value
    FROM bifrost.metrics.points
    WHERE time_unix_nano >= $1::timestamptz
      AND time_unix_nano < $2::timestamptz
      AND metric_name = $3
      AND metric_type = 'gauge'
      AND unit = $4
    GROUP BY service_name, series_id
)
SELECT service_name, avg(mean_value) AS measure
FROM series_mean
GROUP BY service_name
ORDER BY measure DESC NULLS LAST, service_name
LIMIT 21;
```

Apply active bound filters and validated WHERE inside series_mean. Retain all
groups if at most 20 rows return; otherwise retain the first 10. Preserve
existing null groups; separate-series mode ranks series identities. This
supersedes the earlier chart-bucket-mean selector, not the approved chart
calculation/precision. No production code changed; native SQL/EXPLAIN and
integration proof remain pending.

## Agreed revised delta-rate group-selection SQL

The maintainer approved the concrete raw-increase selector ("Agree",
2026-11-29).

Purpose/UI role: choose delta-rate groups shown on the Metrics chart by ranking
their recorded increases over the selected range.

Convention and justification: local OpenObserve ranks counters by range increase.
OTLP deltas already contain increments, so sum them directly without cumulative
reset reconstruction. Sources: metricDefaults.ts::buildBreakdownRank counter
case and [OTel sums](https://opentelemetry.io/docs/specs/otel/metrics/data-model/#sums).

```sql
WITH series_increase AS (
    SELECT service_name, series_id, is_monotonic,
           CASE WHEN count(int_value) = count(*)
                THEN CAST(sum(CAST(int_value AS DECIMAL(38, 0)))
                          AS DOUBLE)
                ELSE sum(coalesce(CAST(int_value AS DOUBLE),
                                  double_value))
           END AS increase
    FROM bifrost.metrics.points
    WHERE time_unix_nano >= $1::timestamptz
      AND time_unix_nano < $2::timestamptz
      AND metric_name = $3
      AND metric_type = 'sum'
      AND aggregation_temporality = 1
      AND unit = $4
    GROUP BY service_name, series_id, is_monotonic
)
SELECT service_name, is_monotonic, sum(increase) AS measure
FROM series_increase
GROUP BY service_name, is_monotonic
ORDER BY measure DESC NULLS LAST, service_name, is_monotonic
LIMIT 21;
```

Apply active bound filters and validated WHERE inside series_increase. Keep all
groups up to 20; if 21 rows return, retain the first 10. Explicit aggregation
overrides replace the outer sum through the existing allowlist. This supersedes
the earlier summed-chart-rate selector, not the approved bucketed delta-rate
chart calculation. Reuse selected identities for complete chart timelines.
No production code changed; native SQL/EXPLAIN/integration proof is pending.

## Agreed cadence-aware counter windows

The maintainer chose "Follow openobserves" (2026-11-29), rejecting fallback-only
counter windows. Follow the local cadence-aware method rather than hardcode
window = max(240, step + 60).

Purpose/UI role: size counter-rate windows for the Metrics chart so measured
export spacing contributes to the samples behind each displayed rate.

Verified local behavior: metricDefaults.ts::buildExportIntervalQuery counts
samples per series over 600 seconds, with a 3600-second probe if unmeasurable;
snapExportInterval derives window_seconds/count from the densest series and
snaps to [1,5,10,15,30,60,120,300,600] seconds. useMetricsExplorerGrid.ts::
measureExportInterval stops at the first measurable result (or a read failure),
propagates cancellation and otherwise returns unknown. computeAlignedStepSeconds
aligns the chart step to the measured cadence unless that exceeds the displayed
range. rateWindowSeconds uses max(4*cadence, step+cadence), with cadence equal
to max(configured baseline, measured export interval). Local OpenObserve's
configured scrape baseline falls back to 15 seconds; this observation does not
invent a Wyrd scrape setting or silently finalize its fallback mapping.

Record concrete probe SQL, fallback mapping and final read budget before
implementation. This approval changes the cadence/window policy; it does not
approve unshown probe SQL, a new persistent cache, arbitrary retry loop or
changes to the separate point ceiling. The old counter handoff's no-probe/
fixed-60-second claim is superseded. Existing 63-case counter comparison remains
calculation evidence only, not proof of a new probe or full composed query.
No production code changed; native/integrated proof remains pending.

## Agreed counter export-cadence probe SQL

The maintainer approved the concrete probe ("Aggree", 2026-11-29).

Purpose/UI role: measure sample density for the selected counter so its Metrics
chart can choose a cadence-aware rate window.

Convention: matches local OpenObserve metricDefaults.ts::buildExportIntervalQuery
and useMetricsExplorerGrid.ts::measureExportInterval: count per series over
10 minutes, take the largest count, try one hour only when unmeasurable. The
nested aggregate is required by that count-per-series then maximum calculation.

```sql
SELECT max(samples) AS samples
FROM (
    SELECT series_id, count(*) AS samples
    FROM bifrost.metrics.points
    WHERE time_unix_nano > $1::timestamptz - $2::interval
      AND time_unix_nano <= $1::timestamptz
      AND metric_name = $3
      AND unit = $4
      AND metric_type = 'sum'
      AND aggregation_temporality = 2
      AND is_monotonic
    GROUP BY series_id
) AS series_counts;
```

$1 is the selected range end, $2 initially ten minutes then one hour only if
needed; $3/$4 identify selected metric name/unit and predicates select cumulative
monotonic sums. This is a metric-level cadence probe, like the vendor path;
chart filters continue to apply to actual rate calculations. Estimate spacing
from window_seconds/count and snap to the vendor common intervals. Count below
two or an unmeasurable estimate is unknown, not zero cadence. At most two
statements, sequential only if wider probing is needed. Existing vendor read-
failure/cancellation behavior is documented in the cadence policy above; no
unbounded retries. Final fallback/step mapping and full page budget are separate
remaining implementation details. No production code changed; native SQL/
EXPLAIN and integration verification remain pending.

## Agreed counter cadence fallback and step alignment

The maintainer approved these concrete rules ("Agree", 2026-11-29).

Purpose/UI role: set counter-rate SQL step/lookback parameters so displayed
Metrics-chart points align with measured export spacing.

Convention: follow local OpenObserve metricDefaults.ts::computeAlignedStepSeconds
and rateWindowSeconds, including its default 15-second cadence floor. No new
cadence setting is introduced by this decision.

```text
cadence = max(15 seconds, measured export interval)
window = max(4 * cadence, step + cadence)
```

Round the range-based step upward to a multiple of measured export interval,
unless that exceeds the displayed range. If measurement is unavailable, retain
the range-based step and use the fallback. Fifteen seconds is a floor, not a
claim that OTLP exports at that frequency: measured 60 seconds yields at least
a four-minute window. Unmeasurable probes use fallback, cancellation propagates,
and insufficient samples remain gaps. This supersedes the earlier fixed-60-
second/four-minute-only proposal. Record the chart point ceiling and complete
rate SQL/budget separately. No production code changed; native/integrated
verification remains pending.

## Agreed counter chart resolution and output bound

The maintainer approved actual OpenObserve-style resolution ("agree",
2026-11-29), replacing the earlier unapproved 48-point counter proposal.

Purpose/UI role: bound cumulative-counter Metrics-chart resolution and returned
rate values per selected series/group.

Convention: local metricDefaults.ts::computeStepSeconds uses a 300-interval
target and 15-second minimum step. Use:

```text
base_step_seconds = max(15, ceil(range_seconds / 300))
```

Apply the approved export-cadence alignment afterwards. Evaluation SQL is:

```sql
SELECT unnest(generate_series(
    $1::timestamptz,
    $2::timestamptz,
    $3::interval
)) AS at;
```

Inclusive endpoints permit at most 301 evaluations per selected group; do not
claim a strict 300-point bound. At most 20 selected groups means a 6020-row
counter-chart output ceiling. Preserve the existing byte ceiling; overflow
errors rather than silently truncates. This changes counter-chart resolution,
not the already-recorded point/bucket owners of other pages. No production code
changed; native SQL/EXPLAIN/integration proof remains pending.

## Agreed counter reset semantics

The maintainer approved the standards correction ("agree", 2026-11-29).

Purpose/UI role: compute counter increments feeding the Metrics rate chart and
group ranking without inventing activity at a restart marker.

Convention and justification: OTel zero-duration restart markers establish a
baseline and contribute zero; a true known-start reset is different. Using this
recorded OTLP information is required to interpret restarts correctly. The old
changed-start-only proposal missed this distinction. Source:
[OTel unknown start-time handling](https://opentelemetry.io/docs/specs/otel/metrics/data-model/#cumulative-streams-handling-unknown-start-time).

Within each series/window, previous values come from lag():

```sql
CASE
  WHEN previous_time IS NULL THEN 0
  WHEN start_time_unix_nano = time_unix_nano THEN 0
  WHEN start_time_unix_nano <> previous_start
       OR value < previous_value
    THEN value
  ELSE value - previous_value
END AS increase
```

The first observed sample contributes zero as the window baseline. A zero-
duration marker also contributes zero; otherwise a known changed start or
counter decrease contributes the new value, and ordinary samples contribute
the difference. Example: 100 -> restart marker 150 -> 180 contributes 0 + 30,
not 150 + 30. Preserve decimal integer subtraction/summation before rate
conversion; use the floating path for floating/mixed samples as in the existing
owner. No new storage guard, dedup or recording convention. This supersedes the
old artifact's unqualified changed-start CASE. The existing 63-case comparison
must be extended for this case using its owner; it is not already proof of the
correction. No production code changed; native/integrated proof is pending.

## Agreed counter rate and edge extrapolation

The maintainer approved the current local OpenObserve calculation/order
("approve", 2026-11-29).

Purpose/UI role: turn each series' corrected counter increase into per-second
Metrics-chart values.

Convention: follow src/config/src/meta/promql/value.rs::extrapolate_from_delta
in local OpenObserve HEAD 5af9b9c38a1508d18cadc2cf9563c48d6ed938d7, specifically
its edge adjustment before zero-point clipping.

```sql
increase
  * (sampled_seconds + start_extension + end_extension)
  / sampled_seconds
  / window_seconds AS rate
```

Mean spacing is sampled_seconds/(sample_count-1). At either edge use the actual
gap when below 1.1*spacing, otherwise half spacing. AFTER that, shorten the
start extension if extrapolating would imply a negative counter (using the
sampled first value and corrected increase, as the vendor does). Require two
distinct sample times; otherwise show a gap. Compute per-series rates before
applying the selected cross-series aggregation. Reuse the approved reset and
integer arithmetic stages; preserve existing legend controls.

The older native comparison pinned OpenObserve 69bd367d9bb18a0b45e1878019bba178fd6380ae;
it is not proof of the current edge ordering. Extend/rerun existing comparison
machinery against the current source and approved zero-duration reset behavior,
without a new harness or benchmark. No production code changed; current native/
SQL/EXPLAIN/integration proof remains pending.

## Agreed cumulative-counter group selection

The maintainer approved the selector ("agree", 2026-11-29).

Purpose: select counter groups with the largest increase over the selected range.
Current UI role: Observe -> Metrics -> selected cumulative counter -> grouped
chart and legend; choose displayed lines, replacing existing ranking by summed
plotted bucket rates, without adding a panel.
Convention: local OpenObserve metricDefaults.ts::buildBreakdownRank uses whole-
window increase and fixed selected identities. Follow that policy, retaining
the approved OTLP reset/start information and integer arithmetic.

The final aggregation over the approved per-series calculation is:

```sql
SELECT service_name,
       sum(extrapolated_increase) AS measure
FROM per_series_increase
GROUP BY service_name
ORDER BY measure DESC NULLS LAST, service_name
LIMIT 21;
```

per_series_increase is a CTE, not a physical table or additional API. Apply the
approved reset/edge calculation once per series over a window ending at the
selected range end, spanning max(selected range duration, rate window), as
OpenObserve rankWindowOf does. Apply active bound filters/validated WHERE before
per-series calculation. Keep all groups if at most 20 rows return, otherwise
the first 10. Reuse selected identities for complete chart timelines; preserve
explicit null-group handling. Retain existing aggregate overrides through the
allowlist and series identities in apart mode. Compose final executable SQL
at the existing metric owner; do not reuse the superseded rolling-bucket
ranking artifact. No production change or new native proof claimed.

## Agreed counter cadence loading and statement ceiling

The maintainer approved this loading behavior ("approve", 2026-11-29).

Purpose: measure cadence without delaying the first counter chart.
Current UI role: the existing Observe -> Metrics selected counter chart loads
first; background discovery updates its step/window when necessary.
Convention: local useMetricsExplorerGrid.ts::ensureExportInterval waits until
the chart has landed, then measures cadence and realigns in the background.
Follow that pattern. One explicit justified difference: vendor realignIfStale
checks step changes; Wyrd must also refresh when the rate window changes, since
rate values depend on the window even when the step is unchanged.

1. Load counter selection/chart using the approved fallback parameters.
2. Run the approved cadence probe, at most two statements.
3. Refresh affected counter queries once if measured cadence changes their
   parameters, preserving displayed chart data while refreshing.
4. Cancel work when selection changes; stale results cannot replace new state.

Worst case including one refresh: 6 Bifrost statements in grouped mode,
8 in apart mode, excluding the separately counted metric selector/facets.
This ceiling includes initial selection/chart, up to two probes, one refreshed
selection/chart and apart label batches. It is an upper bound, not a requirement
to repeat unaffected work or labels. Reuse existing SvelteKit/metric request
owners; no new persistent cache or general query framework. Native/integrated
HTTP/statement and partial-state evidence remains pending. No production change.

## Agreed histogram mean calculation and placement

The maintainer approved the weighted mean and its existing main-chart placement
("agree", 2026-11-29).

Purpose: calculate observation-weighted histogram mean.
Current UI role: Observe -> Metrics -> selected histogram -> existing Mean line
in the main chart beside p50/p95/p99. The current histogramWindows UI calculation
moves into SQL; no new panel or separate mean read.
Convention: aggregate sums/counts then divide, as documented in
[Prometheus histogram means](https://prometheus.io/docs/practices/histograms/#count-and-sum-of-observations).
Do not average per-series means.

Over each selected group's histogram increments:

```sql
CASE
  WHEN count(observation_sum) = count(*)
  THEN sum(observation_sum)
       / nullif(sum(observation_count), 0)
END AS mean
```

Missing sums produce unavailable mean; zero observations do not become zero
latency/value. Delta increments are recorded directly; cumulative histogram
inputs require per-series increases first. Preserve source unit and group/
meaning identities. Include this expression in the SAME statement as the main
chart percentiles, not a separate read per mean/percentile. Source rows/CTE
composition, bucket quantiles and histogram increases are specified separately.
Reuse existing metric/histogram owners. No production code changed; native
SQL/EXPLAIN/integration proof remains pending.

## Agreed explicit-histogram percentile semantics

The maintainer approved these semantics ("agree", 2026-11-29).

Purpose: estimate p50/p95/p99 from histogram bucket populations.
Current UI role: existing selected-histogram main-chart percentile lines in
Observe -> Metrics. Move bucketPercentile's calculation into the SAME statement
as Mean; do not add a separate read per quantile or calculate in the browser.
Convention: local OpenObserve histogram.rs::bucket_quantile_sorted and
[Prometheus histogram_quantile](https://prometheus.io/docs/prometheus/latest/querying/functions/#histogram_quantile)
use linear interpolation for explicit/classic bucket layouts, with overflow
and first-bucket special cases.

For q in 0.50/0.95/0.99, select the first bucket whose cumulative count reaches
q*total_count, then calculate:

```sql
CASE
  WHEN total_count = 0 THEN NULL
  WHEN upper_bound IS NULL THEN lower_bound
  WHEN bucket_index = 1 AND upper_bound <= 0 THEN upper_bound
  ELSE lower_bound
       + (upper_bound - lower_bound)
       * (q * total_count - count_before)
       / nullif(bucket_count, 0)
END
```

Include overflow population in total_count. upper_bound NULL identifies the
unbounded final bucket; lower_bound is its last finite predecessor, if present.
Return that finite bound and preserve the existing UI >= marker when the
quantile falls in overflow. Without a finite bound return unavailable. For
first finite buckets with positive upper bound, use zero as lower bound; with
nonpositive upper bound use that upper bound as the estimate. Zero observations
return unavailable, not zero latency/value. Preserve recorded units. Retain
all bucket populations; do not apply percentile_cont to bucket bounds or average
per-series percentile estimates. Bucket-layout combination and cumulative
increments are separate remaining details. No production code changed; native
SQL/EXPLAIN/integration verification remains pending.

## Agreed explicit-histogram layout separation

The maintainer approved retaining layout identity ("agree", 2026-11-29).

Purpose: combine explicit-histogram buckets only when boundaries match.
Current UI role: existing Metrics histogram chart/distribution distinguish
layouts; preserve those identities to avoid misleading merged percentiles.
Convention: [Prometheus metric types](https://prometheus.io/docs/concepts/metric_types/)
explains that classic/explicit layouts with different bounds are not generally
aggregatable. Retain current explicit-layout separation; automatic rebucketing
is outside this closeout.

After per-series increments, group by the selected keys and meaning plus bounds;
the concrete Service/time/layout part is:

```sql
GROUP BY at, service_name, explicit_bounds
```

Compatible layouts merge; differing layouts remain separately identified as
today. Do not subtract arrays with differing boundaries. Native exponential
histograms have distinct compatibility rules; this explicit-layout approval
does not define them. No production code changed; native SQL/EXPLAIN and
integration proof remain pending.

## Agreed cumulative-histogram reset calculation

The maintainer approved this reset calculation ("approve", 2026-11-29).

Purpose: reconstruct observation increases from cumulative histograms.
Current UI role: existing selected-histogram Mean/percentile, recordings-per-
second and distribution charts. This is per-series processing in the current
histogramQuery owner before groups merge.
Convention: structured counter-histogram resets include known changed OTLP
start, decreased observation count or decreased population in any comparable
bucket. Observation sum alone may legitimately decrease for negative values
and must not trigger reset. Sources:
[Prometheus resets](https://prometheus.io/docs/prometheus/latest/querying/functions/#resets)
and [OTel resets](https://opentelemetry.io/docs/specs/otel/metrics/data-model/#resets-and-gaps).

For comparable layouts, with previous values from each series' lag:

```sql
CASE
  WHEN previous_time IS NULL THEN 0
  WHEN start_time_unix_nano = time_unix_nano THEN 0
  WHEN start_time_unix_nano <> previous_start
       OR observation_count < previous_count
       OR bucket_decreased
    THEN bucket_count
  ELSE bucket_count - previous_bucket_count
END AS bucket_increase
```

bucket_decreased means ANY bucket population decreased for the histogram
sample; reset all components together, not each independently. Preserve decimal
count arithmetic. First sample/zero-duration restart marker contributes zero;
missing sums remain unavailable as approved. Do not subtract different layouts;
the layout-change policy is a separate remaining decision. No production code
changed; native SQL/EXPLAIN/integration verification remains pending.

## Agreed cumulative explicit-layout transitions

The maintainer approved the transition behavior ("approve", 2026-11-29).

Purpose: handle cumulative histogram samples whose explicit bounds change.
Current UI role: existing Metrics histogram Mean, percentile, rate and distribution
views; prevent existing positional array subtraction from comparing different
value ranges.
Convention and justified scope: incompatible explicit buckets cannot be directly
subtracted. Systems that reconcile them require bucket-conversion logic; this
closeout already preserves separate layouts without rebucketing. Source:
[Prometheus metric types](https://prometheus.io/docs/concepts/metric_types/).

When recorded start/count establishes a reset, use the approved reset rule.
Otherwise count/sum differences remain usable for Mean and rate, but mark the
bucket increase unavailable across the transition:

```sql
CASE
  WHEN layout_changed AND NOT known_reset THEN NULL
  ELSE bucket_increase
END AS comparable_bucket_increase
```

layout_changed compares a current and an existing previous layout within the
same series; absence of a previous sample follows the separately approved
baseline rule. known_reset here uses recorded start/count evidence, not a
comparison of unrelated bucket positions. Resume bucket differences for
subsequent comparable samples. Propagate unavailable contributions into affected
percentile/distribution aggregates rather than treating them as zero. Preserve
valid independent Mean/rate values. This is explicit no-rebucketing transition
behavior, not a new storage guard or data-recording convention. No production
code changed; native SQL/EXPLAIN/integration proof remains pending.

## Agreed histogram recordings-per-second chart

The maintainer approved this calculation and separate chart statement
("agree", 2026-11-29).

Purpose: show how many observations the histogram records per second.
Current UI role: existing recordings-per-second chart below the main histogram
chart in Observe -> Metrics. Move histogramWindows' count/bucket-width browser
calculation into SQL. Convention: OpenObserve metricDefaults.ts's histogram
count-rate variant sums per-series rates after reset handling.

Final aggregation over the internal per_series_rates CTE:

```sql
SELECT at, service_name, explicit_bounds,
       sum(observation_rate) AS rate
FROM per_series_rates
GROUP BY at, service_name, explicit_bounds
ORDER BY at, service_name, explicit_bounds;
```

Source is bifrost.metrics.points. Delta histogram rates use recorded observation
increments divided by bucket seconds. Cumulative histograms use the approved
reset-aware, cadence-aware calculation applied to observation counts. Preserve
layout identity and apart mode. Apply active bound filters/validated WHERE
before rate calculation. This is one separate rate-panel statement, not a read
per series; query stages do not introduce additional requests. No production
code changed; native SQL/EXPLAIN/integration verification remains pending.

## Agreed histogram view selector

The maintainer approved the layout/loading revision ("agree", 2026-11-29).

Purpose: let engineers select the histogram question they are investigating
without loading all views.
Current UI change: Observe -> Metrics currently renders the histogram main
Mean/percentile chart plus rate and distribution panels simultaneously. Replace
those simultaneous panels with one primary chart and a view selector:

| View | Contents |
|---|---|
| Percentiles (default) | Existing Mean/p50/p95/p99 lines |
| Observation rate | Observations per second |
| Distribution | Counts by recorded value bucket |

Only the selected view runs its chart data query. Keep existing approved
calculations; switching views changes chart execution, not metric identity.
Use existing Chart renderer, common URL selection and authenticated load owners.
Do not introduce a new dashboard/chart framework or eagerly preload inactive
views. Selection/label/cadence costs remain explicitly counted separately.

Convention: local OpenObserve MetricDetailView.vue has one primary overview
chart and selectable function variants in metricDefaults.ts. Follow that
presentation. Explicit justified difference: retain Wyrd's existing whole-range
distribution bars rather than add a new heatmap renderer during SQL closeout.
A bar histogram is a standard frequency-distribution view:
[Grafana histogram](https://grafana.com/docs/grafana/latest/visualizations/panels-visualizations/visualizations/histogram/).
This supersedes simultaneous rendering of the three existing histogram panels,
not their retained functionality. No production code changed; native/integrated
verification remains pending.

## Agreed Distribution view contract

The maintainer approved the complete Distribution contract ("approve",
2026-11-29).

Purpose: show how recorded observations are distributed across value ranges.
Current UI role: existing histogram distribution bars, now selected through
Observe -> Metrics -> Distribution rather than rendered as an eager extra panel.
Convention: retain Grafana-style whole-range bucket-frequency bars; OpenObserve's
heatmap also shows changes through time, which this closeout does not add.
[Grafana histogram](https://grafana.com/docs/grafana/latest/visualizations/panels-visualizations/visualizations/histogram/).

Final aggregation over the approved histogram-increment CTE:

```sql
SELECT service_name, explicit_bounds, bucket_index,
       CASE WHEN count(bucket_increase) = count(*)
            THEN sum(bucket_increase)
       END AS count
FROM histogram_increments
GROUP BY service_name, explicit_bounds, bucket_index
ORDER BY service_name, explicit_bounds, bucket_index;
```

histogram_increments is an internal CTE reading bifrost.metrics.points with the
selected range, metric, unit, active filters/validated WHERE and retained group
IDs. Delta populations contribute directly; cumulative populations use approved
reset/layout transitions. Missing bucket contributions remain unavailable.
Preserve other selected group/meaning identities and apart mode. No time
bucketing, rate conversion or browser aggregation is needed for distribution.

Budget: one group-selection read then one distribution read; apart adds one
label batch. No inactive-view or cadence-probe reads. Preserve existing result-
size ceilings; do not truncate bars silently. Existing owner verification must
cover known totals, resets, incompatible layouts, filters and fixed statement
counts at two data sizes. Final literal CTE composition and native SQL/EXPLAIN/
integration proof remain required; this contract is not proof they ran.
No production code changed.

## Agreed shared histogram group selector

The maintainer approved the shared selector ("agree", 2026-11-29).

Purpose: choose histogram groups with the most observations.
Current UI role: displayed groups for Metrics -> Percentiles, Observation rate
or Distribution; replaces ranking embedded in histogramQuery. Share a valid
selection across views rather than independently selecting for each panel.
Convention: local OpenObserve metricDefaults.ts::buildBreakdownRank ranks
histogram breakdowns by observation-count increase. Follow that measure and
the approved all-up-to-20/otherwise-top-10 policy.

Final aggregation over the approved per-series calculation:

```sql
SELECT service_name, aggregation_temporality, explicit_bounds,
       sum(observation_increase) AS measure
FROM per_series_histograms
GROUP BY service_name, aggregation_temporality, explicit_bounds
ORDER BY measure DESC NULLS LAST,
         service_name, aggregation_temporality, explicit_bounds
LIMIT 21;
```

per_series_histograms is an internal CTE over bifrost.metrics.points, not a new
stored table or API: delta counts directly, cumulative counts through approved
reset-aware range-increase processing. Apply active bound filters and validated
WHERE before calculation. Preserve selected group/meaning/layout identities and
apart mode. One selection statement, followed only by the selected view's data
statement; reuse a still-valid selection when switching views. Keep all up to
20 groups, otherwise first 10; no exact omitted count. No production change or
native SQL/EXPLAIN/integration proof claimed; literal composition remains work.

## Implementation readiness

The UI/query map above is the current status. Preserve the approved decisions
and compose their final statements at the existing metric owners; stale
historical proposals do not reopen them. The old counter handoff/artifacts are
annotated as superseded where ranking, cadence, resolution, reset or edge rules
changed. Their previous 63-case result remains evidence of that old calculation,
not proof of the revised page.

Before implementation, close M2/M3/M8 and final time-view accounting, write
complete executable SQL for composed reads, and attach focused native evidence.
No server metric function/UDF, browser calculation pipeline, new chart family,
new caching framework or additional review loop is introduced by this cleanup.
