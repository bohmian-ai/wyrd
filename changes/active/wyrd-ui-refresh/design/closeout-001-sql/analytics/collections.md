# Saved-analytics revision and reference collections

Status: agreed CLOSE-003 composition, 2026-12-01; native SQL/plan and connected
implementation proof pending. Supersedes historical Y2/Y3 and their one-read
estimates. [Contract/callers](../../closeout-003/analytics.md) records the agreed
HTTP, SDK, CLI and MCP completion. These collections add no UI screen and do not
paginate dashboard panels. Exact asset/pin reads and execution stay with existing
`ASSET_AT_SQL`/`PINS_SQL` and Analytics owners.

## Common contract and target authorization

Keep existing GET `/v1/analytics/assets/{id}/revisions` and `/references`, adding
`after` and nullable `next_cursor`; fixed display 50/read 51. Each call first
uses the existing exact target read and authorization/audit (`Analytics::load`)
on the caller TenantConn. Absent/unreadable targets retain the existing identical
asset-not-found behavior; no collection data is returned. No new table, API
family, generic resolver, permission model or all-pages loop.

Tokens identify collection, tenant, parent asset and the complete seek tuple.
Use existing cursor encoding/validation facilities, or the smallest owner-local
encoding if no reusable owner fits; no cursor store/signing service. Malformed
or mismatched tokens return existing validation errors. A token never grants
access; reauthorize every request. This is ordinary current-state continuation,
not a snapshot of concurrent edits. Only the last displayed eligible entry is
used as next position; discard the look-ahead row. Existing byte/deadline/query
limits and cancellation remain enforced.

## Revisions

`$1` target asset ID, `$2` decoded last revision or NULL. Read only fields needed
by AssetRevisionSummary, not definition JSON. Revision numbers are unique per
asset, so this is the full stable order and seek; no timestamp tie-breaker.

```sql
SELECT revision, title, created_by, created_at
FROM wyrd.analytics_asset_revisions
WHERE asset_id = $1
  AND ($2::integer IS NULL OR revision < $2)
ORDER BY revision DESC
LIMIT 51;
```

Response retains `revisions` plus `next_cursor`. Two data SELECTs including the
existing target read. Exact revision GET, immutable saves and stale-base conflict
semantics are unchanged.

## Reference eligibility: exact existing access, before LIMIT

The existing `Analytics::visible()` returns a candidate superset; using it and
dropping unreadable rows after LIMIT does not implement the agreed visible page
or exact hidden count. Reuse the existing `holds`/EffectivePermissions checker
at Analytics to calculate these request-local bindings:

| Binding | Meaning |
|---|---|
| `$1::uuid` | Authorized target asset ID |
| `$2::uuid` | Caller account ID, for existing maintainer access |
| `$3::boolean` | Holds analytics Read, Write or ManageAccess at All scope |
| `$4::uuid[]` | Candidate exact asset IDs for which existing access-grant checks allow Read, Write or ManageAccess |
| `$5::boolean` | Holds Cards Read or Write at All scope |
| `$6::text[]` | Candidate Service families for which existing full-family Cards Read or Write checks allow access |

Enumerate candidate IDs/families from the caller's current grant and ceiling
scopes, then evaluate each candidate using the existing `contains` methods,
including every ceiling. Broad flags also use these methods. This needs no SQL
permission lookup, flattening failure fallback or tenant asset crawl. Exact-version
Card grants do not imply family access when no viewed version is supplied, as
in the existing references operation. Preserve the existing maintainer branch.

This gives the exact `Analytics::access(..., version=None).read` predicate:
maintainer OR an analytics grant OR an associated-family grant. Keep the
projection once in Analytics and the SQL predicate once at its query owner for
both reads. Do not introduce a generic SQL permission compiler. Existing row
access checking remains a security assertion; a projection mismatch is an error,
not a reason to return a short silently filtered page or fetch more candidates.

## Visible reference page

`$7::uuid` and `$8::integer` are the last displayed referencing asset ID and
pinned target revision, both NULL on page one. Validate both-or-neither. Current
membership is existing `x.revision = a.current_revision`; retain archived
referrers and distinct target revision entries, as today. The later agreed
stable identity ordering supersedes Y3's mutable updated-at ordering. One asset
can pin two revisions of the target, so an asset-ID-only cursor would skip rows.

```sql
SELECT a.id, a.kind, a.current_revision, r.title, x.target_revision
FROM wyrd.analytics_asset_references x
JOIN wyrd.analytics_assets a
  ON a.data_tenant_id = x.data_tenant_id AND a.id = x.asset_id
 AND a.current_revision = x.revision
JOIN wyrd.analytics_asset_revisions r
  ON r.data_tenant_id = a.data_tenant_id AND r.asset_id = a.id
 AND r.revision = a.current_revision
WHERE x.target_id = $1
  AND (
    a.maintainer = $2 OR $3::boolean OR a.id = ANY($4::uuid[])
    OR (a.service_family IS NOT NULL
        AND ($5::boolean OR a.service_family = ANY($6::text[])))
  )
  AND ($7::uuid IS NULL OR (a.id, x.target_revision) > ($7, $8))
ORDER BY a.id, x.target_revision
LIMIT 51;
```

Map existing `from`, `kind`, `title`, `pinned` fields; preserve exact revision
identities and current response semantics. No definition text or hidden identity
is projected. Only the first 50 entries are returned in `references`.

## Whole-collection hidden count

Same authorized target and same access bindings. Deliberately no cursor/LIMIT:
the existing `hidden` counts unreadable reference entries over the complete
current-referrer collection, including multiple pins from one referrer. It is
not the visible-page remainder, a distinct-asset count or an authorization bypass.

```sql
SELECT count(*) AS hidden
FROM wyrd.analytics_asset_references x
JOIN wyrd.analytics_assets a
  ON a.data_tenant_id = x.data_tenant_id AND a.id = x.asset_id
 AND a.current_revision = x.revision
WHERE x.target_id = $1
  AND NOT (
    a.maintainer = $2 OR $3::boolean OR a.id = ANY($4::uuid[])
    OR (a.service_family IS NOT NULL
        AND ($5::boolean OR a.service_family = ANY($6::text[])))
  );
```

Foreign keys guarantee the current revision's existence; no revision content
join is needed for counting. Preserve checked conversion to the existing count
type. Count failure fails this collection read rather than inventing zero.
Response: existing `{ references, hidden }` plus nullable `next_cursor`.
Three data SELECTs including target authorization, with a fixed statement count
independent of rows. The exact count still requires work over matching references;
pagination bounds page materialization, not the full aggregate's scan cost.

## Consumers, dependencies and proof

HTTP routes and existing shared `Analytics` client, Python/TypeScript projections,
CLI revisions/references and MCP analytics.revisions/references forward `after`
and expose `next_cursor` together. No implicit eager iterator or compatibility
endpoint. Existing pin/archive/copy/access/execution operations keep their owner
and bounds; no partial dependency resolution is substituted for full execution.
This metadata work is CLOSE-003; Dashboard execution reconciliation is CLOSE-002.

Reuse existing saved-analytics journeys, StatementCapture at 1/50 returned rows
and native index fixtures. Cover newest-first revision continuation; visible
references after long unreadable stretches without a fetch loop; restricted
ceilings and exact-version-only Service grants; multiple pins from one referrer;
current versus older referrer revisions; archived referrers; global hidden count;
and cross-tenant/unreadable-target denial. Root authorization precedes collection
reads; report HTTP, data/control statements and sequential waves separately.
EXPLAIN uses the existing target-reference and revision primary-key indexes,
allowing assessed target-local ordering and the required exact aggregate. Do
not claim LIMIT alone prevents a scan or introduce an index without evidence.
