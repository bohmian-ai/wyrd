# Traces

Settled direction: follow the agreed OpenObserve approach. Concrete SQL approval is preserved below; migration does not reopen decisions or approve sketches.

SQL notation inherited from the research: `F` means the same resolved time
range, typed filters and validated WHERE expression before pagination. Angle
brackets are unresolved sketch placeholders, not executable or approved SQL.
An implementor must not fill these gaps with an invented query.


User journey: filtering for a Service used only in a child span still finds
its trace; clicking the trace opens its waterfall. Spans mode lists matching
spans directly. Do not add a default Root spans chip or silently turn Traces
into Spans mode.

Preserve the existing populations, making them explicit:

| View | Source and population | Proposed aggregation |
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

The root selection already owned by Binds.roots is:

```sql
SELECT <root columns>
FROM bifrost.traces.spans
WHERE <root time range> AND parent_span_id IS NULL
  AND trace_id IN (
    SELECT trace_id FROM bifrost.traces.spans WHERE F
  )
ORDER BY <existing selected order and cursor ties>
LIMIT 51
```

The nested membership predicate is earned by child-span discovery. Retain
and reuse its existing owner; omit membership when there is no non-time
filter, as today. Do not assert that this query must scan every file, that
LIMIT guarantees early termination, or that Bifrost prohibits membership.
Verify the actual physical plan and runtime pruning evidence.

Replace packed trace reads using the existing plain traceOverviewQueries
shapes: three chart reads and two whole-range reads. Propose approx_distinct
in place of their exact distinct counts; no chart-to-tile derivation.

**Budget:** 7 base reads (list, one bounded visible-ID enrichment, three
charts and two totals) + O open facets. With two default-open facets, initial
load is 9 reads. All base reads except visible-ID enrichment can start in
wave 1; enrichment is wave 2 and must not hold back the list or charts.
Existing enrichment time slack is retained, not expanded or represented as a
new completeness guarantee. Waterfall-on-open retains its existing budget.

T1 discovery behavior is approved: the selected Service may match any span,
including a child, to find its trace. This approves discovery semantics only,
not every list-summary calculation, concrete query or read budget above. Neither a new
result cache nor progressive partition walking is proposed. Bifrost excludes
result caching as a correctness dependency, not trace membership itself.


## Readiness

This page preserves the existing decisions and remaining SQL work. Where only
a query shape or algorithm is recorded, the concrete statement still needs to
be recorded and agreed here before implementation. The OpenObserve direction
is settled; completing SQL detail does not authorize redesigning the page.
