# Browser RUM: Performance

Route: /t/:tenant/rum?tab=performance, with app and resolved range state.
Status: visuals, SQL, response, bounds and read budget agreed.
Implementation/authority updates/runtime verification pending.
Read the [shared RUM contract](README.md) for surfaces, inputs and loading.

## Purpose and layout

Help an engineer find changes in browser experience and which pages/requests
need investigation. Keep app/time controls and observed sampling context.

| Visual | Meaning |
|---|---|
| LCP, INP, CLS tiles | Approximate p75 and measured-view sample size |
| Three separate vital trends | Per-bucket p75, separate units/panel outcomes |
| Slow pages | Ten normalized view names, view/sample counts and per-page p75s |
| Slow requests | Ten method/normalized URL groups, count/failures/rate/p75 |

LCP/INP are milliseconds; CLS is unitless. Show p75 and measured-view count,
e.g. LCP p75 2.1s · 1,240 measured views. No measurements is Unknown, never zero.
Remove old measured-of-total/unsupported coverage columns and their read: an
in-window measurement need not have an in-window view-start event, and a missing
sample need not mean unsupported. A valid measured CLS zero remains real data.
Counts are observed sampled telemetry; do not extrapolate total traffic.

Current live view has only two tables. Tiles, trends and page breakdown are
approved additions; current packed nested/window/tagged SQL is replaced by the
reads below at the existing RumSql/Rum server owner. Reuse latest-sample SQL
composition there; no frontend aggregation, UDF or new read store.

## Vital tile measurements

```sql
WITH latest_vitals AS (
  SELECT view_id, name,
         last_value(value ORDER BY client_time, sequence) AS value
  FROM bifrost.rum.events
  WHERE ingested_at >= $1::timestamptz
    AND ingested_at < $2::timestamptz
    AND application_id = $3
    AND kind = 'vital'
  GROUP BY view_id, name
)
SELECT name,
       count(*) AS measured_views,
       approx_percentile_cont(value, 0.75) AS p75
FROM latest_vitals
GROUP BY name
ORDER BY name;
```

$1/$2 selected ingestion range, $3 authorized application ID string. Latest
client_time/sequence sample per view/vital contributes once, then approximate
p75 is calculated across those view measurements. The reduction earns the CTE;
raw-update percentiles would overweight frequently updated views. Three output
rows maximum; preserve named/unit-bearing Unknown rows for absent vitals.
No coverage or separate denominator query. No payload projection.

## Vital trend panels

Run this same parameterized shape independently for each vital:

```sql
WITH bucket_vitals AS (
  SELECT date_bin($4::interval, ingested_at,
                  $1::timestamptz) AS at,
         view_id,
         last_value(value ORDER BY client_time, sequence) AS value
  FROM bifrost.rum.events
  WHERE ingested_at >= $1::timestamptz
    AND ingested_at < $2::timestamptz
    AND application_id = $3
    AND kind = 'vital'
    AND name = $5
  GROUP BY at, view_id
)
SELECT at,
       count(*) AS measured_views,
       approx_percentile_cont(value, 0.75) AS p75
FROM bucket_vitals
GROUP BY at
ORDER BY at;
```

$1/$2/$3 match tiles; $4 existing analytics interval (<=200 points); $5 LCP, INP
or CLS. Three fixed statements with separate outcomes. Each view contributes
its latest sample within each ingestion-time bucket; a view can contribute to
several buckets. These are received-measurement trends, not page-start counts.
Tiles use the whole-range latest sample, never averaged bucket percentiles.
Anchor bins at range start and render sparse buckets in fixed time positions;
missing buckets are unmeasured, not zero. Keep each vital in its own unit/chart.

## Slow pages

```sql
WITH page_views AS (
  SELECT view_id,
         last_value(name ORDER BY client_time, sequence) AS page
  FROM bifrost.rum.events
  WHERE ingested_at >= $1::timestamptz
    AND ingested_at < $2::timestamptz
    AND application_id = $3
    AND kind = 'view'
  GROUP BY view_id
), view_vitals AS (
  SELECT view_id,
         last_value(value ORDER BY client_time, sequence)
           FILTER (WHERE name = 'LCP') AS lcp,
         last_value(value ORDER BY client_time, sequence)
           FILTER (WHERE name = 'INP') AS inp,
         last_value(value ORDER BY client_time, sequence)
           FILTER (WHERE name = 'CLS') AS cls
  FROM bifrost.rum.events
  WHERE ingested_at >= $1::timestamptz
    AND ingested_at < $2::timestamptz
    AND application_id = $3
    AND kind = 'vital'
  GROUP BY view_id
)
SELECT p.page, count(*) AS views,
       count(v.lcp) AS lcp_views,
       count(v.inp) AS inp_views,
       count(v.cls) AS cls_views,
       approx_percentile_cont(v.lcp, 0.75) AS lcp_p75_ms,
       approx_percentile_cont(v.inp, 0.75) AS inp_p75_ms,
       approx_percentile_cont(v.cls, 0.75) AS cls_p75
FROM page_views p
LEFT JOIN view_vitals v ON v.view_id = p.view_id
GROUP BY p.page
ORDER BY lcp_p75_ms DESC NULLS LAST, views DESC, p.page ASC
LIMIT 10;
```

Same $1/$2/$3. page_views supplies one received view identity/name; view_vitals
supplies latest values before the identity LEFT JOIN. Counts cannot multiply
with updates/vital names. Missing vitals stay Unknown with measured count zero.
No generic joins or raw payloads. Rank LCP p75 descending, then view count/name;
no mixed-unit score. Top ten is a preview, not a paged catalog/total-page count.

The cohort is view declarations received in range, with measurements received
in that range. It cannot attribute a vital whose view declaration lies outside
that window; don't claim every tile measurement appears in this table or force
unlike cohort totals to match. No silent lookback. A row opens [Sessions](sessions.md)
with exact normalized page/app and the same resolved from/to, using approved
list membership semantics. No per-page request or Card lookup.

## Slow requests

```sql
SELECT method, name AS url,
       count(*) AS requests,
       count(*) FILTER (
         WHERE outcome <> 'ok' OR status_code >= 500
       ) AS failures,
       100.0 * count(*) FILTER (
         WHERE outcome <> 'ok' OR status_code >= 500
       ) / count(*) AS failure_percent,
       approx_percentile_cont(duration_ms, 0.75) AS p75_ms
FROM bifrost.rum.events
WHERE ingested_at >= $1::timestamptz
  AND ingested_at < $2::timestamptz
  AND application_id = $3
  AND kind = 'resource'
GROUP BY method, name
ORDER BY p75_ms DESC NULLS LAST, requests DESC, method ASC, url ASC
LIMIT 10;
```

Same $1/$2/$3. Resource name is stored normalized URL; method is uppercase and
duration_ms already milliseconds. Each resource event is one recorded request;
no latest-per-view reduction. Preserve current failure rule: non-ok outcome
(network error/abort) or HTTP >=500; 4xx alone is not failure. Rate uses the same
group denominator, positive for returned groups. Approximate p75 replaces exact.
Top ten by p75/count/stable method+URL, no per-resource payload/trace reads.
This table remains informative text; no new resource explorer is implied.

## Sampling notice

```sql
SELECT min(sample_rate) AS min_sample_rate,
       max(sample_rate) AS max_sample_rate
FROM bifrost.rum.events
WHERE ingested_at >= $1::timestamptz
  AND ingested_at < $2::timestamptz
  AND application_id = $3;
```

Same app/range, all event kinds may establish observed rates. Equal min/max
shows one session sampling rate; differing values show their range. Both null
means no figure. Replace old distinct-rate enumeration/exact count, not a
truncated array with a fabricated count. Two scalar aggregate values, no sort
or distinct-set state; input scan cost still exists.

## Response contract

Keep existing Performance/explorer HTTP owners and one updated shared wire
shape; Rust server builds it, TypeScript UI renders it. Seven named sections:

| Field | Successful value |
|---|---|
| vitals | Three name/unit/measured_views/nullable p75 rows |
| lcp_trend | Ordered at/measured_views/p75 points, ms |
| inp_trend | Ordered at/measured_views/p75 points, ms |
| cls_trend | Ordered at/measured_views/p75 points, unitless |
| pages | Agreed ten-row page summaries/sample counts |
| resources | Agreed ten-row request summaries/failure percentage |
| sampling | Nullable min_sample_rate/max_sample_rate object |

Reuse existing RUM section+problems convention with a narrow typed Performance
section identity. Each requested section has successful data OR null plus one
stable WyrdProblem in problems, never both/neither. Empty trends/pages/resources
are []; absent vital p75 is null/count zero; empty sampling is an object with
both rates null. Root validation/application denial fails/gates the whole read;
a trend failure preserves tiles/other successful data. No new generic result
framework, UI-only workflow or public SDK read wrapper.

Remove old total/supported coverage and sample_rates/sample_rate_count fields;
update shared server/UI wire contracts and callers together. Shared generic
limit removal is approved in README; fixed-preview inputs aren't silently ignored.
Standalone and explorer Performance return the same shape, without legacy aliases.

## Read budget and proof

| Work | Bifrost statements |
|---|---:|
| Vital tiles | 1 |
| Three trends | 3 |
| Slow pages | 1 |
| Slow requests | 1 |
| Sampling notice | 1 |
| **Total** | **7** |

One existing explorer/standalone HTTP operation, existing shared application/
catalog metadata, then independent reads with concurrency four. One aggregate
HTTP response completes after the reads settle; it is not per-panel streaming.
Keep panel outcomes independent. No Sessions/Errors/payload reads or polling on
Performance. Seven queries can scan the selected partitions repeatedly; pages
has two source reads. This isn't one scan or a terabyte-latency claim. Existing
admission/deadline/memory controls apply. Revise Browser RUM's old Performance
one-to-three ceiling explicitly; other views have their own budgets.

Use existing HTTP/UI/native query/StatementCapture/plan tests: two source sizes,
final sample vs updates, per-bucket views, different app/range, sparse/unknown/
valid-zero states, approximate units/accuracy, page cohorts/ranking, resource
failure definition, sampling empty/mixed, fixed seven reads and panel isolation.
Do not re-prove shared dependency semantics, pin SQL strings or add benchmarks.
Native runtime/EXPLAIN evidence is now linked below; browser/UI proof remains pending.

Sources: live rum/(explorer)/+page.svelte; rum-host/server/rum-explorer.ts; server
components/rum/sql.rs and service.rs; wyrd-spec/rum.rs; owning Browser RUM design.
UI root is crates/wyrd/wyrd-server/wyrd-ui. Inspiration: [Datadog browser
performance](https://docs.datadoghq.com/real_user_monitoring/application_monitoring/browser/monitoring_page_performance/).
Specific compact layout/query cohorts above are Wyrd decisions.

## Runtime evidence

[Runtime SQL proof](../../closeout-001-runtime-sql-proof.md) records successful
actual RUM queries, 53 result/cursor checks, native plans and the retained PG
mapper plan test. Published-file skipping, integrated page/HTTP statement counts
and UI behavior remain implementation verification; do not claim this isolated
query proof completes them.
