# TASK-008-R1: finish Performance scan reduction and boot statement proof

Status: ready remediation. Contract: SPEC-wyrd-ui-refresh revision 5, approved.
Original task: changes/active/wyrd-ui-refresh/tasks/TASK-008-rum.md.
Review base: 913ff3ab5a3168ff06a1caf095746561e5625371.
Reviewed candidate: 9814f0fc96a4d7cbf7979f58f60116b442ea984c.
Retained original IDs: UIPERF-008-3 and UIPERF-008-4.

## Outcome and diagnosed gaps

A reader opening Performance should execute one bounded analytics statement without repeatedly scanning the same application/time population. A reader opening a deep link should have executable proof that the composed bootstrap shares one application statement.

UIPERF-008-3 is an incomplete original fix under implementation-plan.md hard rule 2 and the audit's shared-scan target. server RUM sql.rs:109–145 combines four independent EVENTS branches with UNION ALL; one Oracle execution removes repeated admission/SYSTEM requests but does not remove repeated range scans. The task explicitly acknowledges this. Its old-versus-current latency samples do not show that the audit's shared-scan target worsens latency.

UIPERF-008-4 is an evidence gap under the audit's count-test requirement, not an established production duplication defect. The initial session deep-link UI test pins H1/B2, but no runtime test pins the single application SELECT. Rust SDK StatementCapture currently covers get_error/get_performance and artifact/SYSTEM statements; the SQL leaf test cannot detect an accidental second call by get_explorer.

Full authority, scenario, evidence and consequence are recorded in findings-validation.md; preserve the original IDs.

## Smallest correction boundary

For UIPERF-008-3, finish the conventional query correction in the existing RUM SQL/service owners. Combine same-range work so the physical plan demonstrates shared population work rather than four independent table scans. Keep one Bifrost execution and one associated SYSTEM lookup. Inspect the physical plan; a named CTE or UNION alone is insufficient. Preserve final/latest per-view vital selection before exact p75, unknown-browser coverage, exact view/support/distinct-rate totals, the 16-rate bound, resource limits, application and ingestion-time pruning, tenant authority and per-section failures. If disputing the original target instead, provide a controlled same-workload measured comparison showing that target worsens latency, as required by the maintainer; current old-versus-remediation measurements do not do that.

For UIPERF-008-4, extend the existing runtime statement-capture mechanism around the real composed get_explorer/deep-link read. Assert exactly one attributable application-table SELECT while returning the requested view and drawer. Execute the focused test and record candidate-bound results. No production change is requested for this evidence gap unless the new assertion exposes a real defect.

Affected consumers are the existing Performance API/SDK/UI and explorer bootstrap. Keep all closed artifact, object-fetch, selector-pagination and sampling bounds. Do not introduce caches, materialized views, new frameworks, new product surfaces, unrelated refactors or benchmarks.

## Observable closure scenarios and verification

| Finding / existing requirement | Closure scenario | Narrowest credible proof |
| --- | --- | --- |
| UIPERF-008-3; hard rule 2, REQ-028 | Read a populated Performance range containing multiple final/update vital samples, unsupported vitals, multiple rates and resources; exact results remain unchanged, output stays bounded and one Oracle execution is used. Empty range remains valid. | Existing RUM query owner and focused integration/journey assertions plus actual physical-plan evidence establishing shared range work. Retain UI B1 and open-detail +1 assertions and SYSTEM pin. Record the plan and exact candidate-bound commands/results in original task evidence. |
| UIPERF-008-4; audit count test, hard rule 2 | Initial populated session deep link returns the base list and timeline through the real explorer handler with exactly one application statement, H1 and B2. | Existing StatementCapture against the real server/Postgres boundary, tied to get_explorer. Retain the UI deep-link assertion; execute the added focused SDK/handler journey. |

Use the owning mise tasks and targeted selectors already listed in TASK-008's remediation evidence. Existing runner examples: mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(/components::rum::/)' for owner checks; the test:rum:journey lane or its exact focused Rust SDK integration selector under scripts/postgres/with-test-postgres.sh for runtime proof; existing WYRD_UI_INTEGRATION=1 ui-rum.integration.test.ts invocation for affected UI counters. Discover the appropriate physical-plan test/inspection at its current owner; do not add a new framework.

Run format/lints and affected checks for changed files; codegen only if contracts change. Update the before/after table honestly if counts or measurements change, naming actual measured revisions. Do not claim historical timing is a new candidate measurement. Return implementation and evidence to the caller; do not initiate another review or Git action.
