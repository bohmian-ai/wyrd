# Service detail

Route: /t/:tenant/cards/detail?kind=Service&name=...&version=...&uid=...
Status: page read/design contract agreed; implementation and verification pending.
No production changes. This file owns Service page SQL as it is settled; implement the agreed contracts below, not the superseded packed queries
described as current implementation evidence.

## Journey and current reads

Open an exact Service version, inspect its declared components and verification
bindings, investigate recent evidence, or select Charts, Versions or YAML.
Overview evidence currently uses one resolved last-six-hours range.

| View | Current source/owner | Inspection |
|---|---|---|
| Exact Card/header, metadata, declared graph/bindings, YAML | cards.get_by_ref, shared by readCard in the load context | Already one shared read, not one per panel/component |
| Header version choices / Versions tab | listVersions → up to five sequential cards.list pages of 100, then browser semantic sorting | Replace with the approved SemVer-descending cursor owner below |
| Relationships | Existing paginated relationship owners | Review separately; exact Card refs already returned must be reused |
| Needs attention / subject verdicts / binding verdicts | overview.ts::readVerification over verification.results | Currently nested GROUPING SETS with decoder flags; rejected foundation |
| Signals and By component span figures | readServiceTelemetry over traces.spans, workload_card_uid scope | Currently packed whole/subject grouping sets |
| Error logs | readServiceTelemetry over logs | Already one plain whole-range aggregate |
| Gateway calls/tokens/currency costs | readServiceTelemetry over gateway.calls | Currently usage UNNEST plus multiple grouping sets; inspect each consumer before replacement |
| Verifier labels absent from declared bindings | overview.ts::nameVerifiers | Current cards.list UID filter; inspect reuse of existing cards.lookup |
| Charts tab | Existing server dashboard execution with Service selection | Review separately; do not execute on Overview |

Owners: src/routes/t/[tenantKey]/cards/detail/+page.server.ts, +page.svelte,
ServiceOverview.svelte and ServiceDeclared.svelte; src/lib/service-host.ts;
src/lib/overview.ts; packages/ui/src/lib/cards.ts and loaders.ts, all under
crates/wyrd/wyrd-server/wyrd-ui.

## Agreed exact Card read

```ts
{ op: 'cards.get_by_ref', card_ref: { kind: 'Service', name, version, uid } }
```

Approved by the maintainer ("Agree"): use the existing readCard owner, which
already shares the request across panels
using the current load context. Reuse its returned Card/spec/server-derived
relationships for metadata, description, declared components, verification
bindings and YAML. No new cache, duplicate loader or per-component Card read.

Require the exact URL reference. An invalid reference makes no read. Missing
or unreadable Card stops dependent page reads; never substitute latest.
The API owns registry resolution, hydration, authorization and server-derived
relationships. Do not replace it with browser Bifrost SQL or a second registry
query. This operation is a UI read, not a claim of one internal SQL statement.

Navigation follows the [shared SvelteKit policy](../README.md#sveltekit-loading-and-hover-preloading):
real links preload the exact destination. Load only the selected tab's content.
Independent evidence panels must not be held behind unrelated version paging.

## Agreed version navigation behavior

Current listVersions issues up to five sequential cards.list requests of 100
rows each, in created_at/card_uid ascending order. It sorts only those at most
500 rows by semantic version in the browser. When a family has more than 500
versions, the claimed newest version can therefore be missing.

The existing /cards/{kind}/{name}/versions API is not a bounded replacement:
it returns all version strings, has no cursor, and its SQL numeric-triple plus
prerelease-boolean order does not fully compare prerelease identifiers.
Do not switch to it and claim the problem is solved.

Approved by the maintainer ("Agree. Version table should be sorted by semver
highest and use pagination"):

- Keep version navigation in descending semantic version order, prereleases
  included, instead of changing to registration order.
- A version chooser loads one 50-row page when opened; additional choices use
  standard cursor pages. The selected exact version is always shown, even if
  outside that page.
- The Versions tab uses the same server ordering and paginated source; do not
  fetch 500 versions to sort locally or label a truncated subset as newest.
- The ordinary Service header/Overview does not wait for a version-history
  crawl. Keep existing hover navigation for exact version links.

The generated ordering column/index and keyset SQL are now approved below.
The typed list API extension is also approved below. Existing numeric version columns alone do not implement complete
prerelease precedence. This is the previously recorded semantic-order question,
not permission to add a second sorting contract or silently drop prereleases.
Extend an existing list owner; do not invent a frontend ranking cache or a new
workflow. The same owner is used by other Card headers, whose behavior must
remain explicit when the shared implementation is changed.

## Agreed version SQL and schema

Approved by the maintainer ("Agree"): one database-generated version_precedence
column, an immutable precedence function, one family-order index and plain
keyset SQL with UID ties. The preceding approval also fixes highest SemVer
first, prerelease correctness and build metadata excluded from precedence.
The earlier Q2 draft identified the same candidate; approval is recorded here,
not inferred from that draft.

Add one generated column and its page index through a new migration:

```sql
ALTER TABLE wyrd.cards
ADD COLUMN version_precedence bytea
GENERATED ALWAYS AS (wyrd.semver_precedence(version)) STORED;

CREATE INDEX cards_family_version_page
ON wyrd.cards
  (data_tenant_id, kind, name, version_precedence DESC, card_uid DESC)
WHERE status <> 'deleted';
```

wyrd.semver_precedence is the approved new immutable database function, not an
existing PostgreSQL function or extension. Generation computes existing rows
and future inserts from the immutable version string, so there is no separately
mutable key or Rust-writer/backfill job. It is read-order support, not a new
Card identity, public Card field, metric function or Bifrost projection.

The private byte representation to verify during implementation is:
major/minor/patch as unsigned fixed-width big-endian bytes; stable tag 0x02 or
prerelease tag 0x01; each prerelease identifier tagged numeric 0x01 followed by
a fixed-width digit length and ASCII digits, or text 0x02 followed by ASCII and
NUL; identifier list ends with 0x00. Build metadata is excluded. Numeric length
uses eight unsigned big-endian bytes, avoiding integer parsing of arbitrarily
long numeric prerelease identifiers. Core fields use eight bytes each, within
the range already accepted by existing registry numeric columns. The database
function receives existing validated version strings; validate the encoding
against the canonical SemVer comparison in tests rather than shipping another
public parser. No version length restriction or truncating index key is implied.
Existing index-entry constraints must be considered before finalizing this
representation for unusually long stored versions; the scheme is not yet
runtime-proven. The encoding is private implementation detail of the approved
precedence column; prove it before relying on the SQL order.

First page uses the same agreed summary projection as Cards overview (including
Service description), plus the private precedence key for cursor creation:

```sql
SELECT card_uid, kind, name, version, spec_hash, artifact_hash,
       CASE WHEN kind = 'Service'
                  AND jsonb_typeof(spec -> 'description') = 'string'
            THEN spec ->> 'description' END AS description,
       status, created_at, updated_at, version_precedence
FROM wyrd.cards
WHERE kind = $1 AND name = $2 AND status <> 'deleted'
  /* existing caller-readable version scopes */
ORDER BY version_precedence DESC, card_uid DESC
LIMIT 51;
```

Next page adds this before ORDER BY:

```sql
AND (version_precedence, card_uid) < ($3::bytea, $4::uuid)
```

Read 51/show 50. Card UID provides a deterministic tie for versions with equal
SemVer precedence, including build-only differences. Do not sort builds as
higher semantic versions. Permission predicates apply before LIMIT; the cursor
key remains opaque/internal rather than extending public CardSummary.

## Agreed existing list API extension

Approved by the maintainer ("agree"): add optional order to ListCardsRequest,
using a typed enum:
registration_asc (the existing default) or version_desc. The selected Service
family requests:

```ts
cards.list({
  kind: 'Service', name,
  order: 'version_desc',
  include_prerelease: true,
  limit: 50,
  cursor: next_cursor ?? null
})
```

Require exact kind and name for version_desc, matching the approved family
index. Keep every existing filter/visibility/lifecycle rule. Missing order
retains the exact current registration-order behavior and registration cursor
format; do not change Cards overview or unrelated SDK callers.

Response stays ListCardsResponse { items: CardSummary[], next_cursor }.
The server encodes a version-order cursor containing mode, precedence bytes
and Card UID. Caller treats it as opaque. Read 51/show 50 and build continuation
from the last displayed row, not the probe row. Reject a cursor for a different
order using the existing validation/error contract; changing family/filter/order
restarts pagination. No custom client sorting or full-history fetch.

Reuse the registry SQL/permission/summary owner and expose the typed option
through the existing HTTP and SDK/list surfaces. Keep server-only cursor bytes
out of CardSummary. Do not add another endpoint or change the separate unpaged
versions route as an incidental UI fix. Per requested version page: one list
operation, one bounded page SELECT plus existing transaction/timeout/auth
mechanics; no statements or sequential waves per version.

The same read supplies the opened chooser and Versions tab, retaining the
approved exact-selected-version display and hover-link policy. Concrete UI
URL cursor spelling is implementation-owned under existing conventions.
The API extension is approved; implementation and verification remain pending.

Verify numeric order (2/10), stable vs prerelease, numeric/text prerelease
identifiers and prefixes, and equal-precedence build ties using the existing
SemVer owner as reference. Capture 1/50-row budgets and tenant-scoped EXPLAIN
for the bounded family page. No new test harness or benchmark.

Sources: [SemVer precedence](https://semver.org/#spec-item-11), existing
wyrd-semver VersionBlock, and registry migrations/version_query.rs inspected
in this pass. No physical-plan or migration runtime proof is claimed yet.

## Agreed relationship reads

Approved by the maintainer ("Agree"): keep the existing Relationships flow
with returned outbound refs and one bounded inbound read.

The Relationships panel shows two directions:

- Outbound: what this exact Service references, already returned in its Card's
  server-derived relationships.outbound_refs. No extra read.
- Inbound: readable Cards referencing this exact Service, from one standard
  50-row cards.related page, with the existing opaque cursor.

```ts
{
  op: 'cards.related',
  card_ref: exactServiceRef,
  direction: 'inbound',
  cursor: cursor ?? null
}
```

Keep the current readRelated/loadRelationshipList owners. Do not fetch each
related Card or request include_spec/include_inbound for this panel. The current
server owner reads an exact visible root, then its indexed incoming edge range,
joins each related live Card inside the same statement, applies visibility before
LIMIT, and returns summaries in kind/name/version/UID order. Those stored edge
keys serve navigation, not the semantic-version order of the Versions table.
No result count or per-row API hydration is needed. Hovering a specific link
can preload that related Card's detail page; rendering the panel cannot.

The root is already readable before this dependent request. Existing server
root/readability checks still apply: reuse that owner rather than skipping the
API's trust boundary. SQL owner is
crates/wyrd/wyrd-sql/src/queries/cards/lookup.rs::related_statement,
through server components/cards/lookup.rs. Its root CTE exists to resolve an
exact readable Card within the single authorized page statement, not to pack
multiple UI panels. Preserve its indexed edge pagination, cursor/visibility
and absence behavior. Current full CardRow projections within lookup/related
are a separate shared-owner payload opportunity; approving this page read does
not silently authorize rewriting other callers or dropping Service descriptions.

## Agreed Overview/Charts distinction and removable starters

Maintainer agreed the following product correction after asking what Signals
and Charts mean. Signals is currently a fixed Overview tile strip, not another
storage source. Charts currently mixes read-only built-ins with authored/saved
charts. That fixed content assumes HTTP/model workloads without justification.

- Remove the fixed runtime Signals tiles from Overview. Keep declaration, components and verification bindings as its common foundation;
  recorded execution evidence is reached through the agreed filtered Verify link. This ruling does not silently resolve the separately
  pending By component telemetry table.
- Charts is the Service's configurable chart surface, retaining explicitly
  declared/saved charts. No universal model/token/cost chart or request label.
- Maintainer additionally requires a few included starter charts suitable for
  observable/verifiable Services. Users can delete them. They must not remain
  a separate read-only built-in region; deletion must survive navigation/reload,
  and the page must not silently restore removed starters.
- Starter selection is approved below; exact source/population/SQL still require
  review.
  Observable does not guarantee every telemetry type; absent evidence must be
  an honest no-data state, not invented zero health or a configuration error.
  No model/HTTP assumptions and no automatic chart per discovered metric name.

### Agreed Grafana-style starter set

Approved by the maintainer ("Agree"): four removable starters, operation rate,
operation error rate, p50/p95/p99 operation duration and verification outcomes.
The maintainer requested common engineering charts comparable to Grafana. Grafana's
Service overview uses Rate, Errors and Duration (RED), plus optional duration
heatmaps and dependency views. Recommend RED plus Wyrd verification:

| Starter | User question | Proposed measure |
|---|---|---|
| Operation rate | Has demand increased or stopped? | Service operations per second; choose and name the trace operation population explicitly before SQL |
| Operation error rate | What share of that work fails? | Failed operations divided by all operations in the same population, percent |
| Operation duration | Has that work become slower? | p50/p95/p99 duration of the same operations, milliseconds |
| Verification outcomes | Does observed behavior meet declared expectations? | Accepted result counts by passed/failed/inconclusive over time |

The first three must use the same explicitly chosen operation population;
all-span error rates cannot be mixed with root-only duration and described as
one RED population. HTTP requests, worker jobs and agent runs are examples of
operations, not assumptions inferred from every span. Settle source/population
and exact SQL after agreeing the chart inventory. These are removable starters,
not new fixed Signals tiles. No HTTP/model-specific defaults are proposed.

CPU/memory utilization, queue depth/saturation, dependencies, model token/cost
and business measures are useful optional charts when the Service exports those
measurements. They are not guaranteed common Card fields; do not invent data or
automatically add a chart per metric name. No heatmap/dependency chart is needed
by default to satisfy the requested small starter set.

A Service without the required telemetry/results shows honest no data. Use
existing saved/declared chart customization; no product chart was added or
removed during this research. The four-chart inventory is approved. Exact operation population, chart SQL
and customization persistence mechanics remain to settle.

Reference: [Grafana Service overview](https://grafana.com/docs/grafana-cloud/observe-and-act/monitor-applications/application-observability-kg/service-detail/service-overview/).
This supports the RED inventory; adding verification outcomes and using generic
operation labels are Wyrd recommendations, not claims about Grafana behavior.

### Agreed aggregate Service chart scope

Maintainer correction: "No we should use service_name. The charts should reflect
the aggregate service." The exact-Card-UID default chart proposal is rejected.
The Service Card version still controls declaration/version inspection, but the
Service charts aggregate recorded activity by service_name across versions.
Do not inject service_version, workload_card_uid or component UID restrictions
that silently reduce these charts to the selected Card release. Preserve the
selected time range, explicit user filters and viewer/tenant authorization.
No implicit environment selection was approved by this correction; an explicit
environment filter applies uniformly when selected.

```sql
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND service_name = $4
```

$4 is the page's selected recorded service_name; $3 is the shared chart bucket.
Use corresponding time columns and the recorded service_name for other chart
sources, including the accepted verification source. Do not infer scope by
reading every Service version or expanding all component IDs.

Inspection confirms analytics service.rs::population currently resolves
ExecutionSelections.scope.service_uid into an exact UID/component population.
The existing Service page passes scopedSelections(range, selection.service.uid).
Updating only the chart SQL would leave that narrower restriction in place.
The implementation must reconcile aggregate-name execution with the existing
server-owned query authorization/scope mechanism before the chart is complete;
no bypassing grants or merely deleting a security check. The agreed aggregate
family-dashboard and SQL-owned-time sections below define typed scope/parameter
wiring and authored-chart behavior.

### Aggregate execution wiring — inspected

The maintainer reaffirmed that charts aggregate service_name across all versions.
Existing ExecutionSelections already has service: Option<String>, and the
existing typed ParameterBinding::Service binds it. Reuse those owners rather
than inventing another service-name input or scope enum. Bind positions for
starter SQL are range_start, range_end, bucket, service ($1 through $4).

Current execute_dashboard_definition requires exact scope when family=true and
loads the family dashboard through the resolved exact population. Aggregate
family dashboard access/selection must therefore be adapted in that owner,
preserving ordinary asset/Card/data authorization while using the existing
service name and family lookup. The approved aggregate family execution below
assigns this to the existing analytics population owner. Service selection alone
is a binding value, not an authorization grant or an automatic row filter for
arbitrary SQL. Starter SQL includes its name predicate;
user-authored filters remain authored, and shared execution must not silently
add a selected-version population to aggregate Service charts.

### Agreed operation-rate query

Approved by the maintainer ("Agree"): one plain count-per-bucket read over
service_name across versions, server/consumer spans plus roots, divided by
bucket seconds. Use common resolved range/explicit filters and range-start bins.

```sql
SELECT date_bin($3::interval, start_time_unix_nano,
                $1::timestamptz) AS at,
       count(*) / EXTRACT(EPOCH FROM $3::interval) AS operations_per_second
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND service_name = $4
  AND (kind IN (2, 5) OR parent_span_id IS NULL)
  /* same bound explicit environment/other chart filters */
GROUP BY 1
ORDER BY at;
```

One count per bucket, divided by its duration in seconds. Preserve the existing
Service Charts relative ranges (15m, 1h, 6h, 24h, 7d) and shared analytics bucket
selection. Those range widths divide into their selected bucket widths; anchor
bins to range start so no partial epoch-aligned bucket is introduced. Reuse the
existing at-most-200-points-per-series chart bucket owner; do not add Verify's
separate 48-bucket rule here. Empty observed intervals do not prove zero traffic;
retain honest no-data rendering. No new metric counter or browser division.
This concrete rate SQL and operation population are approved; implementation
and runtime verification remain pending.

### Agreed operation population for runtime starter charts

The entry-span rule is now approved with the operation-rate query:
(kind IN (2, 5) OR parent_span_id IS NULL). Server and consumer spans represent
inbound work; roots cover other traced top-level operations. If kept, use these
same rows for rate, error numerator/denominator and duration percentiles, with
status_code = 2 as the recorded error marker. Its approval is the explicit operation-rate agreement, not inferred from
the earlier service-name correction. No sampled-traffic extrapolation is proposed.

### Agreed operation error-rate query

Approved by the maintainer ("Agree"): one percent-per-bucket read with the
same operations, service_name, range and filters as operation rate.

```sql
SELECT date_bin($3::interval, start_time_unix_nano,
                $1::timestamptz) AS at,
       100.0 * count(*) FILTER (WHERE status_code = 2)
         / NULLIF(count(*), 0) AS error_rate_percent
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND service_name = $4
  AND (kind IN (2, 5) OR parent_span_id IS NULL)
  /* same bound explicit environment/other chart filters */
GROUP BY 1
ORDER BY at;
```

Use precisely the approved operation-rate population and range-start buckets.
The numerator counts recorded OTLP ERROR status, the denominator all matching
operations; UNSET is not inferred to be ERROR. Return percent from SQL, not a
browser aggregation. One statement, at most the existing chart bucket ceiling;
no inferred successful traffic when there is no evidence. This query is approved; implementation and runtime verification remain pending.

### Agreed operation-duration query

Approved by the maintainer ("Agree"): one query returns p50/p95/p99 using
approximate percentiles, the shared operation population and millisecond output.

```sql
SELECT date_bin($3::interval, start_time_unix_nano,
                $1::timestamptz) AS at,
       approx_percentile_cont(duration_nano, 0.50) / 1e6 AS p50_ms,
       approx_percentile_cont(duration_nano, 0.95) / 1e6 AS p95_ms,
       approx_percentile_cont(duration_nano, 0.99) / 1e6 AS p99_ms
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND service_name = $4
  AND (kind IN (2, 5) OR parent_span_id IS NULL)
  /* same bound explicit environment/other chart filters */
GROUP BY 1
ORDER BY at;
```

One statement returns all three series in milliseconds; approximate aggregates
follow the settled Observe direction rather than retaining every duration for
exact percentile_cont. The three runtime charts share the operation population,
range, bins and filters, not one packed chart-result query. The browser renders
the returned percentiles; it does not average bucket percentiles into totals.
Missing evidence remains no data. Concrete SQL is agreed; native DataFusion execution/plan verification
remains required.

### Agreed verification-outcomes query — complete statement

Approved by the maintainer ("Agree") after reviewing the complete statement,
shared-owner reuse and SQL-owned time predicates. The maintainer requested
expansion after the earlier SELECT hid its source behind an undefined alias. The complete
statement below uses the three actual tables and defines every intermediate
name. No table/projection named executions is assumed.

```sql
WITH candidate_results AS (
  SELECT r.execution_id, r.result_id, r.ended_at, r.verdict, i.origin
  FROM bifrost.verification.results r
  JOIN bifrost.verification.execution_inputs i
    ON i.execution_id = r.execution_id
  WHERE r.ended_at >= $1::timestamptz
    AND r.ended_at < $2::timestamptz
    AND i.service_name = $4
), accepted_checkpoint AS (
  SELECT execution_id,
         last_value(value -> 'terminal' ->> 'result_id'
                    ORDER BY sequence, event_id) AS result_id
  FROM bifrost.verification.execution_events
  WHERE event = 'checkpoint'
    AND execution_id IN (
      SELECT execution_id FROM candidate_results
    )
  GROUP BY execution_id
)
SELECT date_bin($3::interval, r.ended_at, $1::timestamptz) AS at,
       r.verdict, count(*) AS executions
FROM candidate_results r
LEFT JOIN accepted_checkpoint c
  ON c.execution_id = r.execution_id
WHERE r.origin = 'direct' OR r.result_id = c.result_id
GROUP BY 1, 2
ORDER BY at, r.verdict;
```

Parameters: $1 selected range start, $2 exclusive range end, $3 chart bucket
interval, $4 recorded service_name across all versions. With no additional
filters, this is the full statement. When an explicit shared environment or
other supported execution-dimension filter is selected, add its bound predicate
to candidate_results against i; do not drop it from one chart or apply it after
aggregation. No service_version/Card UID predicate is implicit.

Why the two intermediate relations exist:

- candidate_results bounds the result scan by finish time and Service name.
  The input join supplies recorded Service attribution and direct/queued origin;
  no input-recorded-time window excludes long-running executions.
- accepted_checkpoint selects the latest retained checkpoint only for IDs
  with a candidate result. The IN predicate restricts checkpoint identities;
  it avoids reducing every execution's history for this one chart. It does not
  assert unmeasured partition/scan pruning or zero CTE re-evaluation cost.
- The final aggregate counts a queued result only when that checkpoint names
  it. Direct results use their existing no-checkpoint path. This is accepted
  result selection, not max(result ended_at), result-ID ordering or a second
  lifecycle reducer. Missing/unselected results do not become failed outcomes.

All stages are one Bifrost statement, with one chart output shape and no tagged
panels or per-execution calls. The candidate/selected-result composition must be
provided by the existing execution-source owner during implementation; do not
copy checkpoint-selection logic into service-charts.ts. Status aggregation and
payload outputs are omitted because this chart does not consume them.

The nested identity predicate and checkpoint aggregate serve the demonstrated
accepted-result rule and bounded candidate scope. They are not optional UI
packing. No artificial event-time lookback is introduced. Actual grants/deadlines
still bound query work; the output bucket limit does not bound candidate count.

Source-checked against schemas.ts::EXECUTIONS and InputResolver.latest_state /
direct. Native DataFusion syntax, permission behavior and plans still need
verification; this research does not claim runtime execution. Focused tests must
cover selected vs orphan retry results, direct executions, cross-version name
aggregation, same-filter counts and an execution admitted before the range but
completed within it. No new table, verifier API, PR dependency or browser math.

### Agreed execution-selection reuse

Approved by the maintainer ("Agree") after asking whether accepted-result
selection should be a reusable UDF: reuse/extend the existing shared execution
SQL owner, not
implementing a custom query-engine function. It owns identity/checkpoint/direct
selection once; callers supply scope/time mode and their projection/aggregate.
The Service chart then adds only completion buckets and verdict counts. Verify
list/detail/PR set reads reuse that same selection owner. Expanded SQL and binds
remain visible in Open in Query; the complete statement above remains the
reviewable SQL contract rather than hidden per-page reducers.

A scalar UDF evaluates values; representing this multi-table relation as a
DataFusion table function requires a TableProvider. That is additional engine,
planning/catalog and permission integration without a demonstrated calculation
that SQL cannot express. No new UDF, UDTF, durable view/table or API is proposed.
Use one owner-level behavioral test set for selected/orphan/direct results;
caller tests cover only scope/time/aggregation and read budgets.

Source: [DataFusion UDF kinds](https://datafusion.apache.org/library-user-guide/functions/adding-udfs.html).
The reuse mechanism is approved; no new abstraction is required. The complete chart statement above is approved, with implementation/runtime
proof pending. Reuse the already-present owner before adding one.

### Agreed starter customization persistence

Approved by the maintainer ("Agree"): reuse the existing Service-family
dashboard asset and analytics create/update revision APIs. This is shared Service configuration across versions, governed
by existing family/asset edit permissions, not a new per-user preference store.

1. If the family has no saved dashboard, render the four starter definitions
   as an unsaved dashboard; a read does not initialize database state.
2. When an authorized user edits/removes a starter and explicitly saves, create
   the existing family-associated dashboard or update its current asset with
   the existing base_revision concurrency contract.
3. Subsequent visits render the saved dashboard as the complete customized
   starter/family layout. Do not append default starters alongside it.
4. Saving zero panels is a valid customized empty dashboard; it must remain
   empty after reload. No saved dashboard and a saved empty dashboard are
   different existing states; no tombstone/preferences table is needed.
5. Add/edit/delete follows existing dashboard editing. Keep authored
   ServiceSpec.charts versioned and separate; deleting a starter does not delete
   an authored Card definition or an unrelated saved chart asset. Permission or
   load failure is not proof that no family dashboard exists.

Use existing dashboard shape validation, family association/access handling,
immutable revisions and stale-base conflict behavior. Do not overwrite concurrent
edits with an ad hoc blind save or add a new concurrency guard. The current
latest_family_dashboard SQL already returns the latest non-archived family
asset/current revision by updated_at DESC, id DESC LIMIT 1 and has index-plan
tests. Reuse that owner instead of introducing another family lookup.

Sources inspected: components/analytics/service.rs::place and create/update;
wyrd-sql queries/analytics.rs::latest_family_dashboard; shared client
Analytics::create/update; Observe dashboard edit UI and existing base-revision
conflict handling. The Service tab currently has no starter-delete control;
connect the existing dashboard editing responsibility instead of a parallel
customization workflow. Concrete aggregate service-name execution is settled
below; connect ordinary UI routing/wiring through those approved existing owners.
This persistence behavior is approved; implementation and verification remain
pending.

### Agreed aggregate family-dashboard execution

Approved by the maintainer ("Agree"): use the existing
POST /analytics/dashboards/execute request, existing service selection and
family-dashboard association:

```ts
{
  definition, // Existing DashboardDefinition object
  family: true,
  selections: {
    range: { last: '24h' },
    service: 'support'
  }
}
```

No exact Service UID scope is supplied for this aggregate execution.

Extend family=true handling to resolve the associated dashboard from the
existing selected Service name when no exact scope is present. Enforce that
service_name on every data scan through the existing population-planning owner,
including edited/saved charts, while preserving ordinary table/asset/Card grants.
The existing service binding alone only supplies a parameter; it is not sufficient
to enforce the saved-asset Service boundary. Keep explicitly version-scoped
execution working when exact scope is requested elsewhere. No new endpoint,
per-version lookup, per-component read or parallel chart execution path.

This approved wiring requires an owner contract change: current architecture/wyrd-design.md
Execution and ResolvedPopulation describe exact-version-only Service scopes.
The already-approved aggregate behavior requires an additional name-based family
population in that same execution/planning owner, not turning off scope checks.
Update the owning authority as part of the change. Public request fields service
and family already exist; returned executed-population metadata must represent
name aggregation honestly and cannot claim a selected exact version.

The existing all-scan display-window rewrite conflicts with the approved
finish-time chart's supporting identity reads. The following agreed time-window
and SQL-owned enforcement sections resolve that conflict; it is not an open
planner-design decision.

### Agreed chart time-window semantics

Oracle mod.rs::restrict_scan_range applies the display range to every TableScan
using that table's declared time column. Analytics supplies this range to each
executed panel. Existing architecture/wyrd-design.md Execution requires the same
all-scan rule. This is actual source behavior, not merely an untested concern.

Example: an execution admitted at 10:55 completes at 11:05. A chart for 11:00–12:00
correctly selects its result, but the automatic input recorded_at >=11:00 filter
removes its identity row. A selected checkpoint outside the display range is
similarly removed. The expanded SQL alone cannot overcome that injected filter.

Approved by the maintainer ("Agree"): correct the shared chart rule: the analytic fact source is bounded
by the requested event-time range; supporting identity/state reads must be
restricted to candidate identities but need not share that time window.
For this chart, results.ended_at is range-bounded and input/checkpoint reads
are restricted to those candidate execution IDs. Preserve tenant/grant checks,
query admission/memory/deadline limits and no per-execution calls. Do not add an
arbitrary lookback, a new accepted-results table, a UDF or a per-chart bypass.

The general rule and SQL-owned enforcement are approved below. Update the
owning authority and focused tests with that implementation; do not add a new
planner proof mechanism.
The full verification-chart SQL is now approved, but not runtime-proven.

### Agreed SQL-owned time enforcement

Actual flow: analytics::prepare sets ExecutedQuery.range for every chart;
Oracle::logical_plan invokes restrict_scan_range before optimization, which
unconditionally adds the same window to every TableScan. No existing candidate-
identity reasoning was found in that helper. Continuing the current rewrite
cannot satisfy the approved completion-time plus supporting-identity semantics.

Approved by the maintainer ("Agree") after clarifying the shared ingestion
timestamp and table-specific time axes: keep range/binding resolution in the
existing executor, and put each source's actual predicates in its SQL/shared
query owner instead of adding a new general planner proof mechanism. All built-in
chart statements already have explicit time predicates; the shared accepted-
execution source additionally restricts support reads to candidate execution IDs.
Remove the blanket per-scan window injection for chart execution rather than
adding a chart-specific exemption, arbitrary lookback or new proof metadata.
Keep ordinary authorization/payload gates, admission, resource limits, deadlines
and existing logical/physical optimization.

Meaningful contract change: user-authored SQL must use its range bindings for
windowed behavior; the executor would no longer force every source into the
same display range. The approved built-in/shared queries are behavior-tested
for both time bounds and identity restrictions. This is not runtime proof that
any arbitrary custom SQL prunes every table. Update the owning architecture and focused tests to reflect this approved
contract. Implementation/runtime proof remains pending; do not invent a generic
join-proof subsystem.

### Agreed removal of fixed By component runtime table

The live By component table shows spans, errors, p95, Gateway calls and
model token/cost values for declared components plus extra current-code rows.
The earlier Q3 ruling removed this-Service/other-subject rows while retaining
declared components plus no-component. It predates the now-approved removal
of fixed runtime Signals in favor of configurable charts.

Approved by the maintainer ("Agree"): remove the remaining fixed By component
telemetry table from the
Overview, retaining the declared component graph/list with its own verification
evidence and links. Component runtime investigations use configurable charts
or scoped Observe navigation. This deletes its span/gateway grouping reads
rather than creating another mandatory metric panel. Do not remove the component
declaration or verification summaries. This explicitly supersedes the earlier Q3 table-retention ruling; it is
separate from and consistent with the approved removal of Signals.

The correlation badge removal is approved below and resolves the last
mandatory telemetry-read consumer. During implementation,
remove unused local queries/decoder only after inspecting shared callers.
Do not delete Gateway/Observe or user-authored chart capabilities. This is
product/query simplification, not a change to telemetry recording.

### Existing implementation evidence

The current Service Charts tab runs four automatic logical SQL statements:
verification, tokens/cost, span/log-volume UNION, and discovered metrics. These
still exist in production; they are not the agreed new default inventory.
Current automatic metric SQL averages gauge/sum values grouped by metric name
only; it does not preserve counter/rate semantics or metric identity. Current
usage expands arrays and regroups per call; remove it from universal defaults,
not from explicitly requested model investigations. Current verification query
reads produced results directly; the kept verification chart must reuse
the approved accepted-result selection below.

User-authored ServiceSpec.charts and saved family assets must not be silently
deleted as a built-in cleanup. Existing server dashboard execution owns scopes,
authorization and distinct-query reuse. One HTTP execution request is not one
SQL statement. All chart/data loading follows the shared SvelteKit policy.

Owners: src/lib/service-charts.ts::BUILT_INS, METRICS, chartsDefinitions,
metricCharts and costTotal; cards/detail/ServiceCharts.svelte; +page.server.ts
loadCharts. Charts default to 24h and execute separately from the 6h Overview.
The drift chart in older mock notes is not currently a live built-in.

Implementation ownership: reuse the already approved existing
family dashboard/panel editing and saved assets for deletion/persistence. Do
not invent a preference table, new chart workflow, write-on-GET initialization,
or schema before showing why the existing owner cannot support the behavior.
Treat no saved customization and an explicitly saved empty dashboard distinctly,
so deleting every starter does not resurrect defaults.

## Agreed removal of correlation status badge

ServiceDeclared.svelte shows a Telemetry correlation section explaining how
records carry workload/subject UIDs. Its deployment facts and examples come
from the already-read Card, but the "receiving" / "nothing in 6h" badge consumes
the current Service-wide span aggregate.

Approved by the maintainer ("Agree"): remove that observed-status badge while
retaining the declared
correlation instructions and exact UID examples. With Signals and By component
removed, do not retain a runtime span query solely to paint a badge. This avoids
implying service health from the presence/absence of spans. No new last-seen or
heartbeat query is proposed. The declared section needs no additional IO.
This resolves the last inspected telemetry-query consumer. readServiceTelemetry
has one production caller, Service sections; the other inspected calls are tests.
Remove that mandatory Overview read and dead-only decoding during implementation,
without changing other pages or retaining a query solely for the badge.

## Agreed declaration-only verification and navigation

Maintainer agreed to keep declaration information without execution reporting,
and specified: "We should just have link that takes to the verification page
and filtered by service_name and time."

Keep a compact Verification bindings section containing declared Verifier,
subject/alias, runs-on and on-failure information from the already-read Card.
Remove result percentages and the proposed Latest execution column. Replace
Overview execution reporting with one View verification link. Remove Needs
attention and component pass-percentage badges rather than retaining a result
aggregate for another display. Keep component identities/declaration/navigation.

```ts
const search = new URLSearchParams({
  from: range.from,
  to: range.to,
  where: JSON.stringify([{ column: 'service_name', value: serviceName }])
});
const href = `${base}/verify?${search}`;
```

base is the existing tenant route prefix; range is the one resolved Overview
range (currently six hours); serviceName is the selected recorded Service name.
Use the existing URL-state/navigation owner for composition and a real anchor
for hover preload. Exact absolute bounds preserve the viewed window. Do not
add workload_card_uid/service_version, old Verify cursors or unrelated filters.
The destination aggregates all Service versions under service_name and the
selected range. Clicking/hovering starts that destination's approved read budget,
not an eager verification read while rendering Service Overview.

No Overview readVerification, nameVerifiers label hydration or per-component/
per-binding result query remains necessary. Other pages using those shared
helpers still need their own inspection; delete only Service-local dead code
unless the final caller is gone. Chart verification outcomes remain a separate
opt-in/customizable Charts-tab concern with the source SQL above.

Overview read budget after approved removals: one shared exact Card operation,
then one existing inbound cards.related page; no Bifrost/runtime/result queries.
Version choices add one cards.list page only when opened. These are UI-operation
budgets, not claims about internal registry authorization/SQL statements.
Selected tab loads and hover preload reuse follow the common contract.

## Already settled Service decisions

The earlier Q3 ruling retained declared-component/no-component runtime rows.
The maintainer has now explicitly superseded it: remove fixed Signals and the
By component runtime table. Retain the declared component graph/list and declared
verification bindings/navigation; do not retain execution-result badges or reads. See [closeout handoff](../../closeout-handoff.md#sql-and-pages).

Reuse the approved verification lifecycle/result-selection owner when result
acceptance matters; do not derive an independent UI verdict engine or preserve
orphan-produced-result behavior as an accidental contract.

## Implementation and verification handoff

The complete verification starter-chart statement, shared selection reuse,
aggregate Service-name scope, SQL-owned source bounds, four starters and saved
customization behavior are agreed. Implement them in the existing owners and
update their architecture/contracts together. Service Overview is declaration-
only with related navigation and its filtered Verify link. Do not revive removed
telemetry, pass-rate or attention queries while simplifying other Card pages.

Opening Overview costs one shared exact Card operation followed by one inbound
related page, with no Bifrost reads. Version navigation adds one list page on
open. YAML reuses the exact Card. Charts uses the existing dashboard execution
request; default starters cost four logical Bifrost statements. A saved family
layout replaces defaults (zero panels means zero default reads). Add one read
per additional distinct declared/saved query subject to existing dashboard
panel/batch limits and within-request query deduplication; no cost grows with
data-row count or number of executions. Retain the existing concurrency ceiling.
Registry/asset authorization/metadata statements are counted in their owners,
not hidden by claiming an HTTP request is one SQL statement.

Verification remains to run: real registry migration/precedence and page-index
plans; accepted vs orphan/direct outcomes and admitted-before-window completion;
Service-name aggregation across releases; viewer/tenant and payload denial;
shared filters/time/buckets; empty datasets; revision conflicts; persistent
starter deletion including empty dashboard; native SDK/wire contract generation;
hover preload reuse without eager per-row fetching. Use existing fixtures,
StatementCapture at 1/50 rows, native Bifrost plans and browser test owners.
No runtime performance/migration claim is made by design agreement.

The sortable-key encoding/index limits must preserve accepted version inputs;
do not silently add a version-length restriction to make the index pass.
Surface any implementation-discovered contract conflict before changing it.
Other Card detail pages are reviewed in separate files. No automatic implementation,
review loop, benchmark, commit or push follows this design agreement.
