# TASK-008 r2 exact vital proof

Status: ready for remediation.
Contract: SPEC-wyrd-ui-refresh revision 5, REQ-028; Browser RUM final-sample analysis; implementation-plan.md hard rule 2.
Original task: changes/active/wyrd-ui-refresh/tasks/TASK-008-rum.md.
Reviewed base: 9814f0fc96a4d7cbf7979f58f60116b442ea984c.
Reviewed candidate: 8a86f4a079751121e8fe2f062e4c3d4d0b5c9f4b.
Original finding: UIPERF-008-3, EVIDENCE_GAP. UIPERF-008-4 is closed.

## Outcome and diagnosed gap

An engineer reading Performance must receive the exact p75 of each view's final vital sample, counting each measured view once. The r1 remediation explicitly required populated repeated-update input and exact unchanged results. The r2 rewrite changes that aggregation to ordered LAST_VALUE and a second percentile aggregation, but its plan test executes empty input. The existing 17-rate SDK journey seeds view/resource events only; UI assertions check row shape and coverage rather than numeric p75. No actual production arithmetic defect is established.

Full evidence and locations are in findings-validation.md. The evidence table's exact-semantics row must describe assertions that actually establish that claim.

## Smallest correction boundary

Extend the existing RUM SQL-owner proof with deterministic populated input against the actual RumSql::performance statement. Reuse the installed DataFusion/schema and current test mechanisms; shared aggregation mathematics needs proof once at its owner. Include multiple views and several updates for the same view/vital with deliberately different values, so aggregating all updates or choosing an earlier update yields a different result. Exercise both client-time ordering and sequence ordering for equal client times. Assert a hand-computable exact p75 and the measured-view count. Avoid a fixture where an incorrect aggregation happens to produce the same expected percentile.

Retain the real-server journey as consumer-path proof and keep its existing coverage/rate/resource assertions. Do not duplicate unchanged dependency guarantees across SDKs. If new assertions expose a real defect, correct it in the existing SQL/service owner; this evidence gap alone does not require production changes.

Preserve the accepted single scoped events population, one Oracle execution/SYSTEM lookup, application/time pruning, tenant authorization/audit, unknown-browser coverage, exact totals, 16-rate bound, resource limits, empty behavior and existing decoder contract. Previously closed artifact/object/selector/deep-link findings remain closed. No caches, materialized views, new framework, public surface, benchmark or unrelated refactor.

## Observable closure and verification

| Finding / requirement | Closure scenario | Narrow proof |
| --- | --- | --- |
| UIPERF-008-3; REQ-028; Browser RUM analysis | Read populated repeated-update vitals across views; the returned count and numeric p75 equal the final-per-view expected values. Earlier updates and equal-time lower-sequence updates cannot affect that result. | Focused actual SQL-owner execution with deterministic values and explicit numeric assertions, at the existing owner boundary. |
| UIPERF-008-3; existing hard rule 2 evidence | The task evidence names the exact assertions, candidate and successful focused command. Existing scan/count/coverage/rate/resource proof remains valid. | Correct the existing evidence row without presenting historical page timings as new candidate measurements. |

Discover the owning mise tasks before execution. Use mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=<new-or-extended-owner-test>)', substituting the actual fully qualified test name and recording it. Retain the existing scan pin and run its exact selector when affected. Use the existing repository Postgres lifecycle only if the selected correction affects the real handler or decoder; the established test:rum:journey runner and focused integration selector are available. No full journey suite is required for pure owner-test/evidence changes.

Run affected format/lint checks and git diff --check. Codegen is required only if a contract changes; no contract change is requested. Return implementation and evidence to the caller without starting review or Git actions.
