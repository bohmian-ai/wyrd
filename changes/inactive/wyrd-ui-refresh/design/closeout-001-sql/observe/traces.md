# Traces

Settled direction: follow the agreed OpenObserve approach. Concrete SQL approval is preserved below; migration does not reopen decisions or approve sketches.

SQL notation: `F` means the same resolved time range, typed filters and
validated WHERE expression before pagination. The concrete query sections below
define the statements; historical implementation snapshots are not alternatives.


User journey: filtering for a Service used only in a child span still finds
its trace; clicking the trace opens its waterfall. Spans mode lists matching
spans directly. Do not add a default Root spans chip or silently turn Traces
into Spans mode.

Preserve the existing populations, making them explicit:

| View | Source and population | Agreed aggregation |
|---|---|---|
| Trace list | Root spans in range whose trace contains a span matching F | Existing keyset order, LIMIT page size + 1 |
| Visible-row details/counts | Spans for the page's bounded trace IDs | Existing single batched read; no per-row requests |
| Spans chart | Spans matching F | count(*) per bucket |
| Errors chart | Spans matching F | count(*) FILTER (WHERE status_code = 2) per bucket |
| Duration chart | Roots in range of traces matching F | Approximate p50/p95 per bucket |
| Matching-span totals | Spans matching F | Span count, approximate distinct traces/error traces, approximate span p95 |
| Root-duration totals | Roots in range of traces matching F | Whole-range approximate p50/p95 |
| Open facet | Matching spans under F | One field GROUP BY; retain the existing trace-count meaning using approximate distinct trace_id |

Thus the same Service/WHERE selection finds the same traces, while span
counts and root durations remain different, clearly named measurements.
Absence of a retained root is not repaired by inventing a synthetic root;
changing that existing behavior would need a separate explicit decision.

## Agreed trace-list SQL

The maintainer approved retaining the existing Binds.roots/listQuery foundation
and shared cursor pagination ("Agree"). With a Service selected:

```sql
SELECT start_time_unix_nano, name, service_name,
       duration_nano, status_code,
       encode(trace_id, 'hex') AS trace_id,
       encode(span_id, 'hex') AS span_id
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND parent_span_id IS NULL
  AND trace_id IN (
      SELECT trace_id
      FROM bifrost.traces.spans
      WHERE start_time_unix_nano >= $1::timestamptz
        AND start_time_unix_nano < $2::timestamptz
        AND service_name = $3
  )
ORDER BY start_time_unix_nano DESC,
         encode(trace_id, 'hex'),
         encode(span_id, 'hex')
LIMIT 51;
```

$1/$2 are the shared absolute [from,to) range; $3 is the selected Service in
this example. Apply all active bound facets and the validated WHERE expression
together to matching spans inside the membership query. The outer population
remains roots in the same range: do not additionally require the root to match
the child's Service. With no non-time filters, omit the entire membership
condition and its inner scan, as the existing owner does.

Read 51/show 50. Keep the existing shared cursor, supported sorts, tie ordering
and backward traversal; do not create a new trace-specific pagination helper.
Apply the list cursor to the outer roots only, not to matching child spans.
Freeze the range across pages; changing selection resets the cursor. The nested
membership condition is earned by the already-approved child-span discovery
behavior; no new discovery decision is introduced by approving its concrete SQL.

One statement selects the root page. Existing bounded visible-ID enrichment is
a separate read, documented below, not a per-row request or part of this SQL.
Do not claim LIMIT guarantees early termination or that membership must scan
every file. Native SQL/EXPLAIN and actual physical scan/pruning evidence remain
pending. No production code changed.

## Agreed visible-trace summary SQL

The maintainer approved retaining countsQuery and its existing bounded window
("Agree"). One batched read supplies span/error counts for the displayed
page's distinct trace IDs, at most 50:

```sql
SELECT encode(trace_id, 'hex') AS trace_id,
       count(*) AS spans,
       count(*) FILTER (WHERE status_code = 2) AS errors
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND trace_id IN (
      decode($3, 'hex'),
      decode($4, 'hex')
  )
GROUP BY trace_id;
```

The shown two-ID form expands only the bound ID placeholders to fit the
visible page. $1 is the earliest displayed root start minus one hour; $2 is
the latest displayed root end plus one hour. Reuse TRACE_SLACK_MS and the
existing root-bound calculation. This counts spans within that bounded window;
it does not promise recovery of spans outside it. Do not reapply discovery
facets/WHERE: these counts describe the selected traces within the summary
window, not only their filter-matching spans. There is no UI dedup stage.

An empty or failed list issues no summary read. Summary failure preserves the
root list with a separate summary state. Read only displayed trace IDs, never
the extra pagination sentinel. One dependent statement per nonempty page,
independent of displayed row count; no per-trace reads. Native verification and
production integration remain pending. No production code changed.

## Agreed Spans chart SQL

The maintainer approved one plain aggregate replacing the packed Spans-chart
read ("Agree"):

```sql
SELECT date_bin($3::interval, start_time_unix_nano) AS at,
       count(*) AS spans
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
GROUP BY 1
ORDER BY 1;
```

$1/$2 are the page's selected absolute range; $3 is the existing chart interval.
Append the same active bound facets and validated WHERE used to discover
traces, directly to these span rows. Count matching spans, including children;
no root or trace-membership predicate is needed for this measurement. Preserve
the existing bin alignment. Range/filter changes refresh the chart; list
pagination does not. Keep this read separate from Errors and Duration. One
statement regardless of bucket count, no joins, nesting or packed grouping.
Reuse traceOverviewQueries' existing plain shape; no separate SQL owner.
Implementation/integration and native SQL/EXPLAIN verification remain pending.
No production code changed.

## Agreed Errors chart SQL

The maintainer approved one plain aggregate replacing the packed Errors-chart
read ("Agree"):

```sql
SELECT date_bin($3::interval, start_time_unix_nano) AS at,
       count(*) FILTER (WHERE status_code = 2) AS errors
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
GROUP BY 1
ORDER BY 1;
```

Use the same absolute range, existing interval, active bound facets and
validated WHERE as the Spans chart. Apply those selection predicates directly
to span rows. Keep status_code = 2 inside the aggregate FILTER so buckets
containing matching spans but no errors return zero. This measures ERROR spans,
not failed traces or error percentage. Empty populations produce no buckets.
One statement, independent of list pagination; range/filter changes refresh it.
Reuse traceOverviewQueries' plain query shape; no joins, nesting or packed
GROUPING SETS. Implementation/integration and native SQL/EXPLAIN verification
remain pending. No production code changed.

## Agreed Duration chart SQL

The maintainer approved approximate root-duration p50/p95 per bucket for traces
found by the current selection ("Agree"). With a Service selected:

```sql
SELECT date_bin($3::interval, start_time_unix_nano) AS at,
       approx_percentile_cont(duration_nano, 0.50) / 1e6 AS p50,
       approx_percentile_cont(duration_nano, 0.95) / 1e6 AS p95
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND parent_span_id IS NULL
  AND trace_id IN (
      SELECT trace_id
      FROM bifrost.traces.spans
      WHERE start_time_unix_nano >= $1::timestamptz
        AND start_time_unix_nano < $2::timestamptz
        AND service_name = $4
  )
GROUP BY 1
ORDER BY 1;
```

$1/$2 are the same selected absolute range; $3 is the existing interval; $4
is the selected Service in this example. Apply all active facets and validated
WHERE inside membership exactly as for the approved trace list. Omit membership
when no non-time filters are active. Reuse Binds.roots and the existing plain
traceOverviewQueries owner. Preserve existing bin alignment and p50/p95 output
names; return milliseconds. One statement supplies both estimates independently
of pagination. Range/filter changes refresh the chart. Whole-range percentile
tiles use their own population query, never averages of bucket percentiles.
Implementation/integration and native SQL/EXPLAIN verification remain pending.
No production code changed.

## Agreed matching-span totals SQL

The maintainer approved one whole-range aggregate, replacing exact distinct
trace counts with estimates ("Agree"):

```sql
SELECT count(*) AS spans,
       approx_distinct(trace_id) AS traces,
       approx_distinct(trace_id)
         FILTER (WHERE status_code = 2) AS error_traces,
       approx_percentile_cont(duration_nano, 0.95)
         / 1e6 AS span_p95_ms
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz;
```

Append the same active bound facets and validated WHERE directly to matching
span rows. spans is the exact matching-span count; traces estimates distinct
traces containing matching spans; error_traces estimates distinct traces with
matching ERROR spans. Label estimated trace counts accordingly. span_p95_ms is
the approximate p95 duration of matching spans, in milliseconds. These values
cover the whole selected absolute range, independently of list pagination;
never derive them from displayed rows or chart buckets. No root-membership
predicate is required for these span measurements. Preserve the existing
caller shape and shared plain query owner. Implementation/integration and
native SQL/EXPLAIN verification remain pending. No production code changed.

## Agreed whole-range duration totals SQL

The maintainer approved one root-duration aggregate for the entire selection
("Agree"). With a Service selected:

```sql
SELECT approx_percentile_cont(duration_nano, 0.50)
         / 1e6 AS p50_ms,
       approx_percentile_cont(duration_nano, 0.95)
         / 1e6 AS p95_ms
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND parent_span_id IS NULL
  AND trace_id IN (
      SELECT trace_id
      FROM bifrost.traces.spans
      WHERE start_time_unix_nano >= $1::timestamptz
        AND start_time_unix_nano < $2::timestamptz
        AND service_name = $3
  );
```

Use the same absolute range and trace-discovery predicates as the approved list
and Duration chart. Apply all active bound facets and validated WHERE inside
membership; omit membership without non-time filters. One statement returns
both approximate percentiles in milliseconds for the whole selection. Empty
populations return null percentile values. Pagination has no effect; never
average chart-bucket percentiles into these totals. Reuse the existing plain
traceOverviewQueries owner and Binds.roots. Implementation/integration and
native SQL/EXPLAIN verification remain pending. No production code changed.

## Agreed facet SQL

The maintainer approved one plain query per opened facet, estimating distinct
matching traces ("Agree"). For Service:

```sql
SELECT service_name AS value,
       approx_distinct(trace_id) AS n
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
GROUP BY service_name
ORDER BY n DESC, value
LIMIT 11;
```

Apply the same active bound facets and validated WHERE directly to matching
spans. Show ten values and use the eleventh as a more-values sentinel. Label
counts as estimates. Other supported facets use the same shape with an
existing allowlisted column, never arbitrary user SQL identifiers. Load only
opened facets; selection changes refresh open facets, charts and the list.
Pagination affects only the list and its dependent visible-row summary. No
nested query, packed grouping or per-value read. Reuse the shared facet owner;
do not copy its implementation per field. Implementation/integration and
native SQL/EXPLAIN verification remain pending. No production code changed.

## Agreed waterfall SQL

The maintainer approved retaining the existing exact-trace waterfall query
and behavior ("Agree"):

```sql
SELECT encode(span_id, 'hex') AS span_id,
       encode(parent_span_id, 'hex') AS parent_span_id,
       name, service_name, start_time_unix_nano,
       duration_nano, status_code
FROM bifrost.traces.spans
WHERE trace_id = decode($1, 'hex')
ORDER BY start_time_unix_nano, span_id;
```

$1 is the selected trace ID. The list's time range and filters are navigation
context and do not narrow retained waterfall spans. One statement starts on
intentional hover/navigation through the existing SvelteKit loading owner;
rendering the list does not fetch every waterfall. Retain the existing 10,000-
span executor ceiling: exceeding it errors instead of displaying an incomplete
trace. Expanding/collapsing uses loaded data; full attributes load only when a
span is selected. No joins or nested SQL. This exact-identity read intentionally
has no time predicate, so verify the actual trace-ID access path and native
scan evidence; do not claim time pruning. Reuse waterfallQuery/loadTraceWaterfall.
Implementation/integration and native SQL/EXPLAIN verification remain pending.
No production code changed.

## Agreed selected-span detail SQL

The maintainer approved retaining the existing exact-identity full-record
inspector query ("Agree"):

```sql
SELECT *
FROM bifrost.traces.spans
WHERE trace_id = decode($1, 'hex')
  AND span_id = decode($2, 'hex');
```

$1/$2 identify the selected trace/span. Selecting a span loads its complete
stored record, including attributes, events, links and payload fields. SELECT *
is intentional for this inspector; list and chart projections remain narrow.
One statement per selected span, with no eager per-waterfall-row detail reads.
Do not reapply discovery filters or the list's time range. Retain the existing
executor ceiling of ten returned records, with overflow reported as an error.
Missing records use the existing empty state; denied reads preserve permission
errors. Expanding already-loaded attributes performs no query. Reuse
detailQuery/loadRecordDetail; no new detail endpoint or decoding path.
Implementation/integration and native SQL/EXPLAIN verification remain pending.
No production code changed.

## Agreed Spans-mode list SQL

The maintainer approved retaining the existing direct matching-span list
("Agree"):

```sql
SELECT start_time_unix_nano, name, service_name,
       duration_nano, status_code,
       encode(trace_id, 'hex') AS trace_id,
       encode(span_id, 'hex') AS span_id,
       encode(parent_span_id, 'hex') AS parent_span_id
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
ORDER BY start_time_unix_nano DESC,
         encode(trace_id, 'hex'),
         encode(span_id, 'hex')
LIMIT 51;
```

Apply active bound facets and validated WHERE directly to rows. No root
restriction or trace-membership subquery. Reuse listQuery with signal=spans,
existing sorting and cursor traversal, read 51/show 50. Spans mode does not
issue the trace-list's dependent batched summary query. Selecting a row uses
the approved exact selected-span detail query. Implementation/integration and
native SQL/EXPLAIN verification remain pending. No production code changed.

Replace packed trace reads using the existing plain traceOverviewQueries
shapes: three chart reads and two whole-range reads. All three charts and both
whole-range reads are approved above, including approx_distinct in place of
exact distinct counts. No chart-to-tile derivation.

## Agreed loading and statement budget

The maintainer approved this fixed contract ("Yes"):

| Interaction | Bifrost statements |
|---|---:|
| List, three charts and two totals | 6 |
| Summaries for a nonempty displayed trace page | +1 |
| Each opened facet | +1 |
| Open waterfall | +1 |
| Select span details | +1 |

Traces mode costs 7 base reads for a nonempty page; Spans mode costs 6 because
it skips trace summaries. Add only actually opened facets. Do not treat two
default-open facets as a newly approved default. Lists, charts, totals and open
facets start independently; only the trace summary depends on list results.
Render each section as it settles; a slow chart must not delay rows. Reuse
existing SvelteKit load/support and component boundaries, without a new cache
or custom per-panel API framework.

Pagination reloads only the list and its trace summary (Traces mode). Selection
changes refresh affected sections and cancel stale work; closed facets and
unopened details issue no read. Preserve the existing bounded summary time
window. These are Bifrost data-statement counts, not a claim that all HTTP or
predicate-validation work is free: capture browser/server requests and
validation separately through existing test machinery. No per-row reads; bounds
do not grow with the number of result rows. Native/integrated proof is pending.

T1 discovery behavior is approved: the selected Service may match any span,
including a child, to find its trace. This approves discovery semantics only,
not every list-summary calculation, concrete query or read budget above. Neither a new
result cache nor progressive partition walking is proposed. Bifrost excludes
result caching as a correctness dependency, not trace membership itself.


## Readiness

Page behavior, population and query foundations are settled in the agreed
sections below. Production wiring and native SQL/EXPLAIN/read-budget evidence
remain implementation work in the page task. Do not reopen the vendor direction
or treat a historical implementation snapshot as another design choice.
