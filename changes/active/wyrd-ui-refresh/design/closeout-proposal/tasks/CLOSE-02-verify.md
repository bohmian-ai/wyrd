---
id: CLOSE-02
spec: SPEC-wyrd-ui-refresh
status: proposed
depends_on: [CLOSE-01]
---

# Verify list, facets and bounded execution inspection

## Outcome and scope

Verify: execution table with Failed column; ten mock facets; verdict timeline; top-three Verifier timeline; selected execution graph/detail, input/session members, drift inspector and bounded output preview.

This is a draft, not implementation authorization. P5/P6 approve owner/HTTP projection and missing fields. Q5 and Bifrost-only history are settled.

## Existing owners and connected flow

Use findings-disposition.md's verified core owners and literal SQL below. Inputs are the authenticated viewer, explicit range/cut, exact Card/provider identity and bounded cursor. Outputs are independently loaded typed panel rows. Source authorization runs before source IO and filtering precedes pagination. No viewer query substitutes SYSTEM. Retain existing timeout/cancellation and stable problem responses.

## Ownership and dependencies

One implementer works in the core wyrd-ui-refresh checkout on change/wyrd-ui-refresh, one task at a time. You are not alone in the codebase: preserve other edits and adapt to them. Do not create or use per-task worktrees. Do not merge/finish an old branch, reset/stash/checkout, change Git identity, commit or push. The preceding task dependency includes sequential scheduling; proposal.md, Implementation order states the shared-file/domain dependency. Do not launch review; return the candidate to the maintainer.

## Mock panels and reference

Verify: execution table with Failed column; ten mock facets; verdict timeline; top-three Verifier timeline; selected execution graph/detail, input/session members, drift inspector and bounded output preview.

Reference: changes/active/wyrd-ui-refresh/design/mock and, for Verify/PR/execution, changes/active/verification-workflow-ui/design/mock. Preserve recorded deviations in implementation-plan.md, Maintainer rulings. A new deviation or schema/engine/contract/harness addition requires maintainer approval first. All source locations in this task are on change/wyrd-ui-refresh at the initial bce7e1c5a unless a salvage branch is named.

## Final panel SQL and code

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

### E1 — Verify metadata execution page

```sql
SELECT * FROM (WITH accepted AS (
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
AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz) executions WHERE ($5::text IS NULL OR status = $5) AND ($6::text IS NULL OR verdict = $6) AND ($7::timestamptz IS NULL OR (recorded_at,execution_id) < ($7,$8)) ORDER BY recorded_at DESC,execution_id DESC LIMIT 51;
```

E0 means literal inlining of the immediately preceding SQL, not an executable table/function name. Use existing allowlisted scalar predicates for all selected fields before LIMIT. The P6 failed filter variant is described in E4; do not page first and filter afterward.

### E2 — Verify facet and verdict chart

```sql
SELECT status,count(*) AS executions FROM (WITH accepted AS (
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
AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz) executions GROUP BY status ORDER BY executions DESC,status LIMIT 11;

SELECT date_bin($5::interval,recorded_at) AS at,verdict,count(*) AS executions FROM (WITH accepted AS (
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
AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz) executions GROUP BY at,verdict ORDER BY at,verdict LIMIT 1001;
```

Each facet is a separate literal statement with one of status,verdict,verifier_card_uid,service_name,subject identity,run_id,group_id,Repository identity,PR identity,failed requirement. Apply the same filter population as the list, with conventional self-facet exclusion only if existing mock behavior calls for it. Repository = subject_kind Repository and origin pull_request, not a nonexistent repository column. Output-derived failed facet uses E4.

### E3 — Verify top-three Verifier timeline

```sql
WITH counts AS (SELECT verifier_card_uid,count(*) AS n FROM (WITH accepted AS (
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
AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz) executions GROUP BY verifier_card_uid), leaders AS (SELECT verifier_card_uid FROM counts ORDER BY n DESC,verifier_card_uid LIMIT 3)
SELECT date_bin($5::interval,recorded_at) AS at,CASE WHEN verifier_card_uid IN (SELECT verifier_card_uid FROM leaders) THEN verifier_card_uid ELSE NULL END AS verifier,count(*) AS executions
FROM (WITH accepted AS (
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
AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz) executions GROUP BY at,verifier ORDER BY at,verifier LIMIT 1001;
```

CASE chooses a series in this one mock-required chart, not different result shapes or panels. Server labels NULL as other and uses verifier_ref for leaders; actual UID/label cannot collide. A range with fewer than four Verifiers has no invented other series.

### E4 — Failed requirements and member summaries

```sql
SELECT e.*,to_json(o.output) AS output FROM (WITH accepted AS (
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
AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz) e LEFT JOIN bifrost.verification.execution_outputs o ON o.result_id = e.result_id AND o.ended_at = e.ended_at AND o.ended_at >= $3::timestamptz AND o.ended_at < $4::timestamptz ORDER BY e.recorded_at DESC,e.execution_id DESC LIMIT 100001;
```

Supported Variant functions do not establish typed array UNNEST. Proposed default under P6: bounded server streaming decode of typed requirements, filter before the returned 50-row page, aggregate facet/chart before returning; query 100001 and refuse the output-dependent panel if more than 100000 candidates, asking for a narrower range. Never report truncated totals. Cursor is over the filtered ordered rows, not raw output positions. The response and working memory stay bounded; no per-execution queries, new function or table. Missing fact for a pure SQL failed-array expression: proven Variant-array expansion in the pinned engine. Default is the existing server decoder, not fabricated SQL support. Member page uses E0 with 50 frozen/source IDs and LIMIT 51; no outputs unless the selected panel needs them. A new engine scalar function is an alternative requiring separate A6 approval, not authorized by these tasks.

Core read correction A34: S/components/verification/service/inspection.rs:538-565 must not consult queue.execution_status for Action::Read. Use caller-bound Bifrost records; retain queue mutation paths. Keep separate status events ordered by occurred_at and checkpoint selection ordered by sequence. Update the incomplete table comment, not the producers.

## Exact deletions and tests to rewrite

| ID | Exact core boundary | Replacement/owner |
|---|---|---|
| X16 | L/schemas.ts:263-285 SINCE slack, UI EXECUTIONS lifecycle relation and stale JSON PR projections; L/observe.ts:1552-1585,1606-1652 verifyDiscoveryQueries/discoveryRows facet/index multiplexing. | Server E0-E4, existing status-event semantics; CLOSE-02/03. Keep existing viewer grants; no SYSTEM workaround. |
| X17 | L/execution.ts:87 MEMBER_READS and :234-237 per-member inspections; :103-110 identity queries/slack history SQL replaced at their owner. | Bounded member page, E0/D2/P4; CLOSE-02/03. Do not delete independently selected publications/details/feedback. |
| X28a | H/ui-pages.test.ts:989-997 GROUPING SETS and six-CTE regex; facet-index CASE/rank assertions. | Pending/running/completed/direct, selected versus orphan results, top-three-plus-other, failed/repository filters, denial and 13-query ceiling; CLOSE-02. |

Rewrite ui-pages.test.ts Verify discovery and ui-library/integration inspection cases, verification_runtime selected-state/member cases. Preserve definition, feedback, publication and cancellation authorization.

## Named branch salvage

Port only the following commit/symbol hunks under delete-list.md, BRANCH SALVAGE. Its per-commit file/range list is the maximum candidate source; the narrower symbol restriction wins. All unlisted hunks are excluded, generated files are regenerated and old evidence is not proof.

Commit 175cef55a:

CLOSE-02: verifier_ref shape, result/input writer propagation and accepted exact-ref pins only. No new SQL read to hydrate result labels.

- crates/vala/vala-bifrost-redux/src/tables/fields.rs: +61,16.
- crates/vala/vala-bifrost-redux/src/tables/mod.rs: +1419, +1806, +1973.
- crates/vala/vala-bifrost-redux/src/tables/staged.rs: +14, +16, +38,2, +58, +74,11, +93,5, +281,27, +484,48.
- crates/vala/vala-bifrost-redux/src/tables/verification/execution_inputs.rs: +11, +38,4, +44,3, +68.
- crates/vala/vala-bifrost-redux/src/tables/verification/mod.rs: +24.
- crates/vala/vala-bifrost-redux/src/tables/verification/results.rs: +8,2, +29,2, +56.
- crates/wyrd/wyrd-server/src/components/github/pull_requests.rs: +782.
- crates/wyrd/wyrd-server/src/components/verification/service.rs: +918, +950, +1040,0, +1046.
- crates/wyrd/wyrd-server/src/scribe_outbox.rs: +2648, +2653, +2852.
- crates/wyrd/wyrd-server/src/verification/groups.rs: +286.
- crates/wyrd/wyrd-server/src/verification/results.rs: +31, +38, +237,5, +378,5, +388, +446, +613,14, +701,2, +714, +718,2, +721, +737, +893,61.
- crates/wyrd/wyrd-server/src/verification/runner.rs: +270, +285,15, +637, +677,2.
- crates/wyrd/wyrd-server/src/verification/scheduler.rs: +553.
- crates/wyrd/wyrd-server/src/verification/state.rs: +494.
- crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs: +38, +213,2, +278,2, +1466,3, +1543,3, +2454,5, +2474, +2503, +2729,5, +3933,4, +3965,4, +4107,37.
- crates/wyrd/wyrd-sql/src/queries/verifier_executions/pull_requests.rs: +34, +41, +79,2, +413,3, +510,4, +567,5.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

Commit 74f5ecde0:

CLOSE-02: canonical recorded CardRef owner/schema/producer, excluding generated artifacts; regenerate them later.

- crates/vala/vala-bifrost-redux/src/tables/fields.rs: +17, +62,3, +69.
- crates/wyrd-spec/src/reference.rs: +415,22.
- crates/wyrd/wyrd-server/src/verification/results.rs: +613,2, +616,5.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.
- f7e296462: discard from delivery. Test/evidence-only or stale remediation: preserve historical record, write candidate-bound behavior evidence in core.
- a5c8be496: discard from delivery. Test/evidence-only or stale remediation: preserve historical record, write candidate-bound behavior evidence in core.
- 05c931ca3: discard merge result from delivery. Read individual source commits only; never replay this integration.

Commit 898907b00:

CLOSE-02: MemberPage/GroupMember bounded response types and retained member-summary decoder only. Do not adopt review sets, SYSTEM context, PostgreSQL inspection or an hour-slack query. Rewrite summary SQL as E0.

- crates/wyrd-spec/src/verification/execution.rs: +1297,201.
- crates/wyrd/wyrd-server/src/verification/inputs.rs: +34,2, +39, +254,30, +347,4, +358, +361, +369, +371,2, +374,183, +873,5, +884,6, +892,2, +898, +926,18, +1036,12, +1061, +1159,24.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.
- c2ad4138d: discard merge result from delivery. Read individual source commits only; never replay this integration.

Commit 3b8435b65:

CLOSE-02: HTTP composed/member inspection route wiring only, if reused by the bounded owner. No SDK/CLI/MCP projections and no Postgres execution reads.

- crates/wyrd/wyrd-server/src/components/verification/routes.rs: +5, +22,4, +52, +795,58.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.
- 8050856a7: discard merge result from delivery. Read individual source commits only; never replay this integration.

Commit 0ce2116de:

CLOSE-02: bounded member request/continuation and response rendering only. No MCP adapter/generated catalog transplant; no unrelated selection state changes.

- crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/components/VerificationExecution.svelte: +594, +597,3, +601, +606,4.
- crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/contract.ts: +97,2, +139.
- crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/execution.ts: +4,2, +8, +28,2, +62,3, +80,2, +92,3, +103,5, +111,9, +121,0, +123,17, +143,43, +187, +189.
- crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/node.ts: +113,4.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

Commit c0656a7c5:

CLOSE-02: label discovery consumes retained verifier_ref only. UI lifecycle SQL/review-set work not adopted.

- crates/wyrd/wyrd-server/wyrd-ui/src/lib/verify-host.ts: +14.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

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
