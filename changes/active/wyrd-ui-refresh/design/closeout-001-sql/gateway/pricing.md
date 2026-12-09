# Settings -> LLM Gateway -> Pricing

Status: four-query read packet, optional fifth history query and administration
budget amendment approved 2026-11-29. Implementation and native proof pending.
No production changes or new runtime/EXPLAIN proof.

## Existing page and purpose of each read

Price catalog status comes from the existing background catalog owner. The
Prices in force table lists requested deployment/models from configured model
lists OR retained tenant pricing, in alphabetical keyset pages (default/max
200). Each row shows analytics price/source, rates and unknown state. Details
show the selected model's analytics/enforcement price and newest-first retained
versions, 50 at a time. Override editing and retirement keep their existing
write paths. A model may have history without a current deployment.

Recommend preserving all of that. Replace the single JSON-packed view with
four fixed metadata statements plus one history statement only when Details
is open. Reuse `GatewayAdministration::pricing_view`, PriceBook and existing
catalog caches. No Bifrost or new price/identity projection table.

## 1. Saved governance

Purpose/UI: resolve the pinned enforcement catalog and existing budget-currency
fallback used by the selected model's detail/form.

```sql
SELECT governance FROM wyrd.gateway_policies;
```

Keep existing defaults when absent. Do not read a runtime snapshot to display
this form or decrypt provider credentials.

## 2. Active currency

Purpose/UI: label rates/override form with the same workspace currency as
Controls. Reuse its already-approved calculation and fallback semantics.

```sql
SELECT entry->>'currency' AS currency
FROM wyrd.gateway_model_pricing
WHERE active
LIMIT 1;
```

## 3. Model identity page

Purpose/UI: show models configured by deployments and models with retained
pricing, including inactive-only history; don't fetch every version to find
model names. $1/$2 are nullable after-deployment/model keys; $3 page size + 1.

```sql
WITH RECURSIVE priced(deployment, model, n) AS (
  (SELECT p.deployment, p.model, 1
   FROM wyrd.gateway_model_pricing p
   WHERE (p.deployment, p.model) > (coalesce($1, ''), coalesce($2, ''))
   ORDER BY p.deployment, p.model
   LIMIT 1)
  UNION ALL
  SELECT next.deployment, next.model, priced.n + 1
  FROM priced
  CROSS JOIN LATERAL (
    SELECT p.deployment, p.model
    FROM wyrd.gateway_model_pricing p
    WHERE (p.deployment, p.model) > (priced.deployment, priced.model)
    ORDER BY p.deployment, p.model
    LIMIT 1
  ) next
  WHERE priced.n < $3
), listed AS (
  (SELECT d.name AS deployment, m.model
   FROM wyrd.gateway_provider_deployments d
   CROSS JOIN LATERAL jsonb_array_elements_text(
     coalesce(d.deployment->'models', '[]'::jsonb)
   ) AS m(model)
   WHERE d.name >= coalesce($1, '')
     AND (d.name, m.model) > (coalesce($1, ''), coalesce($2, ''))
   ORDER BY d.name, m.model
   LIMIT $3)
  UNION
  SELECT deployment, model FROM priced
)
SELECT deployment, model
FROM listed
ORDER BY deployment, model
LIMIT $3;
```

Retain this existing bounded distinct-key seek. The recursive/LATERAL part is
earned: advancing past a complete model key avoids walking its retained price
versions. The existing test `pricing_listing_seeks_each_model_once_however_long_its_history`
seeds 10,000 versions and asserts index-only/index scans and fewer than 50
pricing rows touched. That test is inspected, not rerun in this design session;
it must be adapted/run for the split query. A shorter DISTINCT over all pricing
history is not an approved replacement without proving equivalent bounded work.
Deployment model-list expansion is required by the existing JSON document.

Read at most 201 keys, display 200, take cursor from the last displayed pair.
Do not batch-fetch prices for the probe. Exact selected Details outside this
page adds its pair to the batch below (at most 201 total), preserving current
off-page detail behavior. No per-model request or repeated metadata owner.

## 4. Current prices and model context, one identity batch

Purpose/UI: fill displayed rows and selected detail with the in-force tenant
override, override marker and stored deployment needed by existing PriceBook.
Two-pair example; bind the bounded actual pairs and one frozen request time.

```sql
WITH wanted(deployment, model) AS (
  VALUES ($1::text, $2::text), ($3::text, $4::text)
)
SELECT w.deployment, w.model, d.deployment AS stored,
       (
         SELECT p.entry || '{"active": true}'::jsonb
         FROM wyrd.gateway_model_pricing p
         WHERE p.deployment = w.deployment AND p.model = w.model
           AND p.active AND p.effective_at <= $5::timestamptz
         ORDER BY p.effective_at DESC
         LIMIT 1
       ) AS in_force,
       EXISTS (
         SELECT 1
         FROM wyrd.gateway_model_pricing p
         WHERE p.deployment = w.deployment AND p.model = w.model
           AND p.active
       ) AS overridden
FROM wanted w
LEFT JOIN wyrd.gateway_provider_deployments d ON d.name = w.deployment
ORDER BY w.deployment, w.model;
```

The two per-identity index probes are existing semantics: latest active price
effective now and whether any active override exists (including future prices).
They use the existing partial active index; SQL returns one row per bounded
identity, not retained history. These subqueries are justified by index-backed
latest-row/existence lookups; do not replace them with unbounded history
aggregation or one client call per model. PriceBook keeps tenant/catalog
precedence and different analytics/enforcement pins. Query only metadata;
no provider credential values or network price fetch on page load.

## 5. Selected model's history, only when opened

Purpose/UI: fill the existing newest-first version table and Older versions.
$1/$2 exact selected pair, $3 nullable before-effective-time, $4 at most 51.

```sql
SELECT entry || jsonb_build_object('active', active) AS entry, effective_at
FROM wyrd.gateway_model_pricing
WHERE deployment = $1 AND model = $2
  AND effective_at < coalesce($3, 'infinity'::timestamptz)
ORDER BY effective_at DESC
LIMIT $4;
```

Display 50 and cursor from last displayed timestamp. Preserve the existing
per-model effective-time uniqueness and active flags; never label a future or
retired price current merely because it is newest. Current analytics and
enforcement catalog entries displayed alongside history come from their
existing cache/PriceBook, not a new SQL scan. Closed Details has zero history
read; no exact history total.

## Convention, budget trade-off and proof

Latest effective price via indexed ORDER BY/LIMIT and cursor-paged version
history are standard temporal-record reads. PostgreSQL explains why matching
indexes can stop at LIMIT without scanning remaining rows:
[Indexes and ORDER BY](https://www.postgresql.org/docs/current/indexes-ordering.html).
The distinct-key recursion is Wyrd's measured-work adaptation to a table that
stores many versions per model; the existing source/test justifies retaining
it. SQL-built whole-page JSON is removed, not the stored JSON price documents.

One existing typed API response, four metadata statements normally, five with
Details open; empty identity batch skips current-price read. No per-row HTTP or
PostgreSQL call. Existing enforcement-catalog pin cache may add one owner
revision read on miss; warm cache adds zero. Do not load a runtime snapshot or
mint credentials for this UI. All metadata uses tenant RLS and `gateway:read`.

The maintainer approved amending architecture's one-statement view budget for
Pricing; reconcile authority wording during implementation. Preserve read-201/show-200
model choices and read-51/show-50 selected history. No new chart, model search
API or price-source semantics. Source splitting needs native StatementCapture
and EXPLAIN proof at existing owners: fixed counts at 1/200 models, long history
index work, neighbor-tenant exclusion, future/retired overrides, off-page detail,
catalog fallback and absent/unavailable data. No native replacement proof yet.

Sources: Gateway `Pricing.svelte`/`+page.server.ts`,
`components/gateway/service/views.rs::pricing_view/enforcement_catalog`,
`wyrd-sql/src/queries/gateway.rs::PRICING_VIEW_SQL` and its inline pg test,
and `20261125005100_gateway_active_pricing.sql`.
