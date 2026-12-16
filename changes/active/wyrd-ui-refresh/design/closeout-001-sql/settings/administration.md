# Administration read contract

Status: agreed CLOSE-003 composition, 2026-12-01. Native SQL/plans and connected
implementation remain unverified. This file supersedes the corresponding SQL
sketches/read estimates in historical CLOSE-13 J5–J8 and CLOSE-3. The agreed
[consumer contracts](../../closeout-003/administration.md) own the interaction
and public-surface details; this file owns their query composition.

All reads use the existing principal-administration permission/audit owner and
caller TenantConn/RLS. SQL values are binds. There is no SYSTEM substitution,
new table, migration, permission resolver or all-grants JSON envelope.

## Roles and role pickers

GET `/v1/access/roles`: `q` is a literal case-insensitive name prefix, `name`
selects one exact role, and `after` is continuation. Exact `name` excludes both
`q` and `after`. A missing exact name returns an empty collection. The existing
server still decides mutation validity; collection selection grants no authority.
Response is `{ roles, next_cursor }`. Read 51, display 50; exact-name mode reads
at most one. Preserve existing alphabetical database collation/name ordering.

### Role definitions — first read

`$1` is the lowercase search prefix escaped for LIKE (`\\`, `%`, `_`), with
one trailing `%`, or NULL; `$2` exact name or NULL; `$3` decoded last name or
NULL. Names retain existing lowercase validation. No new search index is implied.

```sql
SELECT id, name, permissions, description
FROM wyrd.auth_roles
WHERE ($1::text IS NULL OR name LIKE $1 ESCAPE '\')
  AND ($2::text IS NULL OR name = $2)
  AND ($3::text IS NULL OR name > $3)
ORDER BY name
LIMIT 51;
```

### Holder counts — second read

Bind only displayed role IDs as `$1`; do not count the look-ahead row. Reuse the
existing assignable-principal and role-holder meanings. Missing successful
aggregate rows become zero; a failed query is an error, never a zero member count.

```sql
WITH holders AS (
  SELECT b.role_id,
         coalesce(b.user_id, b.service_account_id,
                  m.user_id, m.service_account_id) AS principal_id
  FROM wyrd.auth_role_bindings b
  LEFT JOIN wyrd.auth_group_memberships m
    ON m.data_tenant_id = b.data_tenant_id AND m.group_id = b.group_id
  WHERE b.role_id = ANY($1::uuid[])
), eligible AS (
  SELECT id FROM wyrd.auth_users WHERE status <> 'deleted'
  UNION ALL
  SELECT id FROM wyrd.auth_service_accounts
  WHERE principal_kind = 'service' AND status <> 'deleted'
)
SELECT h.role_id, count(DISTINCT h.principal_id) AS member_count
FROM holders h
JOIN eligible p ON p.id = h.principal_id
GROUP BY h.role_id
ORDER BY h.role_id;
```

The full direct/Group count includes suspended eligible accounts and excludes
deleted/internal/system/tenant-admin subjects, as today. Reuse these reads for
an exact role after PUT instead of scanning every role. The server retains all
existing built-in, bound-role deletion and mutation authorization checks.

## Selected account: complete summary and one grant page

GET `/v1/principals/{id}/access?after=...` returns existing account fields and
complete binding-derived `permissions`, a 50-entry `grants` page and
`next_cursor`. This explicitly replaces the former all-grants response meaning;
all existing projections/callers change together. Credentials remain a separate
independently authorized request. No new credential-specific effective-access
calculation or new implicit permission is introduced.

### Exact account metadata — first read

`$1` is the selected principal ID. Return existing non-enumerating principal
not-found when absent/ineligible. This lookup does not build directory assignments
or identity-issuer labels; keep their existing owners where those fields are used.

```sql
SELECT id, 'user'::text AS kind, status,
       NULL::text AS restriction_kind, NULL::text AS restriction_name
FROM wyrd.auth_users
WHERE id = $1 AND status <> 'deleted'
UNION ALL
SELECT id, principal_kind AS kind, status, restriction_kind, restriction_name
FROM wyrd.auth_service_accounts
WHERE id = $1 AND principal_kind = 'service' AND status <> 'deleted';
```

The next two reads bind `$1` as the User ID or NULL, `$2` as the Service-account
ID or NULL, according to this validated account. Exactly one is non-null.
Their common account-binding predicate stays once at the existing SQL owner.

### Complete permission contributions — second read

```sql
SELECT DISTINCT b.scope, r.permissions AS role_operations
FROM wyrd.auth_role_bindings b
JOIN wyrd.auth_roles r
  ON r.data_tenant_id = b.data_tenant_id AND r.id = b.role_id
WHERE b.user_id = $1::uuid OR b.service_account_id = $2::uuid
   OR b.group_id IN (
     SELECT m.group_id FROM wyrd.auth_group_memberships m
     WHERE m.user_id = $1::uuid OR m.service_account_id = $2::uuid
   );
```

This intentionally reads every distinct contributing scope/bundle for this
account; applying a page limit would make the summary wrong. Existing
`compile_binding` and permission deduplication produce the full union. Reuse
the existing decode/failure behavior; do not add a second authority checker.

### Grant provenance — third read

`$3` is the decoded last binding ID or NULL. This adds the source and operation
fields omitted from J7's sketch so the existing AccessGrant decoder is complete.

```sql
SELECT b.id, b.role_id, b.scope, b.source, b.group_id,
       r.name AS role, r.permissions AS role_operations, g.name AS group_name
FROM wyrd.auth_role_bindings b
JOIN wyrd.auth_roles r
  ON r.data_tenant_id = b.data_tenant_id AND r.id = b.role_id
LEFT JOIN wyrd.auth_groups g
  ON g.data_tenant_id = b.data_tenant_id AND g.id = b.group_id
WHERE (
  b.user_id = $1::uuid OR b.service_account_id = $2::uuid
  OR b.group_id IN (
    SELECT m.group_id FROM wyrd.auth_group_memberships m
    WHERE m.user_id = $1::uuid OR m.service_account_id = $2::uuid
  )
)
AND ($3::uuid IS NULL OR b.id > $3)
ORDER BY b.id
LIMIT 51;
```

Group subjects carry the existing Group source ID/name; direct-account bindings
map `direct` to Direct and `idp` to Provider. Keep separate binding IDs even if
two sources contribute the same role/scope. Only direct bindings retain the
existing drawer removal action. Grant/revoke refreshes summary and page one.

## Settings shell counts

Reuse the already-selected compact-count salvage as GET `/v1/access/counts`,
HTTP/UI only. Response: `{ people: { active, suspended }, services: { active,
suspended }, roles }`, with existing numeric count types. Two ordinary reads:

```sql
SELECT count(*) FILTER (WHERE kind = 'user' AND status = 'active') AS users_active,
       count(*) FILTER (WHERE kind = 'user' AND status = 'suspended') AS users_suspended,
       count(*) FILTER (WHERE kind = 'service' AND status = 'active') AS services_active,
       count(*) FILTER (WHERE kind = 'service' AND status = 'suspended') AS services_suspended
FROM (
  SELECT 'user'::text AS kind, status
  FROM wyrd.auth_users WHERE status <> 'deleted'
  UNION ALL
  SELECT 'service'::text AS kind, status
  FROM wyrd.auth_service_accounts
  WHERE principal_kind = 'service' AND status <> 'deleted'
) principals;
```

```sql
SELECT count(*) AS roles FROM wyrd.auth_roles;
```

People/Service-account shell totals remain active plus suspended. This replaces
the layout's three collection requests, not its permission/refusal behavior.
Each child owns its list. Gateway Controls no longer receives an exhaustive
`roleNames` array: its intentional picker uses the same bounded role owner.

## Retained directory and redacted-list SQL

Keep current PrincipalQuery filters, PrincipalPage wire meaning and limit
validation (UI default 100, existing maximum 200), rather than the historical
sketch's generic 50. Split `principal_directory.rs`'s existing page composition:
base eligible scalar rows with the current kind/exact-name/exact-email/held-Role
predicates before ID seek/LIMIT; existing independent filtered status counts;
J6's grouped assignments for displayed IDs; first-issuer labels for displayed
User IDs. Read ahead by one using the existing limit; enrich only displayed IDs.
Assignments remain distinct role/scope pairs in their existing order and include
Group-derived roles. Preserve restriction fields and all existing returned labels.

Reuse `COUNT_ASSIGNABLE_PRINCIPALS_SQL`'s filter meaning without its unnecessary
identity projection. First-issuer selection is this one set read, `$1` displayed
User IDs; a missing row remains no external issuer under existing authentication
label logic. Source rows use the existing `(created_at, issuer)` precedence:

```sql
SELECT DISTINCT ON (user_id) user_id, issuer
FROM wyrd.auth_user_identities
WHERE user_id = ANY($1::uuid[])
ORDER BY user_id, created_at, issuer;
```

J6's assignment SQL and J9's redacted issuer page remain the supplied statements
in historical CLOSE-13, with actual owner projections retained. Operator/platform
bounded/redacted directory salvage remains assigned exactly as in the approved
disposition; do not transplant its rejected envelope/client expansion or touch
the frozen worktree. No new SQL design is needed for those unchanged shapes.

## Loading, bounds and observable proof

The [administration completion](../../closeout-003/administration.md) fixes
caller updates, local failures, cursor scoping and hover preload. Data ceilings:
shell one HTTP/two SELECTs; Roles/picker one HTTP/two SELECTs; directory one
HTTP/four SELECTs; selected access one HTTP/three SELECTs plus independent keys.
Exact-role/default selection adds at most one intentional exact-role request;
never issue one per displayed row. Identity validation precedes selected-account
reads; roles/holder counts and directory/enrichment are dependent waves. Count
auth/control/transaction and shared-layout costs separately in whole-page capture.

Use existing principal journeys, StatementCapture at two sizes and native
TenantConn/index fixtures. Prove beyond-page role selection/editing, filtered
directory counts, inherited/direct duplicate holders, complete permissions across
grant pages, source-specific removal and count/credential denial. Plans must
restrict role/account/group/tenant work at existing indexes; no native success,
new index, benchmark or full-scan-free exact aggregate is claimed by this design.
