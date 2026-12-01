# Settings -> LLM Gateway -> Deployments

Status: two-flat-query replacement and two-statement budget approved 2026-11-29.
No production changes or runtime proof.

## Current UI and query roles

The administrator browses deployment adapter, allowed models, access mode,
named credential and status. Expanding a row shows its configuration and
fallback rules. Secrets owns credentials; this tab reads no call history.
The typed administration view currently packs rows and fallback policy into
one SQL-generated JSON result, then attaches cooldown from replica-local memory.

Preserve UI/API/permissions and replace that packing with two
flat SELECTs at the existing service/query owner.

### Deployment page and credential state

Purpose/UI: one page of configured deployments and active/revoked/missing
credential state, without per-row reads or provider-key decryption.

```sql
SELECT d.name, d.deployment, c.state AS credential_state
FROM wyrd.gateway_provider_deployments d
LEFT JOIN wyrd.gateway_provider_credentials c
  ON c.data_tenant_id = d.data_tenant_id
 AND c.name = d.credential_name
 AND c.provider = d.credential_provider
WHERE d.name > coalesce($1, '')
ORDER BY d.name
LIMIT $2;
```

Forced tenant RLS applies to both tables. Retain the composite credential key;
never join name alone or project secret ciphertext. $1 is nullable after-name
cursor; $2 requested page size + 1 (at most 201, current default/max 200).
Trim the probe and derive next from last displayed name.

### Fallback policy

Purpose/UI: supply the expanded deployment's existing Fallback rules field.

```sql
SELECT fallback
FROM wyrd.gateway_policies;
```

RLS scopes the singleton; no row means the existing empty policy. Server
combines results into the same typed view and adds in-memory cooldown. Do not
repeat a large policy document in every deployment row. Opening/closing a
loaded row reads nothing; More makes one view request with the same two-read
ceiling. No Bifrost, runtime snapshot, KMS or provider network request.

## Convention, trade-off and explicit authority conflict

Paginated configuration rows joined directly to related status are normal
SQL/UI foundations. A separate singleton policy read serves an existing detail
field without nested JSON packing or per-row policy reads. No new API/framework.

This changes one packed metadata statement to two flat statements in the same
typed request. `architecture/wyrd-design.md` Gateway administration currently
requires one SQL statement per view. The maintainer approved amending that
budget for this view to two flat statements, rather than retaining JSON
aggregation solely to satisfy the one-statement number. Update authority
wording during implementation; approval here does not claim it already changed.

Reuse owner tests/journeys for tenant isolation, composite credential matching,
missing/revoked keys, no policy, 1/200 rows and 201st probe, fixed statement
count, expand/no-read and index EXPLAIN. Source inspection is not runtime proof.

Sources: Gateway `Deployments.svelte`/`+page.server.ts`,
`service/views.rs::deployments_view`, `wyrd-sql/src/queries/gateway.rs`, and
Gateway administration section of `architecture/wyrd-design.md`.
