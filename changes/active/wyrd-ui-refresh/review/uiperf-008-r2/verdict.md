# TASK-008 r2 focused performance remediation review

Verdict: FIX_REQUIRED

## Immutable subject and authority

Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-008-r2.
Base: 9814f0fc96a4d7cbf7979f58f60116b442ea984c.
Candidate: 8a86f4a079751121e8fe2f062e4c3d4d0b5c9f4b, detached.
Reviewed range: git diff 9814f0fc9 8a86f4a07. Source remained immutable.

Contract: approved SPEC-wyrd-ui-refresh revision 5; original tasks/TASK-008-rum.md; implementation-plan.md hard rule 2; original review/ui-performance-audit/TASK-008.md. The r1 verdict, findings-validation and TASK-008-R1-performance-closure records were read from change/wyrd-ui-refresh, because they are absent from this candidate checkout. Only UIPERF-008-3 and UIPERF-008-4 and regressions introduced by this diff are in scope. Previously closed findings remain closed.

Applied the maintainer-worktree revised wyrd-task-review skill, AGENTS.md Testing rules, changes/spec-driven-development.md, agent_docs maintainer/Rust guidance, TESTING.md, architecture/wyrd-design.md Browser RUM, architecture/bifrost-design.md Oracle, and architecture/wyrd-security-posture.md resource visibility and tenant binding. No benchmark was requested or run. The existing ignored-journey convention is accepted.

## Independent coverage and navigation

A fresh remediation validator covered both original findings, changed SQL and decoding, production planner boundaries, explorer statement capture, measurements, relevant contracts and unaffected prior closures. A separate fresh focused check independently confirmed the remaining exact-semantics evidence gap and assessed the MemTable plan proof against production Oracle. Their results agree; the calling role assembled this verdict and remediation from that evidence.

No additional broad repository, lifecycle, recovery or security specialist was selected: this diff changes no public contract, durable write, permission mechanism or recovery state. The remediation validator covered unchanged tenant/audit dependencies and affected consumers. The focused SQL/planner check supplies the separate expertise needed for this aggregation rewrite. Required independent coverage is complete.

Navigation: RumSql::performance in server components/rum/sql.rs produces the statement; Rum::performance_of in service.rs executes and decodes it through existing query authority. Oracle plans the scoped events relation through its cut-bound providers. The new Rust integration test drives routes::get_explorer and captures its application-table statement; the existing UI journey pins request and Oracle counts. The existing SDK performance journey covers coverage, rate cardinality/cap and resource output bounds.

## Reconciled coverage matrix

| Requirement / original finding | Implementation and proof | Result |
| --- | --- | --- |
| Hard rule 2; UIPERF-008-3 shared range work | sql.rs:107–158 has one EVENTS relation and a single nested aggregate/window chain. performance_scans_the_range_once at :233–277 plans the actual statement with the managed events schema and asserts one DataSourceExec; the task records four with the former UNION. Production Oracle/provider source supports one shared scoped population. | PASS for scan correction |
| REQ-028; Browser RUM exact final-vital analysis; UIPERF-008-3 | LAST_VALUE ordered by client_time/sequence precedes exact percentile_cont. No concrete calculation defect found. However, SDK rum.rs:1183 seeds no vital events, the UI asserts shape/coverage, and the plan test runs empty input. No committed assertion checks multiple updates, latest-per-view values or numeric p75. Required r1 populated exact-result proof remains absent. | FAIL; UIPERF-008-3 EVIDENCE_GAP |
| Hard rule 2; UIPERF-008-4 deep-link application count | New a_deep_link_reads_its_application_once captures real get_explorer descendants, asserts exactly one statement touching wyrd.rum_applications and verifies selector/application/session/timeline results without section errors. Reported focused journey execution is recorded in the task. Existing UI H1/B2 evidence remains valid. | PASS; closed |
| REQ-028; affected coverage and bounded results | Existing 17-rate journey asserts exact total/support counts, exact distinct-rate count, 16 sorted returned rates and resource limit. SQL computes window totals before filtering. No changed per-row calls or unbounded output found. | PASS, except exact-vital proof above |
| Tenancy, audit, durability and contracts | No new Postgres statement, migration, public type or durable mutation. Tenant authority and application/ingested_at pruning remain. Existing tenant/name primary key and FORCE RLS in 20261125008000_rum.sql, tenant/service/name index in 20261125008100_rum_read_indexes.sql remain applicable. Analytical events retain hourly partition and application Bloom pruning. Existing WyrdError and Errors rustdoc remain; supplied codegen passes. | PASS within affected scope |
| Mandatory performance evidence | H/P/B/waves/median table is present and consistent with the count assertions. Page timings explicitly name historical revisions. Added controlled four-scan/single-scan timings show no observed worsening at that seed and are not used as a dispute. The row claiming exact semantics overstates its assertions. | FAIL only for the same proof/record gap |
| Prior UIPERF-008-1, -2, -5, -6 | Carry forward r1 history-probe, distinct-map, selector-pagination and rate-bound evidence. Changed SQL was inspected for effects on the rate bound; other owners are unchanged. | PASS; remain closed |

The MemTable plan is a SQL-owner regression pin, not a direct measurement of production leaf topology. Production can legitimately have persisted/live or partition leaves. One scoped relation plus unchanged Oracle planning/provider behavior establishes removal of duplicated section scans without requiring a new engine harness. It does not prove populated arithmetic; that is the remaining finding.

## Evidence and limits

Supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-008-r2-checks.log ends with exit 0 and records workspace/server Clippy, UI checks with zero errors/warnings and 169 passing tests, and codegen in sync. Focused RUM runtime results are implementation records checked against actual assertions, not executions in that log. Historical timing is not described as a fresh r2 browser measurement.

A fresh exact nextest attempt for components::rum::sql::tests::performance_scans_the_range_once entered a cold dependency rebuild and was interrupted with exit 130 before tests executed. No behavioral failure or new PASS is inferred. No Docker/pnpm/mise denial was observed; no fresh external-service journey was completed. git diff --check 9814f0fc9 8a86f4a07 passed.

## Disposition and convergence

UIPERF-008-4 closes. UIPERF-008-3 remains only as the original populated exact-semantics proof gap, independently confirmed; its full record appears once in findings-validation.md. This second unsuccessful remediation review reflects incomplete existing proof, not an observed fix-induced regression, missed new defect or expanding expectation. The scan implementation is accepted within the stated proof limits.

Next bounded scope: one focused populated aggregation test and correction of its evidence claim. No production redesign, cache, materialized view, framework, benchmark or full journey suite is required. Remediation record: TASK-008-R2-exact-vital-proof.md.
