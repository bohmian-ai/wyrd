# Gateway, Home, Experiments and Service chart reads

Final design decisions for these four surfaces. These are
acceptance ceilings for the proposed implementation. No new endpoint has
been measured. Apply the [shared counting rules](backend-reads.md#counting-rules).

## Common contract

Use the existing tenant API prefix `/v1/tenants/{tenantKey}`. Paths below
are relative to it. New analytical operations use typed POST JSON with
closed request shapes in `wyrd-spec`. Retain existing resource operations
and their methods. Browser and headless callers share the HTTP
contracts. No new SDK methods, CLI commands or MCP operations.

Authorize the caller and the requested scope before selecting, ranking
or grouping. Rust builds parameterized SQL over Bifrost. A typed operation
cannot widen the caller's table, row, column or parent visibility. Keep
dedicated Run and verification reads under their existing access rules.
Use absolute UTC `[from,to)` bounds for time windows. Bind opaque cursors
to tenant, selection, order and frozen window. Fetch one lookahead row
for paged lists and never issue a count just to detect another page.
Preserve lossless timestamps, integer counts and monetary precision.
Return typed rows, units, optional continuation and section-specific
problems. A refusal, missing permission or failed query cannot produce
a zero, an empty success or an unfiltered retry.

Tables start with a live session, no cached product responses and the
parent Card already open for a tab. Add one HTTP request and one preceding
browser wave on cold session entry. If a deep link first requires a full
[parent Card](../../../../crates/wyrd/wyrd-server/src/components/cards/service.rs#L156),
add one HTTP request and one Bifrost inventory statement, each in one
preceding wave. HTTP waves are browser dependencies. Bifrost waves count
sequential analytical reads along the longest path. Metadata-only requests
have zero Bifrost waves. All four have **zero PostgreSQL analytical reads
and zero additional warm Oracle catalog statements**. Report existing
authentication, permissions, registry and layout metadata separately.
No requests for local presentation changes or fresh cache hits.

## Gateway

Keep [Gateway administration views](../../../../crates/wyrd/wyrd-server/src/components/gateway/service/views.rs#L120)
and move [usage reads](../../../../crates/wyrd/wyrd-server/wyrd-ui/app/lib/gateway.ts#L97)
under the same Gateway owner. Require Gateway view access and applicable
Bifrost read grants on each analytical request. Never send call payloads
or credentials. Preserve [independent panel delivery](../spec.md#administration).

- `admin/gateway/usage/summary` takes `from, to, deployment?, section`.
  One section per request. Counts return requests, failed, refused and
  unpriced. Costs return exact decimal strings by currency. Outcomes return
  succeeded, failed and refused counts per bucket. Latency returns approximate
  p50 and p95 seconds over terminal calls. Use 24h/1h, 7d/6h (default)
  or 30d/1d windows and buckets anchored at the start. Filter on `started_at`.
  Controls uses an additional `unpriced` section for UTC month to date.
  Count a terminal call as failed when it neither succeeded nor was refused.
- `admin/gateway/usage/models` adds an optional previous or next cursor
  to the window and deployment. Return up to 50 deployment/model pairs
  in ascending lexical order with counts and p95. Batch token dimensions
  and per-currency costs separately for exactly the displayed pairs.
  Expand usage only for tokens. Return input, output and cache-read input
  totals. A failed enrichment leaves the page usable with that field
  unavailable. Never price an unpriced call at zero. Across all sections,
  count it only if cost is missing, the call was not refused and it
  either succeeded or reported usage. Refusals
  never count as failures. Keep the 5,000-row aggregate and 4 MiB per-read
  ceilings. Fail the affected section on overflow.
- Deployments uses the existing administration view alone. Selecting
  a row reuses that page. Historical usage belongs to Overview.

| Interaction | HTTP | HTTP waves | Bifrost | Bifrost waves |
|---|---:|---:|---:|---:|
| Overview including administration view, four panels and model page | 6 | 1 | 7 | 2 |
| Change window or deployment with view cached | 5 | 1 | 7 | 2 |
| Next or previous model page | 1 | 1 | 3 | 2 |
| Refresh one panel | 1 | 1 | 1 | 1 |
| Deployments page | 1 | 1 | 0 | 0 |
| Controls, principal choices, missing names batch and month count | 4 | 2 | 1 | 1 |
| Pricing including optional history, or one administration page alone | 1 | 1 | 0 | 0 |

Empty model pages omit both enrichments. Controls skips the extra names
request when all names are known. Reuse the current configuration reads
for Overview, Deployments, Controls and Pricing (respectively 1, 2, 3
and at most 5 Gateway configuration statements). Count principal choices
and any existing cold enforcement catalog resolution separately.

## Home

Preserve [Home selection and independent sections](../spec.md#investigation).
Start selection, failed executions, observed Services and Card inventory
together over the same resolved window (default six hours).

- Reuse `GET analytics/home` once. An unset selection runs the two Rust
  starter definitions in one `POST analytics/dashboards/execute` using
  a named Home preset. A saved dashboard uses its existing execution
  operation pinned to the displayed revision. Saved empty or refused
  selections run neither. Preserve existing revision conflicts and edits.
- Reuse Verify search for the ten newest selected failures with exact
  execution and result links. Resolve distinct Verifier UIDs with one
  [Card lookup](../../../../crates/wyrd/wyrd-sql/src/queries/cards/lookup.rs#L56)
  inside the request. Skip on empty. Missing labels never hide failures.
- `analytics/home/services` takes `from, to`. Return up to twelve named
  Services ordered by errors descending, operations descending, then name.
  Include operations, errors, error percentage and approximate p95 ms.
  One dependent grouped read supplies trends for only those names. Preserve
  rankings if trends fail. Reuse the operation population below.
- Reuse `cards.inventory` for readable counts including prereleases and
  exact recent versions. Inventory is independent of the time range.
  Starter charts show operation counts across all named Services and
  selected verification completions by verdict across the authorized
  population. Neither chart is limited to the displayed lists.

| Interaction | HTTP | HTTP waves | Bifrost | Bifrost waves |
|---|---:|---:|---:|---:|
| Open with starters | 5 | 2 | 5 | 2 |
| Open with saved dashboard of D distinct reads | 5 | 2 | 3 + D | max(2, ceil(D/4)) |
| Open with empty layout or refused selection | 4 | 1 | 3 | 2 |
| Change range with selection and inventory cached | 3 | 1 | 3 + D | max(2, ceil(D/4)) |
| Refresh Services alone | 1 | 1 | 2 | 2 |
| Refresh recent failures alone | 1 | 1 | 1 | 1 |

For range changes D is two for starters or zero without panels. At zero
omit the execution request. An empty Service list saves one statement.
Budget one [selection lookup](../../../../crates/wyrd/wyrd-server/src/components/analytics/service.rs#L1638),
one asset load if selected, at most one Verifier label statement and
two [inventory statements](../../../../crates/wyrd/wyrd-sql/src/queries/cards/list.rs#L256)
for counts and recent versions. A saved execution rechecks the pinned
revision and permissions once. These are PostgreSQL metadata operations.

## Service charts

Extend the [Analytics execution owner](../../../../crates/wyrd/wyrd-server/src/components/analytics/service.rs#L2661).
Use the same dashboard execution operation with a typed Service preset,
exact versioned Service reference and absolute range (default 24 hours).
Rust resolves the authorized version's declared charts and the family
layout once. Return ordered declared and family panel groups with
revision, source, resolved range, interval, typed series and independent
panel outcomes. An absent family layout selects starters. An empty saved
layout stays empty. A denial cannot select starters. Declared charts
remain version-specific even when the analytical population spans versions.

Reuse the [four starter definitions](../../../../crates/wyrd/wyrd-server/wyrd-ui/app/lib/service-charts.ts#L58)
in Rust. Count server, consumer or root spans once by Service name across
versions. Return operations per second, ERROR percentage and approximate
p50/p95/p99 duration in milliseconds. The fourth panel counts selected
results by verdict and completion time for that family. Use the shared
Verify selection and range-anchored buckets. Never treat a missing
percentile as zero. Preserve independent failures for the four panels.

| Interaction | HTTP | HTTP waves | Bifrost | Bifrost waves |
|---|---:|---:|---:|---:|
| Open or change range, starters only | 1 | 1 | 4 | 1 |
| Declared charts plus saved family or starters | 1 | 1 | D | ceil(D/4) |
| Empty family and no declared charts | 1 | 1 | 0 | 0 |
| Explicit preview of one authored chart | 1 | 1 | 1 | 1 |
| Move, resize or open an already loaded panel | 0 | 0 | 0 | 0 |

For both dashboard surfaces, D counts distinct executable visible reads
after binding and deduplication across groups. Preserve [existing limits](../../../../crates/wyrd-spec/src/analytics.rs#L33)
of 24 panels per definition, eight declared definitions, one separate
family layout, 5,000 result rows per panel and four concurrent reads
across the request. At most 24 reads on Home and 216 on Service, including
the family. Eight declared definitions with starters allow 196 reads.
Count four-wide groups for budgeting, with no artificial
barrier between groups. Batch saved chart pins and query pins once each.
Resolve the exact Service definition through the authorized Card owner,
without a second full Card hydration or inventory lookup.

Built-ins use stable preset identifiers. Rust supplies editable definitions
when a user customizes starters. Preserve [Open in Query](../../../../crates/wyrd/wyrd-server/wyrd-ui/app/lib/overview.ts#L54)
with the authorized SQL and binds from the executed plan, excluding internal
authorization predicates and secrets. Navigation itself executes nothing.
Only Workbench and explicitly authored dashboard or declared chart definitions
accept SQL. Apply normal SQL permissions again when executing them.

## Experiments

Keep [Run search, detail, metrics and files](../../../../crates/wyrd/wyrd-server/src/components/experiments/service.rs#L1144).
Use their current typed requests and responses. Search defaults to 50,
maximum 200, with selection before batched summaries. Run detail includes
linked Cards and hardware recording state. Use [HistoryReader](../../../../crates/wyrd/wyrd-server/src/components/experiments/history.rs#L912)
for recorded revisions, parameters, latest metrics, associations and
measurements. Additional operations below are under `experiments`.

- `runs/compare` takes two or three distinct selected Run IDs from one
  Experiment. Return ordered independent Run outcomes. Batch each of
  the five detail reads across the set. Never call get once per table row.
- `runs/metric-histories` takes at most twelve explicit Run/metric pairs,
  each with its own optional cursor. Resolve authorized Runs once and
  select up to 200 points plus lookahead **per pair** in one grouped
  statement. Preserve the requested metric order and its existing tie
  breakers, gaps, exact values, per-series
  continuations and errors. Use the existing single metric operation
  for one pair. Fetch only visible missing series or requested next pages.
- `runs/{runId}/hardware` takes a cursor and returns up to 2,000 samples
  with name, value, timestamp, Run sequence and ordinal in ascending
  timestamp/sequence/ordinal order. Skip disabled recording.
- Reuse Verify search for lineage with up to 20 exact Model UIDs per
  selection, bounded from Run start to the frozen end. Surface additional
  Models as another selection. Return 50 judgments ordered by recorded
  time then execution ID descending with selected result, status and
  verdict. No models means no request.
- `runs/{runId}/tables` accepts a cursor or one exact path. Return 50
  references in path order or the exact reference, including table UID,
  display name and recorded time. Select the newest sequence and ordinal
  per path **before** filtering by kind. A file may replace a table.
- Extend the [Run files operation](../../../../crates/wyrd/wyrd-server/src/components/experiments/service.rs#L1650)
  with an exact Run-relative path for deep links, mutually exclusive
  with paging and search. Return at most one current match. For either
  mode resolve missing Artifact Card metadata in one registry batch.
- `runs/{runId}/table-preview` takes the path and expected table UID.
  Resolve the authorized Run, then its current reference. Refuse a changed
  or unrelated UID before querying data. Check the caller's table access
  independently. Resolve the table within the verified Experiment and
  restrict its rows to the selected Run. Return typed columns and at most
  50 rows with a truncation flag. Keep a registered zero-row table visible.
  Never accept a physical table name or SQL from the browser.

| Interaction | HTTP | HTTP waves | Bifrost | Bifrost waves |
|---|---:|---:|---:|---:|
| Run list, filter, sort or page | 1 | 1 | 4 | 4 |
| Exact Run detail alone or comparison set | 1 | 1 | 5 | 5 |
| Cold Run tab with switcher and full detail in parallel | 2 | 1 | 9 | 5 |
| Summary-only tab, selected Run absent from switcher page | 2 | 2 | 9 | 9 |
| Compare with initial visible metric curves | 2 | 2 | 7 | 7 |
| One metric or one batch of curves, including Load more | 1 | 1 | 2 | 2 |
| Hardware page or table reference page or exact path | 1 | 1 | 2 | 2 |
| One lineage page | 1 | 1 | 1 | 1 |
| File page (50), exact file path or plot metadata page (24) | 1 | 1 | 3 | 3 |
| Artifacts tab, files and tables in parallel | 2 | 1 | 5 | 3 |
| Preview a selected table | 1 | 1 | 3 | 3 |
| Open a known file through the existing preview operation | 1 | 1 | 1 | 1 |

The four list statements select the page, load recorded revisions, then
load parameters and latest metrics in batches. Detail uses the same
revision and two history reads plus linked Cards and hardware state.
Each comparison uses those five reads once across all Run IDs. A metric
batch resolves the Runs once and reads all requested series once.

Tab rows are incremental once the Run is loaded. A summary already in
the listing needs no detail call. On a deep link outside the loaded
artifact pages, look up the file and table path in parallel (at most two
additional requests, five statements, three analytical waves) before
previewing the matching item. Reuse [authorized file inspection](../../../../crates/wyrd/wyrd-server/src/components/storage/routes.rs#L649).
Count storage bytes and transfers separately. Lazy image loads are
individual media requests, at most 24 per plot page. No automatic file
previews or downloads for each row in a listing.

## Evidence for acceptance

These choices follow [opaque pagination](https://google.aip.dev/158),
[Sentry's typed series](https://docs.sentry.io/api/explore/query-explore-events-in-timeseries-format/),
[MLflow's Run and metric history operations](https://mlflow.org/docs/latest/api_reference/rest-api.html)
and [Grafana's query inspection](https://grafana.com/docs/grafana/latest/visualizations/panels-visualizations/panel-inspector/).
The numerical ceilings derive from Wyrd's workflows and owners.

Compare one and fifty qualifying rows, including a known positive probe.
Capture HTTP requests, dependencies and Oracle submissions. Use
`StatementCapture` for SQLx handler statements and separate authorization
work from product metadata. Verify warm catalog silence, bounded
concurrency, cancellation after dispatch, and EXPLAIN evidence for time,
identity and page pruning. Check no per-row access, cross-tenant refusals,
mixed currencies and token fanout, a slow sibling, empty saved layouts,
duplicate panel reads, chart revision changes, equal timestamps, Run
comparisons and a replaced output path. Use the same cases through the
SPA and direct HTTP. A lower count that drops data fails.
