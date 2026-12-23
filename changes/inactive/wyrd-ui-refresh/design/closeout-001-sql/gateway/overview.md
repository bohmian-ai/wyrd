# Settings -> LLM Gateway -> Overview

Status: existing layout, seven-read decomposition and standard model-table
paging, concrete statements, complete bounds and viewer authority approved.
Implementation and native/integrated verification remain pending.
Usage accounting is a separate page. No production changes/proof.

## Actual current UI

Settings LLM Gateway has Overview, Deployments, Controls and Pricing tabs;
only the selected tab's loader runs. Overview has a 24h/7d/30d range selector
(7d default), a paged configured-deployment filter, request/failure/refusal/
known-cost/unpriced tiles, two charts, a By deployment and model table and
this server's call-recording status. Controls also makes one current-month
unpriced-call aggregate; Deployments/Pricing are configuration/history reads.
The other reviewed tabs have their own page files; their reads are not
Overview queries.

| Overview view | Existing source | Purpose |
|---|---|---|
| Requests / failures / policy refusals / unpriced tiles | `bifrost.gateway.calls` | Range-level call counts and known-vs-unknown pricing |
| Known-cost tiles, per currency | Same | Sum recorded cost without combining currencies |
| Requests-by-outcome chart | Same | Bucketed successful/failed/refused calls |
| Latency p50/p95 chart | Same, terminal/start times | Show recorded end-to-end call latency |
| By deployment/model table | Same, usage list for tokens | Attribute calls, failures, latency, token dimensions and costs |
| Deployment choices | Existing `gateway/views/overview` | One paged configured-name read, independent of telemetry rows |
| Call-recording status | Same view, recorder in-memory health | This answering server's staging/drop state; no analytical query |

Actual owner `src/lib/gateway.ts::overviewRead` currently packs all analytical
views into one GROUPING SETS statement, prepending a marker to each usage list
before UNNEST to preserve per-call counts/cost/latency. It uses exact
percentile_cont. This is not a simple approved target just because it has one
statement. `shapeOverview` decodes grouping flags; the model table is unpaged
under a 5000-row result cap. These are the concrete simplification targets.

## Page foundation — approved 2026-11-29

Keep the existing Overview panels, per-currency costs, explicit unpriced
state and deployment/range controls. Paginate the model table with the shared
read-51/show-50 keyset standard. Do not add panels as part of SQL remediation.

Replace the packed statement at the existing Gateway query owner with reads
whose role is explicit:

1. Range call-count tiles: one flat aggregate.
2. Known range cost by currency: one flat aggregate.
3. Request-outcome timeline: one flat bucketed aggregate.
4. Latency timeline: one flat bucketed approximate p50/p95 aggregate.
5. Model-table page: one grouped count/error/refusal/unpriced/approximate-p95
   query with bounded paging and stable ties.
6. Token dimensions for the displayed model identities: one batch query that
   expands usage only for token sums; never expands rows used for call counts.
7. Costs by currency for those same displayed identities: one batch query.

Maximum seven analytical statements, independent of displayed table rows;
first five can start together, final two follow model identities. No per-model
query and no marker rows/GROUPING SETS/packed flags. Range/deployment changes
affect all views. Model pagination affects the table and its two batches, not
the tiles/charts. Existing configured-deployment choices and recorder health
stay with their typed administration view. The concrete SQL, cursor,
output/byte/HTTP/wave budgets and authority are approved in the sections below.

Convention: [Cloudflare AI Gateway analytics](https://developers.cloudflare.com/ai-gateway/observability/analytics/)
shows requests, tokens, errors and cost; [LiteLLM monitoring](https://docs.litellm.ai/docs/proxy/prometheus)
includes request rate/failures/latency and model-group breakdowns. Wyrd retains
that conventional monitoring content. Separate plain queries follow this
closeout's approved readability rule; neither vendor reference is evidence
that those vendors execute this exact seven-statement plan. Approximation
follows the settled large-data percentile policy and is approved in the
concrete queries below; native accuracy/pruning proof remains required.

## Tile SQL — approved 2026-11-29

Both statements share the existing resolved/frozen `windowOf` range: $1/$2
are RFC3339 from/to bound as timestamps. If a deployment is selected, append
`AND requested_deployment = $3` at the existing query owner in both statements;
bind the selected value. Otherwise omit the predicate and bind. No nullable-OR
condition, name lookup or SQL string interpolation of user values.

### Request/failure/refusal/unpriced tiles

Purpose/UI: one row supplies the four count tiles and the existing failed-call
percentage (failed divided by requests); no expanded usage or payload reads.

```sql
SELECT count(*) AS requests,
       count(*) FILTER (
         WHERE outcome <> 'succeeded' AND NOT refused
       ) AS failed,
       count(*) FILTER (WHERE refused) AS refused,
       count(*) FILTER (
         WHERE cost IS NULL AND NOT refused
           AND (outcome = 'succeeded' OR usage IS NOT NULL)
       ) AS unpriced
FROM bifrost.gateway.calls
WHERE started_at >= $1::timestamptz
  AND started_at < $2::timestamptz;
```

The unpriced test remains an aggregate FILTER, preserving the existing
list-column scan/pushdown restriction. Failed excludes policy-refused calls.
No calls gives zero counts; unpriced means unknown cost, not a zero-price
estimate. Preserve current successful-or-recorded-usage eligibility; this
change does not redefine provider billing or reprice historical calls.

### Known-cost tiles, one per currency

Purpose/UI: sum recorded exact costs across the full selected population for
the currency tiles/footer; never derive total cost from a paginated model page.

```sql
SELECT currency,
       CAST(sum(CAST(cost AS DECIMAL(38, 12))) AS VARCHAR) AS amount
FROM bifrost.gateway.calls
WHERE started_at >= $1::timestamptz
  AND started_at < $2::timestamptz
  AND cost IS NOT NULL
  AND currency IS NOT NULL
GROUP BY currency
ORDER BY currency;
```

Retain exact DECIMAL sums/string transport, including recorded zero costs.
No usable recorded costs means no known-cost currency rows, not inferred zero
spend. Unpriced count remains visible separately. No exchange-rate API,
currency conversion, cross-currency sum, token-based repricing or browser
money aggregation. The two tile reads can run independently/in parallel.

Convention/justification: direct conditional counts and currency-separated
exact sums are ordinary aggregate-query foundations for request/spend tiles.
Cloudflare/LiteLLM support the need for these views, not this exact SQL. Wyrd's
explicit unknown-cost state and unit/currency separation preserve its recorded
accounting. Only count/cost data are projected. Verify filtered/unfiltered
range, deployment, refusal vs failure, no usage/unpriced, zero known cost,
multiple currencies, exact decimals and empty populations through existing
Gateway UI/query owners. Native plans must show `started_at` partition bounds
and selected `requested_deployment` pruning on published data. No runtime
proof has been performed for these replacements.

## Chart SQL — approved 2026-11-29

Purpose/UI: the two existing Overview panels show call outcomes over time and
recorded end-to-end Gateway call duration. Each uses one plain aggregate.
$1/$2 are the same frozen range as the tiles, $3 is its interval. Reuse current
24h/1h, 7d/6h, 30d/1d choices (24/28/30 buckets). Anchor buckets at $1; bind
an optional selected deployment as $4 and append its predicate before grouping.
No model-page cursor or row selection affects either chart.

### Requests by outcome

```sql
SELECT date_bin($3::interval, started_at, $1::timestamptz) AS at,
       count(*) FILTER (
         WHERE outcome = 'succeeded' AND NOT refused
       ) AS succeeded,
       count(*) FILTER (
         WHERE outcome <> 'succeeded' AND NOT refused
       ) AS failed,
       count(*) FILTER (WHERE refused) AS refused
FROM bifrost.gateway.calls
WHERE started_at >= $1::timestamptz
  AND started_at < $2::timestamptz
GROUP BY 1
ORDER BY 1;
```

Counts partition the recorded call population by existing outcome/refusal
semantics. Do not expand usage or derive counts from token events. Preserve
existing empty-bucket gaps; no calls is not a positive availability assertion.

### End-to-end call duration

```sql
SELECT date_bin($3::interval, started_at, $1::timestamptz) AS at,
       approx_percentile_cont(
         date_part('epoch', terminal_at) - date_part('epoch', started_at),
         0.50
       ) AS p50_seconds,
       approx_percentile_cont(
         date_part('epoch', terminal_at) - date_part('epoch', started_at),
         0.95
       ) AS p95_seconds
FROM bifrost.gateway.calls
WHERE started_at >= $1::timestamptz
  AND started_at < $2::timestamptz
GROUP BY 1
ORDER BY 1;
```

Preserve existing all-terminal-call population, including failures/refusals;
this is Gateway elapsed duration. Current caption "call start to last token"
does not describe `terminal_at - started_at` for refusals/non-streaming calls.
Change that caption to "call start to completion" without adding token-timing
reads or silently restricting the population to successes. The call table
declares both timestamps non-null. Use approximate percentiles as approved in
the Gateway foundation; preserve seconds. No per-call values sent to the UI,
browser percentile calculation or average of bucket percentiles.

Convention/justification: request outcome counts and duration percentiles are
ordinary traffic/latency monitoring panels; the cited Gateway references
justify those user questions. Flat bucket aggregates follow the agreed SQL
rule. Approximation is the explicit large-data adaptation; it is not a claim
of equality with exact percentile_cont or a vendor's exact latency population.
Each query returns at most 30 rows at current ranges, independent of call
volume. Execute separately so one chart's failure need not discard the other.
Existing owner fixtures/journeys must cover units, approximate accuracy,
range origin/boundaries, outcome populations, deployment filtering and empty
gaps. Native execution/EXPLAIN remains pending.

## Model-table SQL packet — approved 2026-11-29

Purpose/UI: populate the existing By deployment and model table with call
counts, approximate p95, token dimensions and per-currency known cost. Keep
requested deployment/model identity, matching current source/labels rather
than switching to resolved fallback targets or Card identity. Both fields are
non-null in CallsTable. Reuse the shared keyset rule at the existing owner;
do not introduce a separate cursor codec or grow-prefix pagination.

### 1. Summary page

```sql
SELECT requested_deployment AS deployment,
       requested_model['model'] AS model,
       count(*) AS requests,
       count(*) FILTER (
         WHERE outcome <> 'succeeded' AND NOT refused
       ) AS failed,
       count(*) FILTER (WHERE refused) AS refused,
       count(*) FILTER (
         WHERE cost IS NULL AND NOT refused
           AND (outcome = 'succeeded' OR usage IS NOT NULL)
       ) AS unpriced,
       approx_percentile_cont(
         date_part('epoch', terminal_at) - date_part('epoch', started_at),
         0.95
       ) AS p95_seconds
FROM bifrost.gateway.calls
WHERE started_at >= $1::timestamptz
  AND started_at < $2::timestamptz
GROUP BY 1, 2
ORDER BY deployment, model
LIMIT 51;
```

Display 50; the 51st only indicates more. Preserve existing alphabetical
deployment/model order, not a new rank by count/latency. The cursor comes from
the last displayed pair and freezes range/deployment selections. For the next
page, append this source predicate before GROUP BY (concrete unfiltered-deployment
bind positions; existing binder remaps after an optional deployment predicate):

```sql
AND (
  requested_deployment > $3
  OR (requested_deployment = $3 AND requested_model['model'] > $4)
)
```

This removes whole preceding identity groups, so it does not truncate samples
inside any returned group's aggregate. It needs no HAVING/window/subquery.
Previous-page traversal uses the same owner's reverse comparator/order and
reverses displayed rows, preserving shared paging semantics. A changed range/
deployment resets the cursor; do not advertise a cross-refresh snapshot.

### 2. Token dimensions for displayed identities, one batch

Concrete two-identity example; expand the bound predicate to 1..50 displayed
pairs only, never one request per pair. $1/$2 stay the frozen full range.

```sql
WITH amounts AS (
  SELECT requested_deployment AS deployment,
         requested_model['model'] AS model,
         unnest(usage) AS amount
  FROM bifrost.gateway.calls
  WHERE started_at >= $1::timestamptz
    AND started_at < $2::timestamptz
    AND (
      (requested_deployment = $3 AND requested_model['model'] = $4)
      OR (requested_deployment = $5 AND requested_model['model'] = $6)
    )
)
SELECT deployment, model,
       CAST(sum(CAST(amount['quantity'] AS DECIMAL(38, 0))) FILTER (
         WHERE amount['dimension'] = 'input_tokens'
       ) AS VARCHAR) AS input_tokens,
       CAST(sum(CAST(amount['quantity'] AS DECIMAL(38, 0))) FILTER (
         WHERE amount['dimension'] = 'output_tokens'
       ) AS VARCHAR) AS output_tokens,
       CAST(sum(CAST(amount['quantity'] AS DECIMAL(38, 0))) FILTER (
         WHERE amount['dimension'] = 'cache_read_input_tokens'
       ) AS VARCHAR) AS cache_read_input_tokens
FROM amounts
WHERE amount['unit'] = 'tokens'
GROUP BY deployment, model
ORDER BY deployment, model;
```

UNNEST is earned solely by the stored usage list. Its isolated query never
counts calls or sums costs. Each pair returns at most one token row; absent
dimension stays null/unknown, recorded zero stays zero. Retain exact integer
sum/string transport; do not convert large token totals to lossy Number for
exact displays. Do not add cached-input to input as another total or treat
non-token units as tokens. The selected pairs already enforce deployment;
additional typed predicates use the same source owner.

### 3. Known costs for displayed identities, one batch

```sql
SELECT requested_deployment AS deployment,
       requested_model['model'] AS model,
       currency,
       CAST(sum(CAST(cost AS DECIMAL(38, 12))) AS VARCHAR) AS amount
FROM bifrost.gateway.calls
WHERE started_at >= $1::timestamptz
  AND started_at < $2::timestamptz
  AND cost IS NOT NULL
  AND currency IS NOT NULL
  AND (
    (requested_deployment = $3 AND requested_model['model'] = $4)
    OR (requested_deployment = $5 AND requested_model['model'] = $6)
  )
GROUP BY 1, 2, 3
ORDER BY deployment, model, currency;
```

Again bind only displayed pairs, at most 50; no row per pair request, no
per-pair limit or browser money sum. Join returned rows to the summary by
deployment/model in memory for presentation. Keep each currency independently;
unpriced counts remain the summary's full-range values. Missing cost rows
display unknown, never inferred zero; partial known cost remains marked with
unknown remainder. An enrichment failure must not be presented as zero and
need not erase the already-loaded summary/other panels.

### Flow, convention and verification

Initial page: five independent analytical reads (two tile, two chart, summary
page), then at most two parallel enrichment statements for its displayed
identities: seven statements/two dependent data waves. No visible model rows
means both enrichments skip. Model pagination reads only summary/tokens/cost,
leaving unchanged tiles/charts in place. Range/deployment changes refresh all
affected views from a single resolved range; cancel stale responses.

Convention/justification: bounded keyset summary tables with batched enrichment
are the repository read standard. Alphabetical identity order is retained
existing behavior. Separate list-valued token aggregation prevents fan-out
from corrupting call counts/latency/money; the single CTE is required to expose
the list entries, not a new generic execution framework. Per-currency cost
separation preserves existing accounting. Native SQL correctness, field access,
DECIMAL limits, approximate accuracy and pruning still need proof. Existing
owner journeys must cover 1/50/51 groups, tied deployment names across models,
next/back pages, filter reset, full-range totals, missing/multiple usage
dimensions/currencies and independent enrichment failure. Do not pin SQL text.

## Complete Overview budget and loading

Interaction behavior approved 2026-11-29 after clarification: model-table
paging reloads only summary/tokens/cost; range or deployment changes reload
the whole monitoring population. This is not approval of every numerical cap
or metadata statement in the earlier bundled proposal. Read counts below
follow the approved seven-query foundation; preserve that distinction.

| Interaction | Browser / host data requests | Owner reads |
|---|---|---|
| Initial Overview / range or deployment change | 1 normal page/data navigation | At most 7 Bifrost statements + 1 deployment-choice metadata SELECT |
| Model-table next/back page | 1 SvelteKit data navigation | At most 3 Bifrost statements, no tile/chart/deployment-choice reload |
| More configured deployment choices | 1 existing host action/view request | 1 metadata SELECT, no monitoring SQL |
| Inactive Deployments/Controls/Pricing tab | 0 | 0 reads for that tab |

The initial host load makes one typed Gateway view API call plus seven query
stream calls (eight upstream read requests), not one API request per model.
Query-stream batches are not separate HTTP requests. Calls run as the viewer
with ordinary Bifrost grants and managed-row visibility; no captured payload
columns are queried and no Usage-style internal report exception applies.
Configuration/status view checks `gateway:read`. Recorder health is from memory.

Keep the existing choice metadata statement at its typed owner:

```sql
SELECT name
FROM wyrd.gateway_provider_deployments
WHERE name > coalesce($1, '')
ORDER BY name
LIMIT $2;
```

$1 is the existing nullable after-name cursor, $2 requested page size + 1;
current default/max 200 means read 201/display 200 configured names. This is
the configuration selector, not the 50-row analytical model table. Preserve
the selected value even if it is beyond the loaded choice page. Source:
`gateway.rs::DEPLOYMENT_NAMES_SQL/gateway_deployment_names`. Use existing
index/EXPLAIN coverage; no configuration row hydration or runtime snapshot.

Use SvelteKit's native layout/page load dependency separation to meet the
approved table-only refresh. A Gateway `+layout.server.ts` can own stable
Overview inputs, metadata and the four tile/chart statements; its URL
dependencies are tab/range/deployment, not model cursor. The page loader owns
summary/enrichment and depends on model cursor plus parent resolved inputs.
Return parent chart work as promises where necessary so awaiting parent input
does not make the model query wait for unrelated panels. This new load file
serves the demonstrated independent-reload requirement; it is not a new API,
cache or query implementation. Keep existing query owner/component and
authenticated executor. Tabs other than Overview have their existing loaders.
Use real anchors and inherited hover preloading for navigation/paging, reuse
framework preloads and cancel stale work. Do not retain a frozen past relative
range indefinitely: an explicit refresh resolves a new population and resets
its cursor; ordinary next/back follows the frozen displayed range.

This follows [SvelteKit load dependencies](https://svelte.dev/docs/kit/load#Rerunning-load-functions).
The current single `+page.server.ts` reruns all Overview work, so merely adding
a cursor there cannot satisfy the approved three-read paging budget.

Data bounds: call tiles 1 row; charts at most 30 rows each; summary read 51/
show 50; tokens at most 50 rows; currency aggregates retain the existing
5000-row complete-result ceiling (overflow fails, never silently drops
currencies). Make the SDK's existing 4 MiB encoded-result ceiling explicit
for each query. Retain the existing bounded server query deadline; do not
introduce the earlier unapproved explicit 30-second override.
No new configuration option.
Legend/display formatting does not issue SQL. Two dependent analytical waves:
four tile/chart reads + summary, then at most two displayed-identity batches;
the choice view can run alongside initial reads. A concurrency cap can schedule
more groups without creating a per-row dependency or changing statement count.

Verification: capture initial/filter/page/choice interactions at 1/50 groups
and test 51-group pagination; empty page skips enrichment. Show viewer-denied
and failed panels without synthesizing zeros, discard stale results and reuse
hover preloads. Verify Bifrost source pruning/range bounds separately from
statement count; preserve PostgreSQL selector index use. No native proof yet.

Source: Gateway route `+page.server.ts`, `Overview.svelte`,
`src/lib/gateway.ts::overviewRead/shapeOverview/loadOverview/unpricedMonthRead`,
`components/gateway/service/views.rs::overview_view`, and
`tables/gateway/calls.rs`. Gateway call capture/staging/enforcement behavior is
not changed by this page's read remediation.
