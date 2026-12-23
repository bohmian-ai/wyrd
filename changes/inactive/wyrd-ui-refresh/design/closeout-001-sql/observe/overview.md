# Observe overview

Settled direction: follow the agreed OpenObserve approach. Concrete SQL approval is preserved below; migration does not reopen decisions or approve sketches.

SQL notation: `F` means the same resolved time range, typed filters and
validated WHERE expression before pagination. The concrete query sections below
define the statements; historical implementation snapshots are not alternatives.

## Retained page and populations

Keep tiles, three independent trends, the traces-only Service table and six
Recent failures. Root tiles/charts use `parent_span_id IS NULL` under selected
Service/environment predicates. Service rows use their own entry spans
(`kind IN (2, 5) OR parent_span_id IS NULL`); their requests need not sum to
root totals. Overview never uses child-trace membership attribution.

Remove obsolete coverage/freshness logic, population/partial prose, Service
Card descriptions/hydration, logs-only/metrics-only Service rows and their
Error logs/Last signal columns. Keep Traces/Logs drill-downs and dashboard copy.
Ten plain reads supply three charts, root totals, log totals, Service summary,
Service count, failures and two independent selectors. No dedup, tagged/grouping-set decoder,
greedy Card pages or `name_version` filter remains necessary for this page.

## Settled query foundation


Keep the implemented layout and nine existing reads, adding the approved
independent Service-count aggregate below: ten reads in total.
Concrete approximate-percentile statements approved below supersede the earlier
exact implementations. All statement composition must preserve the settled behavior.
Do not restore UI dedup or change Service attribution.

Use the whole-range population for tile percentiles, never averages of chart
percentiles. The old 201-row Service/selector limits are historical implementation evidence,
not a vendor-derived Overview display standard. Keep selector data-read bounds
distinct from visible Service presentation, and preserve the six-failure bound. Approximation tests must protect accuracy, not assume t-digest is
always exact for a small seed or merely rename a test to make it pass.


## Readiness

Page behavior, population and query foundations are settled in the agreed
sections below. The distinct-Service tile correction was approved by the
maintainer on 2026-12-01; it does not reopen the other population decisions.
Production wiring and native SQL/EXPLAIN/read-budget evidence
remain implementation work in the page task. Do not reopen the vendor direction
or treat a historical implementation snapshot as another design choice.

## Agreed distinct-Service count — 2026-12-01

The maintainer approved counting distinct Service names across the full selected
range and filters, independently of the 12-row preview. Keep the tile label
“Traced services”; versions/environments remain dimensions of the Service table.
Use the same entry-span population and active bound predicates as that table:

```sql
SELECT count(DISTINCT service_name) AS services
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND (kind IN (2, 5) OR parent_span_id IS NULL);
```

Append selected Service/environment predicates through Binds.where, before
aggregation. A Service appearing in several versions/environments counts once;
a NULL name is not a named Service. A successful empty population returns zero;
a refused/failed count is unavailable, never a zero. Do not derive the count
from preview rows or capped selectors. This separate scalar follows conventional
whole-population totals and keeps the query readable. It increases the fixed
Overview ceiling from nine to ten Bifrost statements, in one dependency wave.
No Card or per-Service read.

Loading (maintainer decision, 2026-12-01): the page load resolves the range
and reads no telemetry. The page reads each of the ten sections in its own
browser request to the host `observe/overview/support` route, which wraps
`loadOverviewSection` in the shared `untilDeparted` helper; each section
follows the existing `Streamed` owner. A newer selection or leaving the page
aborts the requests in flight, which stops their upstream reads, and a
superseded answer never replaces a newer one. A selection therefore costs one
SvelteKit data request (or the document) plus ten section requests.
The other nine reads retain their existing roles and bounds.

`loadObserveOverview` adds a separate count result and the host renders that
result in the tile. Neither it nor working logs/charts waits for a failed trace
summary. Current page-wide root/Service gating must follow the already-approved
independent-section contract. Preserve `?/save` and `overviewDashboard`, producing
saved queries/binds from the same owners under current viewer authority.

Proof: more than 12 Service names still produce the full count; repeated names
across versions/environments count once; filters change the full count and
preview together; empty/denied/failed results remain distinct. Native SQL,
pruning and two-size ten-statement capture remain execution work.

## Agreed root-totals SQL

This completes the existing totals query under the settled layout/population;
it does not reopen settled populations or introduce a new read.
Whole-range roots supply request/error tiles and latency summaries:

```sql
SELECT count(*) AS requests,
       count(*) FILTER (WHERE status_code = 2) AS errors,
       100.0 * count(*) FILTER (WHERE status_code = 2)
         / nullif(count(*), 0) AS error_rate,
       approx_percentile_cont(duration_nano, 0.50)
         / 1000000.0 AS p50_ms,
       approx_percentile_cont(duration_nano, 0.95)
         / 1000000.0 AS p95_ms
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND parent_span_id IS NULL;
```

$1/$2 are the resolved selected range. This is the unfiltered statement. Existing
Binds.where appends service_name = bound selection and/or deployment_environment
= bound selection only when selected. No nullable-parameter OR predicates,
identity membership query, registry read or result packing. Preserve existing
selected-field/null behavior. All other Overview affected panels use the same
selected range/service/environment; selector choice reads retain their agreed
whole-range independent population. Zero roots means requests/errors zero,
error_rate and percentile estimates null, never healthy/zero-latency inference.

Compared with current overviewQueries totals, only the percentile function
changes to the proposed approximate owner; existing p50_ms/p95_ms shape stays.
One Bifrost statement in the ten-read budget. Never derive whole-range
percentiles by averaging chart buckets. Existing caller/aggregate owner coverage
must prove population/filter/range/empty behavior and meaningful approximate
latency accuracy, without requiring approximate estimates to equal exact seed
percentiles. No runtime SQL/EXPLAIN proof or production code change here.

Root-totals SQL approved by the maintainer ("Agree"). Implementation and runtime
verification pending. Approximate p50/p95 is approved for this totals statement;
remaining percentile statements are documented/approved separately.

## Agreed Requests chart SQL

Keep the existing Requests time chart split by deployment environment. One
plain root-span aggregate, same selected range/service/environment as totals:

```sql
SELECT date_bin($3::interval, start_time_unix_nano,
                $1::timestamptz) AS at,
       coalesce(deployment_environment, 'unset') AS environment,
       count(*) AS requests
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND parent_span_id IS NULL
GROUP BY 1, 2
ORDER BY 1, 2;
```

$1/$2 resolved selected range; $3 comes from existing overviewBucket (at most
30 buckets per series), not Home/Service's separate 200-point chart owner or
Verify's 48-bucket rule. Range-start origin prevents an extra partial epoch-
aligned bucket. Existing Binds.where appends only active bound service_name/
deployment_environment predicates, consistently with totals; unselected filters
add no clause. No aggregate over child-span trace membership, registry join,
packed grouping or per-environment read. Environment grouping/neutral unset
label are current behavior. Values are request/root counts per bucket, not a
per-second rate or unique end-user count. Preserve missing/no-data/error states
and fixed-position time rendering with the existing chart owner.

One Bifrost statement, still part of the ten-read Overview budget.
Source owner: observe.ts overviewQueries chart helper; make its origin explicit
for all Overview chart callers. Verify range/filter/series and boundary behavior
at the shared chart owner, not by pinning SQL text. No runtime SQL/EXPLAIN proof
or production change in this design pass.

Requests chart SQL approved by the maintainer ("Agree"). Implementation and
runtime verification pending.

## Agreed Error-rate chart SQL

```sql
SELECT date_bin($3::interval, start_time_unix_nano,
                $1::timestamptz) AS at,
       100.0 * count(*) FILTER (WHERE status_code = 2)
         / nullif(count(*), 0) AS error_rate
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND parent_span_id IS NULL
GROUP BY 1
ORDER BY 1;
```

Same resolved $1/$2, overviewBucket $3 and active bound Service/environment
predicates as Requests/totals. Unlike Requests' existing environment series,
this retains the existing single selected-population error-rate series.
Numerator counts recorded ERROR roots (status_code=2), denominator all matching
roots in the bucket. Output percent, no browser averaging or per-environment
percent summation. A bucket with roots but no errors is 0%; an empty population
has no bucket, not a fabricated healthy 0%. Preserve normal fixed-position
chart/no-data/permission/error behavior. Explicit range-start bin origin.

One plain Bifrost statement, one of the ten reads. No joins, nested
query, second denominator query or lifecycle/registry reads. Existing root
population/filter/bucket owners remain authoritative; caller verification covers
error numerator/denominator and empty/non-error/error buckets without pinning
SQL spelling. Runtime SQL/EXPLAIN and implementation remain pending.

Error-rate chart SQL approved by the maintainer ("Agree"). Implementation and
runtime verification pending.

## Agreed Latency chart SQL

```sql
SELECT date_bin($3::interval, start_time_unix_nano,
                $1::timestamptz) AS at,
       approx_percentile_cont(duration_nano, 0.50)
         / 1000000.0 AS p50,
       approx_percentile_cont(duration_nano, 0.95)
         / 1000000.0 AS p95
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND parent_span_id IS NULL
GROUP BY 1
ORDER BY 1;
```

Same resolved $1/$2, overviewBucket $3 and active bound Service/environment
predicates as Requests/error rate/totals. Keep the existing p50/p95 output names
and milliseconds; no new p99 series. Percentiles are approximate estimates of
the matching root durations within each bucket. Do not average these into the
whole-range tiles; their separately approved query computes its own population.
Empty buckets do not become zero-latency observations. Range-start origin,
fixed-position time rendering and no-data/permission/error states are shared.

One plain Bifrost statement in the ten-read Overview budget. No
joins, nesting, browser percentile computation or query per percentile/series.
Compared with current overviewQueries latency, use approximate percentiles and
the explicit origin already agreed for the common chart helper. Focus existing
coverage on range/filter/population, meaningful estimate accuracy and output
units/series; do not require approximation to equal exact tiny-fixture values.
Implementation and runtime SQL/EXPLAIN verification remain pending.

Latency chart SQL approved by the maintainer ("Agree"). Implementation and
runtime verification pending.

## Agreed Log totals SQL

```sql
SELECT count(*) FILTER (WHERE severity_number >= 17) AS error_logs,
       count(*) AS records
FROM bifrost.logs.records
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz;
```

Use the same resolved $1/$2 and existing bound service_name/deployment_environment
predicates as the selected Overview population, against the log fields. Logs
use their own time_unix_nano partition/time column, not span start time. Severity
17 begins OTLP ERROR; include ERROR/FATAL levels. Keep records as the total
matching log population so the UI distinguishes logs present with no errors
from no matching logs. Do not reinterpret the latter as healthy or a failure.

One existing plain Bifrost statement within ten reads, no trace joins, root
condition, grouped result packing, registry hydration or body scan. No log
payload projection. Existing caller tests protect time/filter/severity and
empty-vs-zero-error behavior; shared severity constants remain at their owner.
SQL/EXPLAIN runtime proof and implementation pending. Owner: overviewQueries
logTotals in packages/ui/src/lib/observe.ts.

Log totals SQL approved by the maintainer ("Agree"). Implementation and runtime
verification pending. time_unix_nano is the logs table's declared event-time
column, not a universal Bifrost timestamp name; query each source's declared
partition/time field as specified by its table definition.

## Service summary: replacement scope

Retain one plain aggregate over entry spans, using the selected time, Service
and environment predicates. Keep requests, errors, error percentage and
approximate p95; no registry hydration or per-Service query. Present a bounded
Overview summary following the settled OpenObserve direction, separate from a
fully browsable catalog. Do not bring back the historical read-201/show-200
contract as the target.

### Concrete statement completing the settled direction

Purpose/UI role: populate the Overview Services preview with each Service's
entry-request volume, errors and approximate p95, with links to Traces/Logs.

```sql
SELECT service_name, service_version, deployment_environment,
       count(*) AS requests,
       count(*) FILTER (WHERE status_code = 2) AS errors,
       100.0 * count(*) FILTER (WHERE status_code = 2)
         / nullif(count(*), 0) AS error_rate,
       approx_percentile_cont(duration_nano, 0.95)
         / 1000000.0 AS p95_ms
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND (kind IN (2, 5) OR parent_span_id IS NULL)
GROUP BY service_name, service_version, deployment_environment
ORDER BY error_rate DESC NULLS LAST,
         service_name ASC NULLS LAST,
         service_version ASC NULLS LAST,
         deployment_environment ASC NULLS LAST
LIMIT 12;
```

Append active bound Service/environment predicates at the existing Binds.where
owner before grouping. Keep existing Service/version/environment identities;
this is not a new cross-version aggregation. No subquery, join, health scorer,
Card hydration, exact total, pagination or per-Service detail read. This is an
Overview preview, not a full Service catalog. Empty means no entry evidence.
Full-range latency is computed from matching entries, never chart percentiles.

Vendor relationship: local OpenObserve global Overview retains 12 Service
cards, sorted by its error/latency health flags, then error rate and stable
identity. Wyrd retains the existing table and uses error rate/stable identity
directly: it has no approved baseline/health-flag requirement. This deliberately
omits that additional vendor machinery; it does not copy Home's errors-count/
traffic ranking or the separate OpenObserve catalog's pagination. The 12-row
bound follows the settled Overview direction, replacing inherited 201/200.

This statement is agent-completed implementation detail under that settled
direction, not a claim of a new explicit numerical/ranking approval. Preserve
the decision-audit ruling below rather than reopening the same question.
Native execution, approximate accuracy, filters and published-source pruning
still need proof. Output LIMIT bounds rows, not aggregation scan work.

## Recent failures: existing query, transcribed

The user sees the six newest failed roots under the same selected range,
Service and environment as the root tiles. Clicking one opens its trace.
This records the existing query without introducing a new behavior:

```sql
SELECT encode(trace_id, 'hex') AS trace_id,
       encode(span_id, 'hex') AS span_id,
       name, service_name, deployment_environment,
       start_time_unix_nano,
       duration_nano / 1e6 AS duration_ms,
       status_message
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND parent_span_id IS NULL
  AND status_code = 2
ORDER BY start_time_unix_nano DESC
LIMIT 6;
```

Append only active bound Service/environment predicates through the existing
Binds.where owner. No trace-membership lookup, detail hydration or total-count
query. This is a bounded preview, not a paginated history. Source:
packages/ui/src/lib/observe.ts::overviewQueries.failures. Preserve the existing
empty/error states. The query is source-transcribed, not newly runtime-verified.

## Service and environment selectors: existing queries, transcribed

Both controls discover choices over the selected time range independently of
the selected Service/environment. This lets the user change either selection
without the other control hiding its alternatives. Each is its own query;
neither derives choices from the bounded Service summary.

```sql
SELECT DISTINCT service_name
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND service_name IS NOT NULL
ORDER BY service_name
LIMIT 201;
```

```sql
SELECT DISTINCT deployment_environment
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND deployment_environment IS NOT NULL
ORDER BY deployment_environment
LIMIT 201;
```

These are current source statements, not a newly approved claim of complete
choice coverage. Their historical cap is separate from visible Overview rows;
LIMIT does not bound distinct aggregation work. Keep this distinction explicit
when connecting the existing selector control. No vendor-derived 200-row
Overview requirement follows from these statements. No runtime proof is claimed.

## Changes and verification still required

- Approved SQL changes: approximate root latency percentiles and explicit
  range-start origin for the three chart queries. Log totals remain unchanged.
- The Service summary statement above completes the settled layout direction;
  verify it at the existing owner. Its old 201-row draft is not the target.
- Retain the ten-statement ceiling: three charts, root totals, log totals,
  Service summary, distinct-Service count, Recent failures and two selectors. No per-row
  reads. Independent panels render as they settle through the existing loader;
  distinguish dependency waves from the executor's concurrency limit.
- Use the existing owner tests to cover selected/unselected Service and
  environment, empty ranges, root versus Service-entry populations, error
  numerator/denominator, percentile units and range-start bucket boundaries.
  Capture page statements at two data sizes after wiring; do not test SQL text.
- Execute the final statements against native Bifrost and inspect actual scan
  metrics on published data for time/Service/environment pruning. Grouped reads
  legitimately aggregate and sort; output LIMIT alone is not pruning evidence.
  The RUM runtime proof does not verify any of these Overview statements.

## Evidence for the settled Overview direction

The 2026-11-28 decision audit withdrew repeated requests to approve top-12:
no new numerical/ranking approval is inferred from that agent-authored queue.
The concrete Service statement above completes the standing direction.
At local OpenObserve `5af9b9c38a1508d18cadc2cf9563c48d6ed938d7`,
`web/src/views/OverviewTab.vue:1640–1650` shows up to 12 Service cards;
its separate `ServicesCatalog.vue` uses pagination and a distinct retrieval
bound. Wyrd keeps its table and error-rate/identity order without copying
vendor health thresholds, catalog retrieval or Home's errors/traffic ranking.
Historical 201/200 Overview display limits are superseded; selector bounds
remain separately recorded above. This evidence needs no renewed research.
