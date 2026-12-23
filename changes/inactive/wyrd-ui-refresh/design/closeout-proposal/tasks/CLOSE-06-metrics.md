---
id: CLOSE-06
spec: SPEC-wyrd-ui-refresh
status: proposed
depends_on: [CLOSE-05]
---

# Metric mathematics in SQL or the server

## Outcome and scope

Metrics: metric identities/search, gauge/counter charts, Latest/Max/Mean, histogram latency/rate/distribution, raw table, facets/group keys/series labels and matching Open in Query dataset.

This is a draft, not implementation authorization. Q4 is settled. No browser analytics; no new engine function or durable projection approved.

## Existing owners and connected flow

Use findings-disposition.md's verified core owners and literal SQL below. Inputs are the authenticated viewer, explicit range/cut, exact Card/provider identity and bounded cursor. Outputs are independently loaded typed panel rows. Source authorization runs before source IO and filtering precedes pagination. No viewer query substitutes SYSTEM. Retain existing timeout/cancellation and stable problem responses.

## Ownership and dependencies

One implementer works in the core wyrd-ui-refresh checkout on change/wyrd-ui-refresh, one task at a time. You are not alone in the codebase: preserve other edits and adapt to them. Do not create or use per-task worktrees. Do not merge/finish an old branch, reset/stash/checkout, change Git identity, commit or push. The preceding task dependency includes sequential scheduling; proposal.md, Implementation order states the shared-file/domain dependency. Do not launch review; return the candidate to the maintainer.

## Mock panels and reference

Metrics: metric identities/search, gauge/counter charts, Latest/Max/Mean, histogram latency/rate/distribution, raw table, facets/group keys/series labels and matching Open in Query dataset.

Reference: changes/active/wyrd-ui-refresh/design/mock and, for Verify/PR/execution, changes/active/verification-workflow-ui/design/mock. Preserve recorded deviations in implementation-plan.md, Maintainer rulings. A new deviation or schema/engine/contract/harness addition requires maintainer approval first. All source locations in this task are on change/wyrd-ui-refresh at the initial bce7e1c5a unless a salvage branch is named.

## Final panel SQL and code

### N1 — Gauge timeline and counter timeline

```sql
SELECT date_bin($4::interval,time_unix_nano) AS at,series_id,last_value(coalesce(CAST(int_value AS DOUBLE),double_value) ORDER BY time_unix_nano) AS value,last_value(coalesce(CAST(int_value AS VARCHAR),CAST(double_value AS VARCHAR)) ORDER BY time_unix_nano) AS text
FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND metric_name = $3 AND metric_type = 'gauge'
GROUP BY at,series_id ORDER BY at,series_id LIMIT 10001;

WITH points AS (
 SELECT series_id,time_unix_nano AS t,start_time_unix_nano AS started,aggregation_temporality,is_monotonic,CAST(int_value AS DECIMAL(38,0)) AS i,double_value AS d
 FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND metric_name = $3 AND metric_type = 'sum'
), prior AS (
 SELECT *,lag(t) OVER series AS pt,lag(started) OVER series AS ps,lag(i) OVER series AS pi,lag(d) OVER series AS pd FROM points WINDOW series AS (PARTITION BY series_id ORDER BY t)
), increments AS (
 SELECT *,CASE WHEN aggregation_temporality = 1 THEN coalesce(CAST(i AS DOUBLE),d)
 WHEN pt IS NULL THEN CASE WHEN started >= $1::timestamptz THEN coalesce(CAST(i AS DOUBLE),d) ELSE 0 END
 WHEN started <> ps THEN coalesce(CAST(i AS DOUBLE),d)
 WHEN i IS NOT NULL AND pi IS NOT NULL THEN CAST(CASE WHEN i >= pi THEN i-pi ELSE i END AS DOUBLE)
 ELSE CASE WHEN coalesce(CAST(i AS DOUBLE),d) >= coalesce(CAST(pi AS DOUBLE),pd) THEN coalesce(CAST(i AS DOUBLE),d)-coalesce(CAST(pi AS DOUBLE),pd) ELSE coalesce(CAST(i AS DOUBLE),d) END END AS increase
 FROM prior WHERE is_monotonic OR aggregation_temporality = 1
)
SELECT date_bin($4::interval,t) AS at,series_id,sum(increase)/$5::double AS value FROM increments GROUP BY at,series_id ORDER BY at,series_id LIMIT 10001;
```

Separate statements for the selected metric kind, not both on every load. $5 is actual bucket duration in seconds. Retain existing mixed integer/double and reset semantics from metricQueries; exact integer subtraction occurs before conversion. Non-monotonic cumulative sums use last value per series/window, not rates. Group only compatible metric meaning/type/unit/temporality; explicit cross-series choice aggregates afterward at the server/SQL owner. Do not replace a gauge last-value rule with an average of samples. Reject excess series/rows or page identities first; never sum/fold arbitrary values in renderer.

### N2 — Explicit histogram bucket normalization

```sql
WITH points AS (
 SELECT time_unix_nano AS t,start_time_unix_nano AS started,series_id,aggregation_temporality,explicit_bounds AS bounds,bucket_counts AS counts,histogram_count AS n,histogram_sum AS total
 FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND metric_name = $3 AND metric_type = 'histogram'
), prior AS (
 SELECT *,lag(t) OVER series AS pt,lag(started) OVER series AS ps,lag(n) OVER series AS pn,lag(total) OVER series AS ptotal,lag(counts) OVER series AS pcounts,lag(bounds) OVER series AS pbounds
 FROM points WINDOW series AS (PARTITION BY series_id ORDER BY t)
), deltas AS (
 SELECT *,CASE WHEN aggregation_temporality = 2 AND pt IS NULL AND started < $1::timestamptz THEN false ELSE true END AS usable,
 CASE WHEN aggregation_temporality = 2 AND pt IS NOT NULL AND started = ps AND n >= pn AND bounds = pbounds THEN true ELSE false END AS subtract
 FROM prior
), expanded AS (
 SELECT date_bin($4::interval,t) AS at,series_id,bounds,unnest(generate_series(1,CAST(cardinality(counts) AS BIGINT))) AS bucket,unnest(counts) AS current_count,pcounts,subtract
 FROM deltas WHERE usable
)
SELECT at,series_id,bounds,bucket,sum(CAST(current_count AS DECIMAL(38,0))-CASE WHEN subtract THEN CAST(array_element(pcounts,bucket) AS DECIMAL(38,0)) ELSE 0 END) AS count
FROM expanded GROUP BY at,series_id,bounds,bucket ORDER BY at,series_id,bounds,bucket LIMIT 100001;
```

This is one domain normalization, no panel tags. First pre-range-start cumulative point is baseline; changed start/count reset or changed bounds starts a new distribution. Preserve current strict validation for impossible negative counts. Keep incompatible bounds separate. Native histogram/exponential/summary raw browsing remains intact. Exact quantiles cannot be reconstructed from summary quantiles as if they were raw samples. If requested derived native histogram math lacks engine support, use the existing server metrics owner; never send normalization rows to browser for math.

### N3 — Histogram quantile timeline

```sql
WITH buckets AS (WITH points AS (
 SELECT time_unix_nano AS t,start_time_unix_nano AS started,series_id,aggregation_temporality,explicit_bounds AS bounds,bucket_counts AS counts,histogram_count AS n,histogram_sum AS total
 FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND metric_name = $3 AND metric_type = 'histogram'
), prior AS (
 SELECT *,lag(t) OVER series AS pt,lag(started) OVER series AS ps,lag(n) OVER series AS pn,lag(total) OVER series AS ptotal,lag(counts) OVER series AS pcounts,lag(bounds) OVER series AS pbounds
 FROM points WINDOW series AS (PARTITION BY series_id ORDER BY t)
), deltas AS (
 SELECT *,CASE WHEN aggregation_temporality = 2 AND pt IS NULL AND started < $1::timestamptz THEN false ELSE true END AS usable,
 CASE WHEN aggregation_temporality = 2 AND pt IS NOT NULL AND started = ps AND n >= pn AND bounds = pbounds THEN true ELSE false END AS subtract
 FROM prior
), expanded AS (
 SELECT date_bin($4::interval,t) AS at,series_id,bounds,unnest(generate_series(1,CAST(cardinality(counts) AS BIGINT))) AS bucket,unnest(counts) AS current_count,pcounts,subtract
 FROM deltas WHERE usable
)
SELECT at,series_id,bounds,bucket,sum(CAST(current_count AS DECIMAL(38,0))-CASE WHEN subtract THEN CAST(array_element(pcounts,bucket) AS DECIMAL(38,0)) ELSE 0 END) AS count
FROM expanded GROUP BY at,series_id,bounds,bucket), ranked AS (
 SELECT *,sum(count) OVER (PARTITION BY at,series_id,bounds ORDER BY bucket) AS cumulative,sum(count) OVER (PARTITION BY at,series_id,bounds) AS total FROM buckets
), chosen AS (
 SELECT *,row_number() OVER (PARTITION BY at,series_id,bounds ORDER BY bucket) AS position FROM ranked WHERE cumulative >= $5::double * total AND count > 0
)
SELECT at,series_id,bounds,CASE WHEN bucket > cardinality(bounds) THEN array_element(bounds,cardinality(bounds))
 ELSE coalesce(array_element(bounds,bucket-1),least(0.0,array_element(bounds,1))) + (array_element(bounds,bucket)-coalesce(array_element(bounds,bucket-1),least(0.0,array_element(bounds,1)))) * ($5::double*total-(cumulative-count))/count END AS value,
 bucket > cardinality(bounds) AS at_least
FROM chosen WHERE position = 1 ORDER BY at,series_id LIMIT 10001;
```

The nested bucket relation is the literal N2 normalization, not a physical relation or UDF. Bind 0.50/0.95 for the selected chart. Quantiles are estimates from bucket interpolation, not exact raw-sample percentiles; keep the existing label and open-ended at_least flag. Output names exactly match plotted dataset. Zero total returns no quantile, not zero. The server may compute several requested quantiles in one homogeneous quantile-series result; that is one chart, not unrelated panel shapes.

### N4 — Histogram distribution and metric summary

```sql
SELECT series_id,bounds,bucket,sum(count) AS count FROM (WITH points AS (
 SELECT time_unix_nano AS t,start_time_unix_nano AS started,series_id,aggregation_temporality,explicit_bounds AS bounds,bucket_counts AS counts,histogram_count AS n,histogram_sum AS total
 FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND metric_name = $3 AND metric_type = 'histogram'
), prior AS (
 SELECT *,lag(t) OVER series AS pt,lag(started) OVER series AS ps,lag(n) OVER series AS pn,lag(total) OVER series AS ptotal,lag(counts) OVER series AS pcounts,lag(bounds) OVER series AS pbounds
 FROM points WINDOW series AS (PARTITION BY series_id ORDER BY t)
), deltas AS (
 SELECT *,CASE WHEN aggregation_temporality = 2 AND pt IS NULL AND started < $1::timestamptz THEN false ELSE true END AS usable,
 CASE WHEN aggregation_temporality = 2 AND pt IS NOT NULL AND started = ps AND n >= pn AND bounds = pbounds THEN true ELSE false END AS subtract
 FROM prior
), expanded AS (
 SELECT date_bin($4::interval,t) AS at,series_id,bounds,unnest(generate_series(1,CAST(cardinality(counts) AS BIGINT))) AS bucket,unnest(counts) AS current_count,pcounts,subtract
 FROM deltas WHERE usable
)
SELECT at,series_id,bounds,bucket,sum(CAST(current_count AS DECIMAL(38,0))-CASE WHEN subtract THEN CAST(array_element(pcounts,bucket) AS DECIMAL(38,0)) ELSE 0 END) AS count
FROM expanded GROUP BY at,series_id,bounds,bucket) normalized GROUP BY series_id,bounds,bucket ORDER BY series_id,bounds,bucket LIMIT 10001;

SELECT series_id,bounds,last_value(value ORDER BY at) AS latest,max(value) AS max,avg(value) AS mean FROM (WITH buckets AS (WITH points AS (
 SELECT time_unix_nano AS t,start_time_unix_nano AS started,series_id,aggregation_temporality,explicit_bounds AS bounds,bucket_counts AS counts,histogram_count AS n,histogram_sum AS total
 FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND metric_name = $3 AND metric_type = 'histogram'
), prior AS (
 SELECT *,lag(t) OVER series AS pt,lag(started) OVER series AS ps,lag(n) OVER series AS pn,lag(total) OVER series AS ptotal,lag(counts) OVER series AS pcounts,lag(bounds) OVER series AS pbounds
 FROM points WINDOW series AS (PARTITION BY series_id ORDER BY t)
), deltas AS (
 SELECT *,CASE WHEN aggregation_temporality = 2 AND pt IS NULL AND started < $1::timestamptz THEN false ELSE true END AS usable,
 CASE WHEN aggregation_temporality = 2 AND pt IS NOT NULL AND started = ps AND n >= pn AND bounds = pbounds THEN true ELSE false END AS subtract
 FROM prior
), expanded AS (
 SELECT date_bin($4::interval,t) AS at,series_id,bounds,unnest(generate_series(1,CAST(cardinality(counts) AS BIGINT))) AS bucket,unnest(counts) AS current_count,pcounts,subtract
 FROM deltas WHERE usable
)
SELECT at,series_id,bounds,bucket,sum(CAST(current_count AS DECIMAL(38,0))-CASE WHEN subtract THEN CAST(array_element(pcounts,bucket) AS DECIMAL(38,0)) ELSE 0 END) AS count
FROM expanded GROUP BY at,series_id,bounds,bucket), ranked AS (
 SELECT *,sum(count) OVER (PARTITION BY at,series_id,bounds ORDER BY bucket) AS cumulative,sum(count) OVER (PARTITION BY at,series_id,bounds) AS total FROM buckets
), chosen AS (
 SELECT *,row_number() OVER (PARTITION BY at,series_id,bounds ORDER BY bucket) AS position FROM ranked WHERE cumulative >= $5::double * total AND count > 0
)
SELECT at,series_id,bounds,CASE WHEN bucket > cardinality(bounds) THEN array_element(bounds,cardinality(bounds))
 ELSE coalesce(array_element(bounds,bucket-1),least(0.0,array_element(bounds,1))) + (array_element(bounds,bucket)-coalesce(array_element(bounds,bucket-1),least(0.0,array_element(bounds,1)))) * ($5::double*total-(cumulative-count))/count END AS value,
 bucket > cardinality(bounds) AS at_least
FROM chosen WHERE position = 1) plotted GROUP BY series_id,bounds ORDER BY series_id,bounds LIMIT 51;
```

Each statement is independent. Normalization inlines only the selected domain query. Summary computes from complete plotted windows, never repeated on every row then deduplicated. Mean uses known elapsed/count semantics for the displayed measure; histogram mean is sum(delta histogram_sum)/sum(delta histogram_count), null unless every sum exists. Apply the same reset rules as N2 in a separate scalar query if the mean panel is displayed. Preserve decimal text where existing summary contract promises integer exactness. Browser only renders values/labels; SQL or server returns final numbers. Test reset, first baseline, mixed numeric types, missing sum, changed bounds, empty/open bucket and overflow boundaries at the existing owner.

### T3 — One facet

```sql
SELECT service_name,count(*) AS records FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz GROUP BY service_name ORDER BY records DESC,service_name LIMIT 11;
```

Instantiate once per selected allowed column and source, with its real partition time and the same selected filter population. Traces use count(DISTINCT trace_id) when faceting trace membership. A severity_text facet may also aggregate max(severity_number) as its display level: one homogeneous facet, not packing.

## Exact deletions and tests to rewrite

| ID | Exact core boundary | Replacement/owner |
|---|---|---|
| X15 | L/observe.ts:601-630 dynamic mixed metric-summary protocol, :711-723 repeated-summary dedup, :825-845 histogram cross-panel intermediates, :849-885 Tally/Group/bucketPercentile analytics and :923-987 histogramWindows reduction. | N1-N4 one domain normalization at SQL/server owner, separate chart/summary/distribution. Move needed reset/precision logic; do not delete semantics. CLOSE-06. Formatting helpers such as bucketLabel may remain render-only. |
| X28i | L/plot tests expecting generic sum/fold/rank and histogram browser reducer tests associated with L/observe.ts:871,923. | Renderer keeps points unchanged; OTLP reset/histogram math tests move once to SQL/server owner. CLOSE-05/06. Keep typed caption and empty-gap tests. |

Move useful reset/precision/histogram fixtures to existing SQL/server owner once; browser tests assert render-only values and exact Open in Query dataset. Preserve integer-over-2^53, resets, temporality, missing sum and changed bounds behavior.

Delete/move browser reducer assertions specifically at H/ui-pages.test.ts:367-448 and imports :14-16, and H/ui-library.test.ts:103,1955. Preserve their math scenarios once at SQL/server owner; replace browser assertions with rendered values/dataset equality.

## Named branch salvage

None. In particular, no TASK-001 branch hunk enters core. The previous task may already supply shared kept behavior.

## Ordered acceptance and execution evidence

Implement cohesive behavior, then record actual focused commands/results and candidate identity here. Do not manufacture RED from environment or build failures. Use existing runners and StatementCapture. Scenarios define coverage, not a forced order or a new framework.

1. Open every named panel through its real HTTP/UI consumer and compare content, order, labels, links and interactions with the reference. Empty, loading, denied, unavailable and failed sources remain distinct. No count derived from a capped display list is labeled complete.
2. At 1 and 50 displayed rows (and the existing larger retained fixtures where applicable), assert the fixed data-statement budget in findings-disposition.md, Budget ledger. Capture total HTTP, PostgreSQL data/control/permission statements, Bifrost statements and dependent waves including shared layouts. No per-row reads; opening a continuation issues only that page, never page-one-through-N replay.
3. Seed multi-day Bifrost published plus live data and run EXPLAIN/EXPLAIN ANALYZE for each changed read shape. Show real time-partition and stamped-dimension/identity file pruning. Identity-only P10 reads explicitly demonstrate Bloom/file pruning and explain why time pruning is unavailable; do not invent timestamp windows. Do not require absence of a Bifrost sort.
4. For each changed PostgreSQL read, EXPLAIN at the large fixture proves the intended existing/proposed identity, latest, primary, listing or binding index. No per-row correlated lookup/count subplans. Mark a storage type N/A only when no read of that storage changes; counts over a matching range are distinguished from scanning unrelated rows.
5. Run as both a user and service account with scoped grants. Authorized panels expose only allowed tenant/parent/source rows. Without the needed grant the panel refuses and exposes no counts/identities from that source. A mixed-source derived query must authorize every source; independent authorized panels remain usable.
6. Re-run Open in Query on the exact producing SQL/binds and compare the displayed dataset. Browser only formats/layouts rows, never changes their measured population or mathematical values.

## Verification and handoff

Future execution only; none is claimed in this draft. Discover the owning mise task/selector before running the focused test. UI source changes require mise run ui:check; schema/generated contract changes also require mise run codegen:check. Use the narrow relevant Rust/PostgreSQL/Bifrost lane during implementation, not gate per scenario. No benchmark, new harness, ignored/weakened test or synthetic host load. Full aggregate and journey evidence is collected once in CLOSE-16.

Return implemented with exact behavior/verification evidence and limitations. Maintainer initiates review. Findings first compare the mock and plainness, name the user-visible defect or growing budget, and state the plain fix. After two FIX_REQUIRED rounds stop and escalate; do not automatically generate a third remediation or alter approved design.
