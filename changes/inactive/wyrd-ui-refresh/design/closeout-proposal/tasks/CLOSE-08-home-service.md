---
id: CLOSE-08
spec: SPEC-wyrd-ui-refresh
status: proposed
depends_on: [CLOSE-07]
---

# Home and Service Overview match their mocks

## Outcome and scope

Home: Requires your action diagnostics, Services activity/verdicts/sparklines, registry counts/recent registrations and Observe summary. Service: identity/metadata/declaration/graph, Signals totals, declared components plus no component, verification bindings, Gateway usage, relationships/files and existing contextual actions.

This is a draft, not implementation authorization. P2 diagnostic text and source permissions. Q3 rows are settled. Preserve approved Change Requests removal and other recorded deviations.

## Existing owners and connected flow

Use findings-disposition.md's verified core owners and literal SQL below. Inputs are the authenticated viewer, explicit range/cut, exact Card/provider identity and bounded cursor. Outputs are independently loaded typed panel rows. Source authorization runs before source IO and filtering precedes pagination. No viewer query substitutes SYSTEM. Retain existing timeout/cancellation and stable problem responses.

## Ownership and dependencies

One implementer works in the core wyrd-ui-refresh checkout on change/wyrd-ui-refresh, one task at a time. You are not alone in the codebase: preserve other edits and adapt to them. Do not create or use per-task worktrees. Do not merge/finish an old branch, reset/stash/checkout, change Git identity, commit or push. The preceding task dependency includes sequential scheduling; proposal.md, Implementation order states the shared-file/domain dependency. Do not launch review; return the candidate to the maintainer.

## Mock panels and reference

Home: Requires your action diagnostics, Services activity/verdicts/sparklines, registry counts/recent registrations and Observe summary. Service: identity/metadata/declaration/graph, Signals totals, declared components plus no component, verification bindings, Gateway usage, relationships/files and existing contextual actions.

Reference: changes/active/wyrd-ui-refresh/design/mock and, for Verify/PR/execution, changes/active/verification-workflow-ui/design/mock. Preserve recorded deviations in implementation-plan.md, Maintainer rulings. A new deviation or schema/engine/contract/harness addition requires maintainer approval first. All source locations in this task are on change/wyrd-ui-refresh at the initial bce7e1c5a unless a salvage branch is named.

## Final panel SQL and code

### V1 — Latest visible stable Service families

```sql
SELECT card_uid,kind,name,version,created_at,spec ->> 'description' AS description
FROM (SELECT DISTINCT ON (name) card_uid,kind,name,version,created_at,spec,version_major,version_minor,version_patch
      FROM wyrd.cards WHERE kind = 'Service' AND status NOT IN ('deleted','failed','expired') AND NOT version_is_prerelease
      ORDER BY name,version_major DESC,version_minor DESC,version_patch DESC,card_uid DESC) latest
ORDER BY created_at DESC,card_uid DESC LIMIT 13;
```

Insert existing push_visible before DISTINCT ON, never after LIMIT. The same live/stable/visible predicate supplies SELECT count(DISTINCT name) FROM wyrd.cards for the family scalar. For continuation apply the outer created_at/card_uid cursor. Index-only matching-range work is legitimate for exact counts; do not claim a count can read only 13 rows.

### A1 — Verification count panel by workload_card_uid

```sql
SELECT workload_card_uid,count(*) FILTER (WHERE verdict = 'passed') AS passed,count(*) FILTER (WHERE verdict = 'failed') AS failed,count(*) FILTER (WHERE verdict = 'inconclusive') AS inconclusive,count(*) AS results,max(ended_at) AS latest FROM bifrost.verification.results WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz AND workload_card_uid IN ($3,$4) GROUP BY workload_card_uid ORDER BY workload_card_uid LIMIT 201;
```

These panels explicitly count produced result records, not execution outcomes. Where a panel is named executions or latest outcome, use E0 instead, selecting its checkpoint-chosen result; never silently change that denominator. Bind only the visible Service/subject page. A2/A3 Service variant adds workload_card_uid=$3 and the bounded declared subject/occurrence predicate.

### A2 — Verification count panel by subject_card_uid

```sql
SELECT subject_card_uid,count(*) FILTER (WHERE verdict = 'passed') AS passed,count(*) FILTER (WHERE verdict = 'failed') AS failed,count(*) FILTER (WHERE verdict = 'inconclusive') AS inconclusive,count(*) AS results,max(ended_at) AS latest FROM bifrost.verification.results WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz AND workload_card_uid IN ($3,$4) GROUP BY subject_card_uid ORDER BY subject_card_uid LIMIT 201;
```

These panels explicitly count produced result records, not execution outcomes. Where a panel is named executions or latest outcome, use E0 instead, selecting its checkpoint-chosen result; never silently change that denominator. Bind only the visible Service/subject page. A2/A3 Service variant adds workload_card_uid=$3 and the bounded declared subject/occurrence predicate.

### A3 — Verification count panel by binding_id,verifier_card_uid,subject_card_uid

```sql
SELECT binding_id,verifier_card_uid,subject_card_uid,count(*) FILTER (WHERE verdict = 'passed') AS passed,count(*) FILTER (WHERE verdict = 'failed') AS failed,count(*) FILTER (WHERE verdict = 'inconclusive') AS inconclusive,count(*) AS results,max(ended_at) AS latest FROM bifrost.verification.results WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz AND workload_card_uid IN ($3,$4) GROUP BY binding_id,verifier_card_uid,subject_card_uid ORDER BY binding_id,verifier_card_uid,subject_card_uid LIMIT 201;
```

These panels explicitly count produced result records, not execution outcomes. Where a panel is named executions or latest outcome, use E0 instead, selecting its checkpoint-chosen result; never silently change that denominator. Bind only the visible Service/subject page. A2/A3 Service variant adds workload_card_uid=$3 and the bounded declared subject/occurrence predicate.

### A4 — Home Service activity totals

```sql
SELECT workload_card_uid,count(*) AS requests,count(*) FILTER (WHERE status_code = 2) AS errors,percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) AS p95 FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND parent_span_id IS NULL AND workload_card_uid IN ($3,$4) GROUP BY workload_card_uid ORDER BY workload_card_uid LIMIT 13;
```

### A5 — Home Service activity timeline

```sql
SELECT workload_card_uid,date_bin($5::interval,start_time_unix_nano) AS at,count(*) AS requests,count(*) FILTER (WHERE status_code = 2) AS errors FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND parent_span_id IS NULL AND workload_card_uid IN ($3,$4) GROUP BY workload_card_uid,at ORDER BY workload_card_uid,at LIMIT 2401;
```

### A6a — Home observed scalar

```sql
SELECT count(*) AS spans,count(*) FILTER (WHERE status_code = 2) AS errors,percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) AS p95 FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz;
```

### A6b — Home observed timeline

```sql
SELECT date_bin($3::interval,start_time_unix_nano) AS at,count(*) AS spans,count(*) FILTER (WHERE status_code = 2) AS errors FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz GROUP BY at ORDER BY at LIMIT 201;
```

### A7 — Home action details

```sql
WITH candidates AS (
 SELECT * FROM bifrost.verification.results WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz AND verdict = 'failed'
), chosen AS (
 SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id
 FROM bifrost.verification.execution_events WHERE event = 'checkpoint' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM candidates)
 GROUP BY execution_id
), selected_results AS (
 SELECT r.* FROM candidates r JOIN bifrost.verification.execution_inputs i ON i.execution_id = r.execution_id
 LEFT JOIN chosen c ON c.execution_id = r.execution_id WHERE NOT i.queue_execution OR r.result_id = c.result_id
)
SELECT r.result_id,r.execution_id,r.verifier_card_uid,r.verifier_ref,r.subject_kind,r.subject_name,r.subject_version,r.workload_card_uid,r.binding_id,r.ended_at,to_json(o.output) AS output
FROM selected_results r JOIN bifrost.verification.execution_outputs o ON o.result_id = r.result_id AND o.ended_at = r.ended_at WHERE o.ended_at >= $1::timestamptz AND o.ended_at < $2::timestamptz ORDER BY r.ended_at DESC,r.result_id DESC LIMIT 21;
```

verifier_ref is approved salvage and must land before this read. At the verification owner decode output.requirements once; name failed IDs and drift detail.features recorded scores/thresholds. Preserve outcome spellings from typed reports. Show 20 results and a continuation; do not invent absent scores. If action rows instead aggregate occurrences, group counts in a separate A1-style statement and use this detail page as examples, explicitly labeled; a capped detail page is not the exact count. The selected_results CTE already excludes orphan queued results.

### A8 — Home action count

```sql
WITH candidates AS (
 SELECT * FROM bifrost.verification.results WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz AND verdict = 'failed'
), chosen AS (
 SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id
 FROM bifrost.verification.execution_events WHERE event = 'checkpoint' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM candidates)
 GROUP BY execution_id
), selected_results AS (
 SELECT r.* FROM candidates r JOIN bifrost.verification.execution_inputs i ON i.execution_id = r.execution_id
 LEFT JOIN chosen c ON c.execution_id = r.execution_id WHERE NOT i.queue_execution OR r.result_id = c.result_id
)
SELECT count(*) AS action_groups FROM (SELECT verifier_card_uid,subject_card_uid,workload_card_uid FROM selected_results GROUP BY verifier_card_uid,subject_card_uid,workload_card_uid) failures;
```

Exact count, not the length of A7. This uses the same selected failing-result population as A7; its count is independent of the displayed detail cap.

### S1 — Declared components plus no component

```sql
SELECT subject_card_uid,count(*) AS spans,count(*) FILTER (WHERE status_code = 2) AS errors,percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) AS p95 FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND workload_card_uid = $3 AND (subject_card_uid IN ($4,$5) OR subject_card_uid IS NULL) GROUP BY subject_card_uid ORDER BY subject_card_uid NULLS LAST LIMIT 201;
```

One row per distinct declared exact component UID plus null; render declaration rows without telemetry as no records. Do not fold undeclared subjects into null. Page declared components if more than the bound; Service Signals S2 remains whole-Service. Alias rows referring to the same UID display that same component measurement without multiplying totals.

### S2 — Service Signals

```sql
SELECT count(*) AS spans,count(*) FILTER (WHERE status_code = 2) AS errors,count(*) FILTER (WHERE parent_span_id IS NULL) AS requests,percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) AS p95,percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) FILTER (WHERE parent_span_id IS NULL) AS root_p95 FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND workload_card_uid = $3;
```

### S3 — Service error logs

```sql
SELECT count(*) AS logs,count(*) FILTER (WHERE severity_number >= 17) AS errors FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND workload_card_uid = $3;
```

Absent source/denial is distinct from a successful zero. Source columns verified B/logs/records.rs.

### S4 — Service binding verdict counts

```sql
SELECT binding_id,verifier_card_uid,subject_card_uid,count(*) FILTER (WHERE verdict = 'passed') AS passed,count(*) FILTER (WHERE verdict = 'failed') AS failed,count(*) AS results,max(ended_at) AS latest FROM bifrost.verification.results WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz AND workload_card_uid = $3 GROUP BY binding_id,verifier_card_uid,subject_card_uid ORDER BY binding_id,verifier_card_uid,subject_card_uid LIMIT 201;
```

Use the bounded binding occurrence page. Latest execution verdict instead uses E0; do not infer it from these counts.

### S5-total — Service Gateway call counts total

```sql
SELECT count(*) AS calls FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND workload_card_uid = $3;
```

No usage expansion on call counts.

### S5-components — Service Gateway call counts components

```sql
SELECT subject_card_uid,count(*) AS calls FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND workload_card_uid = $3 AND (subject_card_uid IN ($4,$5) OR subject_card_uid IS NULL) GROUP BY subject_card_uid ORDER BY subject_card_uid NULLS LAST LIMIT 201;
```

No usage expansion on call counts.

### S6-total — Service Gateway costs total

```sql
SELECT currency,CAST(sum(CAST(cost AS DECIMAL(38,12))) AS VARCHAR) AS amount FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND workload_card_uid = $3 AND cost IS NOT NULL GROUP BY currency ORDER BY currency LIMIT 201;
```

Currencies separate; no float reduction.

### S6-components — Service Gateway costs components

```sql
SELECT subject_card_uid,currency,CAST(sum(CAST(cost AS DECIMAL(38,12))) AS VARCHAR) AS amount FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND workload_card_uid = $3 AND (subject_card_uid IN ($4,$5) OR subject_card_uid IS NULL) AND cost IS NOT NULL GROUP BY subject_card_uid,currency ORDER BY subject_card_uid,currency LIMIT 201;
```

Currencies separate; no float reduction.

### S7-total — Service Gateway tokens total

```sql
SELECT CAST(sum(CAST(u['quantity'] AS DECIMAL(38,12))) AS VARCHAR) AS tokens FROM (SELECT unnest(usage) AS u FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND workload_card_uid = $3) used WHERE u['unit'] = 'tokens';
```

Only token query expands usage. Absent token quantity remains null, not synthetic zero.

### S7-components — Service Gateway tokens components

```sql
SELECT subject_card_uid,CAST(sum(CAST(u['quantity'] AS DECIMAL(38,12))) AS VARCHAR) AS tokens FROM (SELECT subject_card_uid,unnest(usage) AS u FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND workload_card_uid = $3 AND (subject_card_uid IN ($4,$5) OR subject_card_uid IS NULL)) used WHERE u['unit'] = 'tokens' GROUP BY subject_card_uid ORDER BY subject_card_uid NULLS LAST LIMIT 201;
```

Only token query expands usage. Absent token quantity remains null, not synthetic zero.

Selected-report binds: D1/D2 $5/$6 (A7 $3/$4) are real retained checkpoint start and fixed cut; input records are exact candidate-ID lookups. If finite start is unavailable apply approved P10, never epoch/slack. Missing selection/input is excluded from selected-outcome charts; label an empty response No retained selected report, never No execution ran or guessed success.

## Exact deletions and tests to rewrite

| ID | Exact core boundary | Replacement/owner |
|---|---|---|
| X04 | R/t/[tenantKey]/+page.server.ts:48-57 Service Map/family local semver selection and :80 complete-family claim from partial list. | V1 plus separate exact count; CLOSE-07/08. |
| X06 | H/overview.ts:68 DETAIL; :140-162 sets/wanted/flags builder, :166-188 mixed verification decoder, obsolete Verification mixed-shape result fields. | A1-A3/A7 independent typed panel data; CLOSE-08. Keep occurrence identity and ordinary binds utility if still used. |
| X07 | H/overview.ts:217-232 activity whole/bucket grouping/decoder; :251-259 observed whole/bucket grouping/decoder. | A4/A5 and A6a/A6b; CLOSE-08. |
| X08 | H/overview.ts:317-320 subject/whole span shape; :327-383 marker-usage and four-group Gateway shape/decoder. | S1/S2, G scalar/component queries; CLOSE-08. No span-identity dedup added. |
| X09 | R/t/[tenantKey]/cards/detail/ServiceOverview.svelte:148-153 this Service and other subject rows, plus only the recordedBy/byUid reconstruction used exclusively for them. | Declared rows plus null no component, S1. Keep declaration graph and Signals totals; CLOSE-08. |
| X12 | H/overview.ts:520-527 nameVerifiers result-label registry listing; H/subject-host.ts:75-78 unnamed-result label lookup and Home actions label listing at R/+page.server.ts:88-97. | Retained verifier_ref from CLOSE-02, no result-only label lookup; CLOSE-08/09. Keep exact Verifier definition navigation's independent authorization. |
| X28b | H/ui-pages.test.ts:1159 supporting() recognizes grouping SQL. H/ui-pages.integration.test.ts:99 grouped detection. | Identify fixture reads by actual panel owner/ordinary result schema; hold a specific panel and prove unrelated panels render. CLOSE-04/05/08. Do not add a new fixture engine. |
| X28h | H/ui-pages.test.ts:2617 isActivity grouping signature; :2638 held whole-range signature. H/ui-fixtures.ts:407 facetsFor grouping parser, :434 wholeFor parser, :451-452 dispatch and :920 Overview grouping detector. | Typed homogeneous fixtures for the actual panel SQL/result; retain held-response/independent scheduling assertions. CLOSE-04/05/08. |

Rewrite overview/Home/Service fixtures and route cases for correct counts/diagnostics, unequal groups, exact p95/currencies, null subject, undeclared subject exclusion from By component and independent source failures. Keep outbound Card and paged inbound behavior.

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
