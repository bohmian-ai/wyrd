# Observe, Execution and Trace read contracts

Final read design for [the console](ui-architecture.md). These are ceilings
for the new Rust owners, pending proof. The new ceilings count product requests from an authenticated
SPA. Do not preserve the old routes, loader boundaries or SQL plans.
The same counting rules apply to [Gateway, Home, Experiments and Service charts](product-reads.md).

## Data ownership

| Store | What the server reads when a user opens an execution |
|---|---|
| [PostgreSQL](../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs#L657) | Authentication and authorization metadata, Card registry metadata and live queue metadata such as claim status, Card IDs and a result ID pointer. |
| [Bifrost](../../../../architecture/bifrost-design.md#L489) | Retained execution identity, inputs, events, checkpoints for queued work, outputs, results, verdicts and evidence. |

The result ID points to the result in Bifrost. Verify, Observe, Execution
and Trace use Bifrost for all analytical rows, charts, counts and facets.
The server checks current grants against the [recorded authorization parent](../../../../architecture/wyrd-design.md#L2797).
After queue cleanup, authorized users can still read the retained result
without loading the original Cards. Opening a Card definition requires
its own permission.

## Counting rules

Each row describes one successful uncached interaction. HTTP counts include
each product request. Browser waves count sequential dependencies. Bifrost
counts statements across all those requests. Engine waves count dependent
analytical steps along the longest path. Independent reads can start together.
Cold entry adds one session request and one preceding browser wave. Count
each request's authorization separately. No extra session or predicate
preflight. A fresh cache hit, purely visual change or cancelled-before-start
read costs zero. Record retries and explicit refreshes separately.

Use typed contracts in wyrd-spec and the [RUM page pattern](../../../../crates/wyrd-spec/src/rum.rs#L877).
The tenant comes from the authenticated route. Searches share absolute
half-open time bounds, structured filters and optional WHERE. Page inputs
add sort, direction, grouping where supported, limit and opaque cursor.
Return typed items and continuation. Default to 50 items. Use the
[Oracle outer limit](../../../../architecture/bifrost-design.md#L1442)
or equivalent bounded SQL for one lookahead row. Keep collection limits
distinct from pagination. Never issue a count solely for continuation.
Do not silently restart at page one on an empty or invalid continuation.

Rust owns the projections over canonical Bifrost SQL. Preserve authorization
before filtering or aggregating, including sensitive attributes. Keep
summary failure independent of rows and preserve per-section errors.
Exercise the same authenticated HTTP reads directly and through the SPA.
Preserve existing MCP tools without adding App operations. No SQL
fallback or new SDK requirement.

## Observe

[Sentry](https://docs.sentry.io/api/explore/query-explore-events-in-timeseries-format/)
supports multiple series per request. [OpenObserve](https://openobserve.ai/docs/reference/api/search/value/)
supports several value fields. Batch only results that refresh together.
Reuse a grouped scan when population and grouping are identical. Retain
independent error and cancellation boundaries where the UI needs them.

OpenObserve runs [log results and histograms concurrently](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/composables/useLogs/useSearchResponseHandler.ts#L82-L88)
and separates [metric discovery](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/services/metrics.ts#L7-L46)
from [range queries](https://github.com/openobserve/openobserve/blob/c534d9b44a/web/src/services/search.ts#L221-L262).
Its [trace list](https://github.com/openobserve/openobserve/blob/c534d9b44a/src/api/search/src/traces/list/mod.rs#L90-L114)
can [look up indexed ranges, recompute summaries and fetch service breakdowns](https://github.com/openobserve/openobserve/blob/c534d9b44a/src/api/search/src/traces/list/query.rs#L87-L173)
for selected IDs. Wyrd needs no service breakdown request for the current
columns. The proposed trace budget depends on computing global order in
the first statement. Verify that plan before adopting the ceiling.

| Interaction | HTTP | Browser waves | Bifrost | Engine waves |
|---|---:|---:|---:|---:|
| Overview, eight visible sections, selectors closed | 8 | 1 | 8 | 1 |
| Both Overview selector lists requested together | 1 | 1 | 2 | 1 |
| Logs, page and severity timeline | 2 | 1 | 2 | 1 |
| Log open or switch | 1 | 1 | 1 | 1 |
| Traces, page and full summary | 2 | 1 | 5 | 2 |
| Spans, page and same full summary | 2 | 1 | 4 | 1 |
| Trace page alone after paging or sorting | 1 | 1 | 2 | 2 |
| Span, log or recorded-point page alone | 1 | 1 | 1 | 1 |
| One facet, attribute name or eligible value search | 1 | 1 | 1 | 1 |
| Metric names and recorded points, no chart selected | 2 | 1 | 2 | 1 |
| Selected ungrouped numeric chart alone | 1 | 1 | 1 | 1 |
| Selected grouped chart or single-measure histogram alone | 1 | 1 | 2 | 2 |
| Selected ungrouped histogram `Percentiles` (`p50`, `p95`, `p99`, `Mean` in parallel) | 4 | 1 | 8 | 2 |
| Selected chart with individual series labels | 1 | 1 | 3 | 2 |
| Group keys or cadence, each on demand | 1 | 1 | 1 | 1 |
| Close inspector or facet, change columns, wrap lines | 0 | 0 | 0 | 0 |

- **Overview.** One typed section operation accepts a named section and
  selection. Preserve [independent delivery](../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-observe-overview-support.tsx#L9)
  of each displayed section (requests, error rate, latency, log totals,
  services, service count, failures, and trace totals when rendered). Defer
  service and environment choices to their controls. One slow section cannot
  delay its siblings. Revisit batching only if it preserves that property.
- **Logs.** Return row summaries with exact timestamp and row ID. A single
  grouped statement yields counts by interval and severity. Fetch payload
  fields only for the selected record. A deep link adds that request in
  the first wave. A span-to-logs link constrains both trace and span ID.
- **Traces and Spans.** Replace the [root-only search](../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts#L475).
  Qualify trace IDs by any matching span. Compute whole-trace start and
  duration for matching IDs before sorting and paging, including spans
  outside the window. Fetch any remaining row summaries in one batch for
  the page. Never rank a page by matching spans and reorder it locally.
  The Spans page uses one ordered selection. Share cached population
  summaries across modes when filters and requested series match.
- **Summary.** Replace [five independent plans](../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts#L1387)
  with at most three. Group matching span and error counts together.
  Compute whole-window matching span and distinct trace totals separately.
  Compute duration percentiles over qualifying traces, once per trace,
  returning bucket and overall percentiles from the same population.
  Never average bucket percentiles. Reuse the same authorized trace
  selection logic as search. Prove the full-history join prunes by trace
  identity. Statement count alone cannot establish acceptable scan cost.
- **Values.** Return bounded key/type suggestions or values, counts and
  cursor. Ten values initially. A batch of F explicitly requested facet
  fields costs at most F statements in one wave, independent of rows.
  Only omit each field's own structured selection. Do not execute a draft.
- **Metrics.** Preserve [metric identity and selection](../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts#L1251),
  units, temporality, bounds, resets and percentile semantics. Return the
  interval and typed series. Select groups first when needed, then plot
  and batch label retrieval concurrently. No matches stop after selection.
  Reuse the existing 20-series limit, top ten on overflow and 16 MiB plot
  ceiling. If refinement needs cadence first, add one preceding read.
  Opening points adds just the point page. Browser RUM and authored
  dashboards keep their existing owners and execution contracts.

## Trace detail

[OpenObserve](https://github.com/openobserve/openobserve/blob/c534d9b44a/src/api/search/src/traces/details.rs#L44-L74)
pages by start time and span ID. [Sentry](https://docs.sentry.io/api/explore/retrieve-a-trace-item/)
retrieves one exact item. Preserve [Wyrd's independent reads](../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-observe-trace.tsx#L46).

| Interaction | HTTP | Browser waves | Bifrost | Engine waves |
|---|---:|---:|---:|---:|
| Open trace without a selected span (summary, then default span detail) | 2 | 2 | 2 | 2 |
| Open with an exact span link, including a later page | 2 | 1 | 2 | 1 |
| Load More or select a different uncached span | 1 | 1 | 1 | 1 |
| Close inspector, switch waterfall/tree/graph, local zoom | 0 | 0 | 0 | 0 |

Page by trace ID with up to 10,000 span summaries and one lookahead.
Return IDs, parent, start, duration, operation, service, status, required
waterfall annotations and a match flag. Apply the incoming window and
predicate to highlighting only. Detail requires both IDs and returns the
authorized record and recorded relationships. Never fetch one record
per graph node. Use [trace ID file pruning](../../../../crates/vala/vala-bifrost-redux/src/tables/traces/spans.rs#L161).
Report partial coverage until exhausted. Keep selection across pages.
A return to fresh cached search results costs zero. A stale return uses
the applicable search budget.

## Execution

Use the existing [execution status owner](../../../../crates/wyrd/wyrd-server/src/components/verification/service.rs#L293)
as the first read. Like [GitHub Actions job inspection](https://docs.github.com/en/rest/actions/workflow-jobs#list-jobs-for-a-workflow-run),
keep the run and its paged work independently addressable. GitHub is a
precedent for the interaction. Wyrd owns the evidence and approval model.

Return lifecycle, selected verdict when visible, waits, approvals, delivery
status and trusted Verifier identity when authorized. Resolve retained
identity from Bifrost even when a queue row still exists. Use queue
state only for live coordination.
Avoid a separate client SQL query for a UID. The exact Card
read still checks its own permission. Without access, show the retained
evidence and mark the definition unavailable. Do not guess a version.

| Interaction | HTTP | Browser waves | Bifrost | Engine waves |
|---|---:|---:|---:|---:|
| Completed direct execution with definition, no optional sections | 2 | 2 | 4 | 4 |
| Claimed, running, ungrouped execution with definition and invocation page, no approvals or PR | 3 | 2 | 3 | 2 |
| Same running execution, status-only poll | 1 | 1 | 1 | 1 |
| Waiting poll with approvals, queue row present, no group, result or PR | 1 | 1 | 2 | 2 |
| One additional invocation or publication page with queue row | 1 | 1 | 2 | 2 |
| Completed direct execution, add details to loaded status | 1 | 1 | 3 | 3 |
| Selected input or one group member page, from loaded status | 1 | 1 | 1 | 1 |
| Selected drift requirement, from loaded status | 1 | 1 | 2 | 2 |
| Review association by pinned execution and pull request | 1 | 1 | 1 | 1 |
| Switch already loaded tab, pan graph, close inspector | 0 | 0 | 0 | 0 |

The first row retains the [four-statement goal](../spec.md#investigation) while
removing the route proxy. The second wave may request the exact definition
and required progress together. Direct runs have no invocation progress.
Never probe them for queue-only parts. Poll status at five seconds when
queued or running and thirty seconds when waiting. Charge any requested
visible progress page separately. Pause when hidden and stop at terminal
state. Refresh only the affected reads after an action.

### Accounting for optional work

Use these branch costs instead of applying the direct-run example to
every execution. Count each independently authorized call, including
repeated retained-state checks in different operations.

- [Retained state](../../../../crates/wyrd/wyrd-server/src/components/verification/service/inspection.rs#L556)
  costs zero checkpoint statements for an unclaimed queue row, otherwise
  one. Add one batched decision lookup when approvals exist. Without a
  queue row or checkpoint identity add one direct lookup and, only if it
  misses, one parent lookup. A queue-free non-direct path adds one
  settlement lookup. Treat these as sequential upper bounds.
- Status adds one input record if grouped or queue-free non-direct, one
  delivery read if associated with a pull request and one selected result
  read if present. Never issue a separate browser call for delivery.
  Invocation and publication pages reuse the accepted state with 200
  entries per page. No per-item lookup.
- Details and finding feedback each cost one HTTP call and their own
  retained-state path plus one selected result read. Fetch feedback only
  for a finding resolved in the report. Count report selection against
  Bifrost. Account separately for [mutable finding feedback](../../../../architecture/wyrd-design.md#L2774).
  For a completed queued PR with identity, no group or approvals, opening
  a report with a finding costs at most five HTTP calls in three browser
  waves and nine Bifrost statements in seven analytical waves. Status
  costs three, then definition, association and details cost one, one
  and two in parallel, then feedback costs two.
- Replace the [remaining SQL selections](../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/execution.ts#L116)
  with typed projections. Select an input by execution and slot. Resolve
  group members from the authorized source snapshot in one batch of up
  to 50. Return the selected drift window and up to 30 preceding results
  from the same binding. Keep the review's repository and generation
  pinned. Include parent visibility in analytical selection and reject
  unrelated identifiers. Do not export complete input maps to select a slot.
- Fetch one publication by its exact producer, attempt and name. Only a
  supported single small file adds a subsequent text preview, capped at
  65,536 bytes. Each request rechecks retained authority. For queued
  work with approvals this pair costs at most two HTTP requests, two
  browser waves, four Bifrost statements and four analytical waves plus
  the authorized file read. Explicit downloads retain the existing storage
  contract. No background object reads.

## Proof required before accepting these ceilings

Use StatementCapture to verify zero additional PostgreSQL catalog
statements on warm analytical reads. Separate existing session and
authorization work from the projection under test. The current
[execution status path](../../../../crates/wyrd/wyrd-server/src/components/verification/service/inspection.rs#L574)
checks queue metadata. When neither a queue row nor an accepted identity
exists, it looks for a direct result in Bifrost. If found,
[direct_identity](../../../../crates/wyrd/wyrd-server/src/components/verification/service/inspection.rs#L783)
resolves the Verifier and subject UIDs through the Card registry to
construct permission scopes. A missing Card can therefore hide an
existing result. Verify retained reads with queue
rows removed and the definition unavailable. Measure control-plane work
separately from Bifrost statements and never infer either from aggregate
PostgreSQL events.

Use StatementCapture with a known control at one and fifty rows. Exercise
both sides of the 10,000-span boundary, later-page selection and equal
timestamps. Check grouped metrics, two simultaneous facet requests,
empty results, denied fields, unavailable sections, late cancellation,
and queued, direct, grouped and queue-free histories. Include cross-tenant
and headless HTTP journeys. Check EXPLAIN on large fixtures for relevant
indexes, time and trace pruning, bounded sorts and no per-row scans.
Compare whole-trace order against a fixture where a short matching child
belongs to the longest trace. Reject a cheap plan that loses its parent.
