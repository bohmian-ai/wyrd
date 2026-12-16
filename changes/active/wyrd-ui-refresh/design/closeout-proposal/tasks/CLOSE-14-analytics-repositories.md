---
id: CLOSE-14
spec: SPEC-wyrd-ui-refresh
status: proposed
depends_on: [CLOSE-13]
---

# Saved analytics and Repository collections

## Outcome and scope

Saved Query/Chart/Dashboard libraries, exact open/dependencies, revision/reference pages and associated saved charts; Registry Repository declared/undeclared/readiness listing and exact policy/activity. Query workbench/profile/cancellation remains the existing owner.

This is a draft, not implementation authorization. P12 pagination approvals; P1 generated key prerequisite for K1. Preserve all existing saved-analytics public surfaces named by spec; HTTP/UI-only rule applies only to optimization additions.

## Existing owners and connected flow

Use findings-disposition.md's verified core owners and literal SQL below. Inputs are the authenticated viewer, explicit range/cut, exact Card/provider identity and bounded cursor. Outputs are independently loaded typed panel rows. Source authorization runs before source IO and filtering precedes pagination. No viewer query substitutes SYSTEM. Retain existing timeout/cancellation and stable problem responses.

## Ownership and dependencies

One implementer works in the core wyrd-ui-refresh checkout on change/wyrd-ui-refresh, one task at a time. You are not alone in the codebase: preserve other edits and adapt to them. Do not create or use per-task worktrees. Do not merge/finish an old branch, reset/stash/checkout, change Git identity, commit or push. The preceding task dependency includes sequential scheduling; proposal.md, Implementation order states the shared-file/domain dependency. Do not launch review; return the candidate to the maintainer.

## Mock panels and reference

Saved Query/Chart/Dashboard libraries, exact open/dependencies, revision/reference pages and associated saved charts; Registry Repository declared/undeclared/readiness listing and exact policy/activity. Query workbench/profile/cancellation remains the existing owner.

Reference: changes/active/wyrd-ui-refresh/design/mock and, for Verify/PR/execution, changes/active/verification-workflow-ui/design/mock. Preserve recorded deviations in implementation-plan.md, Maintainer rulings. A new deviation or schema/engine/contract/harness addition requires maintainer approval first. All source locations in this task are on change/wyrd-ui-refresh at the initial bce7e1c5a unless a salvage branch is named.

## Final panel SQL and code

### Y1 — Exact asset and dependencies

```sql
SELECT a.id,a.kind,a.current_revision,a.service_family,a.maintainer,r.revision,r.title,r.description,r.definition FROM wyrd.analytics_assets a JOIN wyrd.analytics_asset_revisions r ON r.data_tenant_id = a.data_tenant_id AND r.asset_id = a.id AND r.revision = coalesce($2,a.current_revision) WHERE a.id = $1;

SELECT x.target_id,x.target_revision,p.title,p.description,p.definition FROM wyrd.analytics_asset_references x JOIN wyrd.analytics_asset_revisions p ON p.data_tenant_id = x.data_tenant_id AND p.asset_id = x.target_id AND p.revision = x.target_revision WHERE x.asset_id = $1 AND x.revision = $2 AND ($3::uuid IS NULL OR x.target_id > $3) ORDER BY x.target_id,x.target_revision LIMIT 51;
```

Reuse ASSET_AT_SQL/PINS_SQL typed mapping and per-source authorization; this sketch narrows displayed columns but does not remove response fields. If a chart execution needs every declared dependency, respect its existing explicit definition bound and batch exact pins; pagination is for displayed dependency collections, never execute a partial dashboard as complete. No opened discriminator.

### Y2 — Asset revision page

```sql
SELECT revision,title,description,definition,created_by,created_at FROM wyrd.analytics_asset_revisions WHERE asset_id = $1 AND ($2::integer IS NULL OR revision < $2) ORDER BY revision DESC LIMIT 51;
```

### Y3 — Referencing asset page

```sql
SELECT a.id,a.kind,a.current_revision,a.updated_at,r.title,x.target_revision FROM wyrd.analytics_assets a JOIN wyrd.analytics_asset_revisions r ON r.data_tenant_id = a.data_tenant_id AND r.asset_id = a.id AND r.revision = a.current_revision JOIN wyrd.analytics_asset_references x ON x.data_tenant_id = a.data_tenant_id AND x.asset_id = a.id AND x.revision = a.current_revision WHERE x.target_id = $1 AND ($2::timestamptz IS NULL OR (a.updated_at,a.id) < ($2,$3::uuid)) ORDER BY a.updated_at DESC,a.id DESC LIMIT 51;
```

Retain viewer asset visibility before LIMIT; referenced asset IDs do not grant source query authority. Actual schema: migration 20261125003000_analytics_assets.sql:12-83.

### K1 — Repository page owner

```sql
WITH visible_cards AS (
 SELECT card_uid,name,version,spec,selected_at,version_precedence FROM wyrd.cards
 WHERE kind = 'Repository' AND status <> 'deleted'
 AND ($1::boolean OR card_uid = ANY($2::uuid[]) OR name = ANY($3::text[]))
), reach AS (
 SELECT r->>'repository_id' AS repository_id,min(r->>'full_name') AS full_name
 FROM wyrd.github_installations g,jsonb_array_elements(g.repositories) r GROUP BY r->>'repository_id'
), families AS (
 SELECT name,count(*) AS versions FROM visible_cards GROUP BY name
), newest AS (
 SELECT DISTINCT ON (name) name,version,spec FROM visible_cards ORDER BY name,version_precedence DESC,card_uid DESC
), selected AS (
 SELECT name,version,spec FROM visible_cards WHERE selected_at IS NOT NULL
), declared AS (
 SELECT f.name,f.versions,n.spec->>'repository_id' AS repository_id,coalesce(s.version,n.version) AS opens,s.version AS selected_version,coalesce(jsonb_array_length(s.spec->'verified_by'),0) AS bindings
 FROM families f JOIN newest n USING(name) LEFT JOIN selected s USING(name)
), repositories AS (
 SELECT d.name IS NULL AS undeclared,coalesce(d.name,r.full_name,r.repository_id) AS sort_key,d.name,coalesce(d.repository_id,r.repository_id) AS repository_id,r.full_name,coalesce(d.versions,0) AS versions,d.opens,d.selected_version,coalesce(d.bindings,0) AS bindings,
 CASE WHEN d.name IS NULL THEN 'undeclared' WHEN d.selected_version IS NULL THEN 'unselected' WHEN r.full_name IS NULL THEN 'inactive' WHEN d.bindings = 0 THEN 'none' ELSE 'ready' END AS readiness
 FROM declared d FULL OUTER JOIN reach r ON r.repository_id = d.repository_id
), filtered AS (
 SELECT * FROM repositories WHERE (NOT undeclared OR $4::boolean)
 AND ($5::text IS NULL OR strpos(lower(coalesce(name,'') || ' ' || coalesce(full_name,'')),lower($5)) > 0)
 AND ($6::text[] IS NULL OR readiness = ANY($6))
)
SELECT * FROM filtered WHERE ($7::boolean IS NULL OR (undeclared,sort_key) > ($7,$8::text)) ORDER BY undeclared,sort_key LIMIT 51;
```

The result is one homogeneous Repository collection, including reachable undeclared entries as the existing contract requires. undeclared and readiness are real business fields; no code splits tagged result shapes. Viewer visibility is applied before family/version selection. $1 is the all-Repository grant, $2 exact readable UIDs, $3 readable family names; $4 is permitted undeclared discovery. Retain existing independent GitHub connection authority before exposing reach. version_precedence is the approved P1 generated key, not an existing core column. selected_at is declared by migration 20261111000002_repository_cards.sql; versions/readiness/reach fields match Q/cards/lookup.rs:372-412. No arrays of all versions, recursive family walk or empty sentinel row.

### K2 — Repository total

```sql
WITH visible_cards AS (
 SELECT card_uid,name,version,spec,selected_at,version_precedence FROM wyrd.cards
 WHERE kind = 'Repository' AND status <> 'deleted'
 AND ($1::boolean OR card_uid = ANY($2::uuid[]) OR name = ANY($3::text[]))
), reach AS (
 SELECT r->>'repository_id' AS repository_id,min(r->>'full_name') AS full_name
 FROM wyrd.github_installations g,jsonb_array_elements(g.repositories) r GROUP BY r->>'repository_id'
), families AS (
 SELECT name,count(*) AS versions FROM visible_cards GROUP BY name
), newest AS (
 SELECT DISTINCT ON (name) name,version,spec FROM visible_cards ORDER BY name,version_precedence DESC,card_uid DESC
), selected AS (
 SELECT name,version,spec FROM visible_cards WHERE selected_at IS NOT NULL
), declared AS (
 SELECT f.name,f.versions,n.spec->>'repository_id' AS repository_id,coalesce(s.version,n.version) AS opens,s.version AS selected_version,coalesce(jsonb_array_length(s.spec->'verified_by'),0) AS bindings
 FROM families f JOIN newest n USING(name) LEFT JOIN selected s USING(name)
), repositories AS (
 SELECT d.name IS NULL AS undeclared,coalesce(d.name,r.full_name,r.repository_id) AS sort_key,d.name,coalesce(d.repository_id,r.repository_id) AS repository_id,r.full_name,coalesce(d.versions,0) AS versions,d.opens,d.selected_version,coalesce(d.bindings,0) AS bindings,
 CASE WHEN d.name IS NULL THEN 'undeclared' WHEN d.selected_version IS NULL THEN 'unselected' WHEN r.full_name IS NULL THEN 'inactive' WHEN d.bindings = 0 THEN 'none' ELSE 'ready' END AS readiness
 FROM declared d FULL OUTER JOIN reach r ON r.repository_id = d.repository_id
), filtered AS (
 SELECT * FROM repositories WHERE (NOT undeclared OR $4::boolean)
 AND ($5::text IS NULL OR strpos(lower(coalesce(name,'') || ' ' || coalesce(full_name,'')),lower($5)) > 0)
 AND ($6::text[] IS NULL OR readiness = ANY($6))
)
SELECT count(*) AS total FROM filtered;
```

Same filters/visibility as K1, independent of cursor. Exact count over its matching index ranges; no synthetic empty page row. One collection plus one scalar is 2P.

### E0 — Verification owner execution rows

```sql
WITH accepted AS (
 SELECT execution_id,recorded_at,verifier_card_uid,verifier_ref,binding_id,group_id,origin,queue_execution,subject_kind,subject_name,subject_version,subject_card_uid,workload_card_uid,service_name,service_version,deployment_environment,run_id
 FROM bifrost.verification.execution_inputs WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz
), lifecycle AS (
 SELECT execution_id,last_value(status ORDER BY occurred_at,event_id) AS status
 FROM bifrost.verification.execution_events
 WHERE occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND event = 'status' AND execution_id IN (SELECT execution_id FROM accepted)
 GROUP BY execution_id
), checkpoint AS (
 SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id
 FROM bifrost.verification.execution_events
 WHERE occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND event = 'checkpoint' AND execution_id IN (SELECT execution_id FROM accepted)
 GROUP BY execution_id
)
SELECT i.*,r.result_id,r.verdict,r.ended_at,
 CASE WHEN i.queue_execution THEN coalesce(l.status,'pending') WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END AS status
FROM accepted i LEFT JOIN lifecycle l ON l.execution_id = i.execution_id LEFT JOIN checkpoint c ON c.execution_id = i.execution_id
LEFT JOIN bifrost.verification.results r ON r.execution_id = i.execution_id AND (NOT i.queue_execution OR r.result_id = c.result_id)
AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz
```

This is one homogeneous lifecycle relation, not a packed panel program. $3 is the real retained-history start from existing retention metadata, $4 the fixed investigation cut; an unbounded-retention table has no fabricated start, so omit that lower predicate and record the approved P10 exception. Accepted range is independent of completion range. Checkpoints/results after the acceptance range remain eligible through the cut. queue_execution, not an assumed origin list, selects queued/direct semantics. verifier_ref is approved salvage. This server-owned derived relation is inlined per query; it is not a new physical table or database view. No SYSTEM authority. Each source uses current viewer grants and managed parent masking. Exact/group readers select bounded exact execution IDs instead of accepted range, with the same checkpoint-selection and lifecycle semantics.

### Y4 — Saved analytics listing final code

Keep Q/analytics.rs:471-519 list_query's existing validated optional-predicate construction and visibility arguments, producing one ordered LIMIT page. Its QueryBuilder alone is not a user defect and is not a reason to replace indexed predicates with broad optional-OR SQL. Delete only the opened-shape and unbounded collections in X26. Bind every value; paginate by updated_at,id, retain maintainer/granted/family visibility before LIMIT. One P data statement. This is final retained code, not a pending SQL redesign.

A34 — Exact inspection still reads PostgreSQL queue state. Verified core S/components/verification/service/inspection.rs:538-565 retained() opens a tenant transaction and calls queue.execution_status even for Action::Read; :491-497 is the separate mutation-authorization path. User effect: history depends on queue retention/SQL rather than retained Bifrost records. Settled storage ruling requires Bifrost-only history. CLOSE-02 splits the read path onto caller-bound InputResolver/E0 and retains the PostgreSQL queue path only for mutations/recovery coordination. Read history adds zero PostgreSQL queue statements; normal permission/Card-definition reads are counted independently. This is a verified core finding, not a reason to adopt VERIFY's PostgreSQL composed inspection. Tests cover an execution with its queue row absent and refuse cross-parent/tenant access. Authority: implementation-plan.md, Verification history ruling; Q5.

## Exact deletions and tests to rewrite

| ID | Exact core boundary | Replacement/owner |
|---|---|---|
| X25 | Q/cards/lookup.rs:378-381 version arrays; :439-442 synthetic counted empty-row join; CountedRow/null page decoding :444-460. | K1/K2 ordinary domain rows and separate scalar, CLOSE-14. Do not drop reachable undeclared repositories, selection/readiness or visibility predicates. |
| X26 | Q/analytics.rs:597-621 ASSET_QUERY_SQL opened discriminator/UNION and opened decoder; :526-546 unbounded revision/reference reads. | Existing ASSET_AT_SQL/PINS_SQL at :95-121; Y1-Y3 paged collections; CLOSE-14. list_query :471-519 may retain its simple optional-predicate builder if it preserves index plans; builder existence alone is not a defect. |

Rewrite asset opened-tag tests and repository count-sentinel tests as empty/populated/filtered/paged/denied behavior; retain optimistic save, pin authorization, cancellation and dashboard concurrency journeys. No tests of QueryBuilder spelling.

## Named branch salvage

None. In particular, no TASK-001 branch hunk enters core. The previous task may already supply shared kept behavior.

## Ordered acceptance and execution evidence

Implement cohesive behavior, then record actual focused commands/results and candidate identity here. Do not manufacture RED from environment or build failures. Use existing runners and StatementCapture. Scenarios define coverage, not a forced order or a new framework.

1. Open every named panel through its real HTTP/UI consumer and compare content, order, labels, links and interactions with the reference. Empty, loading, denied, unavailable and failed sources remain distinct. No count derived from a capped display list is labeled complete.
2. At 1 and 50 displayed rows (and the existing larger retained fixtures where applicable), assert the fixed data-statement budget in findings-disposition.md, Budget ledger. Capture total HTTP, PostgreSQL data/control/permission statements, Bifrost statements and dependent waves including shared layouts. No per-row reads; opening a continuation issues only that page, never page-one-through-N replay.
3. Seed multi-day Bifrost published plus live data and run EXPLAIN/EXPLAIN ANALYZE for each changed read shape. Show real time-partition and stamped-dimension/identity file pruning. Identity-only P10 reads explicitly demonstrate Bloom/file pruning and explain why time pruning is unavailable; do not invent timestamp windows. Do not require absence of a Bifrost sort.
4. For each changed PostgreSQL read, EXPLAIN at the large fixture proves the intended existing/proposed identity, latest, primary, listing or binding index. No per-row correlated lookup/count subplans. Mark a storage type N/A only when no read of that storage changes; counts over a matching range are distinguished from scanning unrelated rows.
5. Run as both a user and service account with scoped grants. Authorized panels expose only allowed tenant/parent/source rows. Without the needed grant the panel refuses and exposes no counts/identities from that source. A mixed-source derived query must authorize every source; independent authorized panels remain usable.
6. Re-run Open in Query on the exact producing SQL/binds and compare the displayed dataset. Browser only formats/layouts rows, never changes their measured population or mathematical values.

## Verification and handoff

Future execution only; none is claimed in this draft. Discover the owning mise task/selector before running the focused test. UI source changes require mise run ui:check; schema/generated contract changes also require mise run codegen:check. Use the narrow relevant Rust/PostgreSQL/Bifrost lane during implementation, not gate per scenario. No benchmark, new harness, ignored/weakened test or synthetic host load. Full aggregate and journey evidence is collected once in CLOSE-16.

Return implemented with exact behavior/verification evidence and limitations. Maintainer initiates review. Findings first compare the mock and plainness, name the user-visible defect or growing budget, and state the plain fix. After two FIX_REQUIRED rounds stop and escalate; do not automatically generate a third remediation or alter approved design.
