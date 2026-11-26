# TASK-004 Usage UI performance remediation verdict

FIX_REQUIRED

Four audit findings are closed. UIPERF-004-2 has the conventional SQL correction, but lacks the explicitly required physical-plan scan-count assertion. This is an evidence gap, not a demonstrated duplicate scan or incorrect storage total. The retained finding is recorded once in findings-validation.md.

## Immutable subject and scope

Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-004-r1.
Base: ea8f60ea19f586a800f8f8a9b4e098ac030947d3.
Candidate: e0d665e94dd3b06af5a9942718f33eb7fa21eabb, detached and unchanged throughout review.
Direct remediation comparison: git diff ea8f60ea1 e0d665e94.
The base is the merge base; the range contains source fix 9cf05947b and evidence commit e0d665e94. No rebase correspondence is needed.

Authority: approved SPEC-wyrd-ui-refresh revision 4; original tasks/TASK-004-usage.md (original execution revision 2); implementation-plan.md hard rule 2 and Usage rulings; current maintainer instructions; review/ui-performance-audit/TASK-004.md; applicable AGENTS.md; changes/spec-driven-development.md; TESTING.md; agent_docs/index.md, maintainer-style.md and Rust/error conventions; architecture/bifrost-design.md Ingress accounting; architecture/wyrd-design.md Usage ownership; architecture/wyrd-security-posture.md tenant and audit boundaries. The revised task-review skill in the maintainer's wyrd-ui-refresh worktree superseded this checkout's copy.

This review covers UIPERF-004-1 through UIPERF-004-5, the remediation diff and affected callers, consumers, SQL, contracts and assertions. Unchanged original behavioral acceptance is carried forward narrowly from review/TASK-004-r3 (candidate 7a936a5abbb2e9c3114bc0e2d145c62c42e26172). It does not repeat the whole task review or introduce stronger replay, billing or lifecycle promises.

## Independent coverage and navigation

The coordinator established identities, scope and verification limits and reconciled this verdict. One fresh ponytail-rev independently checked prior closure, affected behavior, assertions, SQL security/indexes, performance evidence and applicable repository rules. Its report is findings-validation.md. No new finding was proposed; UIPERF-004-2 remains the same explicit audit obligation and therefore needs no second new-finding validation.

No additional discovery or specialist was selected. The default remediation reviewer covered the bounded set-join catalog bridge, existing tenant/security mechanisms, retention calculation and shared object-inventory query directly. The migration changes no authorization model or durable write lifecycle. Tenant isolation, definer authority/search_path, actual runtime catalog PK and existing query-specific audit boundaries were inspected. There is no unresolved expertise gap requiring another reviewer.

Navigation: Usage page loader → GET /v1/usage → UsageReports::read → concurrent tenant state/SYSTEM identity → ingress query and storage measurement. Storage uses BifrostCatalog::stored_bytes → olap_catalog::list_table_metadata_locations → tenant-derived joined pointer definer → existing live snapshot manifests, plus ObjectInventory::stored_bytes → Oracle. Consumers and proof include the real-server scribe Usage reads, SQL custody/listing integration tests, shared inventory deletion/replay journey and existing UI journey.

## Reconciled review matrix

| Existing requirement or audit target | Implementation and inspected proof | Result |
| --- | --- | --- |
| UIPERF-004-1; one joined pointer listing, no storage cut or nested pointer SELECTs | bifrost_catalog.rs:1894-1921; olap_catalog listing; migration 20261126004000. Real listing test at pg_oracle_membership.rs:832 onward pins one statement for 2/14 tables, exact tenant pointers, missing pointer and installed definer shape. Report test pins one listing and at most two analytical cuts. Existing live snapshot/rewrite semantics preserved. | PASS |
| UIPERF-004-2; one object statement and one physical source scan, exact current storage | inventory.rs:441-458 uses the conventional single-reference window/group SQL. Real deletion/replay/null-Card tests preserve exact totals; existing report test pins two analytical queries. inventory.rs:669-676 only counts SQL text references and never asserts the physical plan. See retained UIPERF-004-2. | FAIL |
| UIPERF-004-3; one SYSTEM lookup per report | service.rs:108-123 resolves once and passes identity through existing executed_by owner. scribe/usage.rs:272-329 asserts exactly one actual SYSTEM SELECT for hourly and 366-day daily requests. Query-specific authority/audit remains. | PASS |
| UIPERF-004-4; one combined tenant-state statement | UsageCustody::tenant_state, usage.rs:424-495. pg_usage_custody.rs:369 onward asserts one statement and canonical cutoff/backlog values for no policy/default, retained declaration, longer policy, minimum and deployment override. | PASS |
| UIPERF-004-5; remove quadratic pointer matching | Each listing row constructs its binding/pointer pair directly; no per-row collection search. Authority and runtime catalog PKs ensure one pointer row per table; listing fixture verifies expansion to 14 rows. | PASS |
| REQ-016; tenant scope, bounded/index-backed reads, exact retention/current storage | Explicit tenant predicates and RLS; authority PK in migration 20260910000025:26; backlog/projection PKs in 20261125004000:55,67; policy PK in 20261125009000:15; SYSTEM partial unique index 20260601000028:40. Iceberg schema migration 20260619000000 delegates runtime table DDL; locked iceberg-rust e849bc4 defines catalog/namespace/table PK at crates/catalog/sql/src/catalog.rs:377-384. Exact all-tenant-table/current-object aggregates intentionally have no truncating LIMIT/month filter. Detailed boundary evidence is in validation. | PASS |
| Hard rule 2; before/after counts, waves and measured median | Required table is present. Direct PG reads 7 → 4, corresponding wire trips 15 → 10, Bifrost 2 → 2, unchanged HTTP/local interaction counts. Median HTTP-route samples 63.40 → 55.58 ms are correctly computed. Cold-authority exclusions and empty-object fixture are disclosed. Physical-scan claim remains unpinned under UIPERF-004-2. | FAIL |
| Applicable invariants and contracts; REQ-016/030 and unaffected original scenarios | No new wire contract or generated projection. Existing SqlError/BifrostCatalogError/WyrdError handling and fallible-item rustdoc preserved; no new cache, materialized view, framework, durable write, audit bypass or foreground ingest work. Existing denial/isolation, replay and UI acceptance carries forward where unaffected. No affected correctness, tenancy, audit, durability or journey regression found. | PASS |

## Verification and convergence

Supplied review-uiperf-004-r1-checks.log ends exit 0 and records successful workspace/all-feature/all-target Clippy, server binary Clippy, UI checks (168 tests) and codegen checks. It names the implementation worktree but embeds no candidate hash. Task evidence records the focused real-Postgres listing/custody tests, inventory unit, deletion/replay and browser Usage journeys, scribe Usage/retention and rewrite checks. These are supplied execution records, not reruns here.

Local exact inventory nextest and Docker attempts through mise stopped before execution: mise could not create its trusted-config symlink under read-only /home/thorrester/.local/state/mise/trusted-configs. This is the allowed sandbox limit; no successful local test run is claimed. Source/assertion inspection and supplied evidence were used. The latency probe is a five-sample warmed HTTP-route measurement, not browser render timing or a large object-history measurement; it does not dispute the audit target.

git diff --check ea8f60ea1 e0d665e94 passed. Final HEAD is the same candidate. Only review records were written; source/tests were not edited and no Git mutation was performed.

This is the first focused UI performance remediation review. The remaining gap is incomplete proof for an original audit target, not a fix-induced regression or expanded expectation. The next bounded task is TASK-004-R1-object-scan-proof.md. Production changes are unnecessary unless the physical plan demonstrates a defect.
