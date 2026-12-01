# Logs

Settled direction: keep the existing paged list and severity timeline; replace
packed facets with one plain query per opened field. No new page design.

## User journey and shared filters

The user selects a time range, clicks facets or edits WHERE. The list,
timeline and every open facet reload against that same selection. A filter
change clears the list cursor; pagination reloads only the list. Opening a
closed facet runs only its query. Closed facets issue no read.

All statements read bifrost.logs.records, bounded by time_unix_nano. $1/$2 are
one resolved absolute [from,to) range shared by the page. The SQL below shows
the unfiltered form. Existing Binds.where appends active typed, bound predicates;
predicateFor validates where_sql and Binds.predicate applies its normalized
expression to EVERY read. Do not drop WHERE from a facet or derive counts from
only the displayed rows. Invalid predicates retain existing refusal behavior.

## Agreed list SQL

```sql
SELECT time_unix_nano, severity_text, service_name, body_text, exception_type,
       encode(trace_id, 'hex') AS trace_id,
       encode(span_id, 'hex') AS span_id,
       observed_time_unix_nano, wyrd_request_id, severity_number
FROM bifrost.logs.records
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
ORDER BY time_unix_nano DESC,
         observed_time_unix_nano ASC, wyrd_request_id ASC
LIMIT 51;
```

Read 51/show 50. Freeze the absolute range across pages and use the last
DISPLAYED row as the next cursor. The next-page predicate, before any optional
filter binds in this unfiltered example, is:

```sql
AND (
    time_unix_nano < $3::timestamptz
    OR (time_unix_nano = $3::timestamptz
        AND observed_time_unix_nano > $4::timestamptz)
    OR (time_unix_nano = $3::timestamptz
        AND observed_time_unix_nano = $4::timestamptz
        AND wyrd_request_id > $5)
)
```

This is the existing listQuery/orderKeys/beyond contract. Reuse its supported
custom columns, selected sort, NULL ordering and backward traversal; do not
create a second Logs cursor implementation. Actual placeholder positions follow
the existing binder when filters precede cursor values. No OFFSET, total count,
SELECT * or per-row detail read is needed for the list.

The maintainer approved retaining this list query and its existing pagination
owner ("Agree"). Append active facet filters and the validated WHERE expression;
read 51/show 50, preserve supported sorting and cursor traversal. Changing
filters resets pagination and refreshes the list, timeline and open facets;
paging reloads only the list. Full log details load only when opened. No joins,
nested list query, total-count query or per-row reads are introduced. This is
approval of the retained design, not new runtime verification.

## Agreed timeline SQL

```sql
SELECT date_bin($3::interval, time_unix_nano) AS at,
       CASE WHEN severity_number >= 17 THEN 'error'
            WHEN severity_number >= 13 THEN 'warn'
            WHEN severity_number >= 9 THEN 'info'
            WHEN severity_number >= 1 THEN 'debug'
            ELSE 'unset' END AS level,
       count(*) AS records
FROM bifrost.logs.records
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
GROUP BY 1, 2
ORDER BY 1;
```

$3 is the existing bucketFor interval. Preserve current severity categories
and timeline behavior; do not apply the list cursor. This transcription retains
logTimelineQuery's existing bin alignment: it does not silently import
Overview's separately approved range-start origin or a new point ceiling.

The maintainer approved retaining this timeline statement ("Agree"). Use the
same selected absolute range, active facets and validated WHERE as the list and
open facets; $3 remains the existing timeline interval. Count the whole matching
range independently of list pagination. Clicking or dragging a time selection
updates the shared range and refreshes affected panels, clearing the list cursor
as for any range change. Retain the existing severity grouping. One statement,
no joins, nesting or separate read per severity. Implementation/integration and
native SQL/EXPLAIN verification remain pending.

## Agreed opened-facet SQL

The existing facet contract shows ten values plus one sentinel, ranked by
matching-record count. Keep the count meaning and null/selected-value handling.
For Service:

```sql
SELECT service_name AS value, count(*) AS n
FROM bifrost.logs.records
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
GROUP BY service_name
ORDER BY n DESC, value
LIMIT 11;
```

For severity:

```sql
SELECT severity_text AS value, count(*) AS n,
       max(severity_number) AS severity_number
FROM bifrost.logs.records
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
GROUP BY severity_text
ORDER BY n DESC, value
LIMIT 11;
```

Other supported facets use the first form with an existing allowlisted field;
never interpolate an arbitrary user-supplied column. Severity's max preserves
the existing numeric level/color interpretation; ranking remains count-first.
The same active filters, including the selected facet's predicate, apply as in
the current owner. Do not add self-excluding facets as an incidental change.
No GROUPING SETS, window ranking, nested query or tagged row decoder is needed.
The maintainer approved both concrete Service and severity statements ("Agree").
The approval includes the shared active filters and validated WHERE expression,
count-first ordering, read 11/show 10 and numeric severity interpretation. Each
opened facet issues one statement; filter changes refresh all affected panels.
Implementation and native SQL/EXPLAIN verification remain pending.

## Agreed selected-record detail SQL

The maintainer approved retaining the existing exact-record full inspector
query ("Agree"):

```sql
SELECT *
FROM bifrost.logs.records
WHERE time_unix_nano = $1::timestamptz
  AND observed_time_unix_nano = $2::timestamptz
  AND wyrd_request_id = $3;
```

The selected list row supplies all three identity values. Opening it loads
the complete stored record, including body and attributes. One on-demand
statement; no eager detail reads for list rows or reapplication of discovery
filters. Preserve detailQuery/loadRecordDetail's existing ten-record executor
ceiling and overflow, empty and permission states. Expanding the loaded body/
attributes issues no further query. Implementation/integration and native
SQL/EXPLAIN verification remain pending. No production code changed.

## Budget, loading and verification

- Two base Bifrost reads: list and timeline. Add one for each open facet, with
  no dependency between these data reads. If Service and severity are both open,
  the cost is four, not two. Opening another adds one; row count adds none.
- Preserve the existing normalized-predicate HTTP validation seam. Its request/
  statement costs must be captured separately from Bifrost data reads; do not
  describe two data queries as two total HTTP requests without checking the host.
- Reuse authenticated SvelteKit loads, URL state and hover preloading. List,
  chart and facet errors remain local; stale selections must not overwrite new
  data. No custom prefetch/cache API or eager per-row reads.
- Existing list owner tests cover equal timestamps, cursor ties and backward/
  custom-sort behavior once. Logs callers cover filter changes updating the
  list/timeline/open facets, severity counts, empty results and lazy facet reads.
- Native SQL and EXPLAIN proof remain unrun for these statements. Use the
  existing Bifrost fixture and published-file scan evidence for time/Service
  pruning. Body predicates have no newly promised full-text index. Record actual
  scan work, not a claim that LIMIT 11 bounds GROUP BY work.
- After wiring, capture statements at two result sizes through the existing
  machinery. Do not assert query text or retest the shared cursor builder here.

Source owners: packages/ui/src/lib/observe.ts::listQuery, orderKeys, beyond,
logTimelineQuery and facetsQuery; schemas.ts::SIGNALS.logs and TIES.logs.
No production code changed. The retained list, timeline, selected-record detail and two facet statements
are explicitly approved.
Native verification remains pending for all these reads.
