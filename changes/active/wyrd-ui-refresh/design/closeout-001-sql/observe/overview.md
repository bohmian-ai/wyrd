# Observe overview

Settled direction: follow the agreed OpenObserve approach. Concrete SQL approval is preserved below; migration does not reopen decisions or approve sketches.

SQL notation inherited from the research: `F` means the same resolved time
range, typed filters and validated WHERE expression before pagination. Angle
brackets are unresolved sketch placeholders, not executable or approved SQL.
An implementor must not fill these gaps with an invented query.

## Agreed and implemented

### Observe Overview: smaller layout, plain reads (maintainer: "agree")
Compared against OpenObserve (`web/src/views/OverviewTab.vue`,
`web/src/plugins/traces/ServicesCatalog.vue`), whose service list is one
`GROUP BY service_name` over raw spans, traces only, with no charts.

- **Kept:**
  - the stat tiles: requests, error rate, p95, error logs and traced services;
  - the three trend charts, each its own panel;
  - the Services table;
  - Recent failures.
- **Removed from the page:**
  - the Signal coverage panel and its Delayed/stopped logic (the fixed 15-minute lag);
  - the "through HH:MM" detail;
  - the population paragraph;
  - Service descriptions and the Card read behind them;
  - the logs-only and metrics-only rows, and the Error logs and Last signal columns.

  The Services table is traces-only: requests, errors, error rate and p95, with Traces and Logs links.
- **Partial badge and note:** removed earlier in the same session ("follow what others do").
- **Population (amends D1):**
  - The tiles and charts count root spans (`parent_span_id IS NULL`) under the selection's WHERE.
  - Each Service row counts that Service's own **entry spans**: `kind IN (2, 5) OR parent_span_id IS NULL`, that is OTLP server and consumer spans plus the roots it starts. This is the Datadog/Grafana practice.
  - So a Service row's requests no longer sum to the tenant total, and "every figure sums the same rows" no longer holds for the table.
  - Trace-membership attribution (`trace_id IN (SELECT …)`) is gone from the Overview.
- **Reads:** one wave of 9 plain Bifrost reads, with no Card read and no per-row read (`packages/ui/src/lib/observe.ts`, `overviewQueries` and `loadObserveOverview`):
  - the three charts, each answered by its own portable SQL, which is also its `executed`;
  - whole-range root totals;
  - log totals;
  - Services grouped by `service_name, service_version, deployment_environment`, `LIMIT 201`;
  - failed roots, `LIMIT 6`;
  - `SELECT DISTINCT` Service choices and environment choices, each `LIMIT 201`, over the whole range.
- **Deleted:**
  - span dedup (`rootsOf`; per A3, the seed now re-sends the identical export, which the batch fence absorbs);
  - GROUPING SETS, the `selected` flags, `flagged()` decoding, and the per-signal choice reads;
  - the greedy Card pages;
  - the `name_version` Card filter field and its test (`crates/wyrd/wyrd-sql/src/queries/cards/field_resolver.rs`), whose only caller this was.

## Remaining proposal


Keep the implemented layout and all nine existing reads: three charts, root
totals, log totals, Service rows, Recent failures and two selector reads.
Only propose replacing exact latency percentiles with approximate percentiles.
Do not restore UI dedup or change Service attribution.

Use the whole-range population for tile percentiles, never averages of chart
percentiles. Retain output bounds of 201 Service/selector rows and six Recent
failures. Approximation tests must protect accuracy, not assume t-digest is
always exact for a small seed or merely rename a test to make it pass.


## Readiness

This page preserves the existing decisions and remaining SQL work. Where only
a query shape or algorithm is recorded, the concrete statement still needs to
be recorded and agreed here before implementation. The OpenObserve direction
is settled; completing SQL detail does not authorize redesigning the page.
