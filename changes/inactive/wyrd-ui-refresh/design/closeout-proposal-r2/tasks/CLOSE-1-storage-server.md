---
id: CLOSE-1
spec: SPEC-wyrd-ui-refresh
status: proposed
depends_on: []
---

# Storage, server readers and settled standards

## Outcome and scope

PR generations remain reachable after recovery; verification pages can read bounded retained members and labels without PostgreSQL history or per-member inspection. Own Oracle, Bifrost declarations/writers, GitHub handoff, existing InputResolver/inspection, and the settled standards edits. No page composition or new execution-row list API belongs here. Authority: STATE.md, Open tasks; design/closeout.md, Decisions and alternatives.

## Ownership and connected flow

One implementer works sequentially in the core wyrd-ui-refresh checkout on change/wyrd-ui-refresh. You are not alone in the codebase: preserve others' edits and adapt to them. No branch merge, checkout, reset, stash, worktree cleanup, commit or push is authorized. Write behavior fresh using named branch references in delete-list.md; do not transplant source files. The maintainer initiates review and the next task.

Viewer → existing HTTP owner → authorized Bifrost or TenantConn read → typed panel rows → rendering. Apply current viewer grants and parent masking before IO/aggregation, for both user and service account. Refuse a source without its grant; never substitute SYSTEM. Lists return 50 plus one for continuation unless another explicit bound is named. SQL values are binds. Preserve cancellation, byte limits and deadlines. UI paths below are relative to crates/wyrd/wyrd-server/wyrd-ui. All core citations are change/wyrd-ui-refresh at bce7e1c5a; other branch evidence is identified in delete-list.md.

## Apply settled wording first

In implementation-plan.md, replace the hard rule requiring combined scans/minimal statements with plain parameterized SELECT, time/stamped WHERE, GROUP BY/date_bin, ORDER BY and LIMIT per panel. Budget ceilings do not grow with rows; reducing independent panel statements is not a goal. Independent panels may run concurrently.

In AGENTS.md, Reads have budgets, retain two-size capture; state that budgets are ceilings, prefer one plain statement per panel, PostgreSQL EXPLAIN shows the intended index, and Bifrost EXPLAIN shows time-partition/file pruning. Drop the blanket no-sort demand. In Code, forbid UI SQL from repairing storage guarantees. In Changes, require each page packet to name panels and literal plain SQL. Apply the exact already-approved wording in design/closeout.md, Decisions and alternatives; do not extend it.

In spec.md, Overview's request clause becomes: Requests, errors and latency count root spans (parent_span_id IS NULL), attributed to the root span's stamped service_name, service_version and deployment_environment. Service and environment selections are WHERE predicates on those columns. Every figure on the page sums the same rows. Remove child-match/Binds.roots/dedup prescriptions.

Mark old packing read tables, minimum-scan review prescriptions and implementation-plan.md:544's one-joined-query clause superseded, as listed in delete-list.md. Keep historical evidence. Review instructions check mock/plainness first, require a user-visible defect or growing budget and a plain fix, and escalate after two rounds. External preference propagation is maintainer-owned, not a repository task. These edits fold into this task; no fourth standards task.

## Named storage and recovery behavior

Use delete-list.md's PR-REVIEWS commit references for PullRequestReviewsTable, hand_off, five-key layout, provider identity and frozen display facts. Keep all eight approved deviation fixes: footer-free/newest-first planning, frozen title/link/cause, five-key tie order, provider identity, complete history paging, generation-only source pins, SQL member assembly, and custom-role Repository access. The native StatementCapture hook remains useful, but its one-statement page expectation does not.

Finish the uncommitted acknowledgment design from that branch: commit admission; acknowledge the fenced generation row; acknowledge member inputs/refusals; activate runnable members; then set pr_handoff_acknowledged_at. Never await Scribe inside admission's transaction. Recovery enumerates null acknowledgments even for superseded/closed/refused/access-loss generations. Keep the partial index and idempotent replay. Correct the migration's cross-row generation lookup to include tenant equality; generation identity is not a tenant boundary. Reference: PR-REVIEWS migration 20261127000000_pull_request_handoff_acknowledged.sql, components/github/pull_requests.rs::hand_off and queries/verifier_executions/pull_requests.rs::ACKNOWLEDGE_SQL.

Use the accepted verifier_ref work from VERIFY, ResultPayloadBuilder and recorded CardRef schema, so result labels come from their immutable records. No registry label hydration. Update the event-table comment to describe status events as well as sequence-selected checkpoints. Remove the retained inspection queue read at components/verification/service/inspection.rs:538; extend the existing InputResolver paths at verification/inputs.rs:277,295,669. Keep PostgreSQL mutation/coordination paths intact.

## Failed-requirement field: explicit approval prerequisite

Only if approved: add failed_requirement_ids as a typed UTF-8 list alongside execution_outputs.output, produced by ResultPayloadBuilder from distinct RequirementResult.id values whose outcome is failed. It shares output's sensitive-column permission; IDs are not downgraded to metadata. No new table, generic decoder or projection endpoint. Reference: tables/verification/execution_outputs.rs:18,50; wyrd-spec/src/verification/execution.rs:669; pinned functions-variant/src/lib.rs:34. The typed list is justified by filtering/faceting before LIMIT without Variant-array SQL support. Fresh unshipped fixtures follow the approved verifier_ref precedent; never claim old absent data means no failures. A production retained-history backfill is not approved by this task.

## Final reader SQL

The verification list's domain joins are in the next task; they are not a new server projection. Existing InputResolver batch reads take a bounded visible member set, not one request per member. A session's existing selected input supplies its frozen member IDs; the reader pages the selection before fetching summaries. PR frozen membership comes from its table. Use the checkpoint selected result for queued members and the direct result for nonqueued members; lifecycle comes from status events, never PostgreSQL queue history.

```sql
WITH accepted AS (SELECT execution_id,recorded_at,verifier_card_uid,verifier_ref,binding_id,group_id,origin,queue_execution,subject_kind,subject_name,subject_version,subject_card_uid,workload_card_uid,service_name,service_version,deployment_environment,run_id FROM bifrost.verification.execution_inputs WHERE execution_id IN ($1,$2)), lifecycle AS (SELECT execution_id,last_value(status ORDER BY occurred_at,event_id) AS status FROM bifrost.verification.execution_events WHERE event = 'status' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM accepted) GROUP BY execution_id), checkpoint AS (SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id FROM bifrost.verification.execution_events WHERE event = 'checkpoint' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM accepted) GROUP BY execution_id), executions AS (SELECT i.*,r.result_id,r.verdict,r.ended_at,CASE WHEN i.queue_execution THEN coalesce(l.status,'pending') WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END AS status FROM accepted i LEFT JOIN lifecycle l ON l.execution_id = i.execution_id LEFT JOIN checkpoint c ON c.execution_id = i.execution_id LEFT JOIN bifrost.verification.results r ON r.execution_id = i.execution_id AND (NOT i.queue_execution OR r.result_id = c.result_id) AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz)
SELECT * FROM executions ORDER BY execution_id LIMIT 51;
```

Bind placeholders expand once for the bounded 50-ID page, not one statement per ID. The consumer returns the selected frozen order, after this set read. Retained lower bounds come from real retention metadata and the upper bound is an inspection cut; never invent one-hour slack. If no trusted lower bound exists, omit it only under the approved identity-only exception. The join uses the direct result without requiring a checkpoint when queue_execution is false. Result/input absence remains not recorded/unavailable as appropriate, never invented success. Return summaries in frozen selection order, without arithmetic. Existing page types/route wiring may be reused from VERIFY; no new list projection contract.

## Deletions, salvage and behavioral proof

Delete-list.md assigns retained queue inspection and label-lookup replacements here. Source references: PR-REVIEWS commits a1a62551f, ef340bed3, 5f7c51896, cbff231b6, 04f4b1b9b, db7ae8cf5, a85e4861d, 90ceacbc9, e7f27ab4d, b73be90b1 and the uncommitted handoff; VERIFY 175cef55a/74f5ecde0 for refs, 898907b00/3b8435b65 for bounded member types/read wiring. Adopt behavior only, with the exclusions in delete-list.md.

Exercise interrupted handoff at generation ACK, input ACK and activation; include superseded/refused generations, different tenants with similar generation values, selected versus orphan results, direct executions, permission denial and bounded member continuation. Reuse pg_github_pull_requests, pg_verifier_executions and the existing native capture owner. Member page ceiling is one selection read plus one set summary read, independent of member count; exact inspection remains its existing bounded section reads. No new panel query or server list projection is added.

Close the three historical Oracle failures in STATE.md without weakening them: published::published_cache_pruning_and_shutdown_are_production_governed, distributed::pg_bifrost_selective_predicate_and_projection_prune_distributed_reads, and published::footer_read_stall_ends_at_query_deadline's cancellation phase. Confirm complete nextest module selectors from declarations before execution. Use mise run test:bifrost:journey:oracle and the focused selectors, not a benchmark. Newest-first sorted LIMIT must work in every session over multi-day files; cancellation must release stalled planning/reads.

## Acceptance and evidence

Compare every owned panel with its mock first: content, fields, ordering, links, selections, paging, empty/denied/error states and exact Open in Query SQL/binds. The Query console preserves authored SQL; do not apply built-in query restrictions to users' queries.

Use existing StatementCapture at 1 and 50 displayed rows, including whole shared layouts. Record total HTTP, PostgreSQL data/control/permission statements, Bifrost statements and sequential waves separately; the declared data ceiling never grows with rows. Continuation reads only its page. Existing authorization/control statements are counted, not called zero. Record exact commands and candidate identity, without inventing execution evidence.

For each changed Bifrost shape, EXPLAIN on multi-day published plus live data demonstrates time-partition and stamped-dimension/file pruning. Approved identity-only investigations demonstrate identity/Bloom pruning and explicitly state unavailable time bounds. PostgreSQL EXPLAIN on a large fixture demonstrates the intended existing identity/list/binding index; semantic version ordering may sort the indexed family. No per-row read/count subplans or no-sort requirement on analytical Bifrost queries. Never weaken a test to pass.

Run the narrowest existing mise lanes and exact nextest selector for each named Rust test. Reuse the native harness; no new framework, benchmark or synthetic host load. Rewrite packing assertions as population/order/permission/budget behavior at their owner. Return implementation and evidence to the maintainer. After two FIX_REQUIRED reviews, stop and escalate the design; do not initiate another review or add machinery.

Path roots: tables/, oracle/, catalog/ mean crates/vala/vala-bifrost-redux/src/; components/, verification/, scribe_outbox.rs mean crates/wyrd/wyrd-server/src/; migrations/ and queries/ mean crates/wyrd/wyrd-sql/migrations/ and crates/wyrd/wyrd-sql/src/queries/. Pinned dependency files are under DataFusion revision 1a0f1af0bc6ce686e5fd25aaee000bd88f6ca17a; source declarations were inspected, no SQL execution is claimed.
