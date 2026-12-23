# TASK-003 focused UI performance remediation review

FIX_REQUIRED

The remediation removes the principal request and statement fan-outs, but Share remains unbounded and the chart picker cannot reach charts beyond its first page. Retained findings: FIND-TASK-003-17 and FIND-TASK-003-18, recorded once in findings-validation.md. No finding was disputed with measurements.

## Immutable subject and authority

- Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-003-r1.
- Base: c76e32a839ecbeb143a008643963148abf5ad9a8.
- Candidate: e48371ceaa8858a92e0a176fc5a40c9b9048480b, detached HEAD; unchanged during review.
- Inspected remediation range: git diff c76e32a839ecbeb143a008643963148abf5ad9a8 e48371ceaa8858a92e0a176fc5a40c9b9048480b.
- Approved contract: SPEC-wyrd-ui-refresh revision 5, changes/active/wyrd-ui-refresh/spec.md. Original task: tasks/TASK-003-saved-analytics.md (historical execution metadata revision 2).
- Focus: UIPERF-003-1 through UIPERF-003-8 in review/ui-performance-audit/TASK-003.md, task UI performance remediation evidence, and this review request's bounded/index-backed SQL and conventional-fix ruling.
- Governing references: AGENTS.md and applicable SQL/SDK directory instructions; changes/spec-driven-development.md; agent_docs/maintainer-style.md; TESTING.md; architecture/wyrd-design.md analytics ownership and execution; architecture/bifrost-design.md query/tenant/audit boundaries; architecture/wyrd-security-posture.md; implementation-plan.md hard rule 2.

Prior TASK-003-r3 PASS at 4e35358b7409e414e309fa2030c5f93a3920a6f0 remains historical context for unchanged behavior. This review does not restart full-task acceptance or reopen the prior rejected cost-total finding. The performance audit was source-only; its counts are baseline call-site formulas, not measured latencies.

## Independent boundary coverage

One fresh remediation validator checked all eight closures, actual assertions, changed contracts/projections, UI consumers and affected execution paths. A separate SQL/domain review covered tenant scoping, migrations, bounded/index-backed reads, grants, transactions, concurrency boundaries and nonblocking audit staging. It independently confirmed FIND-TASK-003-17. A fresh focused UI validation independently confirmed FIND-TASK-003-18 against the picker producer, BFF and consumer. Their evidence is reconciled in findings-validation.md; separate specialist files were omitted to honor the requested record set.

Additional general architecture, maintainability and recovery reviewers were omitted: this is a focused remediation using existing owners, with no new cache, materialized view, framework or recovery subsystem. The validator covered repository rules and unchanged dependencies affected by this diff. The calling role coordinated and recorded the independently checked results.

Navigation: dashboard and Service loaders/actions -> existing Analytics execution/mutation owner -> tenant Analytics and role-binding SQL; QueryArguments -> Oracle scan-range rewriting; shared run_groups -> run_bounded; wire owner wyrd-spec -> CLI/Python/TypeScript consumers. Proof owners: pg_analytics integration, SQL tenant-plan tests, Oracle units, UI loader/action units and the two focused browser journeys.

## Reconciled closure matrix

| Audit finding / existing requirement | Implementation and assertion evidence | Status |
|---|---|---|
| UIPERF-003-1; REQ-010/011 range-scoped execution | Oracle restrict_scan_range reaches each scan; real range-pruning test compares recent/all results, Bifrost read count and scanned files. Oracle cases cover CTE/join/union/subquery and refusal without a time column. General Query execution retains its separate behavior. | PASS |
| UIPERF-003-2; pinned revisions and bounded execution | run_groups resolves distinct chart/query pins in two key joins. dashboard_pins_cost_constant_statements_whatever_the_panel_count asserts execute/save/copy/archive counts [3,3,3,2] for 1, 24 repeated and 24 distinct placements. Separate read deltas prove semantic deduplication. | PASS |
| UIPERF-003-3; REQ-009 sharing and hard rule 2 | Joined exact-scope grants, subject projection, per-layer batched recipient checks and set INSERT remove N+1. Tests pin equal 1/50-subject counts, dependency counts, one INSERT and single mutation HTTP. Scope-index plan test covers 60,000 unrelated bindings. Own-scope results still have no page bound: FIND-TASK-003-17. | FAIL |
| UIPERF-003-4; REQ-011 visible bounded listings | SQL applies visibility before LIMIT 101, keyset cursors and family LIMIT 1. Tests reach the readable asset beyond 2,000 private rows, walk pages and inspect listing/family plans without Sort. Chart-picker consumer discards pagination: FIND-TASK-003-18. | FAIL |
| UIPERF-003-5; REQ-011 dashboard journey | Authorized asset in execution response and server-typed variable_text permit one open request; empty execution reads its root once. Save/copy browser assertions pin mutation plus execute, view mode omits picker. Lazy picker stops after 100 charts: FIND-TASK-003-18. | FAIL |
| UIPERF-003-6; REQ-007/009 immutable revisions and archive | Batched references, mutation RETURNING/CTEs and atomic family placement meet count targets. Tests assert one reference INSERT, archived multiplicity, stale revision conflict, distinct planning inputs and one family-create request before refresh. | PASS |
| UIPERF-003-7; REQ-010/011 Service composition | One definition request combines batches/family, resolves Service once and uses one run_groups. Integration asserts 25 panels, 1 Card + 2 Analytics statements and 25 distinct reads with repeated family queries. Shared owner test peaks at four; composition reaches it through one call. | PASS |
| UIPERF-003-8; declared Service edit | Awaited fs/promises staging and finally cleanup; UI action test pins one Card get, one declaration, file lifetime and redirect. No synchronous staging call remains. | PASS |
| Applicable repository invariants; REQ-030 | Domain review traces TenantConn, forced RLS, tenant-equal joins, optimistic revision CTEs, same-transaction family placement, scoped revoke checks and nonblocking audit staging. Contracts remain in wyrd-spec with consumed projections. Supplied Clippy/codegen/UI checks pass. No additional concrete blocker retained. | PASS within focused scope |

The migrations cited by domain review are 20261125003000_analytics_assets.sql (tenant-leading primary keys and forced RLS), 20261126003000_analytics_listing_indexes.sql (kind and family ordered listings), 20261126060000_auth_role_bindings_scope_key.sql (generated scope key and tenant/scope index), and 20261119000000_scoped_authorization.sql (binding RLS). An index on exact grant scope does not bound the number of grants belonging to that scope.

## Performance evidence and execution limits

The required before/after table is present in the task. Its request/statement formulas agree with the inspected count assertions for the implemented paths. Six measured comparisons disclose the seed, five timed samples after one warm-up, same in-process server/Postgres method and historical pre-fix identity d8fe1a381/ea8f60ea1. Other rows explicitly say not measured. Treat these as historical representative medians, not a fresh timing run of the exact requested base/candidate pair. No measured dispute or claim that the conventional audit targets worsen latency was supplied.

The supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-003-r1-checks.log ends with exit 0. It records workspace/all-feature Clippy, server binary Clippy, TypeScript build, UI typechecking with zero errors/warnings, 175 UI tests, and codegen parity. Postgres, Oracle and browser journey execution results are recorded in the task; their assertions were inspected, but those runtime lanes were not rerun here. The supplied check log is not independent execution output for those lanes. The shared concurrency-owner test and single composition call are accepted without adding a redundant integration sampler.

The validator's review-time mise exec -- docker info attempt was denied access to the Colima Docker socket. Repository-managed Postgres/Bifrost reruns were therefore unavailable; source, actual test assertions and supplied execution evidence were used as authorized. This limit does not affect the two source-proven blocking defects.

Review-local git diff --check on the immutable remediation range passed. Final identity and source cleanliness were rechecked; only this review directory was written. No source/tests, commits, pushes or Git configuration changes were made.

## Remediation and convergence

Use TASK-003-R1-bounded-share-and-chart-picker.md in this directory. This is the first focused performance remediation review, not two failed performance remediation rounds. Both retained findings concern incomplete conventional pagination: one unclosed audit target and one fix-induced reachability regression. No redesign or expanded product scope is required.
