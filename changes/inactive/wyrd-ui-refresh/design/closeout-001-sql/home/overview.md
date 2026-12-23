# Home

Route: `/t/:tenant`
Status: page content, SQL, personal selection and read budgets agreed.
Implementation, authority/contract updates and runtime verification pending.
This is the reconciled CLOSE-001 Home source of truth, not evidence it ships.

## Purpose and approved layout

Preserve Home's visual direction while helping engineers find failed
verifications, identify Services to investigate and reach exact evidence.

| Section | What the user gets | Source |
|---|---|---|
| Recent failed verifications | Latest 10 matching execution rows; exact execution and View all links | Shared Verify execution source + one batched label lookup |
| Services | Top 12 observed names, traffic trends, errors/rate, per-Service p95 | Two plain span queries |
| Editable starter charts | Service operation volume; completed verification outcomes | Existing dashboard executor, two query definitions |
| Cards and recent registrations | Linked readable version counts and five latest registrations | One existing cards.inventory operation |

Activity uses a shared resolved six-hour default range, held in URL state.
SQL uses inclusive `$1` start/exclusive `$2` end. Charts/trends bind `$3` from
existing analytics bucket selection, at most 200 points per series; bins anchor
at range start. Keep the existing time-range controls/parameter owner, not a
new Home bucketing algorithm. Registry inventory has no activity-time filter.
No new global environment/facet/WHERE controls are implied by this contract.

Chart customization is personal per tenant: users add, edit, remove, reorder
and resize through existing analytics editor/definitions. Core investigation/
navigation sections stay fixed initially. Defaults display without a write;
a saved layout replaces defaults, and a saved empty chart area stays empty.
Keep linked Card counts/recent registrations as secondary navigation; no extra
query is justified by their existing decorative distribution bar. The mixed
all-span Observe histogram, pooled p95/error tiles, old grouped action-needed
panel and Service pass-rate cells are replaced by the agreed content.

## Shared owners and query rules

- Execute all reads as the viewer under existing source permissions, tenant
  isolation, admission, deadlines and memory limits. Never run as the author.
- Reuse the shared Verify execution SQL owner for identity/checkpoint-selected
  results/direct executions. See [shared source](../verify/README.md) and
  [Verify overview](../verify/overview.md). The expanded outcome query below
  describes composition through that owner, not a copied Home reducer/UDF/view.
- Service activity groups recorded `service_name` across versions, independent
  of registry UID/version. Its operation population is the approved Service
  chart predicate: SERVER/CONSUMER spans or roots. Counts mean observed
  operations, not unique end-user requests or an invented health score.
- Queries supply their explicit time predicates. Apply the approved chart
  executor correction from [Service](../cards/service.md): do not rewrite every
  supporting table scan with the same window. In-range completions can have
  earlier inputs/checkpoints. Keep supporting reads scoped to candidate IDs.
- No per-row reads, packed GROUPING SETS, tagged result decoders, new analytics
  table/UDF, raw output/report reads, browser version crawl or new cache.

## Recent failed verifications

Reuse the existing RecordTable list owner:

```ts
loadPanel('RecordTable', {
  signal: 'executions',
  where: [{ column: 'verdict', value: 'failed' }],
  columns: [
    'recorded_at', 'execution_id', 'verifier_card_uid',
    'subject_kind', 'subject_name', 'subject_version',
    'service_name', 'status', 'verdict'
  ],
  limit: 10
}, { ...context, range: homeRange })
```

`homeRange` supplies the same resolved Home window. Use existing default
`recorded_at DESC, execution_id ASC` keyset/list machinery and ordinary read-ahead;
show first 10, no Home cursor crawl. This is Verify's input-recorded cohort with
latest accepted verdict `failed`, not a completion-time aggregate. Do not claim
an older failed result remains unresolved or presently requires action.

The shared source/filter/pagination SQL is defined in the linked Verify files;
do not invent a physical table named executions or add another lifecycle
reducer. No displayed-Service UID restriction, optional PR fields/join or output
payload. One Bifrost statement. One existing cards.lookup supplies labels for
up to 10 distinct nonempty Verifier UIDs; skip on empty. Missing definition
visibility keeps the visible execution with UID fallback.

Rows link to exact execution IDs. View all opens Verify with resolved from/to
and the same verdict filter, without a cursor. Panel ceiling: one Bifrost plus
one registry API operation/two dependency waves, independent of Services.

## Services: summary and ranking

Show observed Services with operations in the selected window. Rank by error
count, then traffic, with stable name ties; when errors are zero, busiest comes
first. Do not substitute alphabetical registered versions or claim a family
count from a capped prefix. No latest-version/family-list API extension needed.

```sql
SELECT service_name,
       count(*) AS operations,
       count(*) FILTER (WHERE status_code = 2) AS errors,
       100.0 * count(*) FILTER (WHERE status_code = 2)
         / count(*) AS error_percent,
       approx_percentile_cont(duration_nano, 0.95) / 1000000.0 AS p95_ms
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND service_name IS NOT NULL
  AND service_name <> ''
  AND (kind IN (2, 5) OR parent_span_id IS NULL)
GROUP BY service_name
ORDER BY errors DESC, operations DESC, service_name ASC
LIMIT 12;
```

One Bifrost statement. Error is recorded span `status_code = 2`; denominator
is all operations in that Service group and is positive for every returned
group. Approximate p95 is per Service, in milliseconds, not pooled across
Services or averaged from buckets. The LIMIT bounds output, not aggregate scan
work/group cardinality; normal query resource limits remain necessary.

Rows open Observe filtered by exact service_name and resolved time; provide
Verify navigation with the same name/time. No registry Card version is needed
to investigate an observed Service. Empty means no matching observed Services,
not no registrations or proof traffic stopped.

## Services: traffic sparklines

One batch query uses exactly the names returned by summary. Example for two
names (the actual binder supplies 1–12 scalar parameters):

```sql
SELECT service_name,
       date_bin($3::interval, start_time_unix_nano,
                $1::timestamptz) AS at,
       count(*) AS operations
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND service_name IN ($4, $5)
  AND (kind IN (2, 5) OR parent_span_id IS NULL)
GROUP BY service_name, at
ORDER BY service_name, at;
```

`$1/$2` exactly match summary; `$3` is the shared chart interval; `$4` onward
are bound names, never interpolated literals. Skip if summary is empty/denied.
No second ranking, registry lookup or query per Service. Preserve summary row
order; fixed-position chart buckets must not compress time when rows are absent.
Missing observations are not proof of zero traffic/health.

Table ceiling: two statements/two waves, at most 12 × 200 bucket rows. Render
summary before trends finish; trend failure preserves counts/errors/p95. Range
changes invalidate both and discard obsolete trends. No saved-chart dependency.

## Starter chart: Service operation volume

All authorized observed named Services across versions; operations per bucket:

```sql
SELECT date_bin($3::interval, start_time_unix_nano,
                $1::timestamptz) AS at,
       count(*) AS operations
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND service_name IS NOT NULL
  AND service_name <> ''
  AND (kind IN (2, 5) OR parent_span_id IS NULL)
GROUP BY 1
ORDER BY at;
```

One Bifrost statement, no joins/nesting. Same operation population as the table.
Axis/title say operations per bucket, not operations/second. No registration
scope or pooled latency. Preserve error/permission/no-data states.

## Starter chart: completed verification outcomes

Count accepted completed results by `ended_at`, separated by verdict, across
all authorized Services and subjects. Unlike the recent-failures input-recorded
cohort, an execution admitted earlier can contribute an in-range completion.
Label the chart accordingly; it does not show queued/running lifecycle counts.

```sql
WITH candidate_results AS (
  SELECT r.execution_id, r.result_id, r.ended_at, r.verdict, i.origin
  FROM bifrost.verification.results r
  JOIN bifrost.verification.execution_inputs i
    ON i.execution_id = r.execution_id
  WHERE r.ended_at >= $1::timestamptz
    AND r.ended_at < $2::timestamptz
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

One Bifrost statement. candidate_results bounds finish time and obtains direct/
queued origin; accepted_checkpoint restricts latest checkpoint selection to
those execution IDs. Queued results count only when selected; direct results
retain the existing no-checkpoint path. Unselected/missing results never become
failed outcomes. No arbitrary event lookback/input-time cutoff, PR metadata,
output payload, labels or status aggregation. The two intermediate relations
serve the demonstrated accepted-result rule; reuse one shared source owner.
Do not claim candidate/bucket bounds eliminate all support scans or bound bytes.

## Cards and recent registrations

Reuse existing cards.inventory response, API and registry transaction owner.
It returns readable non-deleted version counts (including prereleases), plus
five newest registrations. Counts are versions, not distinct families or health.
Keep Trigger/Operator/Audit visibility under their generic-page agreements.

The two existing SELECTs remain separate. Unscoped aggregate shape:

```sql
SELECT kind, count(*) AS versions
FROM wyrd.cards
WHERE status <> 'deleted'
GROUP BY kind;
```

Preserve current kind display order: Verifier, Service, Agent, Prompt, Model,
Data, then other kinds by name. Narrow recent rows through the same approved
CardSummary projection/mapping as [Cards overview](../cards/overview.md):

```sql
SELECT card_uid, kind, name, version, spec_hash, artifact_hash,
       CASE WHEN kind = 'Service'
             AND jsonb_typeof(spec -> 'description') = 'string'
            THEN spec ->> 'description' END AS description,
       status, created_at, updated_at
FROM wyrd.cards
WHERE status <> 'deleted'
ORDER BY created_at DESC, card_uid DESC
LIMIT 5;
```

Both reads MUST retain shared push_card_filters/push_visible object-scope
predicates for scoped viewers. TenantConn/RLS supplies tenant isolation; no
manual tenant WHERE predicate. Preserve Service summary description and public
response fields; do not fetch whole Card spec/labels/annotations for five rows.
No per-registration hydration. Reuse the approved registration-order index
(backward scan for recent order); verify plans, don't add a redundant DESC index.
Counts legitimately aggregate visible registry versions, not a capped sample.

Budget: one API request, two data SELECTs, existing transaction/auth/audit
statements accounted at their owners. Both UI sections reuse the same response.

## Personal dashboard selection: storage

Keep chart definitions/layout/current revision in ordinary saved analytics
assets. The only new persistence is this approved optional selection:

```sql
CREATE TABLE wyrd.analytics_home_selections (
    data_tenant_id UUID NOT NULL REFERENCES platform.tenants(data_tenant_id),
    principal_id UUID NOT NULL,
    dashboard_id UUID NOT NULL,
    PRIMARY KEY (data_tenant_id, principal_id),
    FOREIGN KEY (data_tenant_id, dashboard_id)
        REFERENCES wyrd.analytics_assets(data_tenant_id, id)
        ON DELETE CASCADE
);
```

One row per tenant/principal; no row means built-in defaults. No duplicate chart
JSON, title convention, general preferences framework, timestamps or extra index.
Migration uses existing tenant grants, ENABLE/FORCE RLS and current_tenant/
operator policy pattern. Composite FK prevents cross-tenant pointers. Stable
principal identity follows analytics ownership practice; don't add a FK against
legacy user tables. Hard deletion clears the pointer; archive is not deletion.

The existing Analytics server owner and wyrd-sql queries own this behavior;
wire types belong in wyrd-spec with existing first-class Analytics SDK
projections. No new UI-only workflow or automatic MCP expansion. Authority
updates must record personal Home selection and previously agreed chart time
semantics; current implementation/architecture are not silently declared updated.

## Personal dashboard selection: GET

`GET /v1/analytics/home`, no caller-supplied principal/tenant/asset parameters:

```sql
SELECT dashboard_id
FROM wyrd.analytics_home_selections
WHERE principal_id = $1;
```

Bind authenticated caller principal; tenant comes from TenantConn/RLS. This is
one primary-key point lookup. No row returns `{ dashboard: null }`, no dashboard
read and no write. Selected row uses existing authorized Analytics asset loader
and returns `{ dashboard: <AnalyticsAsset> }` with current revision/definition,
not results. Reuse the owner loader/transaction pattern rather than nesting its
public get transaction inside another. Asset permission/kind checks still apply.

Saved zero-panel dashboard remains empty. Missing/denied/unavailable selected
asset is explicit error, not defaults or automatic clearing; Reset stays usable.
Retain existing archived-asset read semantics. Core sections remain independent.
Configuration budget is one HTTP operation, one selection SELECT plus the
existing asset loader's captured budget when selected, not guessed internal SQL.

## Personal dashboard selection: Save and Reset

`PUT /v1/analytics/home` body `{ dashboard_id: AnalyticsAssetId }`. Server derives
tenant/principal, validates a readable unassociated dashboard and refuses new
placement of archived assets through existing Analytics authorization/errors.
Selecting grants no edit/source access. Tenant transaction upsert:

```sql
INSERT INTO wyrd.analytics_home_selections
    (data_tenant_id, principal_id, dashboard_id)
VALUES ($1, $2, $3)
ON CONFLICT (data_tenant_id, principal_id)
DO UPDATE SET dashboard_id = EXCLUDED.dashboard_id;
```

`$1` tenant and `$2` principal are server-derived; `$3` is validated dashboard ID.
Identical PUT is idempotent; later committed preference replaces the earlier.
No new selection ETag/version/locking workflow. Dashboard edits retain existing
base_revision conflicts. Validation/commit follow existing owner transaction
patterns; no nested transaction or cross-owner/private SQL imports.

`DELETE /v1/analytics/home`, no body/identity parameters:

```sql
DELETE FROM wyrd.analytics_home_selections
WHERE principal_id = $1;
```

Bind authenticated principal under RLS. Missing row is already reset. Delete
no dashboard/revision/grant; next load uses defaults. Reset needs no read access
to the old dashboard. Concurrent set/reset follows ordinary row commit order.
Both mutation endpoints return 204; invalidate/reload configuration normally,
with no redundant dashboard read in mutation response.

First Save creates an ordinary private unassociated dashboard through existing
create API, then selects its returned ID with PUT. Subsequent edits update that
personal dashboard through existing base_revision API; no PUT when ID unchanged.
Customize another person's/shared source through existing copy behavior rather
than modifying their source layout. This reuses ordinary asset access semantics.

If create commits but selection fails, keep the saved asset/ID, report partial
success and retry selecting that ID. Don't create a duplicate, delete the asset
to hide success or claim Home was updated. No automatic writes on GET. Existing
saved empty layouts are valid; Reset restores defaults without deleting assets.

## Read ceilings and dependency flow

| Work | API requests | Bifrost statements |
|---|---:|---:|
| Personal Home configuration | 1 | 0 |
| cards.inventory | 1 | 0 |
| Recent failed executions | 1 | 1 |
| Batched failure Verifier labels | 1 | 0 |
| Service summary | 1 | 1 |
| Batch Service trends | 1 | 1 |
| Dashboard execution, two defaults | 1 | 2 |
| **Default maximum** | **7** | **5** |

Start configuration, inventory, failures and summary together. Each starts its
own dependent work immediately when ready: config → dashboard execution;
failures → labels; summary → trends. Two API dependency waves, no wait-for-all
first-wave barrier. Render core sections independently and preserve errors/
empty states locally. Existing dashboard executor returns per-panel outcomes,
deduplicates identical executed reads and limits concurrency to four.

Custom area uses one dashboard with existing maximum 24 panels; don't use batches
to multiply that ceiling. For N distinct executed chart queries (N<=24), Home
ceiling is **3+N Bifrost statements**, at most seven API requests. Saved empty
skips dashboard execution: six API/three Bifrost maximum. Empty failures skip
labels; empty Services skip trends. Never execute hidden defaults after a saved
layout loads. Existing saved refs/pins/source permissions/bounds still apply.

These are page API/data-query ceilings, not claims auth, audit, transactions,
asset dependency loads, Oracle metadata or terminal transport have zero internal
work. Capture those at existing owners. The browser may see one SvelteKit
route/data request that makes these server API calls. Limits don't grow with
source rows; grouped queries still have real scan/aggregation costs.

## SvelteKit behavior and verification

Use existing authenticated +page.server.ts/load owners and URL time state.
Range/layout changes invalidate dependencies, cancel obsolete work and prevent
stale results replacing current selection. No polling by default. Real internal
anchors use existing hover preload and framework navigation reuse; no eager
per-row destinations or separate cache/prefetch API. Each speculative destination
has its own normal budget. Custom SQL owns its explicit range parameters under
the approved executor contract, without generic per-scan rewriting.

Implement with existing journey/StatementCapture/plan machinery, not SQL-text
assertions, a new harness or benchmarks:

- Fixed baseline at two source sizes (e.g. 1/50); table 1/12 row behavior;
  empty dependency skips, saved-empty/no hidden defaults, core section isolation.
- Service ranking, cross-version name grouping, same populations/ranges,
  per-Service errors/p95 and fixed-position sparse trends.
- Shared execution owner once: accepted vs orphan/direct outcomes and earlier
  admission/in-range completion. Home tests only its scope/aggregation/navigation.
- Registry owner: granted scopes, deleted/prerelease visibility and shared
  summary fields. Caller reuses response without extra Card reads.
- Personal selection isolation across users/tenants, primary-key plan,
  existing asset permissions/kind/archive handling, revision conflicts,
  idempotent set/reset and create-success/select-failure recovery.
- Real storage-specific EXPLAIN for intended partition/index behavior. Aggregates
  may scan their bounded time population; LIMIT is not scan-pruning evidence.

No production code/migration, runtime SQL/EXPLAIN or new test result is claimed
by this design. Exact internal owner counts/plans are implementation evidence.

Sources: live Home +page.server.ts/+page.svelte; src/lib/overview.ts; shared
Verify source; cards/list.rs card_inventory; analytics service/dashboard executor
and migration; wyrd-spec analytics/CurrentUserProfile. UI paths are under
crates/wyrd/wyrd-server/wyrd-ui. Product inspiration: [Datadog Service
Page](https://docs.datadoghq.com/tracing/services/service_page/) and
[dashboard configuration](https://docs.datadoghq.com/dashboards/configure/).
Service error-count ranking and personal Home choices are Wyrd decisions, not
claims about Datadog's exact defaults.
