---
id: CLOSE-11
spec: SPEC-wyrd-ui-refresh
status: proposed
depends_on: [CLOSE-10]
---

# Plain Gateway Overview and administration

## Outcome and scope

Gateway Overview: calls/outcomes/latency/models/token/cost figures; Deployments; Pricing and selected history; Controls budgets/limits/fallback/governance/capture.

This is a draft, not implementation authorization. Existing pricing immutability and cache/admission decisions stay. No new snapshot, quota or cache machinery.

## Existing owners and connected flow

Use findings-disposition.md's verified core owners and literal SQL below. Inputs are the authenticated viewer, explicit range/cut, exact Card/provider identity and bounded cursor. Outputs are independently loaded typed panel rows. Source authorization runs before source IO and filtering precedes pagination. No viewer query substitutes SYSTEM. Retain existing timeout/cancellation and stable problem responses.

## Ownership and dependencies

One implementer works in the core wyrd-ui-refresh checkout on change/wyrd-ui-refresh, one task at a time. You are not alone in the codebase: preserve other edits and adapt to them. Do not create or use per-task worktrees. Do not merge/finish an old branch, reset/stash/checkout, change Git identity, commit or push. The preceding task dependency includes sequential scheduling; proposal.md, Implementation order states the shared-file/domain dependency. Do not launch review; return the candidate to the maintainer.

## Mock panels and reference

Gateway Overview: calls/outcomes/latency/models/token/cost figures; Deployments; Pricing and selected history; Controls budgets/limits/fallback/governance/capture.

Reference: changes/active/wyrd-ui-refresh/design/mock and, for Verify/PR/execution, changes/active/verification-workflow-ui/design/mock. Preserve recorded deviations in implementation-plan.md, Maintainer rulings. A new deviation or schema/engine/contract/harness addition requires maintainer approval first. All source locations in this task are on change/wyrd-ui-refresh at the initial bce7e1c5a unless a salvage branch is named.

## Final panel SQL and code

### G1 — Gateway totals

```sql
SELECT count(*) AS requests,count(*) FILTER (WHERE outcome <> 'succeeded' AND NOT refused) AS failed,count(*) FILTER (WHERE refused) AS refused FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND ($3::text IS NULL OR requested_deployment = $3);
```

FAILED is outcome <> 'succeeded' AND NOT refused; UNPRICED is cost IS NULL AND NOT refused AND (outcome = 'succeeded' OR usage IS NOT NULL). Verified H/gateway.ts:31-41. The audit's outcome = 'failed' narrows failures incorrectly. Calls are counted before expanding usage. An outcome refused must not also be subtracted as failed from succeeded.

### G2 — Gateway request timeline

```sql
SELECT date_bin($4::interval,started_at) AS at,outcome,refused,count(*) AS requests FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND ($3::text IS NULL OR requested_deployment = $3) GROUP BY at,outcome,refused ORDER BY at,outcome,refused LIMIT 2001;
```

### G3 — Gateway latency

```sql
SELECT date_bin($4::interval,started_at) AS at,percentile_cont(0.5) WITHIN GROUP (ORDER BY date_part('epoch',terminal_at)-date_part('epoch',started_at)) AS p50,percentile_cont(0.95) WITHIN GROUP (ORDER BY date_part('epoch',terminal_at)-date_part('epoch',started_at)) AS p95 FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND ($3::text IS NULL OR requested_deployment = $3) GROUP BY at ORDER BY at LIMIT 201;
```

### G4 — Gateway model rows

```sql
SELECT requested_deployment,requested_model['model'] AS model,count(*) AS requests,count(*) FILTER (WHERE outcome <> 'succeeded' AND NOT refused) AS failed,count(*) FILTER (WHERE refused) AS refused,percentile_cont(0.95) WITHIN GROUP (ORDER BY date_part('epoch',terminal_at)-date_part('epoch',started_at)) AS p95 FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND ($3::text IS NULL OR requested_deployment = $3) GROUP BY requested_deployment,requested_model['model'] ORDER BY requests DESC,requested_deployment,model LIMIT 201;
```

### G5 — Costs by currency

```sql
SELECT currency,CAST(sum(CAST(cost AS DECIMAL(38,12))) AS VARCHAR) AS amount FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND ($3::text IS NULL OR requested_deployment = $3) AND cost IS NOT NULL GROUP BY currency ORDER BY currency LIMIT 101;
```

For Service scalar use workload_card_uid=$3, for Service Charts enforce union population. Do not CAST money to DOUBLE or combine currencies. Service per-component costs add subject_card_uid group and bounded declared/null predicate.

### G6 — Token quantities by model/dimension

```sql
SELECT requested_deployment,model,u['dimension'] AS dimension,CAST(sum(CAST(u['quantity'] AS DECIMAL(38,12))) AS VARCHAR) AS tokens FROM (SELECT requested_deployment,requested_model['model'] AS model,unnest(usage) AS u FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND ($3::text IS NULL OR requested_deployment = $3)) used WHERE u['unit'] = 'tokens' GROUP BY requested_deployment,model,u['dimension'] ORDER BY requested_deployment,model,dimension LIMIT 2001;
```

A token timeline adds date_bin(started_at) to this one panel query instead of model if that chart is displayed. Service by-component variant selects/groups subject_card_uid; scalar variant omits model groups. UNNEST usage alone: no NULL marker and no call-cost aggregate on expanded rows.

### G7 — Model cost rows

```sql
SELECT requested_deployment,requested_model['model'] AS model,currency,CAST(sum(CAST(cost AS DECIMAL(38,12))) AS VARCHAR) AS amount FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND ($3::text IS NULL OR requested_deployment = $3) AND cost IS NOT NULL GROUP BY requested_deployment,requested_model['model'],currency ORDER BY requested_deployment,model,currency LIMIT 2001;
```

Join already aggregated model/currency rows for presentation; they are not a complete pricing catalog. The month-unpriced card keeps its own existing scalar aggregate, independent of deployment filter when its contract says tenant-month.

### G8 — Month unpriced calls

```sql
SELECT count(*) FILTER (WHERE cost IS NULL AND NOT refused AND (outcome = 'succeeded' OR usage IS NOT NULL)) AS unpriced
FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz;
```

$1/$2 are the UTC month through the current cut; preserve the existing requested period/tenant scope. Source: change/wyrd-ui-refresh H/gateway.ts:31-41,96-113. One Bifrost scalar on the Controls budget in addition to configuration P statements.

### J1 — Gateway deployments and policy

```sql
SELECT d.name,d.deployment,c.state AS credential_state FROM wyrd.gateway_provider_deployments d LEFT JOIN wyrd.gateway_provider_credentials c ON c.data_tenant_id = d.data_tenant_id AND c.name = d.credential_name AND c.provider = d.credential_provider WHERE d.name > coalesce($1,'') ORDER BY d.name LIMIT $2;

SELECT fallback,governance,capture FROM wyrd.gateway_policies;
```

Actual tables/columns verified migration 20260924000000_gateway_administration.sql:18-128. TenantConn/RLS, viewer gateway:read. Compose typed sections in Rust. Do not affect admission snapshots/caches. Controls adds bounded deployments/models and existing active-currency read as separate query.

### J2 — Pricing model page

```sql
SELECT models.deployment,models.model,d.deployment AS stored FROM (
 SELECT deployment,model FROM wyrd.gateway_model_pricing GROUP BY deployment,model
 UNION SELECT d.name AS deployment,m.model FROM wyrd.gateway_provider_deployments d CROSS JOIN LATERAL jsonb_array_elements_text(coalesce(d.deployment->'models','[]'::jsonb)) AS m(model)
) models LEFT JOIN wyrd.gateway_provider_deployments d ON d.name = models.deployment WHERE (models.deployment,models.model) > (coalesce($1,''),coalesce($2,'')) ORDER BY models.deployment,models.model LIMIT $3;
```

This is a homogeneous identity collection; UNION expresses model membership, not panel tags. Read in-force tenant versions for this bounded identity page with one set query J3. Catalog fallback remains existing memory owner. No recursive per-model family walk.

### J3 — In-force pricing page

```sql
SELECT DISTINCT ON (deployment,model) deployment,model,entry,active,effective_at FROM wyrd.gateway_model_pricing WHERE active AND effective_at <= $3::timestamptz AND (deployment,model) IN (SELECT * FROM unnest($1::text[],$2::text[])) ORDER BY deployment,model,effective_at DESC;
```

Use J10 for the existing any-active override flag; never use LIMIT 1 across all models. Preserve immutable version writes and future effective times. gateway_model_pricing_active_idx is existing; migration 20261125005100_gateway_active_pricing.sql:8. Exactly one row per visible model, not per-row SQL.

### J4 — Selected price history

```sql
SELECT entry,active,effective_at,version FROM wyrd.gateway_model_pricing WHERE deployment = $1 AND model = $2 AND ($3::timestamptz IS NULL OR effective_at < $3) ORDER BY effective_at DESC LIMIT 51;
```

Verified migration 20260924000000_gateway_administration.sql:127 has UNIQUE(data_tenant_id,deployment,model,effective_at). Effective time alone is therefore a complete cursor within one model; do not add tie machinery for an unreachable state. Read one selected model, never an optional nested history envelope.

### J10 — Active override and pricing currency

```sql
SELECT deployment,model,bool_or(active) AS overridden FROM wyrd.gateway_model_pricing WHERE (deployment,model) IN (SELECT * FROM unnest($1::text[],$2::text[])) GROUP BY deployment,model ORDER BY deployment,model;

SELECT entry->>'currency' AS currency FROM wyrd.gateway_model_pricing WHERE active LIMIT 1;
```

Existing active currencies are constrained to agree at the governance owner, Q/gateway.rs:204-212. Missing active tenant currency falls back to the existing catalog default, not a new policy. Pricing uses five P data statements: model page with stored deployment, in-force page, override page, active currency, governance policy. History adds one. No per-model query. Controls uses policy + deployment models + currency, and separately G8 for the unpriced card.

## Exact deletions and tests to rewrite

| ID | Exact core boundary | Replacement/owner |
|---|---|---|
| X21 | H/gateway.ts:68-93 grouping/marker read, :156-180 set decoder and maps required only for shape flags. | G1-G7 and typed panel results; CLOSE-11. Keep RANGES, formatting, exact decimal strings and separately authorized controls. |
| X22 | Q/gateway.rs:246-264 DEPLOYMENTS_VIEW_SQL JSON envelope, :268-288 CONTROLS_VIEW_SQL envelope, :327-399 PRICING_VIEW_SQL recursive key walk/nested page/history; S/components/gateway/service/views.rs:91-125 envelope-only StoredDeploymentState/StoredModel/StoredHistory decoding. | J1-J4 typed sections; CLOSE-11. Keep actual in-force pricing/currency semantics and cache/admission snapshot owner. |
| X28f | H/gateway.test.ts:119-129 marker rows, one scan, GROUPING SETS and CASE-percentile literal. | Empty/no usage, multiple usage entries, refused vs failed, exact percentiles and separate currencies with one call counted once; fixed G1-G7 ceiling. CLOSE-11. |

Rewrite gateway.test.ts and existing gateway administration/invocation HTTP seams. Validate one call with multiple/empty usage entries, refused vs failed, exact decimal currencies, future/retired price versions and refused duplicate effective times and continuation.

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
