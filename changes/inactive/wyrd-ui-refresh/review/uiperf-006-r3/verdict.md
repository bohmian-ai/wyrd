# TASK-006 focused UI performance remediation review r3

PASS

## Immutable subject and authority

- Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-006-r3.
- Base: ea8f60ea19f586a800f8f8a9b4e098ac030947d3.
- Prior candidate: 05c233caa3bb6beb0656ad4855832f68efae2ce2.
- Candidate: ddecd07d67ea6c619cf9f7ba0a33966607294323, detached HEAD.
- Cumulative range: git diff ea8f60ea1 ddecd07d6. Focused remediation: git diff 05c233caa ddecd07d6. The prior candidate is an ancestor; no patch-correspondence adjustment is needed.
- Contract: changes/active/wyrd-ui-refresh/spec.md, SPEC-wyrd-ui-refresh revision 4, approved; REQ-020/023/024/030. Older task/plan revision labels do not replace the approved revision.
- Original task: changes/active/wyrd-ui-refresh/tasks/TASK-006-platform-performance.md, including UI performance remediation, Before/after, Review r1 closure and Review r2 evidence.
- Audit: changes/active/wyrd-ui-refresh/review/ui-performance-audit/TASK-006.md, UIPERF-006-1 through UIPERF-006-5. This is the existing audit file; the duplicated request path is absent.
- Governing skill: /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md, read directly as instructed.

Authority includes root AGENTS.md, changes/spec-driven-development.md, agent_docs/index.md, rust.md and maintainer-style.md, TESTING.md, implementation-plan.md hard rule 2, architecture/wyrd-security-posture.md Platform telemetry, architecture/wyrd-design.md server diagnostics, and architecture/bifrost-design.md system-owner diagnostics. The maintainer's throughput ruling remains mandatory. No audit target is disputed. Other authorize_read consumers remain excluded. No benchmark gate is added.

Prior r1 reports and remediation are available in this candidate under review/uiperf-006-r1. The r2 records are absent from this candidate and were read directly from /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/changes/active/wyrd-ui-refresh/review/uiperf-006-r2/: verdict.md, findings-validation.md and TASK-006-R2-denied-search-proof.md. The review uses that packet's two Observable closure rows without expanding their scope.

## Independent coverage and navigation

One fresh remediation validator independently checked prior finding closure, both r2 packet rows, the latest diff, affected consumers, assertion strength and the continued validity of earlier evidence. Its findings-validation.md is complete. The calling role established the subject and authority, obtained independent evidence and reconciled this verdict; it did not validate its own findings.

Additional discovery, domain, invariant, system, repository and maintainer specialists were omitted because the latest change adds eleven lines to the existing journey and updates its task evidence only. It changes no production security, persistence, recovery, contract or abstraction boundary. The remediation validator covered affected authorization/capture seams and unchanged dependencies directly. No new blocker required separate focused validation, and no selected report is missing.

Navigation: Performance loaders call status, one metrics batch and optionally one search; detail uses the fourth telemetry handler. Platform::search_traces sends the SDK request through PlatformCaller live session/grant resolution, telemetry::search_traces, authorized, TraceReads::search and the existing system-owner Oracle path. The journey's checkpoint and finished_request capture the completed request's trace. MetricsSource/Projection and the UI loader tests supply carried-forward metrics/request evidence. CodeGraph was consulted before source tracing. No nested AGENTS.md applies to the changed source/test paths.

## Reconciled coverage matrix

Journey references below mean crates/wyrd/wyrd-testing/tests/bifrost/server/platform_telemetry.rs. Telemetry source references mean crates/wyrd/wyrd-server/src/components/platform/telemetry/. Unchanged acceptance rows retain the source-backed r2 evidence; the latest diff has no production changes that invalidate it.

| Existing requirement / target | Implementation, assertions and execution evidence | Result |
| --- | --- | --- |
| r2 Observable row 1; FIND-TASK-006-12; REQ-023: denied search dispatches no Bifrost work | Journey :1049 checkpoints before the real SDK search. :1051-1054 retains PermissionDeniedRbac; :1055-1065 obtains the finished search request and asserts exactly zero bifrost.oracle.query spans. finished_request :88-105 requires a post-checkpoint handler span and filters by its trace ID; an empty capture cannot silently pass. Successful searches :537-553 supply a positive control using the same capture seam. Existing metrics denial, live-grant, audit and cached-read revocation assertions remain. | PASS |
| r2 Observable row 2: exact execution and task evidence | Task :409 records the assertion location, observed backend distinction and one selected/one passed focused journey. :412 records the exact repository-Postgres runner, formatting/lint results and qualified route medians. The reported mutation moves authorization after the search and fails the new zero-dispatch assertion; production is restored. This is supplied task execution evidence, not a local rerun. | PASS |
| UIPERF-006-1; r1 scan/dispatch and representative target | SearchQuery::of serves both the real search and test-support EXPLAIN through the same Oracle path. Journey :602-646 pins one logical spans TableScan, one LiveScribeExec and at most one DataSourceExec/UnionExec. :537-598 pins one Oracle statement at limits 200 and 5, top-five prefix, descending duration, unique traces and distributed entry behavior. Existing non-entry subsystem membership/exclusion assertions remain. Task records successful journeys and a failing second-scan restoration mutation. | PASS, carried forward |
| UIPERF-006-2; r1 authorization statements and safety | Synchronous authorized reuses identity::decide, preserving staged audit and live PlatformCaller checks. Journey :940-1000 pins no authorization-only set_config/BEGIN/COMMIT under each of status, metrics, search and detail, excluding diagnostic backend work, and requires a live principal_grants read. Allow/deny staging and revoked cached metrics remain pinned. The previously missing search-backend pin closes above. | PASS |
| UIPERF-006-3; REQ-020/024: shared Overview sources | metrics.rs Projection::plan shares existing source families. :1467-1567 asserts exactly six cold backend calls for both replica selections, each family once, projected sums, selected values and fleet queue. No loader request is added. | PASS, carried forward |
| UIPERF-006-4; compact snapshots and retained history | metrics.rs :700-707 and :811-815 project snapshot panels to the latest served point before serialization. :1574-1620 checks one point, departed-replica membership/freshness and 37-point chart histories; journey :910-928 keeps the last finite roster sample and chart history. The unchanged BFF forwards the compact answer. Backend range transfer remains disclosed; this is the audit's explicitly permitted minimum fix. | PASS, carried forward |
| UIPERF-006-5; requested quantiles only | metrics.rs :62-89 selects fleet p95 or selected p50/p95. :1627-1669 checks exact labels/query branches, one call per duration panel and 30 untruncated fleet replicas. Canonical MetricPanel documentation remains in wyrd-spec; the query-sensitive UI fake and assertion exclude p99. | PASS, carried forward |
| UI requests, waves and independent refresh; REQ-024 | Existing ui-pages.test.ts :2741-2768 pins section request counts, batch identities, limit five and concurrency; :2848-2888 pins metrics-only refresh and completion while search is pending. Neither loaders nor their production dependencies changed in r3. | PASS, carried forward |
| Mandatory before/after table and proportionality | Task :376-390 retains HTTP, PostgreSQL/Bifrost statements, sequential waves and measured route medians with method/seed. Counts agree with the pins and removed authorization statements. Existing owners implement conventional scan/source sharing and response projection fixes. No new cache, materialized view, framework, dependency or migration appears. | PASS with measurement limits below |
| Tenancy, privacy, audit, durability, contracts and journeys; REQ-023/030 | Latest diff only strengthens existing proof. Fixed system-owner reads, live permission checks, bounded safe projection and nonblocking audit remain unchanged. Cumulative source-backed acceptance retains canonical wyrd-spec ownership, documented fallible helpers and existing WyrdError paths, with no new public wire field/error/generated projection. No concrete supported-use regression was identified. | PASS |

FIND-TASK-006-12 is closed in findings-validation.md. No blocking finding remains and no remediation file is required.

## SQL, physical support and waits

There is no new PostgreSQL statement or migration. Existing live session lookup uses the unique session_hash index in crates/wyrd/wyrd-sql/migrations/20261123000001_platform_console_sessions.sql:30-32. Principal/grant lookups use primary keys in migrations/20260601000020_admin_principals.sql:31 and :72. These are platform-plane reads, intentionally without tenant predicates; they confer no tenant-data access.

Bifrost search/detail retain the fixed DataTenantId::SYSTEM_OWNER and sole traces.spans authority, bounded seven-day visibility/window, admitted/deadlined query and bounded output. Search allows at most 200 summaries; detail pages allow 2,000 spans plus lookahead. Hour partition pruning and trace-id Bloom support are declared in crates/vala/vala-bifrost-redux/src/tables/traces/spans.rs:161-165 and src/tables/mod.rs:249-276. These are Iceberg declarations, not PostgreSQL migrations. Subsystem/operation/replica/status/duration predicates remain residual filters over the time-pruned source; no nonexistent secondary index is claimed. The physical-plan pin protects one published-plus-live table source. Detail retains trace equality and Bloom support.

No wait on PostgreSQL, Scribe, object storage or Vault is added or moved by r3. The cumulative production correction removes authorization-only pool/transaction waits. Live authentication/grant reads remain sanctioned permission checks; the admitted Oracle diagnostic path retains its existing catalog/storage dependencies. Audit staging remains nonblocking through the process outbox. Prometheus work decreases or stays constant within the existing bound and deadline. No cache or deferred permission check replaces live revocation.

## Verification and measurement limits

The supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-006-r3-checks.log ends with exit 0. It records workspace all-features/all-targets Clippy, server-bin Clippy, UI checks with 168 passing tests and codegen synchronization. It identifies the implementer worktree and does not print an immutable candidate hash. These are supplied results, not fresh execution on this detached checkout. The task separately records the exact affected journey, one selected/one passed, and the authorization-order mutation failure. Earlier task records retain four telemetry journeys and fifteen units. No local runtime pass is claimed.

mise tasks ls --hidden succeeded. The exact r2 packet journey command was attempted:

    mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all -E "test(=platform_telemetry::fleet_metrics_are_safe_and_reauthorized_on_every_read)"'

It exited 1 before launching the runner because mise could not create its trusted-config symlink under read-only /home/thorrester/.local/state/mise/trusted-configs while parsing mise.local.toml (os error 30). The same issue blocked the shell CodeGraph attempt; the MCP exploration succeeded. Source inspection and supplied evidence are used under the maintainer's explicit allowance.

The before/after table retains the inherited session hook. PostgreSQL counts 12 to 6, 17 to 8 and 7 to 4 agree with removing three authorization statements per telemetry request. Overview Prometheus calls 8/10 to 6 and selected waves three to two agree with source-family pins. Bifrost remains one dispatch with one table source. HTTP orchestration remains unchanged.

Latency evidence is explicitly Rust HTTP route medians of five samples against WyrdTestServer and repository Postgres, with the same seed, distinct cold windows and a controlled 25 ms fake backend. These are credible supplied route measurements consistent with the count reductions, not browser page-load measurements. Raw samples/scratch probe were not retained or reproduced; reused section timings are not separate page measurements. R3 changes no production behavior and the packet explicitly requires no remeasurement. The earlier reported browser alert-count failure followed by five passes remains disclosed; no new reproducible regression was established.

## Convergence and preservation

The earlier broad proof gaps converged on one incomplete negative-flow assertion. R3 supplies that assertion at the existing owner and records its focused execution without production churn or expanding expectations. UIPERF-006-1 through UIPERF-006-5 now close; none is disputed on latency grounds. This is focused TASK-006 remediation acceptance, not whole-change closeout.

The candidate remains immutable. Only records under changes/active/wyrd-ui-refresh/review/uiperf-006-r3/ were written. Cumulative git diff --check is clean. No source/test edits, commit, push or Git configuration change occurred.
