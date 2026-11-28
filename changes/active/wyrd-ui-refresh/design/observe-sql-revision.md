# Observe SQL revision

Status: exploring; revised after proposal review, 2026-11-27. This document
is a proposal, not implementation approval. The maintainer requested this
revision. No production code is changed by it. T1 service-filter discovery is
approved (maintainer: "agree"). The original M1 reset/difference behavior was
agreed; the requested OpenObserve-style rolling-rate SQL is now concrete and
verified for final review. Concrete queries and other behavior changes still
require page-by-page approval.

## Outcome and scope

A user selects a range, Service, environment, facet or WHERE expression.
The list, charts, totals and open facets refresh under that same selection.
The list can render while supporting panels load. Each query is readable,
time-bounded and has a row-independent statement budget.

This remains inside closeout task 2, Observe and verification pages. There
are still exactly three closeout tasks. The six steps below are implementation
steps within that task, not six new tasks.

## Authority and constraints

- Keep the approved Overview populations in closeout-handoff §1a: root spans
  for tiles/charts and each Service's entry spans for its table row. Overview
  does not use child-span trace membership.
- Keep A3: no UI deduplication, including charts, totals and Recent failures.
  The Bifrost batch fence absorbs identical export retries within its receipt
  retention; it is not permanent uniqueness of arbitrary re-exported spans.
- Keep Q5: every read uses the viewer's grants.
- Keep A6: no new table, storage mechanism, engine change or public contract
  without approval.
- Use plain DataFusion SQL; no server metric functions, custom UDFs or browser
  metric mathematics. Earlier recommendations for server functions and UDFs
  are withdrawn.
- Delete GROUPING SETS, tagged result rows and CASE-selected result shapes.
  A numeric reset expression or window is not automatically approved by calling
  it plain SQL: each must earn its place in the proposed metric computation.
- Keep existing behavior unless its change is explicitly approved. Missing
  behavior in a mock is not permission to delete a live capability.

Owners: `packages/ui/src/lib/observe.ts`, its existing schemas/components and
`src/lib/server/support.ts`. Architecture authority is
[architecture/bifrost-design.md](../../../../architecture/bifrost-design.md).

## What is wrong with the old proposal

1. A root-only Service filter changed trace discovery, rather than merely
   simplifying SQL. T1 now records approval to retain trace membership.
2. Discarding a histogram's overflow count changes the population used for its
   percentile. Zipped UNNEST support does not make that calculation correct.
3. Comparing counter values alone misses a restart whose new value exceeds
   the previous value. Recorded start time must participate.
4. LIMIT 961 bounds rows, not 20 groups or complete timelines.
5. Approximate aggregates have bounded state per group, not bounded total
   query memory. Group cardinality, scanning and window sorting still cost.
6. Deleting shared helpers before replacing their callers cannot leave each
   implementation step green.

## Read rules — proposed changes require approval

1. Use the table's partition time column and a half-open range. Bind selected
   stamped columns directly where their semantics permit it. Bloom pruning
   depends on the table's declared columns and file contents; an arbitrary
   WHERE expression is not guaranteed to prune files.
2. Prefer approximate span percentiles and distinct trace counts for these
   analytical panels. This changes accuracy and is a proposal, not an already
   settled requirement. Approximate results must be described accurately in
   the UI and tested with a justified tolerance.
3. Keep bounded lists and facet output. Chart buckets must be anchored/sized
   so the selected half-open range intersects at most 48 buckets; nominal
   width alone does not guarantee this for an unaligned date_bin origin.
4. Use separate plain reads for separate panels and one GROUP BY per opened
   facet. Independent panels can have different documented populations; they
   share the selection, not necessarily the same aggregation grain.
5. On a selection change, refresh every visible panel and open facet. Closed
   facets load when opened using the current selection. Clear or visibly mark
   old data while loading, cancel obsolete requests where supported and reject
   stale responses. A response from selection A must not replace selection B.

LIMIT bounds output, not scanning or aggregation cardinality. Approximation,
pruning and lazy loading improve cost; none proves interactive performance at
terabyte scale. No synthetic load or benchmark is added without a request.

## Page SQL — moved to closeout-001-sql

The per-page source of truth is now:

- [Overview](closeout-001-sql/observe/overview.md)
- [Traces](closeout-001-sql/observe/traces.md)
- [Logs](closeout-001-sql/observe/logs.md)
- [Metrics](closeout-001-sql/observe/metrics.md)
- [Dashboards](closeout-001-sql/observe/dashboards.md)

The following sections retain cross-page research and evidence only. They do
not override the page contracts or approve unresolved query sketches.

## Independent loading and selection consistency

Reuse the existing support routes/loaders and panel state components. Return
separate SvelteKit promises for initial panel loads and remove hidden aggregate
awaits inside supporting loaders. Client filter changes must also expose panels
independently; changing SSR alone is insufficient. Handle each read's error at
its panel, including rejected streamed promises.

The resolved time range, filters and validated WHERE are one selection for
all reads. Pagination affects only the list; totals/charts/facets use the full
selected range. A facet-open request uses that current selection. Closing and
reopening a facet without a selection change may reuse its current result;
a selection change invalidates it. Use the host's existing request lifecycle
rather than inventing a new global state or cache system.

## Implementation sequence — after each affected page/query is approved

1. **Shared facets and stat reads.** Replace packed facet and stat reads with
   plain reads and connect their callers. Lazy facets need an approved default
   open set, per-facet state and selection invalidation in this same step.
   Preserve Binds.roots while Traces or stat callers need it; delete wholeRows
   only after its final caller is migrated. Verify facet contents and stat
   values, not SQL text. Test one shared filter/invalidation owner once.
2. **Traces, after concrete query approval (T1 discovery approved).** Retain membership;
   replace packed chart/totals queries with the five plain reads. Keep list,
   bounded enrichment and waterfall behavior. Test child-only Service matches,
   chart/total populations and pagination. Delete only unused helpers.
3. **Logs.** Verify list, timeline and lazy facets together, including combined
   WHERE/facet changes. No list/timeline SQL rewrite is needed merely to claim
   this step. Exercise body-filter correctness and document its scan limits.
4. **Metrics, after M1 and concrete metric queries are approved.** Implement
   one retained metric flow at a time, including group selection, exact integer
   increases, output identity and labels. Check resets both below and above
   the previous value, range edges, gaps, bucket crossings, unequal sampling,
   delta sums, overflow, zero-count histograms and changed bucket layouts.
   Cover existing aggregation/apart behavior and sparse groups (>20 groups
   with one point each); never truncate a retained group's timeline.
5. **Overview, after approximation approval.** Replace exact percentiles only.
   Keep all nine reads and approved populations; verify percentile accuracy
   and existing journeys. No dedup or attribution redesign.
6. **Independent panel completion.** Finish SSR and client-navigation streaming
   through the same supporting loaders. Hold one read and show that the list
   and other panels complete; reverse two filter-response orders and prove
   the old result cannot overwrite the new selection. Carry state/error
   behavior introduced in step 1 through this flow.

Each step leaves callers connected, typechecks and passes its focused checks
before the next. Reconcile spec/read budgets after decisions and before their
implementation, rather than changing behavior and documenting it afterwards.

## Verification and evidence

- Run mise run ui:check for changed UI code and the owning focused native and
  journey tests. Run the browser journey for the affected page; do not repeat
  all four page walks after unrelated steps.
- Capture statements at two row counts (for example 1 and 50) for each changed
  page/read budget. Lazy facets additionally prove zero reads while closed
  and one field read on open. Avoid re-testing shared query machinery in every
  caller or pinning SQL syntax and placeholder positions.
- Use representative seeded files/partitions and EXPLAIN to inspect intended
  pruning and physical operators. Assert actual scan/pruning counters through
  existing execution evidence where available to prove files were skipped.
  A predicate appearing in EXPLAIN alone does not prove skipped files, bounded
  runtime memory or terabyte-scale latency. Do not add a diagnostic API.
- For grouped aggregates/window queries, record the remaining scan/cardinality
  cost honestly. Keep time/grant bounds and errors; no silent partial results.
- No benchmark or synthetic host load is authorized by this plan.

## Evidence and next decision

Local owners: observe.ts::{Binds.roots, traceOverviewQueries, metricBinds,
metricQueries, seriesLabelsQuery}, src/lib/server/support.ts::observeSupport.
The amended Overview ruling is closeout-handoff §1a; A3 remains unchanged.

Pinned OpenObserve source at local revision 69bd367d9 supports the patterns:
`src/api/search/src/traces/mod.rs` groups matching spans by trace_id;
`src/api/search/src/search/mod.rs` issues field-value GROUP BY queries;
`web/src/composables/fieldValueStore.ts` documents expansion-triggered values.
These are evidence for the patterns, not proof that Wyrd has equivalent cost
or that OpenObserve's cache is necessary for correctness.

Primary metric references:
[OpenTelemetry data model](https://opentelemetry.io/docs/specs/otel/metrics/data-model/),
[Prometheus histogram quantiles](https://prometheus.io/docs/prometheus/latest/querying/functions/#histogram_quantile),
[DataFusion aggregate functions](https://datafusion.apache.org/user-guide/sql/aggregate_functions.html).

**T1 approved:** the maintainer agreed that filtering for a Service finds
traces containing that Service anywhere, including child spans. Overview is
unchanged. No additional trace-summary behavior or SQL is approved by that
agreement.

**Next: M1 final review, then its implementation.** The maintainer requested
that this be the last design step before counter implementation. The
[concrete rate handoff](observe-counter-rate.md) and native comparison are now
complete. No production change is made by recording the proposal.
