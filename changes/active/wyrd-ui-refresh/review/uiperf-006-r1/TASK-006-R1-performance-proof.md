# TASK-006-R1 — Pin physical scan and authorization statement counts

Status: ready for implementation.

- Contract: SPEC-wyrd-ui-refresh revision 4; REQ-023/024/030 and implementation-plan.md maintainer hard rule 2.
- Original task: changes/active/wyrd-ui-refresh/tasks/TASK-006-platform-performance.md.
- Reviewed base: ea8f60ea19f586a800f8f8a9b4e098ac030947d3.
- Reviewed candidate: d9c723801ece58a32daa8d001ac0cb2e9e9ba777.
- Retained finding: FIND-TASK-006-12, EVIDENCE_GAP, covering unclosed proof for UIPERF-006-1 and UIPERF-006-2.
- Review evidence: findings-validation.md and verdict.md in this directory.

## Outcome

Opening or refreshing Performance must retain the corrected request/statement cost. Focused executable tests must fail if subsystem search regains a second physical spans source or if any telemetry handler regains an empty authorization transaction. The production corrections already appear sound; this task requires tests and valid execution evidence, with production changes only if those tests expose a concrete defect.

## Diagnosed gap and correction boundary

For UIPERF-006-1, traces.rs:633-672 asserts a single SQL text table reference and time bind. The connected journey's added Http assertion counts one returned trace. Neither proves one Bifrost dispatch or one physical source scan. Reuse the existing search_statement/TraceReads owner and repository DataFusion/Oracle physical-plan inspection mechanisms. Add a focused real-dependency plan assertion for the subsystem query and a connected request/statement-count assertion through the existing platform client/server journey. Use the existing distributed trace fixture with multiple remote entries and a matching non-entry child to assert the expected bounded slowest representatives and unchanged filtering/deduplication.

For UIPERF-006-2, synchronous telemetry::authorized calls transaction-free identity::decide, but synchronous code can still acquire future SQL overhead through callers or changed helpers. No handler-seam count test covers the four routes. Reuse the existing platform telemetry journey and existing SQL execution/observation seam to count statements after live authentication. Assert zero authorization-only set_config, BEGIN and COMMIT statements for status, metrics, search and detail while preserving required live identity/grant reads. Keep the observation narrow; no general metrics framework or new cache is needed. Assert the decision is staged exactly once for allow/deny, denied reads start no backend work, and revocation defeats a cached metrics answer, reusing existing audit/revocation coverage where possible.

## Observable closure

| Prior finding / requirement | Closure scenario and proof tier |
| --- | --- |
| UIPERF-006-1; hard rule 2 and REQ-023/024 | A real planned subsystem query over the canonical time-pruned spans input has one physical source scan. A real platform search request makes one Bifrost statement regardless of returned trace count; the distributed child-membership/multiple-entry fixture retains the expected top-five/limited representatives and filter semantics. Use an owning integration test for physical-plan shape and the existing platform client/server journey for dispatch count and results. SQL text matching alone cannot substitute. |
| UIPERF-006-2; hard rule 2 and REQ-023 | Each of the four real handlers adds zero authorization-only transaction statements after live authentication. Live session/grant checks still execute, a single allow/deny decision is staged, denied calls do not reach a backend, and a withdrawn grant rejects a cached metrics read. Use focused real-server/repository-Postgres tests at the handler seam. |
| FIND-TASK-006-12; review instruction | Run the added count/plan selectors and affected existing telemetry tests; record exact assertions, commands, selected test counts and actual results. Update the original task's pins and before/after evidence to cite these executable tests. Preserve the distinction between route medians and page-load latency. |

## Verification and preserved behavior

Use mise tasks ls --hidden to select existing owning runners. Run exact nextest selectors for every added/named test. The existing unit owner supports mise exec -- cargo nextest run --locked -p wyrd-server --lib -E '<exact selectors>'. The connected owner supports the repository Postgres wrapper, db:migrate:inner and cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all -E '<exact platform_telemetry selectors>'. A physical-plan integration test belongs in its existing owner and corresponding target; confirm its selector from source before running. Run applicable format/lint checks, and UI/codegen checks only when their inputs change. No broad integrated journey suite or new benchmark is required for this bounded proof correction.

Preserve six cold Overview sources in either selection, compact snapshots with historical replica membership, full chart histories, requested quantiles, panel-local failures, independent concurrent metrics/search, cancellation, live permission checks, privacy projection, seven-day visibility, bounded system-owner read authority, nonblocking audit and durable collection behavior. No new API, wire field, SQL migration, index, metric store, cache, materialized view or framework is authorized by this remediation. Do not refactor unrelated authorize_read consumers. Valid test/evidence-only closure is sufficient.
