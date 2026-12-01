# Settings -> LLM Gateway -> Controls

Status: three flat metadata queries, retained monthly unpriced aggregate and
metadata-budget amendment approved 2026-11-29. Label/read-budget proof pending.
No production changes or runtime proof; enforcement/write behavior is unchanged.

## Existing views and their data

Limits, Budgets/unknown-cost policy, Fallback and Capture are separate editable
cards. Read stored policies, configured-deployment/model choices and workspace
currency from the typed Controls view. Attach current approximate quotas from
the existing in-memory ledger. The Budgets card separately shows the current
UTC month's unpriced recorded calls. Principal/Role labels use their existing
bounded owners, not Gateway call history. Only the active tab loads.

## Approved Controls view: three flat metadata statements

Preserve `/admin/gateway/views/controls`, its response shape, `gateway:read`,
RLS and existing policy parsing/defaults. Replace SQL-built page JSON and scalar
subselect packing with these statements at the existing query/service owner.

### Stored policy cards

Purpose/UI: populate the four existing policy forms from their saved state.

```sql
SELECT governance, fallback, capture
FROM wyrd.gateway_policies;
```

The tenant singleton may be absent; use existing defaults. Do not load retained
model price versions into governance or start a runtime snapshot/KMS read.

### Active workspace currency

Purpose/UI: label budget amounts in the tenant's active pricing currency.

```sql
SELECT entry->>'currency' AS currency
FROM wyrd.gateway_model_pricing
WHERE active
LIMIT 1;
```

This is the current `active_currency_sql!` calculation, not a new sampling
rule. The owning write contract permits only one currency across active prices;
therefore ordering does not change the result. Keep existing partial-index
lookup; do not scan/reduce retained inactive history. If absent, retain
`workspace_currency`'s saved-budget currency then USD fallback. No currency
conversion or SQL-derived enforcement spend.

### Deployment/model dropdown choices

Purpose/UI: provide policy target/fallback choices with existing name paging.

```sql
SELECT name, deployment->'models' AS models
FROM wyrd.gateway_provider_deployments
WHERE name > coalesce($1, '')
ORDER BY name
LIMIT $2;
```

$1 nullable after-name, $2 requested size + 1, at most 201 (default/max 200
displayed). Keep selected stored targets even beyond the loaded choice page.
No full deployment document or per-model metadata request is necessary.
Combine these three results in Rust into the existing Controls view.

## Existing monthly unpriced-call query

Purpose/UI: the Budgets card's text explains how many recorded calls this
month had no usable price. It does not calculate quota consumption or change
admission. Keep this existing independent one-row Bifrost aggregate:

```sql
SELECT count(*) FILTER (
         WHERE cost IS NULL AND NOT refused
           AND (outcome = 'succeeded' OR usage IS NOT NULL)
       ) AS unpriced
FROM bifrost.gateway.calls
WHERE started_at >= $1::timestamptz
  AND started_at < $2::timestamptz;
```

$1 UTC month start, $2 this request's resolved now. This is all readable calls
in the month, not Overview's selected deployment/range. Keep `usage IS NOT NULL`
inside the aggregate FILTER because the current table scan cannot push that
list predicate down. Run as viewer through ordinary Bifrost permission; failure
displays unavailable, not zero. No token/cost overview queries run on Controls.

## Other existing consumers and budget boundaries

Principal choices load one existing 200-entry page and, when saved policies
name absent IDs, one existing batch of at most 200 IDs. Reuse its permission,
redaction and paging owner; no get-one loop. Roles come from the existing
Settings parent layout; do not fetch them again in Controls. Quota values come
from `GatewayLedger::quotas` in memory, remain approximate/nullable and never
come from the monthly unpriced count. Unsaved edits must not alter displayed
enforcement facts. Configuration section saves remain existing actions.

Convention/justification: read the saved policy singleton and bounded target
choices to populate configuration forms; use the existing ledger for operational
quota state. Straight SELECTs remove SQL-generated UI rows. The currency read
protects correct units; the separate unpriced count protects unknown-cost
visibility. No new charts, role directory, accounting pipeline or SQL framework.

The maintainer approved changing `architecture/wyrd-design.md`'s one-statement
administration-view rule from one packed statement to three flat metadata
statements for Controls, preserving one typed API request. The Bifrost count
and label APIs are separate existing reads and must not be hidden in that
metadata count. Carry that approved budget amendment into the authority during
implementation. Complete label-owner SQL/call budgets and native proof remain to
verify; no automatic schema/architecture change is claimed.

Sources: `Controls.svelte`, Gateway `+page.server.ts::principals/load`,
`src/lib/gateway.ts::unpricedMonthRead`,
`components/gateway/service/views.rs::controls_view/workspace_currency`,
`wyrd-sql/src/queries/gateway.rs::CONTROLS_VIEW_SQL/active_currency_sql`,
and the Gateway administration/pricing architecture sections.
