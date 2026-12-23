# TASK-004 Usage performance remediation r2 validation

Recommendation: FIX_REQUIRED. The physical-plan assertion now closes the principal r1 proof gap. UIPERF-004-2 remains partially closed solely because the explicitly required old-partition completion scenario has no executable proof. No production defect or new finding is alleged. UIPERF-004-1, UIPERF-004-3, UIPERF-004-4 and UIPERF-004-5 remain closed.

## Subject and authority

Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-004-r2.
Base: ea8f60ea19f586a800f8f8a9b4e098ac030947d3.
Prior candidate: e0d665e94dd3b06af5a9942718f33eb7fa21eabb.
Candidate: 6523e75d9c810b5d5ea0930c1156704728a4472a.
Latest comparison: git diff e0d665e94 6523e75d9.
Cumulative comparison: git diff ea8f60ea1 6523e75d9.

Applied the revised skill at /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md. Governing behavior: approved SPEC-wyrd-ui-refresh revision 4, REQ-016 and applicable REQ-030; original TASK-004 (historical execution revision 2), S05; implementation-plan.md hard rule 2 and Usage rulings; current review instructions; ui-performance-audit/TASK-004.md; prior uiperf-004-r1 verdict, validation and TASK-004-R1-object-scan-proof.md. Reviewed applicable AGENTS.md, changes/spec-driven-development.md, TESTING.md, agent_docs/index.md, rust.md and maintainer-style.md. No nested AGENTS.md applies to the changed source trees. Relevant architecture is wyrd-design.md Usage ownership (405-412), bifrost-design.md Ingress accounting (1205 onward), and wyrd-security-posture.md tenant capabilities and definer boundary (1306-1344).

The original task's unchanged acceptance remains carried forward from TASK-004-r3 and uiperf-004-r1. The latest diff adds a test-support EXPLAIN method, real plan assertions, range-independent storage assertions and evidence; it changes no production aggregate, SQL migration, route, client or wire type. The merged prior review records and added ruling preserve current per-read storage semantics. The base remains the merge base; no patch correspondence after a rebase is needed. HEAD remained the candidate throughout inspection.

## Closure and regression validation

UIPERF-004-1 remains CLOSED. Cumulative source inspection confirms BifrostCatalog::stored_bytes, catalog/bifrost_catalog.rs:1894 onward, lists identity and pointer together through olap_catalog::list_table_metadata_locations, commits that tenant transaction and uses bounded snapshot-manifest work. It does not call read_cut_cached or perform nested scalar pointer reads. Migration 20261126004000_bifrost_table_metadata_locations.sql:13-44 uses one joined statement, no hot-file/revision projection. pg_oracle_membership.rs:833 onward asserts one actual statement for two and fourteen tenant tables, exact overlapping-name tenant separation, NULL missing pointer, installed definer ownership, EXECUTE and empty search_path, and no scalar pointer helper in its body. Unchanged storage rewrite/deletion evidence from r1 remains applicable.

UIPERF-004-2 physical-plan subtarget is CLOSED. inventory.rs:435-449 adds only a cfg(test/test-support) method, explains stored_bytes_sql itself and calls the existing query owner. query at 494 onward still resolves the tenant SYSTEM authority for storage.objects and runs ScheduledQueryCaller; EXPLAIN does not use a disconnected table fixture. pg_card_declaration_route.rs:6448-6488 obtains logical_plan and physical_plan rows, asserts exactly one logical TableScan for bifrost.storage.objects and exactly one UnionExec, one DataSourceExec and one LiveScribeExec for storage.objects. These are actual optimized physical-plan assertions rather than SQL source-text matches. The provider scan at oracle/exec.rs:1836-1875 constructs one persisted input and, when live routes exist, one LiveScribeExec under a union, so (1,1,1) correctly represents one logical inventory source's normal published/live form. The removed text-only unit assertion is superseded by stronger real-owner proof; no gate is weakened.

The same real-server deletion/replay test at pg_card_declaration_route.rs:6335-6507 asserts exact file-plus-envelope bytes after repeated completion, zero after Card deletion and a late completion, eleven bytes for duplicate unowned completions, and zero after their path tombstone. The existing scribe test a_read_issues_two_queries_whatever_its_range_or_sources at usage.rs:687-751 still asserts two actual Oracle queries across hourly/daily ranges, preserving one ingress and one object-total statement. The new assertion at usage.rs:331-334 compares nonzero total current storage for one-hour and 366-day reads. These pass claims have supplied execution evidence. The remaining old-partition proof gap is recorded below.

UIPERF-004-3 remains CLOSED. UsageReports::read at service.rs:108-123 resolves SYSTEM once alongside tenant state and passes it to both existing read owners. scribe/usage.rs:276-334 counts exactly one actual SYSTEM SELECT for each hourly/daily request. Per-query SystemReadAuthority and query audit remain separate; no identity or permission scope is broadened.

UIPERF-004-4 remains CLOSED. UsageCustody::tenant_state at vala-sql/src/queries/usage.rs:424-495 combines backlog, projection and tenant policy into one tenant-bound statement, with PostgreSQL-owned UTC cutoff calculation. pg_usage_custody.rs:369 onward pins one actual statement and canonical cutoff/backlog outcomes for default/absent policy, retained/no-default declarations, longer/shorter policy and deployment override. Earlier tenant-isolation and physical-expiry evidence is unaffected.

UIPERF-004-5 remains CLOSED. The joined row carries its binding and pointer directly into live_file_bytes; the previous collection find per cut is gone. Authority and catalog primary keys preserve one row per table. The fourteen-registration listing assertion remains intact. The latest diff changes none of these mechanics.

## SQL, invariants and proportionality

Carry-forward SQL evidence was checked against cumulative source and unchanged dependencies. New listing migration 20261126004000 binds wyrd.current_tenant(), accepts no arbitrary tenant/catalog/namespace argument, pins an empty search_path and qualifies its relations. It constrains authority.data_tenant_id explicitly. No new GRANT, named-role permission model, write lifecycle or general RLS bypass appears.

Index evidence: vala-sql/migrations/20260910000025_oracle_reader_authority.sql:20-29 defines the tenant/catalog/namespace/table authority PK and tenant-qualified FK; 44 onward forces RLS. Migration 20260619000000 creates the Iceberg schema; runtime catalog table DDL belongs to locked iceberg-rust e849bc4fa46430e6278a4c201106cdd68dc5b244, crates/catalog/sql/src/catalog.rs:377-384, whose catalog/namespace/table PK matches all join equalities. Inspected that actual dependency source, rather than treating test DDL as production index evidence. Migration 20261125004000_usage_accounting.sql:55,67 supplies the tenant-leading contribution and projection PKs; exact backlog aggregates read unresolved caller-tenant contributions, including assigned rows, so the pending-only partial index is not claimed as full coverage. Migration 20261125009000_table_expiration_policies.sql:15,21-22 supplies the tenant/FQN PK and forced RLS. wyrd-sql/migrations/20260601000028_system_principal.sql:40 supplies the unique partial tenant SYSTEM index.

The listing is bounded by the tenant's registered tables and exact current-object totals necessarily read all inventory history. Neither can use a truncating LIMIT or selected-month filter without changing the result. The ingress aggregate retains its bounded parameterized hour_start range and physical tenant binding. No cache, materialized view, new framework, repeated owner or new durable measure is introduced. Snapshot/object-store reads remain the existing authorized current-storage work; the latest remediation adds no production wait. Authorization, per-query audit, publication, durable custody and failure propagation are unchanged. No correctness, tenancy, audit, durability or journey regression was found in affected source.

The new test-support method has intent/invariant rustdoc and # Errors, returns existing WyrdError, and reuses the actual owner. Changed tests retain rustdoc and # Panics. No generated public contract or SDK surface changes; wyrd-spec ownership and existing error conversions remain intact.

## Performance evidence and execution limits

TASK-004-usage.md:514-530 contains the required before/after table and method. HTTP remains one backend report GET per month and zero requests for Chart/Table, legend and CSV. Direct PG reads decrease seven to four; three tenant open/read/commit sequences plus the separate accounting autocommit explain ten corresponding wire trips, versus about fifteen before. State reads move from three sequential statements followed by principal lookup to one state statement concurrent with one principal lookup. Two analytical statements remain; physical-plan assertions now pin the object scan reduction. Cold query-authority work and required snapshot manifests are disclosed exclusions.

The five samples have medians 63.40 ms and 55.58 ms, a 12.3% reduction. Same fixture/machine/Postgres, two warm-ups, ten small custom tables and no objects make this credible bounded server-route evidence. It is not a browser-render measurement or an old/large object-history measurement and does not dispute any audit target. Missing old-object proof cannot be inferred from that latency fixture.

Supplied review-uiperf-004-r2-checks.log ends exit 0 and shows workspace all-feature/all-target Clippy, server binary Clippy, UI checks with 168 passing tests, and codegen consistency. The log names the implementation worktree but embeds no candidate hash; it is supplied candidate-associated evidence, not independently established run provenance. The task records passing exact deletion/replay selector and seven scribe Usage tests for this remediation, plus prior custody/listing, rewrite and UI evidence. Those are supplied results, not fresh review executions.

The local exact deletion/replay command stopped before execution: mise could not create its trusted-config symlink under read-only /home/thorrester/.local/state/mise/trusted-configs. No bypass or successful local behavioral run is claimed. The authorized supplied evidence plus source inspection is used. Both diff --check ranges passed. No source/test files were written.

## Retained finding

### UIPERF-004-2 — EVIDENCE_GAP — old live-object partition scenario remains unproved

Validation: REVISED; original finding partially closed. The one-scan physical-plan obligation is now satisfied. This is the remaining expressly requested semantic fixture, not a newly discovered obligation or an alleged implementation defect.

Authority: ui-performance-audit/TASK-004.md:84-86 requires completions in old partitions with exact totals and unchanged current-storage semantics across selected months. TASK-004-R1-object-scan-proof.md closure scenario 2 repeats that obligation. Current instructions explicitly require closure per that remediation task. REQ-016 and wyrd-design.md:405-412 require storage now apart from the selected ingress period; TESTING.md requires behavioral proof through the real dependency boundary.

Location: TASK-004-usage.md:506 explicitly states old recorded_at partition completions are not covered by a fixture. pg_card_declaration_route.rs:6335-6507 records current-time facts only. scribe/usage.rs:276-334 seeds custom Bifrost tables, not an old live object; its one-hour/366-day reads both include current-time work. The older-hours fixture at usage.rs:588 onward covers usage contributions, not objects inventory partitions.

Starting state and trigger: a tenant retains a live object whose completion is in an older recorded_at partition, outside the selected Usage month; opening Usage or selecting another month invokes the exact current-object aggregate.

Expected proof: a real-owner fixture places a live completion in that older partition, establishes its exact nonzero contribution to current storage, and keeps that contribution when the report's selected ingress month changes. Preserve the existing duplicate/path/Card/null-Card and one-statement/one-source assertions.

Available proof: correct-looking all-history SQL and the real plan assertion, current-time deletion/replay exact totals, and range equality with current custom-table storage. No older inventory-partition completion is exercised. The absence of a SQL time predicate is source evidence, not executable proof that the provider/cut discovers and preserves an old live object's contribution. The task expressly discloses the omission.

Consequence: the required regression scenario can remain green if older inventory data is omitted while current data still returns correct totals. No actual omission or duplicate scan is claimed.

Smallest correction: add only the missing real-dependency fixture/assertion at the existing inventory/Usage test boundary, reusing supported fixture mechanisms for historical managed timestamps/partitions and the current report path. Prove exact old-object bytes and stable current storage for disjoint selected ingress periods; retain existing count/plan and deletion assertions. Record the exact focused execution and update the evidence row. No production SQL change, cache, framework, new benchmark, broad suite or new durable accounting is justified by this evidence gap alone.

This second focused round fixes the former physical-plan gap without regression but leaves an original scenario incomplete. The next scope is that one evidence-only scenario; expectations have not expanded.
