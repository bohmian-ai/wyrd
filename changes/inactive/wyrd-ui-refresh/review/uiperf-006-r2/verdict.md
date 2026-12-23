# TASK-006 focused UI performance remediation review r2

FIX_REQUIRED

## Immutable subject and authority

- Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-006-r2.
- Base: ea8f60ea19f586a800f8f8a9b4e098ac030947d3.
- Prior candidate: d9c723801ece58a32daa8d001ac0cb2e9e9ba777.
- Candidate: 05c233caa3bb6beb0656ad4855832f68efae2ce2.
- Latest remediation: git diff d9c723801 05c233caa. Cumulative context: git diff ea8f60ea1 05c233caa. Both earlier subjects are ancestors; no patch-correspondence adjustment is needed.
- Contract: changes/active/wyrd-ui-refresh/spec.md, SPEC-wyrd-ui-refresh revision 4, approved. The older task/plan revision labels do not supersede that contract.
- Original task: changes/active/wyrd-ui-refresh/tasks/TASK-006-platform-performance.md, especially UI performance remediation and Review r1 closure.
- Prior review and remediation: review/uiperf-006-r1/verdict.md, findings-validation.md and TASK-006-R1-performance-proof.md within this change.
- Original findings: review/ui-performance-audit/TASK-006.md, UIPERF-006-1 through UIPERF-006-5. The duplicated audit path in the request is not present; this existing file contains the named findings.

The revised skill at /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md governs. Applicable authority includes root AGENTS.md, changes/spec-driven-development.md, agent_docs/index.md, rust.md and maintainer-style.md, TESTING.md, spec REQ-020/023/024/030, implementation-plan.md hard rule 2, architecture/wyrd-security-posture.md Platform telemetry, architecture/wyrd-design.md server diagnostics and architecture/bifrost-design.md system-owner diagnostics. Other authorize_read consumers in social, credentials and identity remain explicitly excluded. No benchmark gate is added.

## Independent assignments and navigation

One fresh remediation reviewer checked prior finding closure, every r1 Observable closure row, changed code and affected consumers, tests, measurements, contracts and invariants. A second fresh reviewer independently validated the remaining denied-search proof gap against the exact requirement, real test and handler. The calling role reconciled their evidence into this verdict. No selected review is missing.

Additional domain, invariant, system, repository and maintainer specialists were omitted because the remediation retains the existing fixed system owner, live authorization and audit owners, and introduces no new security model, persistence, recovery lifecycle, framework or abstraction boundary. The remediation reviewer covered those unchanged seams directly; the additional focused validation addresses the only proposed blocker.

Navigation: Performance layout/page loaders call status, metrics batch and optional trace search; trace detail uses the fourth telemetry handler. PlatformCaller resolves live session/principal/grants. telemetry::authorized stages the existing authorization decision. TraceReads uses SearchQuery::of and the existing Oracle system-owner read path; the test-only EXPLAIN helper uses that same query construction. MetricsSource and Projection share sources and close safe bounded DTOs. Backend units, platform client/server journeys and UI loader tests exercise their corresponding seams. CodeGraph was consulted before tracing source. No nested AGENTS.md applies to the changed directories.

## Reconciled coverage matrix

Server paths below are relative to crates/wyrd/wyrd-server/src/components/platform/telemetry. Journey locations refer to crates/wyrd/wyrd-testing/tests/bifrost/server/platform_telemetry.rs. This matrix includes all three Observable closure rows in the r1 remediation packet; its first two rows are split to expose the remaining subgap.

| Existing requirement / closure target | Implementation, assertion and execution evidence | Result |
| --- | --- | --- |
| UIPERF-006-1; r1 row 1: real physical source plan | SearchQuery::of is shared by search and EXPLAIN; traces.rs:261-274 uses the same Oracle path. Journey :602-646 asserts one logical spans TableScan, one LiveScribeExec, at most one DataSourceExec and UnionExec. Published and live inputs form one table source. Task reports successful execution and a failing restoration mutation. | PASS |
| UIPERF-006-1; r1 row 1: one dispatch and distributed representative semantics | Journey :537-598 asserts one bifrost.oracle.query span for each real SDK search at limits 200 and 5, the top-five prefix, sorted unique Http traces and distributed-trace inclusion. Existing :286-348 retains non-entry Bifrost membership and Gateway exclusion. | PASS |
| UIPERF-006-2; r1 row 2: zero authorization transaction statements for all four handlers | Journey :940-1000 checks status, metrics, search and detail for zero authorization-only set_config/BEGIN/COMMIT statements and a live principal_grants read. Capture helper :85-136 follows handler ancestry, excluding diagnostic backend work. Task reports a restoring-authorize_read mutation failing the pin. | PASS |
| UIPERF-006-2; r1 row 2: live checks, single allow/deny staging and revocation of cached metrics | Existing allowed audit-count proof and new denied audit-count proof each pin one decision. Live grant reads are observed across four routes; withdrawn grants reject the cached metrics answer; tenant token rejection and restored access remain. | PASS |
| UIPERF-006-2; r1 row 2: denied calls start no backend work | Journey :1025-1060 counts Prometheus wiremock requests for denied reads. Denied search :1049-1052 checks PermissionDeniedRbac but does not observe Bifrost dispatches. Source mod.rs:260-265 correctly authorizes before TraceReads::search, but the required search-backend regression pin is missing. FIND-TASK-006-12 remains, narrowly. | FAIL: evidence gap |
| FIND-TASK-006-12; r1 row 3: execution and original evidence updates | Task Review r1 closure records exact journey runner, four passing journeys, 15 unit tests and mutation results. Supplied checks log ends exit 0 with Clippy/UI/codegen. Before/after distinguishes route medians from page latency. The row's complete-closure claim is premature only for the preceding missing assertion. | FAIL only for retained subgap |
| UIPERF-006-3; REQ-020/024: six cold Overview sources in either selection | metrics.rs:1467-1567 asserts six actual backend calls, each family once, projected sums, selected answers and fleet queue. Source sharing is unchanged by r1 remediation. | PASS, carried forward and checked |
| UIPERF-006-4; REQ-020/024: compact snapshots with historical membership | metrics.rs:1574-1620 checks one point per snapshot series, departed replica membership and 37-point chart history. Journey :910-928 retains the last finite roster sample and full chart history. This is the audit's permitted minimum projection fix; backend range transfer remains disclosed. | PASS |
| UIPERF-006-5; REQ-020/024: requested quantiles only | metrics.rs:1627-1669 checks four backend calls, 30 fleet p95 series and selected p50/p95. Canonical wyrd-spec documentation and query-sensitive UI fake/p99 assertion agree. | PASS |
| UI requests, waves and independent refresh; REQ-024 | ui-pages.test.ts:2741-2768 pins status, one metrics batch, at most one search, limit five and peak concurrency two across five sections/both selections; :2848-2867 pins metrics-only timer refresh and one explicit search; :2869-2888 proves metrics can finish while search is held. No loader/page production source changed in remediation. | PASS |
| Tenancy, privacy, audit, durability, bounds and contracts; REQ-023/030 | Existing platform-only session/grants, fixed SYSTEM_OWNER/table, seven-day bounds, admitted read and nonblocking decision staging remain. No wire shape or new public error is added. Changed fallible query/test-support helpers have Errors rustdoc and reuse existing error ownership. No concrete journey or durable collection regression was found. | PASS by affected-path inspection and valid carried-forward proof |
| Proportionality and mandatory measurement table | Existing query, authorization, projection and test capture owners are reused. No new cache, materialized view, store, framework, migration or dependency. Task table :376-390 contains requests, statements, waves and qualified medians consistent with the inspected count assertions. | PASS with measurement limits below |

## SQL, indexes and waits

No new PostgreSQL statement or migration is introduced. Live platform session resolution remains supported by the unique session_hash index in crates/wyrd/wyrd-sql/migrations/20261123000001_platform_console_sessions.sql:30-32. Principal/grant keys remain in migrations/20260601000020_admin_principals.sql:31 and :72. Platform-plane queries are intentionally tenantless; they do not grant tenant-data access. The telemetry grant migration is permission evidence, not an index.

Bifrost reads retain DataTenantId::SYSTEM_OWNER and the sole spans binding through the existing SystemReadAuthority. The query has a bounded time window and output limit; no caller chooses owner/table/SQL. Existing hourly time partitioning and trace-id Bloom support are declared in crates/vala/vala-bifrost-redux/src/tables/traces/spans.rs:161-165 and src/tables/mod.rs:241-276. Subsystem/name/status/duration filters are residual filters over the time-pruned input; this review does not misrepresent them as secondary-index lookups. Detail's trace equality uses existing Bloom support. The new real plan assertion now pins the single source missing in r1.

No PostgreSQL, Scribe, object-storage or Vault wait is added or moved onto customer execution. The cumulative correction removes empty authorization transaction waits. Live authentication and permission reads remain sanctioned permission checks. Existing bounded Oracle diagnostics reads retain their admission/catalog/storage path. Prometheus calls decrease or stay constant under the existing concurrency/deadline bound. Audit continues through the nonblocking process outbox. The r1 query factoring/test hook adds no production IO operation or new runtime framework.

## Verification and measurement limits

The supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-006-r2-checks.log ends with exit 0. It records workspace all-features/all-targets Clippy, server-bin Clippy, UI checks with 168 passing tests and codegen checks. It identifies the implementer worktree and does not print an immutable candidate hash; these are supplied results, not fresh runs on this detached checkout. Focused nextest and browser executions are recorded in the task, not in that log. The task reports four telemetry journeys and 15 units passing, plus the two relevant failing restoration mutations. No independent rerun is claimed.

The reviewer attempted mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=components::platform::telemetry::traces::tests::a_search_reads_the_span_window_once)'. It exited 1 before execution because mise could not create its trusted-config symlink under read-only /home/thorrester/.local/state/mise/trusted-configs. Source inspection and supplied evidence are used under the explicit sandbox allowance. This setup limit does not cause the verdict: an available but missing mandatory assertion is an evidence gap.

The before/after table's HTTP counts include the inherited hook. PostgreSQL arithmetic (12 to 6, 17 to 8, 7 to 4) matches removal of three authorization statements per telemetry request. Overview backend calls 8/10 to 6 agree with tests; selected-replica waves reduce from three to two. Medians are explicitly Rust route timings, five samples with the same seed/cold-window method and controlled 25 ms backend delay. The scratch probe/raw samples were not retained and were not reproduced. Related sections reuse the measured route path; they are not independent page-load measurements. No finding is disputed using a latency-worsening claim. The previously reported single browser alert-count failure remains an honestly disclosed execution limitation, with subsequent passes and no established new regression.

mise tasks ls --hidden and cumulative git diff --check succeeded. HEAD remained at the immutable candidate. Only the requested review records were written; no source/test edits, commit, push or Git configuration change occurred.

## Closure and convergence

UIPERF-006-1, -3, -4 and -5 close. UIPERF-006-2 has the conventional production fix and four-handler transaction pins, but remains open only for the denied-search Bifrost-dispatch assertion under existing FIND-TASK-006-12. Independent focused validation confirmed that narrow remaining requirement. No production defect or new product requirement is claimed.

This second unsuccessful performance remediation review shows substantial convergence: scan/dispatch, representative semantics and authorization-transaction evidence gaps are corrected. The remaining issue is incomplete proof of an original r1 closure target, not a fix-induced regression, missed production defect or expanding expectation. The next bounded scope is one existing denied-search assertion and its execution/evidence update.

Validated finding: FIND-TASK-006-12 in findings-validation.md.

Remediation: changes/active/wyrd-ui-refresh/review/uiperf-006-r2/TASK-006-R2-denied-search-proof.md.
