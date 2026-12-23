---
id: CLOSE-03
spec: SPEC-wyrd-ui-refresh
status: proposed
depends_on: [CLOSE-02]
---

# PR history, exact pins and bounded members

## Outcome and scope

PullPage: frozen title/provider link, policy/head, admitted occurrence, current marker, history continuation, exact selected generation and member recorded status/verdict/Failed/refusal. Execution page backlink carries generation/observation time.

This is a draft, not implementation authorization. P10 approves identity-only exception; the generation table and eight deviations are already settled.

## Existing owners and connected flow

Use findings-disposition.md's verified core owners and literal SQL below. Inputs are the authenticated viewer, explicit range/cut, exact Card/provider identity and bounded cursor. Outputs are independently loaded typed panel rows. Source authorization runs before source IO and filtering precedes pagination. No viewer query substitutes SYSTEM. Retain existing timeout/cancellation and stable problem responses.

## Ownership and dependencies

One implementer works in the core wyrd-ui-refresh checkout on change/wyrd-ui-refresh, one task at a time. You are not alone in the codebase: preserve other edits and adapt to them. Do not create or use per-task worktrees. Do not merge/finish an old branch, reset/stash/checkout, change Git identity, commit or push. The preceding task dependency includes sequential scheduling; proposal.md, Implementation order states the shared-file/domain dependency. Do not launch review; return the candidate to the maintainer.

## Mock panels and reference

PullPage: frozen title/provider link, policy/head, admitted occurrence, current marker, history continuation, exact selected generation and member recorded status/verdict/Failed/refusal. Execution page backlink carries generation/observation time.

Reference: changes/active/wyrd-ui-refresh/design/mock and, for Verify/PR/execution, changes/active/verification-workflow-ui/design/mock. Preserve recorded deviations in implementation-plan.md, Maintainer rulings. A new deviation or schema/engine/contract/harness addition requires maintainer approval first. All source locations in this task are on change/wyrd-ui-refresh at the initial bce7e1c5a unless a salvage branch is named.

## Final panel SQL and code

### P1 — PR history

```sql
SELECT generation,observed_at,head_sha,title,full_name,admission_cause,repository_policy_ref,request_key,delivery_id,cardinality(frozen_members) AS member_count FROM bifrost.github.pull_request_reviews WHERE host = $1 AND repository_id = $2 AND pr_number = $3 AND observed_at >= $4::timestamptz AND observed_at < $5::timestamptz AND ($6::timestamptz IS NULL OR observed_at < $6 OR (observed_at = $6 AND generation < $7)) ORDER BY observed_at DESC,generation DESC LIMIT 51;
```

Table/columns are approved PR-REVIEWS salvage, not present in core yet. Use provider identity and a visible investigation range. History continuation never changes current generation.

### P2 — PR current

```sql
SELECT generation,observed_at,head_sha,title,full_name,admission_cause,repository_policy_ref,request_key,delivery_id FROM bifrost.github.pull_request_reviews WHERE host = $1 AND repository_id = $2 AND pr_number = $3 AND observed_at >= $4::timestamptz AND observed_at < $5::timestamptz ORDER BY observed_at DESC,generation DESC LIMIT 1;
```

Range covers retained history for the actual current read, not just the visible history page. Derive retained start from real policy; no epoch constant. If unbounded, record P10 exception and retain sorted-LIMIT early stop.

### P3 — Exact generation

```sql
SELECT generation,observed_at,head_sha,title,full_name,admission_cause,repository_policy_ref,request_key,delivery_id FROM bifrost.github.pull_request_reviews WHERE host = $1 AND repository_id = $2 AND pr_number = $3 AND observed_at >= $4::timestamptz AND observed_at < $5::timestamptz AND generation = $6 LIMIT 1;
```

Timestamp-bearing links use observation day. Generation-only links query exact provider/generation across retention; no guessed observation range and no fallback to current if pin is missing.

### P4 — Frozen member page

```sql
SELECT position,member FROM (
SELECT unnest(generate_series(1,CAST(cardinality(frozen_members) AS BIGINT))) AS position,unnest(frozen_members) AS member
FROM bifrost.github.pull_request_reviews
WHERE host = $1 AND repository_id = $2 AND pr_number = $3 AND observed_at >= $4::timestamptz AND observed_at < $5::timestamptz AND generation = $6
) members WHERE position > coalesce($7,0) ORDER BY position LIMIT 51;
```

Preserve frozen binding order with the one-based position in the immutable member list. Position is an ephemeral page cursor, not a new stored column. Return frozen exact ref, admission disposition/refusal as typed columns. Pass only 50 IDs to E0. Typed parallel list expansion uses the same established generate_series/UNNEST form as L/observe.ts:832-841. No whole frozen-members array returned to UI. Identity-only pins retain P10 exception. P4 is also the execution-to-generation lookup source: use typed list membership at owner, exact execution ID and LIMIT 1, not inputs JSON.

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

## Exact deletions and tests to rewrite

| ID | Exact core boundary | Replacement/owner |
|---|---|---|
| X18 | L/observe.ts:1723 REVIEW_SET_ROWS, :1725-1732 REVIEW_SETS_OF/REVIEW_SETS/REVIEW_MEMBERS/REVIEW_SET, :1739-1745 reviewSets Map, :1773-1776 guessed millisecond member bounds. | P1-P4 plus E0 member page; CLOSE-03. Retain honest missing input/checkpoint/result/output distinctions. |

Rewrite existing ReviewSets fixtures, ui-review-budget.integration.test.ts and PR routes browser cases for 5B ceiling rather than one packed statement; keep exact pins past the first history page.

## Named branch salvage

Port only the following commit/symbol hunks under delete-list.md, BRANCH SALVAGE. Its per-commit file/range list is the maximum candidate source; the narrower symbol restriction wins. All unlisted hunks are excluded, generated files are regenerated and old evidence is not proof.

Commit 87d8ff51b:

CLOSE-03: provider host/repository_id read identity, history cursor and generation pin URL fields only. Exclude any packed query, decoder or one-statement assertion, even in these paths.

- crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/schemas.ts: +153, +155,2, +158,2, +161,17, +278, +292, +711,6.
- crates/wyrd/wyrd-server/wyrd-ui/src/lib/repositories-host.ts: +41,24.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/repositories/[name]/+page.svelte: +16, +29, +37.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/repositories/[name]/pulls/[number]/+page.server.ts: +8,5, +19,7.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/repositories/[name]/pulls/[number]/+page.svelte: +3,3, +16, +22, +27,3, +42, +47, +52,2.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

Commit d3ccdb82e:

CLOSE-03: retained history continuation and exact-pin behavior cases only, replace packed SQL expectations with P1-P4.

- crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-library.integration.test.ts: +15, +52, +54,2, +2651,95.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

Commit e7f27ab4d:

CLOSE-01/03: existing native StatementCapture plumbing and two-size scenario. Discard exactly-one-Bifrost-query expectation; regenerate native declarations from source.

- crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-review-budget.integration.test.ts: +1,122.
- crates/wyrd/wyrd-testing/src/server.rs: +1370,59.
- crates/wyrd/wyrd-testing/src/statements.rs: +37,19.
- sdks/wyrd-sdk-ts/native-testing/src/lib.rs: +58,3, +125,83, +898,26, +977,5, +1006, +1040, +1043,9, +1148.
- sdks/wyrd-sdk-ts/wyrd/tests/support/server.ts: +239,2, +290.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

## Ordered acceptance and execution evidence

Implement cohesive behavior, then record actual focused commands/results and candidate identity here. Do not manufacture RED from environment or build failures. Use existing runners and StatementCapture. Scenarios define coverage, not a forced order or a new framework.

1. Open every named panel through its real HTTP/UI consumer and compare content, order, labels, links and interactions with the reference. Empty, loading, denied, unavailable and failed sources remain distinct. No count derived from a capped display list is labeled complete.
2. At 1 and 50 displayed rows (and the existing larger retained fixtures where applicable), assert the fixed data-statement budget in findings-disposition.md, Budget ledger. Capture total HTTP, PostgreSQL data/control/permission statements, Bifrost statements and dependent waves including shared layouts. No per-row reads; opening a continuation issues only that page, never page-one-through-N replay.
3. Seed multi-day Bifrost published plus live data and run EXPLAIN/EXPLAIN ANALYZE for each changed read shape. Show real time-partition and stamped-dimension/identity file pruning. Identity-only P10 reads explicitly demonstrate Bloom/file pruning and explain why time pruning is unavailable; do not invent timestamp windows. Do not require absence of a Bifrost sort.
4. For each changed PostgreSQL read, EXPLAIN at the large fixture proves the intended existing/proposed identity, latest, primary, listing or binding index. No per-row correlated lookup/count subplans. Mark a storage type N/A only when no read of that storage changes; counts over a matching range are distinguished from scanning unrelated rows.
5. Run as both a user and service account with scoped grants. Authorized panels expose only allowed tenant/parent/source rows. Without the needed grant the panel refuses and exposes no counts/identities from that source. A mixed-source derived query must authorize every source; independent authorized panels remain usable.
6. Re-run Open in Query on the exact producing SQL/binds and compare the displayed dataset. Browser only formats/layouts rows, never changes their measured population or mathematical values.

PR-specific: 10 and 10000 retained generations, delayed publication, exact old pins, generation-only pins, refusal, missing input/checkpoint/result/output, selected vs orphan result, history continuation and provider identity. At most 5B data statements for a selected-page navigation.

## Verification and handoff

Future execution only; none is claimed in this draft. Discover the owning mise task/selector before running the focused test. UI source changes require mise run ui:check; schema/generated contract changes also require mise run codegen:check. Use the narrow relevant Rust/PostgreSQL/Bifrost lane during implementation, not gate per scenario. No benchmark, new harness, ignored/weakened test or synthetic host load. Full aggregate and journey evidence is collected once in CLOSE-16.

Return implemented with exact behavior/verification evidence and limitations. Maintainer initiates review. Findings first compare the mock and plainness, name the user-visible defect or growing budget, and state the plain fix. After two FIX_REQUIRED rounds stop and escalate; do not automatically generate a third remediation or alter approved design.
