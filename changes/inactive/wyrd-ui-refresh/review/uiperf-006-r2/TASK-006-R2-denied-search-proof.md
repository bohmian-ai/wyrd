# TASK-006-R2 — Pin zero Bifrost work for denied trace search

Status: ready for implementation.

- Contract: SPEC-wyrd-ui-refresh revision 4; REQ-023/024/030 and implementation-plan.md hard rule 2.
- Original task: changes/active/wyrd-ui-refresh/tasks/TASK-006-platform-performance.md.
- Prior remediation: review/uiperf-006-r1/TASK-006-R1-performance-proof.md, Observable closure row 2.
- Base: ea8f60ea19f586a800f8f8a9b4e098ac030947d3.
- Prior candidate: d9c723801ece58a32daa8d001ac0cb2e9e9ba777.
- Reviewed candidate: 05c233caa3bb6beb0656ad4855832f68efae2ce2.
- Finding: FIND-TASK-006-12, EVIDENCE_GAP; independently confirmed remaining denied-search proof subgap only.

## Outcome and diagnosed gap

A withdrawn platform telemetry grant must refuse trace search before any Bifrost work. The existing production handler correctly short-circuits authorization before TraceReads::search; no production correction is prescribed.

In crates/wyrd/wyrd-testing/tests/bifrost/server/platform_telemetry.rs:1025-1060, the live grant is withdrawn and cached/uncached metrics and search are denied. received_requests counts only the fake Prometheus server. The search assertion at :1049-1052 checks PermissionDeniedRbac without observing Oracle dispatches. Thus the r1 requirement that denied reads start no backend work lacks its trace-search regression pin, despite the metrics assertion remaining useful.

## Smallest correction boundary

Extend the existing fleet_metrics_are_safe_and_reauthorized_on_every_read journey at its existing denied real SDK search. Reuse its telemetry capture checkpoint and finished_request mechanism to observe that request and assert exactly zero bifrost.oracle.query spans. Keep the exact permission error, live grant/session checks, Prometheus denial counts, single allow/deny staging and cached-read revocation assertions. Update the original task's existing r1 closure/evidence entry to state exactly what is observed and the actual execution result.

No new production code, framework, cache, materialized view, fixture, public contract, migration or benchmark is required. Other authorize_read consumers remain excluded. Do not reopen already closed scan, transaction, projection, quantile or UI behavior without a concrete affected regression.

## Observable closure

| Finding / existing requirement | Scenario, assertion and proof |
| --- | --- |
| FIND-TASK-006-12; r1 Observable row 2; REQ-023 | With a live authenticated platform session whose telemetry permission has been withdrawn, make the existing real SDK trace search. Assert PermissionDeniedRbac and zero bifrost.oracle.query spans associated with that request. Preserve the existing denied metrics assertions. Use the existing real-server/repository-Postgres journey and capture seam; no mock-only substitution. |
| FIND-TASK-006-12; r1 Observable row 3 | Run the exact affected journey selector and record selected test count/result and assertion location in the task's existing evidence. Keep supplied route medians qualified; no latency remeasurement is required for this test-only correction. |

Select existing tasks through mise tasks ls --hidden. The focused runner is:

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all -E "test(=platform_telemetry::fleet_metrics_are_safe_and_reauthorized_on_every_read)"'
```

Run applicable format and affected lint checks through mise. Unchanged UI, codegen, full journey suites and broad aggregates need no duplicate run for this proof-only correction. If the focused assertion reveals a concrete implementation defect, diagnose it at the existing owner before changing production behavior; do not infer one from the present evidence gap.
