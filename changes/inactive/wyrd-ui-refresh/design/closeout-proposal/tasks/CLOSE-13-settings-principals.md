---
id: CLOSE-13
spec: SPEC-wyrd-ui-refresh
status: proposed
depends_on: [CLOSE-12]
---

# Bounded Settings and principal directories

## Outcome and scope

Settings shell counts; People and Service accounts; account drawer grants/keys; Roles and distinct member counts; redacted Secrets/issuer and Operator pages; platform overview/directories; whole-page GitHub/Gateway/Secrets request composition.

This is a draft, not implementation authorization. P7 leaves half merge frozen; P12 approves needed continuation fields. Existing platform workspace index ruling stays closed. HTTP/UI-only new optimization reads.

## Existing owners and connected flow

Use findings-disposition.md's verified core owners and literal SQL below. Inputs are the authenticated viewer, explicit range/cut, exact Card/provider identity and bounded cursor. Outputs are independently loaded typed panel rows. Source authorization runs before source IO and filtering precedes pagination. No viewer query substitutes SYSTEM. Retain existing timeout/cancellation and stable problem responses.

## Ownership and dependencies

One implementer works in the core wyrd-ui-refresh checkout on change/wyrd-ui-refresh, one task at a time. You are not alone in the codebase: preserve other edits and adapt to them. Do not create or use per-task worktrees. Do not merge/finish an old branch, reset/stash/checkout, change Git identity, commit or push. The preceding task dependency includes sequential scheduling; proposal.md, Implementation order states the shared-file/domain dependency. Do not launch review; return the candidate to the maintainer.

## Mock panels and reference

Settings shell counts; People and Service accounts; account drawer grants/keys; Roles and distinct member counts; redacted Secrets/issuer and Operator pages; platform overview/directories; whole-page GitHub/Gateway/Secrets request composition.

Reference: changes/active/wyrd-ui-refresh/design/mock and, for Verify/PR/execution, changes/active/verification-workflow-ui/design/mock. Preserve recorded deviations in implementation-plan.md, Maintainer rulings. A new deviation or schema/engine/contract/harness addition requires maintainer approval first. All source locations in this task are on change/wyrd-ui-refresh at the initial bce7e1c5a unless a salvage branch is named.

## Final panel SQL and code

### J5 — Role page and grouped member counts

```sql
SELECT id,name,permissions,description FROM wyrd.auth_roles WHERE ($1::text IS NULL OR name > $1) ORDER BY name LIMIT 51;

SELECT b.role_id,count(DISTINCT coalesce(b.user_id,b.service_account_id,m.user_id,m.service_account_id)) AS members
FROM wyrd.auth_role_bindings b LEFT JOIN wyrd.auth_group_memberships m ON m.data_tenant_id = b.data_tenant_id AND m.group_id = b.group_id
WHERE b.role_id = ANY($1::uuid[]) AND coalesce(b.user_id,b.service_account_id,m.user_id,m.service_account_id) IN (
 SELECT id FROM wyrd.auth_users WHERE status <> 'deleted' UNION ALL SELECT id FROM wyrd.auth_service_accounts WHERE principal_kind = 'service' AND status <> 'deleted')
GROUP BY b.role_id ORDER BY b.role_id;
```

Preserve assignable-principal eligibility and distinct holders across direct and group bindings. Set missing returned counts to zero only after successful count read. Tenant admin/system are excluded by existing principal universe, not counted merely because they have a binding. Source role_holders in Q/auth/roles.rs:17-30 and assignable_principals_union at principal_directory.rs:20-40.

### J6 — Principal page assignments

```sql
SELECT p.id,p.kind,p.status,p.email,p.name,p.display_name FROM (
 SELECT id,'user'::text AS kind,status,email,username AS name,display_name FROM wyrd.auth_users WHERE status <> 'deleted'
 UNION ALL SELECT id,'service'::text,status,NULL::text,name,NULL::text FROM wyrd.auth_service_accounts WHERE principal_kind = 'service' AND status <> 'deleted') p
WHERE ($1::uuid IS NULL OR p.id > $1) ORDER BY p.id LIMIT 51;

SELECT coalesce(b.user_id,b.service_account_id,m.user_id,m.service_account_id) AS principal_id,r.name,b.scope
FROM wyrd.auth_role_bindings b JOIN wyrd.auth_roles r ON r.data_tenant_id = b.data_tenant_id AND r.id = b.role_id
LEFT JOIN wyrd.auth_group_memberships m ON m.data_tenant_id = b.data_tenant_id AND m.group_id = b.group_id
WHERE coalesce(b.user_id,b.service_account_id,m.user_id,m.service_account_id) = ANY($1::uuid[])
GROUP BY principal_id,r.name,b.scope ORDER BY principal_id,r.name,b.scope;
```

Add existing kind/email/name/role filters before page LIMIT. Read issuer labels in one bounded set over displayed user IDs, not correlated subqueries. If assignments exceed the response budget, show bounded role labels and explicit drawer continuation, never fetch all grants silently. J6 is not a proposal to drop identity_issuer or workload restriction columns from existing response: append those actual scalar fields from the base tables and batch identity read. Retain existing status counts, not count(page).

### J7 — Account grant page

```sql
SELECT b.id,b.role_id,b.scope,b.group_id,r.name AS role,g.name AS group_name FROM wyrd.auth_role_bindings b JOIN wyrd.auth_roles r ON r.data_tenant_id = b.data_tenant_id AND r.id = b.role_id LEFT JOIN wyrd.auth_groups g ON g.data_tenant_id = b.data_tenant_id AND g.id = b.group_id
WHERE (b.user_id = $1 OR b.service_account_id = $1 OR b.group_id IN (SELECT group_id FROM wyrd.auth_group_memberships WHERE user_id = $1 OR service_account_id = $1)) AND ($2::uuid IS NULL OR b.id > $2)
ORDER BY b.id LIMIT 51;
```

Read exact account separately. Page grants before rendering; expose direct versus inherited group source and restrict grant mutations as before. Key listing remains independently authorized and paged. No all-grants JSON envelope.

### J8 — Compact settings counts

```sql
SELECT count(*) FILTER (WHERE kind = 'user' AND status = 'active') AS users_active,
count(*) FILTER (WHERE kind = 'user' AND status = 'suspended') AS users_suspended,
count(*) FILTER (WHERE kind = 'service' AND status = 'active') AS services_active,
count(*) FILTER (WHERE kind = 'service' AND status = 'suspended') AS services_suspended
FROM (SELECT 'user' AS kind,status FROM wyrd.auth_users WHERE status <> 'deleted'
UNION ALL SELECT 'service' AS kind,status FROM wyrd.auth_service_accounts WHERE principal_kind = 'service' AND status <> 'deleted') principals;

SELECT count(*) AS roles FROM wyrd.auth_roles;
```

Two plain scalar sections. The union is one homogeneous principal universe, not result tags. Existing compact-summary source: PRINCIPALS Q/auth/principal_directory.rs:161-175. Use TenantConn and source admin permission.

### J9 — Redacted issuer page

```sql
SELECT issuer_url,jwks_uri,expected_audience,client_id,client_auth,claim_mapping,group_role_map,default_roles,principal_kind,jwks_ttl_secs FROM wyrd.auth_trusted_issuers WHERE ($1::text IS NULL OR issuer_url > $1) AND client_auth IN ('SecretBasic','SecretPost') ORDER BY issuer_url LIMIT 51;
```

Secret-only version shown; all-issuer page omits that one predicate. Do not select sealed secrets. Branch source: PRINCIPALS Q/auth/trusted_issuers.rs:22-48. Retain existing operator page view_columns projection and connection_id cursor; no SQL secret loading.

## Exact deletions and tests to rewrite

| ID | Exact core boundary | Replacement/owner |
|---|---|---|
| X24 | Q/auth/principal_directory.rs:50-75 assignable_principals_sql correlated role JSON; :25-27 correlated first-issuer lookup; Q/auth/roles.rs:58-71 LIST_ROLES_SQL correlated per-role count. | J5-J7 and one bounded issuer-label set read; CLOSE-13. Keep direct/group grant semantics and principal eligibility. |

Rewrite principal directory/role HTTP and pg_principal_roles tests for direct+inherited duplicates, deleted/ineligible accounts, paged grants and redacted secrets. Capture whole-page layout+tab counts for GitHub/Gateway/Secrets at both sizes; no new client-surface campaign.

## Named branch salvage

Port only the following commit/symbol hunks under delete-list.md, BRANCH SALVAGE. Its per-commit file/range list is the maximum candidate source; the narrower symbol restriction wins. All unlisted hunks are excluded, generated files are regenerated and old evidence is not proof.

Commit afdca2754:

CLOSE-13: compact counts, redacted bounded issuer/Operator/platform directories and HTTP/UI consumers only. Exclude broad client projections, new mutable state, account grant JSON and correlated Roles counts. Port count query without manual TenantConn tenant predicates.

- crates/wyrd-spec/src/auth/platform_identity.rs: +241,22.
- crates/wyrd-spec/src/auth/tenant_admin.rs: +6, +114,38.
- crates/wyrd-spec/src/operator_connection.rs: +513,31.
- crates/wyrd/wyrd-server/src/components/operators/routes.rs: +10,2, +19,2, +99,2, +103,2, +108, +110,3, +123,5, +131,8, +140,3.
- crates/wyrd/wyrd-server/src/components/operators/service.rs: +15, +32,4, +154,2, +158,3, +164,9, +184,2, +189,8.
- crates/wyrd/wyrd-server/src/components/platform/identity.rs: +15,2, +36,2, +49, +60, +696,3, +711, +713, +715,2, +724, +728, +730,7, +747,26.
- crates/wyrd/wyrd-server/src/components/platform/provisioning.rs: +45, +570,2, +584,2, +589,29, +620.
- crates/wyrd/wyrd-server/src/components/platform/routes.rs: +16,2, +29, +313, +321, +323, +325,2, +333, +337, +339,7, +347, +353,22.
- crates/wyrd/wyrd-server/src/components/platform/social.rs: +25,2, +35, +53, +125,69.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/platform/ui/+page.server.ts: +2,0, +13,9, +23,3, +28, +30,4.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/platform/ui/admins/+page.server.ts: +6,8.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/platform/ui/admins/+page.svelte: +33.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/platform/ui/workspaces/+page.server.ts: +8,8.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/platform/ui/workspaces/+page.svelte: +44.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/settings/(admin)/+layout.server.ts: +6,3, +13,3.
- crates/wyrd/wyrd-sql/src/queries/auth/trusted_issuers.rs: +12, +22,27, +157,24.
- crates/wyrd/wyrd-sql/src/queries/operator_connections.rs: +47,3, +53,7, +173,2, +180,2, +184,2.
- crates/wyrd/wyrd-sql/src/queries/platform/principals.rs: +205,29.
- crates/wyrd/wyrd-sql/src/queries/platform/tenants.rs: +75,43.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.
- 17c4adf8c: discard merge result from delivery. Read individual source commits only; never replay this integration.
- f6b6edfb8: discard from delivery. Not adopted: client-surface expansion, generated artifacts or historical evidence; HTTP/UI-only ruling supersedes the extra projections.
- aa63b3396: discard merge result from delivery. Read individual source commits only; never replay this integration.

Commit bf52bb058:

CLOSE-13: ACCESS_COUNTS_SQL scalar counts, bounded/redacted issuer settings and summary HTTP/UI use only; discard PRINCIPAL_ACCESS_SQL/grants JSON, clients and evidence. Adapt scalar aggregate into two plain section reads if independent Role total is packed.

- crates/wyrd/wyrd-server/src/components/platform/identity.rs: +37,2, +723,5.
- crates/wyrd/wyrd-server/src/components/platform/provisioning.rs: +603,3.
- crates/wyrd/wyrd-server/src/components/platform/routes.rs: +333,5.
- crates/wyrd/wyrd-server/src/components/platform/social.rs: +26,2.
- crates/wyrd/wyrd-server/src/components/principals/access.rs: +17,5, +27,5, +134,3.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/settings/(admin)/people/+page.server.ts: +13, +15, +18.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/settings/(admin)/people/+page.svelte: +25, +66.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/settings/(admin)/secrets/+page.server.ts: +38, +134, +167.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/settings/(admin)/service-accounts/+page.server.ts: +12, +14, +17.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/settings/(admin)/service-accounts/+page.svelte: +19, +39.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.
- d951862ab: discard merge result from delivery. Read individual source commits only; never replay this integration.

Commit c842f26c9:

CLOSE-13: redacted ViewRow/view_columns projection and bounded Operator page only; Roles correlated count changes not adopted.

- crates/wyrd/wyrd-server/src/components/admin/routes.rs: +2345,3, +2353, +2416,7.
- crates/wyrd/wyrd-server/src/components/operators/service.rs: +186, +190,2.
- crates/wyrd/wyrd-sql/src/queries/operator_connections.rs: +26,9, +37, +57, +60, +182,2, +191,2, +197, +267, +269, +279,0, +286,2, +292, +300,29, +330, +346,10.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.
- da10ca665: discard from delivery. Not adopted: client-surface expansion, generated artifacts or historical evidence; HTTP/UI-only ruling supersedes the extra projections.
- 636ddbdd4: discard from delivery. Not adopted: client-surface expansion, generated artifacts or historical evidence; HTTP/UI-only ruling supersedes the extra projections.
- f66167adf: discard from delivery. Not adopted: client-surface expansion, generated artifacts or historical evidence; HTTP/UI-only ruling supersedes the extra projections.

## Ordered acceptance and execution evidence

Implement cohesive behavior, then record actual focused commands/results and candidate identity here. Do not manufacture RED from environment or build failures. Use existing runners and StatementCapture. Scenarios define coverage, not a forced order or a new framework.

1. Open every named panel through its real HTTP/UI consumer and compare content, order, labels, links and interactions with the reference. Empty, loading, denied, unavailable and failed sources remain distinct. No count derived from a capped display list is labeled complete.
2. At 1 and 50 displayed rows (and the existing larger retained fixtures where applicable), assert the fixed data-statement budget in findings-disposition.md, Budget ledger. Capture total HTTP, PostgreSQL data/control/permission statements, Bifrost statements and dependent waves including shared layouts. No per-row reads; opening a continuation issues only that page, never page-one-through-N replay.
3. Seed multi-day Bifrost published plus live data and run EXPLAIN/EXPLAIN ANALYZE for each changed read shape. Show real time-partition and stamped-dimension/identity file pruning. Identity-only P10 reads explicitly demonstrate Bloom/file pruning and explain why time pruning is unavailable; do not invent timestamp windows. Do not require absence of a Bifrost sort.
4. For each changed PostgreSQL read, EXPLAIN at the large fixture proves the intended existing/proposed identity, latest, primary, listing or binding index. No per-row correlated lookup/count subplans. Mark a storage type N/A only when no read of that storage changes; counts over a matching range are distinguished from scanning unrelated rows.
5. Run as both a user and service account with scoped grants. Authorized panels expose only allowed tenant/parent/source rows. Without the needed grant the panel refuses and exposes no counts/identities from that source. A mixed-source derived query must authorize every source; independent authorized panels remain usable.
6. Re-run Open in Query on the exact producing SQL/binds and compare the displayed dataset. Browser only formats/layouts rows, never changes their measured population or mathematical values.

Whole-page GitHub/Gateway/Secrets capture includes the shared settings layout. Keep PRINCIPALS index/MERGE_HEAD untouched; verify ports against committed branch source, not the conflicted merge.

## Verification and handoff

Future execution only; none is claimed in this draft. Discover the owning mise task/selector before running the focused test. UI source changes require mise run ui:check; schema/generated contract changes also require mise run codegen:check. Use the narrow relevant Rust/PostgreSQL/Bifrost lane during implementation, not gate per scenario. No benchmark, new harness, ignored/weakened test or synthetic host load. Full aggregate and journey evidence is collected once in CLOSE-16.

Return implemented with exact behavior/verification evidence and limitations. Maintainer initiates review. Findings first compare the mock and plainness, name the user-visible defect or growing budget, and state the plain fix. After two FIX_REQUIRED rounds stop and escalate; do not automatically generate a third remediation or alter approved design.
