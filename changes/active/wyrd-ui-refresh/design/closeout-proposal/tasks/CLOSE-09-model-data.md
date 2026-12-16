---
id: CLOSE-09
spec: SPEC-wyrd-ui-refresh
status: proposed
depends_on: [CLOSE-08]
---

# Bounded Model and Data drift checks

## Outcome and scope

Model: identity/artifacts/signature/configuration, signal summaries, drift requirement and feature history, declaration/relationships. Data: schema/baseline/check reader page, latest per check, selected history/recorded feature score/threshold, artifacts and relationships.

This is a draft, not implementation authorization. P3 explicit reader pagination/latest-per-check revises global-newest-30 behavior. Q1 source and Q5 grants settled.

## Existing owners and connected flow

Use findings-disposition.md's verified core owners and literal SQL below. Inputs are the authenticated viewer, explicit range/cut, exact Card/provider identity and bounded cursor. Outputs are independently loaded typed panel rows. Source authorization runs before source IO and filtering precedes pagination. No viewer query substitutes SYSTEM. Retain existing timeout/cancellation and stable problem responses.

## Ownership and dependencies

One implementer works in the core wyrd-ui-refresh checkout on change/wyrd-ui-refresh, one task at a time. You are not alone in the codebase: preserve other edits and adapt to them. Do not create or use per-task worktrees. Do not merge/finish an old branch, reset/stash/checkout, change Git identity, commit or push. The preceding task dependency includes sequential scheduling; proposal.md, Implementation order states the shared-file/domain dependency. Do not launch review; return the candidate to the maintainer.

## Mock panels and reference

Model: identity/artifacts/signature/configuration, signal summaries, drift requirement and feature history, declaration/relationships. Data: schema/baseline/check reader page, latest per check, selected history/recorded feature score/threshold, artifacts and relationships.

Reference: changes/active/wyrd-ui-refresh/design/mock and, for Verify/PR/execution, changes/active/verification-workflow-ui/design/mock. Preserve recorded deviations in implementation-plan.md, Maintainer rulings. A new deviation or schema/engine/contract/harness addition requires maintainer approval first. All source locations in this task are on change/wyrd-ui-refresh at the initial bce7e1c5a unless a salvage branch is named.

## Final panel SQL and code

### M1 — Model bifrost.traces.spans

```sql
SELECT count(*) AS records,count(*) FILTER (WHERE status_code = 2) AS errors,percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) AS p95 FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND subject_card_uid = $3;
```

### M2 — Model bifrost.logs.records

```sql
SELECT count(*) AS records FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND subject_card_uid = $3;
```

### M3 — Model bifrost.metrics.points

```sql
SELECT count(*) AS records FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND subject_card_uid = $3;
```

### D1 — Latest drift report per check

```sql
WITH candidates AS (
 SELECT * FROM bifrost.verification.results WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz AND verifier_card_uid IN ($3,$4)
), chosen AS (
 SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id
 FROM bifrost.verification.execution_events WHERE event = 'checkpoint' AND occurred_at >= $5::timestamptz AND occurred_at < $6::timestamptz AND execution_id IN (SELECT execution_id FROM candidates)
 GROUP BY execution_id
), selected_results AS (
 SELECT r.* FROM candidates r JOIN bifrost.verification.execution_inputs i ON i.execution_id = r.execution_id
 LEFT JOIN chosen c ON c.execution_id = r.execution_id WHERE NOT i.queue_execution OR r.result_id = c.result_id
)
SELECT r.verifier_card_uid,r.verifier_ref,r.binding_id,r.subject_card_uid,r.workload_card_uid,r.execution_id,r.result_id,r.ended_at,r.window_start,r.window_end,to_json(o.output) AS output
FROM (SELECT *,row_number() OVER (PARTITION BY verifier_card_uid,binding_id,subject_card_uid ORDER BY ended_at DESC,result_id DESC) AS place FROM selected_results) r
JOIN bifrost.verification.execution_outputs o ON o.result_id = r.result_id AND o.ended_at = r.ended_at WHERE r.place = 1 AND o.ended_at >= $1::timestamptz AND o.ended_at < $2::timestamptz
ORDER BY r.verifier_card_uid,r.binding_id,r.subject_card_uid LIMIT 201;
```

Feed only the bounded drift-Verifier page, identified from declared requirement kinds, never output text. Queued candidates are already restricted to their checkpoint-selected result before row_number. Model replaces Verifier set with subject_card_uid=$3 and pages drift bindings/check identities at the existing owner. Each immutable Verifier report includes its requirements; decode all typed drift requirements from the latest report. No busy check can evict another merely by having more history. If the check population exceeds the explicit page ceiling return continuation before claiming completeness.

### D2 — Selected drift requirement history

```sql
WITH candidates AS (
 SELECT * FROM bifrost.verification.results WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz AND verifier_card_uid = $3 AND binding_id = $4
), chosen AS (
 SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id
 FROM bifrost.verification.execution_events WHERE event = 'checkpoint' AND occurred_at >= $5::timestamptz AND occurred_at < $6::timestamptz AND execution_id IN (SELECT execution_id FROM candidates)
 GROUP BY execution_id
), selected_results AS (
 SELECT r.* FROM candidates r JOIN bifrost.verification.execution_inputs i ON i.execution_id = r.execution_id
 LEFT JOIN chosen c ON c.execution_id = r.execution_id WHERE NOT i.queue_execution OR r.result_id = c.result_id
)
SELECT r.verifier_card_uid,r.verifier_ref,r.binding_id,r.subject_card_uid,r.workload_card_uid,r.execution_id,r.result_id,r.ended_at,r.window_start,r.window_end,to_json(o.output) AS output FROM selected_results r JOIN bifrost.verification.execution_outputs o ON o.result_id = r.result_id AND o.ended_at = r.ended_at
WHERE o.ended_at >= $1::timestamptz AND o.ended_at < $2::timestamptz ORDER BY r.ended_at DESC,r.result_id DESC LIMIT 30;
```

Decode only the selected immutable requirement ID at the server. Scope standalone checks with binding_id IS NULL and exact subject instead of binding equality. Do not use JSON LIKE or CASE for feature × requirement positions. Preserve recorded ordering or reverse 30 rows for rendering; no recomputation of scores. The selected_results CTE already excludes orphan queued results.

Selected-report binds: D1/D2 $5/$6 (A7 $3/$4) are real retained checkpoint start and fixed cut; input records are exact candidate-ID lookups. If finite start is unavailable apply approved P10, never epoch/slack. Missing selection/input is excluded from selected-outcome charts; label an empty response No retained selected report, never No execution ran or guessed success.

## Exact deletions and tests to rewrite

| ID | Exact core boundary | Replacement/owner |
|---|---|---|
| X10 | H/overview.ts:402-411 within, UNION source tags/null padding/of(source). | M1-M3 independently loaded Model telemetry; CLOSE-09. |
| X11 | H/subject-host.ts:37-49 baselineReaders cursor-exhaustion loop; :64-69 all-reader accumulation; H/overview.ts:464-475 chunk fan-out/global sort/slice; driftQuery :444-445 LIKE and defending comment. | One explicit reader page; D1/D2; CLOSE-09. Keep typed drift decode at :478-500, move to shared server owner. |
| X12 | H/overview.ts:520-527 nameVerifiers result-label registry listing; H/subject-host.ts:75-78 unnamed-result label lookup and Home actions label listing at R/+page.server.ts:88-97. | Retained verifier_ref from CLOSE-02, no result-only label lookup; CLOSE-08/09. Keep exact Verifier definition navigation's independent authorization. |

Rewrite subject-host/overview and Model/Data browser fixtures: one busy Verifier cannot hide another, >50 readers page explicitly, non-drift text cannot consume drift slots, selected outputs only, payload denial never becomes no drift.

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
