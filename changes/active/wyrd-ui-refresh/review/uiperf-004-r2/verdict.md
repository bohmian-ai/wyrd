# TASK-004 Usage performance remediation r2 verdict

FIX_REQUIRED

The physical-plan gap is closed. UIPERF-004-2 remains partially closed because its required old-partition live-object scenario has no executable proof. No production defect is alleged. The other four findings remain closed. The retained finding is recorded once in findings-validation.md; the bounded correction is TASK-004-R2-old-object-proof.md.

## Immutable subject and authority

Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-004-r2.
Base: ea8f60ea19f586a800f8f8a9b4e098ac030947d3.
Prior candidate: e0d665e94dd3b06af5a9942718f33eb7fa21eabb.
Candidate: 6523e75d9c810b5d5ea0930c1156704728a4472a, detached and unchanged.
Latest remediation: git diff e0d665e94 6523e75d9.
Cumulative remediation: git diff ea8f60ea1 6523e75d9.
Base is the merge base. No rebase correspondence is necessary; the latest range also merges prior review records and a plan ruling.

Authority: current maintainer instructions; revised task-review skill at /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md; approved SPEC-wyrd-ui-refresh revision 4, REQ-016 and applicable REQ-030; original tasks/TASK-004-usage.md; implementation-plan.md hard rule 2 and Usage rulings; review/ui-performance-audit/TASK-004.md; prior uiperf-004-r1 verdict, validation and TASK-004-R1-object-scan-proof.md. Applicable repository authority includes AGENTS.md, changes/spec-driven-development.md, TESTING.md, agent_docs/index.md and Rust/error/maintainer conventions, architecture/wyrd-design.md Usage ownership, architecture/bifrost-design.md Ingress accounting and architecture/wyrd-security-posture.md tenant/definer boundaries.

Scope is finding closure and regressions in the latest diff and affected paths, with cumulative source available. Unchanged original acceptance is carried forward from TASK-004-r3 and uiperf-004-r1 where dependencies and proof remain valid. This does not restart the original task review.

## Independent coverage

The coordinator established the subject, navigation and execution limits and reconciled this record. One fresh independent remediation validator covered prior findings, changed code, affected callers, assertions, SQL security/indexes, performance evidence and repository rules; its report is findings-validation.md. The sole remaining item is part of existing UIPERF-004-2, not a new finding requiring separate discovery validation.

No additional discovery or specialist was selected. The latest source changes are a test-support EXPLAIN entry point and test assertions, with no production SQL, authorization model, durable lifecycle or wire-contract change. The validator directly checked the existing Oracle provider representation and carried-forward tenant/definer/index boundary. No unresolved specialist boundary remains.

Navigation: Usage page loader → GET /v1/usage → UsageReports::read → concurrent tenant state/SYSTEM identity → ingress query and storage measurement. Storage combines BifrostCatalog::stored_bytes → joined tenant metadata listing → current snapshots, and ObjectInventory::stored_bytes → SYSTEM-authorized Oracle query. New plan proof uses that same inventory SQL and Oracle owner, not a disconnected provider fixture.

## Reconciled coverage matrix

| Existing obligation | Implementation and proof | Result |
| --- | --- | --- |
| UIPERF-004-1: one joined pointer listing, no storage cut/nested pointer queries | BifrostCatalog::stored_bytes, olap_catalog listing and migration 20261126004000 remain unchanged since r1. pg_oracle_membership listing test pins one statement for 2/14 tables, exact tenant rows, missing pointers and installed definer shape. | PASS |
| UIPERF-004-2: one object statement and physical source scan | inventory.rs:435-449 explains actual stored_bytes_sql via the existing query owner. pg_card_declaration_route.rs:6448-6488 asserts logical scan=1 and physical UnionExec/DataSourceExec/LiveScribeExec=(1,1,1), matching the provider's published/live representation. Existing scribe Usage test pins two analytical statements. | PASS |
| UIPERF-004-2: exact current storage including old live-object partitions, independent of selected month | Existing exact replay, Card/path deletion and unowned-object totals remain. New scribe range assertion compares nonzero current storage over 1h/366d. Task:506 expressly admits no old recorded_at completion fixture; inspected fixtures do not supply it. Retained UIPERF-004-2 in findings-validation.md. | FAIL |
| UIPERF-004-3: SYSTEM lookup once per report | service.rs:108-123 shares the resolved identity; scribe/usage.rs:276-334 pins one actual SYSTEM SELECT per range. Query-specific authority/audit remains. | PASS |
| UIPERF-004-4: one tenant-state statement | UsageCustody::tenant_state combines backlog/retention cutoff; pg_usage_custody one-statement test covers absent/custom/default/minimum/deployment policy and retained declarations. | PASS |
| UIPERF-004-5: linear binding/pointer matching | Each joined row carries its own binding/pointer; no per-cut collection search. Fourteen-table listing assertion preserves exact identities. | PASS |
| Hard rule 2: counts, sequential waves and measured latency | Task:514-530 has the required table. Direct PG reads 7→4, corresponding wire trips about 15→10, HTTP 1→1 and Bifrost 2→2; state and principal reads now proceed concurrently. Samples correctly yield 63.40→55.58 ms medians. Physical scan claim is now pinned. | PASS |
| Tenant-scoped, bounded, index-backed SQL | Unchanged tenant-derived listing and RLS predicates; authority PK migration 20260910000025, contribution/projection PKs 20261125004000, policy PK/RLS 20261125009000, SYSTEM partial unique index 20260601000028. Runtime Iceberg table PK belongs to locked iceberg-rust e849bc4, catalog.rs:377-384; schema migration 20260619000000 does not itself create that index. Details and limits in validation. | PASS |
| Correctness, tenancy, audit, durability, journeys and contracts | Latest remediation adds no production wait or workflow. Existing errors/authorization/publication stay intact. New cfg-gated fallible helper returns WyrdError with intent and # Errors rustdoc. No public/generated contract change, cache, materialized view or framework. No affected regression found. | PASS |

Exact current storage necessarily reads all inventory history; tenant table listing necessarily covers all registered tables. Boundedness does not justify a truncating LIMIT or a selected-month filter. Existing backlog aggregates include assigned unresolved rows; a pending-only partial index is not claimed as complete coverage.

## Verification and limits

Supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-004-r2-checks.log ends exit 0: workspace all-feature/all-target Clippy, server binary Clippy, UI checks with 168 tests and codegen consistency. It names the implementation worktree but contains no candidate hash; this is supplied candidate-associated evidence. The task records the exact passing deletion/replay selector and seven passing scribe Usage tests, with prior listing/custody/rewrite/UI evidence retained. These were inspected, not independently rerun successfully.

Local command attempted: mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E 'test(=pg_card_declaration_route::deleted_objects_survive_completion_replay)'. It exited 1 before execution because mise could not create its trusted-config symlink under read-only /home/thorrester/.local/state/mise/trusted-configs. No bypass or successful fresh behavioral run is claimed. Supplied evidence and source inspection were used as authorized.

Latency is a warmed five-sample HTTP-route measurement with ten small custom tables and no objects, not browser render or historical-object performance. It credibly supports the recorded narrow comparison and does not dispute an audit target. Both cumulative and latest git diff --check passed. Only the r2 review records were written; source/tests and HEAD remain unchanged.

## Convergence

This second focused review closes the former physical-plan proof gap without a demonstrated fix-induced regression. The remaining gap is an incomplete original semantic fixture explicitly named in the audit and R1 remediation, not expanding expectations or a newly alleged production defect. The next scope is one evidence-only historical-object scenario through existing owners. No production redesign, benchmark or broad suite is required.
