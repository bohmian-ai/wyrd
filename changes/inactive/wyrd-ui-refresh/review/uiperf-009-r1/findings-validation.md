# TASK-009 focused remediation validation

Verdict recommendation: FIX_REQUIRED. The conventional implementation fixes are present; three required proof targets remain incomplete. No new production defect is retained.

Subject: base `ea8f60ea19f586a800f8f8a9b4e098ac030947d3`, candidate `8dcddef24edceffcd3caffe0650d626573310dae`; direct two-commit remediation diff. Candidate identity remained unchanged. This review covers UIPERF-009-1 through UIPERF-009-3, their affected callers and invariants. It does not reopen unrelated Forge work or the complete original task.

Authority: current maintainer instructions; revised `wyrd-task-review/SKILL.md` in the `wyrd-ui-refresh` worktree; root `AGENTS.md`; `changes/spec-driven-development.md`; approved SPEC-wyrd-ui-refresh revision 4, REQ-031; `implementation-plan.md` hard rule 2; `review/ui-performance-audit/TASK-009.md`; `architecture/bifrost-design.md` generic partition expiration; `architecture/wyrd-security-posture.md` tenant SQL and audit principles; applicable agent documentation and `TESTING.md`. The original task's revision-3 metadata is stale, but revision 4 preserves its assigned REQ-031 behavior. No conflicting nested AGENTS instructions were found in changed directories.

One fresh remediation reviewer traced the changes independently. A separate fresh focused validator checked the three proposed remaining gaps against source and authority before retention. Existing human-scoped UIPERF identifiers are preserved; these are narrowed closure findings, not newly invented requirements. The single reconciled acceptance matrix is in `verdict.md`.

## UIPERF-009-1 — REVISED, EVIDENCE_GAP

Requirement: the prior finding's regression proof at `review/ui-performance-audit/TASK-009.md:47` explicitly requires query-plan inspection for cursor seek and active-row pruning, under hard rule 2 and the current maintainer's bounded, index-backed SQL requirement.

Starting condition and trigger: an administrator requests one bounded expiration page from a tenant registry containing active eligible registrations, retained registrations, inactive registrations and other-tenant registrations, including a continuation page.

Implemented closure: `crates/vala/vala-sql/src/queries/table_expiration.rs:36` uses one joined SELECT, explicit tenant and active predicates, eligibility before LIMIT and a strict FQN cursor. The handler caps pages at 200, defaults to 100 and fetches at most limit plus one; it truncates that lookahead and emits a continuation. SQL tests at `crates/vala/vala-sql/tests/integration/pg_table_expiration.rs:202` assert one statement, bounded returned rows and exact eligible traversal across multiple pages. HTTP paging at `crates/wyrd/wyrd-testing/tests/bifrost/server/expiration.rs:403`, CLI cursor coverage and browser cursor forwarding corroborate the consumer path. There is no page-draining loop, count query or per-row request.

Missing proof: the implementation evidence at `tasks/TASK-009-expiration.md:634` substitutes returned-row and statement-count assertions for plan evidence. The partial index exists, but no inspected plan establishes the requested cursor seek and pruning for the actual query. LIMIT bounds returned rows, not the amount of work performed before that limit. Neither the tiny-table planner explanation nor the five-run latency table supplies that inspection.

Index evidence: `crates/vala/vala-sql/migrations/20261126009000_bifrost_tables_active_fqn.sql:7` adds `(data_tenant_id, fqn) WHERE status = 'active'`; `20260619000001_olap_minimal.sql` supplies the registration tenant/FQN uniqueness and forced RLS; `20261125009000_table_expiration_policies.sql` supplies the policy tenant/FQN primary key, registration FK and forced RLS. These are appropriate available access paths. The query's `starts_with(t.fqn, $3) OR t.fqn = ANY(...)` eligibility needs plan inspection; no claim that it is inherently nonindexable, or that a production unbounded scan has been demonstrated, is retained.

Consequence: the required performance property remains unproven despite correct output bounds and improved reported latency.

Smallest correction: record a representative EXPLAIN inspection of the production query with actual bindings, first and continuation pages, and the relevant eligibility/active/tenant populations. Establish cursor seeking and active pruning against the migrations. A permanent assertion on an exact optimizer tree is unnecessary. Change production predicates using conventional indexed ranges only if inspection identifies ineffective access. Preserve the bounded single joined SELECT and existing declaration owner.

Independent focused validation: CONFIRMED as this narrowed evidence gap; an assertion of an established nonindexable production predicate is rejected.

## UIPERF-009-2 — CONFIRMED, EVIDENCE_GAP

Requirement: the prior audit's target at `review/ui-performance-audit/TASK-009.md:59` requires locally invalid enhanced forms to make zero backend calls; its regression proof at line 61 retains a separate non-JavaScript fallback. REQ-031 requires the working tenant-admin panel and current instructions require credible user-journey proof without regressions.

Starting condition and trigger: an administrator with an existing visible table submits an empty or below-minimum horizon in the browser, or successfully sets and clears a horizon through ordinary HTML form submission without enhancement.

Implemented closure: actions return the authoritative TableExpirationView. `expiration/+page.svelte:25` replaces only the returned row and applies the action without invalidating layouts. Its forms retain native POST actions and browser `required`/`min` constraints. Browser assertions in `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.integration.test.ts:6504` and line 6562 pin exactly one mutation and no listing/layout reload for enhanced success; the enhanced server-refusal case preserves visible state and makes only its PUT. Existing native failure POSTs at line 6530 exercise stable refusals.

Missing proof: the test never clicks Set with a browser-invalid input while asserting zero backend calls and unchanged state. Its successful set and clear both run with enhancement enabled. Native POST coverage exercises refusals, not successful set/clear and their rendered results. The implementation notes at `tasks/TASK-009-expiration.md:579` claim browser validation and native success, but those required targets are not asserted. Native failure coverage is acknowledged rather than described as absent.

Consequence: the zero-call local-validation target and the preserved successful fallback journey can regress while current request-count tests remain green. Source plausibility does not replace the specifically requested executable proof.

Smallest correction: extend the existing focused browser journey to click an invalid Set and assert zero recorded backend calls, unchanged row/policy and retained page data. Add a successful non-enhanced/native set-and-clear scenario that checks the rendered authoritative result and durable readback; its fallback reload must remain bounded. Reuse the existing BFF, recording hop and server fixtures. No production change is required by this finding.

Independent focused validation: CONFIRMED with the same narrow scope; no code defect is asserted.

## UIPERF-009-3 — CONFIRMED, EVIDENCE_GAP

Requirement: `review/ui-performance-audit/TASK-009.md:75` explicitly requires domain-statement counts at the real HTTP-to-SQL seam for set, overwrite, clear and repeated clear. The current request demands pinning tests that actually assert that target.

Starting condition and trigger: an authenticated tenant administrator sets a horizon, overwrites it, clears it and clears the registered table again through the real HTTP handlers.

Implemented closure: server PUT and DELETE no longer pre-read on successful writes. `table_expiration.rs:110` and line 159 combine the active-registration lookup and lock with mutation in one statement. Clear returns registration existence separately from whether any policy existed, preserving repeated-clear success. The handler's refusal-only lookup preserves missing-table precedence. Registration locks remain held through commit. Existing mutation, refusal, persistence and deactivation-race coverage supports correctness.

Missing proof: `crates/vala/vala-sql/tests/integration/pg_table_expiration.rs:272` captures only the SQL helper invocation, and line 290 does the same for clear, after connection acquisition. The HTTP journeys do not capture domain statements. Reintroducing the original preliminary `get_registered` in either handler would leave all these new one-statement pins green. Thus the tests prove the leaf query budget but do not protect the route budget that the finding targeted. This is not an assertion that the current handler performs an extra read.

Consequence: the original avoidable sequential database read can return without failing the advertised request-to-SQL regression protection.

Smallest correction: count expiration-domain statements around actual authenticated HTTP handler requests against repository Postgres for set, overwrite, clear and repeated clear; assert exactly one per operation. Distinguish unchanged authentication, transaction binding/control and asynchronous audit work from domain statements. Keep the current leaf tests and existing failure/persistence checks. Reuse test-tier capture facilities; no cache, framework, new production instrumentation or production churn is required.

Independent focused validation: CONFIRMED by tracing capture scope, HTTP callers and the original regression target separately.

## Affected invariants and measurements

The changes use conventional keyset pagination, enhanced forms and locked DML CTEs. No cache, materialized view, framework or new dependency was added. Pagination contracts and constants belong to wyrd-spec; CLI and UI consume one page. REQ-031 explicitly excludes MCP and SDK projections, so no new SDK projection is demanded. Changed fallible Rust public items retain rustdoc with Errors sections and public errors use existing WyrdError conversions. Codegen evidence is green; OpenAPI is derived at runtime rather than hand-edited.

The application path remains tenant-bound through TenantConn, explicit tenant predicates and forced RLS. Point mutations use registration tenant/FQN uniqueness and policy tenant/FQN keys. Authorization is still performed before operations and stages allowed/denied decisions on the existing nonblocking Scribe outbox. Policy timestamps remain PostgreSQL statement timestamps; successful mutations commit before the authoritative response. No synchronous deletion, Forge policy behavior, ingest/query path, custody rule or durable recovery protocol changes in this diff. Existing real-server tests cover retained/deployment-owned refusals, permission denial, other-tenant access, not-found behavior, unchanged data and restart persistence; the deactivation race preserves the active-registration guard.

Wait audit: the success path removes the preliminary PostgreSQL registration/policy read. Its registration-lock wait moves inside the single mutation statement; the tenant binding/BEGIN and durable COMMIT remain at their existing sanctioned SQL boundaries. Refused declaration paths retain one registration read to preserve not-found precedence. Listing retains one PostgreSQL statement and its read transaction lifecycle. Enhanced success removes the following list and layout HTTP waits. No Scribe persistence, object-store, Oracle, Vault or other data-plane wait is added or moved.

The required before/after table is present at `tasks/TASK-009-expiration.md:612` and explicitly distinguishes domain statements, transaction overhead, HTTP calls and sequential waves. The reported five-run medians are plausible and consistent with the current request topology: listing 6.78 to 4.33 ms, set-plus-list to set 10.60 to 3.79 ms, clear-plus-list to clear 9.22 to 3.12 ms. They measure an in-process real-server route workload with repository Postgres and a stated common 153-row seed, not complete browser document latency. Separate route-only PUT/DELETE medians are identified. The temporary measurement test and raw samples were not retained; that limits independent reproduction but is not itself a retained finding. No measured dispute of an audit target is claimed. The remaining closure claims must be narrowed until the above proof is supplied.

## Verification limits

The supplied `/home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-009-r1-checks.log` ends in `exit 0`. It contains workspace and server Clippy, UI checks with 168 passing tests, codegen and related checks. It does not contain raw execution output for the focused Postgres/HTTP/CLI/browser journeys; those successful executions are reported in the task's command evidence and were checked against their actual source assertions. Do not confuse the 168 default UI tests with the separately gated integration journey.

A local Docker probe through mise is blocked before Docker execution by an attempted trusted-config symlink under the read-only mise state directory. This review therefore relies on supplied check evidence, recorded functional execution evidence and source inspection, as authorized. It does not invent a fresh runtime result or require a sandbox workaround. The missing assertions and requested plan inspection remain evidence gaps rather than external-access BLOCKED findings. No benchmark was requested or required for this focused review.

Only review records were written; source and tests stayed immutable. This is the first focused remediation review round, so no two-round convergence escalation applies. The next bounded scope is completion of these proof targets using existing owners and fixtures.
