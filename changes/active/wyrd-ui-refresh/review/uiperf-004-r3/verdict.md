# TASK-004 Usage performance remediation r3 verdict

PASS

UIPERF-004-1 through UIPERF-004-5 are closed. Both observable-closure rows in TASK-004-R2-old-object-proof.md are satisfied. No blocking finding remains and no remediation file is required.

## Immutable subject and authority

Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-004-r3.
Base: ea8f60ea19f586a800f8f8a9b4e098ac030947d3.
Prior candidate: 6523e75d9c810b5d5ea0930c1156704728a4472a.
Candidate: 041f7e6063f460fcf408af8d09f54c6f50d6ec7f, detached and unchanged.
Cumulative remediation: git diff ea8f60ea1 041f7e606.
Latest remediation: git diff 6523e75d9 041f7e606.
Both base and prior candidate are ancestors and the corresponding merge bases; no rebased-patch correspondence is needed. The latest range also merges change-branch review and plan records; its sole source change is the existing inventory/Usage integration test.

Authority: current maintainer instructions; revised task-review skill at /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md; approved SPEC-wyrd-ui-refresh revision 4, REQ-016 and applicable REQ-030; tasks/TASK-004-usage.md; implementation-plan.md hard rule 2 and Usage rulings; review/ui-performance-audit/TASK-004.md; prior uiperf-004-r1/r2 verdicts, validation and remediation packets. The request's duplicated audit path resolves to that existing audit. Applicable references include AGENTS.md, changes/spec-driven-development.md, TESTING.md, agent_docs/index.md and Rust/error/maintainer guidance, architecture/wyrd-design.md:405-412, architecture/bifrost-design.md Ingress accounting, and architecture/wyrd-security-posture.md:1306-1344.

This is a focused remediation review, not a new full-task review. Unchanged acceptance from TASK-004-r3 and uiperf-004-r1/r2 is carried forward where dependencies, authority and proof remain valid. Unrelated merged review records do not extend this verdict to other tasks.

## Independent coverage and navigation

The coordinator established identities, authority, navigation and evidence availability, then reconciled the independent report. One fresh remediation validator covered all prior finding closure, both R2 scenarios, latest changed code and affected consumers, performance assertions, tenant/index boundaries and repository invariants. Its independent record is findings-validation.md. No new finding required a separate source validator.

No additional discovery or specialist was selected: the latest source change supplies the missing historical fixture and report assertions within an existing real-server test. It changes no production SQL, security model, durable lifecycle, public contract or orchestration owner. The validator directly checked the affected storage/report seam and carried-forward SQL/tenancy evidence; no material boundary remains unassigned.

Navigation: Usage loader → GET /v1/usage → UsageReports::read → concurrent tenant-state/SYSTEM lookup → ingress aggregate and current storage. Current storage combines BifrostCatalog::stored_bytes through the joined tenant pointer listing with ObjectInventory::stored_bytes through SYSTEM-authorized Oracle. Relevant consumers/proof are pg_card_declaration_route, pg_oracle_membership, pg_usage_custody and real-server scribe Usage tests. Source navigation used CodeGraph before direct reads of missing ranges.

## Reconciled coverage matrix

| Existing obligation | Independently checked implementation and proof | Result |
| --- | --- | --- |
| UIPERF-004-1: one joined pointer statement; remove storage cut and nested pointer queries | BifrostCatalog::stored_bytes, bifrost_catalog.rs:1894-1925, and olap_catalog::list_table_metadata_locations. pg_oracle_membership.rs:833-924 pins one actual statement for 2/14 tables, exact tenant pointers, missing pointer and installed definer shape. | PASS |
| UIPERF-004-2; R2 observable row 1: old live object contributes exact current bytes independently of ingress period | pg_card_declaration_route.rs:6493-6597 sets production intake accepted_at 120 days ago, publishes exactly one row in that day's partition, asserts inventory 11 + 29 = 40, checks authenticated actual Usage responses across disjoint historical/current periods, and asserts 29 after sibling deletion. ObjectFact::row stamps accepted_at as recorded_at. Removing the old object fails the exact inventory assertion. | PASS |
| UIPERF-004-2; R2 observable row 2: physical scan, one object statement and replay/deletion pins preserved | Same test:6451-6492 retains one logical inventory scan and physical UnionExec/DataSourceExec/LiveScribeExec counts (1,1,1), matching the production published-plus-live provider. scribe/usage.rs:687-751 requires two actual analytical queries per report. Exact replay/Card-deletion/late-completion/path-deletion assertions remain. | PASS |
| UIPERF-004-3: one SYSTEM lookup per report | service.rs:108-123 shares identity without sharing query authority; scribe/usage.rs:276-334 counts one actual SYSTEM SELECT per hourly/daily read. | PASS |
| UIPERF-004-4: one tenant-state statement | UsageCustody::tenant_state, vala-sql usage.rs:424-495. Real pg_usage_custody assertions pin one statement and exact default/custom/minimum/deployment/retained cutoffs and backlog. | PASS |
| UIPERF-004-5: linear binding/pointer matching | Joined rows carry their own pointers; no per-row collection search. Fourteen-table listing assertions remain unchanged. | PASS |
| Hard rule 2: HTTP/statements/waves/median table | Task:520 onward records HTTP 1→1, direct PG reads 7→4, corresponding wire trips about 15→10, Bifrost statements 2→2 and object source scans 3→1. State and principal reads proceed concurrently. Supplied samples correctly yield medians 63.40→55.58 ms. Count assertions match the claimed scope. | PASS |
| Tenant-scoped, bounded, index-backed SQL | Listing migration 20261126004000:13-44 derives current tenant, pins empty search_path and qualified relations. Authority PK: 20260910000025:20-29; contribution/projection keys: 20261125004000:53,66; policy PK/RLS: 20261125009000:15; SYSTEM index: wyrd-sql 20260601000028:40-42. Runtime Iceberg PK is carried from inspected locked iceberg-rust e849bc4, catalog.rs:377-384; 20260619000000 creates only its schema. | PASS |
| REQ-016/030 and applicable correctness, tenancy, audit, durability, journey and contract rules | Existing owners, parameter-bound ingress and tenant physical bindings remain. Query-specific authority/audit is preserved. Fallible helper rustdoc/# Errors and WyrdError remain; no wire/generated contract change. No cache, materialized view, framework, duplicate owner or production wait was added by the latest remediation. No affected regression found. | PASS |

The report fixture includes real table storage, so HTTP checks require equal totals and at least 40 object bytes; exact object contribution is pinned separately on the same inventory summand used by UsageReports::read. This is the combined existing-owner proof permitted by R2, not an assertion that incidental table bytes establish object correctness. The current report period is approximately 15 days plus one hour, rather than the task narrative's literal 30 days; it excludes the 120-day-old completion and satisfies the required cross-period scenario. This wording difference does not weaken closure.

Exact current-object totals and all registered-table storage require the tenant's complete relevant history/table set. A truncating LIMIT or selected-month inventory predicate would be incorrect. Ingress remains range-bounded. The pending-only backlog index is not claimed to cover assigned unresolved rows. The cumulative fixes remove duplicate identity/state/cut work and retain existing authorized snapshot/manifest reads; the latest change adds no production wait.

## Verification and limits

The supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-004-r3-checks.log ends exit 0: workspace all-feature/all-target Clippy, server binary Clippy, UI checks with 168 passing tests and codegen consistency. It names the implementation worktree without embedding a candidate hash; this is supplied candidate-associated evidence, not independently proven execution provenance. Task evidence records the exact historical-object/deletion selector PASS, seven passing scribe Usage tests, test Clippy and format, with prior listing/custody/rewrite/journey results carried forward.

Local exact attempt: mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E 'test(=pg_card_declaration_route::deleted_objects_survive_completion_replay)'. It exited 1 before execution because mise could not create its trusted-config symlink under read-only /home/thorrester/.local/state/mise/trusted-configs. No successful fresh runtime test is claimed. Supplied evidence plus source inspection is used under the maintainer's explicit sandbox allowance.

Latency evidence is five warmed HTTP-route samples on the same machine/Postgres with ten small custom tables, two warmups and no objects. It supports the narrow before/after comparison, not browser render or large historical-object performance, and disputes no audit target. The R2 evidence-only change requires no new latency experiment. Both cumulative and latest git diff --check passed.

## Closure and convergence

R1 lacked physical-plan proof; r2 supplied that proof while the old-partition fixture remained incomplete. This candidate completes the remaining original evidence obligation through existing owners. No fix-induced regression or expanding expectation was identified. All five findings are closed, no retained blocker remains, and no further remediation is prescribed.

Only verdict.md and findings-validation.md were written under this review directory. Candidate HEAD and tracked source/tests remain unchanged. No commit, push or Git configuration change was performed.
