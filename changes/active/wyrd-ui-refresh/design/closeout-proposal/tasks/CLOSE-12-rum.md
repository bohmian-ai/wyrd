---
id: CLOSE-12
spec: SPEC-wyrd-ui-refresh
status: proposed
depends_on: [CLOSE-11]
---

# Separate RUM Performance panels and application reads

## Outcome and scope

RUM application picker, Sessions, timeline, Errors/detail and Performance vitals/resources/support/sampling. Existing source-map error journey remains.

This is a draft, not implementation authorization. No approved RUM mock; use spec plus approved idioms and existing no-mock ruling. Q5 viewer grants apply.

## Existing owners and connected flow

Use findings-disposition.md's verified core owners and literal SQL below. Inputs are the authenticated viewer, explicit range/cut, exact Card/provider identity and bounded cursor. Outputs are independently loaded typed panel rows. Source authorization runs before source IO and filtering precedes pagination. No viewer query substitutes SYSTEM. Retain existing timeout/cancellation and stable problem responses.

## Ownership and dependencies

One implementer works in the core wyrd-ui-refresh checkout on change/wyrd-ui-refresh, one task at a time. You are not alone in the codebase: preserve other edits and adapt to them. Do not create or use per-task worktrees. Do not merge/finish an old branch, reset/stash/checkout, change Git identity, commit or push. The preceding task dependency includes sequential scheduling; proposal.md, Implementation order states the shared-file/domain dependency. Do not launch review; return the candidate to the maintainer.

## Mock panels and reference

RUM application picker, Sessions, timeline, Errors/detail and Performance vitals/resources/support/sampling. Existing source-map error journey remains.

Reference: changes/active/wyrd-ui-refresh/design/mock and, for Verify/PR/execution, changes/active/verification-workflow-ui/design/mock. Preserve recorded deviations in implementation-plan.md, Maintainer rulings. A new deviation or schema/engine/contract/harness addition requires maintainer approval first. All source locations in this task are on change/wyrd-ui-refresh at the initial bce7e1c5a unless a salvage branch is named.

## Final panel SQL and code

### U1 — RUM vitals

```sql
SELECT name,percentile_cont(0.75) WITHIN GROUP (ORDER BY latest) AS p75,count(*) AS views FROM (SELECT view_id,name,last_value(value ORDER BY client_time,sequence) AS latest FROM bifrost.rum.events WHERE application_id = $1 AND ingested_at >= $2::timestamptz AND ingested_at < $3::timestamptz AND kind = 'vital' GROUP BY view_id,name) latest_vitals GROUP BY name ORDER BY name LIMIT 11;
```

Latest-per-view is domain semantics, not duplicate concealment. Keep view identity/application scope and exact vital set. Do not count every report as a separate user view.

### U2 — RUM resources

```sql
SELECT name,method,count(*) AS requests,count(*) FILTER (WHERE outcome <> 'ok' OR status_code >= 500) AS failures,percentile_cont(0.75) WITHIN GROUP (ORDER BY duration_ms) AS p75 FROM bifrost.rum.events WHERE application_id = $1 AND ingested_at >= $2::timestamptz AND ingested_at < $3::timestamptz AND kind = 'resource' GROUP BY name,method ORDER BY p75 DESC,name,method LIMIT 101;
```

### U3 — RUM support

```sql
SELECT count(*) AS views,count(*) FILTER (WHERE vital_support LIKE '%LCP%') AS lcp,count(*) FILTER (WHERE vital_support LIKE '%INP%') AS inp,count(*) FILTER (WHERE vital_support LIKE '%CLS%') AS cls FROM bifrost.rum.events WHERE application_id = $1 AND ingested_at >= $2::timestamptz AND ingested_at < $3::timestamptz AND kind = 'view';
```

These are explicit persisted support labels, unlike substring-searching arbitrary judgment JSON. Retain missing/unsupported state separately from zero measurements.

### U4 — RUM sampling

```sql
SELECT sample_rate,count(*) AS views FROM bifrost.rum.events WHERE application_id = $1 AND ingested_at >= $2::timestamptz AND ingested_at < $3::timestamptz AND kind = 'view' GROUP BY sample_rate ORDER BY sample_rate LIMIT 101;
```

Keep the existing configured MAX_SAMPLE_RATES/oversize behavior rather than silently truncate. Other Sessions/Error/detail SQL stays at current owner with bounded IDs/ranges. Table columns/time layout: B/rum/events.rs:37-84.

### U5a — RUM selector page

```sql
SELECT name,service_name FROM wyrd.rum_applications WHERE name > coalesce($1,'') AND ($2::text[] IS NULL OR service_name = ANY($2)) ORDER BY name LIMIT 51;
```

Retain all existing application_columns scalar fields/redacted response mapping; the two displayed columns here are verified Q/rum.rs:155-175. TenantConn plus existing family visibility, no selected flag.

### U5b — RUM selected application

```sql
SELECT * FROM wyrd.rum_applications WHERE name = $1;
```

Reuse rum_application at Q/rum.rs:129-140 and separately authorize the selected application. Never use selector visibility as authorization for an exact read.

## Exact deletions and tests to rewrite

| ID | Exact core boundary | Replacement/owner |
|---|---|---|
| X23 | S/components/rum/sql.rs:107-151 RumSql::performance conditional section key, view/resource/vital multiplexing and place rank. Q/rum.rs:144-175 RumApplicationListed.selected and application_page selected/page UNION. | U1-U4 plus separate ordinary app selector/exact app read; CLOSE-12. Keep latest-per-view domain rule and authorization for selected app. |
X29: Q/rum.rs:144-175 selected/page UNION and :566 one-statement proof -> U5a/U5b, as specified in delete-list.md.
| X28g | S/components/rum/sql.rs:162-200 every_read_is_few_pruned_bounded_statements one-statement promise; Q/rum.rs:566 selected/page one-statement assertion. | Correct latest-per-view p75, resource failures, unsupported vitals and sample-rate counts; separate app/list and U queries, pruning and grants. CLOSE-12. |

Rewrite RumSql performance and application_page one-statement tests as result/paging/refusal tests; existing RUM browser journeys cover current no-mock reference. Keep bounded source-map offload and artifact cleanup behavior.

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
