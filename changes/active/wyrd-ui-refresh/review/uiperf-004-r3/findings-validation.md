# TASK-004 Usage performance remediation r3 validation

PASS

All five scoped audit findings are closed. UIPERF-004-2's remaining historical-object evidence gap is closed by the real inventory fixture and the actual Usage report consumer. No new blocking finding is retained.

## Subject and authority

Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-004-r3.
Base: ea8f60ea19f586a800f8f8a9b4e098ac030947d3.
Prior candidate: 6523e75d9c810b5d5ea0930c1156704728a4472a.
Candidate: 041f7e6063f460fcf408af8d09f54c6f50d6ec7f.
Latest range: git diff 6523e75d9 041f7e606.
Cumulative range: git diff ea8f60ea1 041f7e606.

Applied the maintainer's revised task-review skill at /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md. Authority is current maintainer instructions; approved SPEC-wyrd-ui-refresh revision 4, REQ-016 and applicable REQ-030; implementation-plan.md hard rule 2 and Usage rulings; original tasks/TASK-004-usage.md; the audit and prior r1/r2 records, including TASK-004-R2-old-object-proof.md. The duplicated audit path in the request resolves to the existing review/ui-performance-audit/TASK-004.md referenced by those records.

Reviewed root AGENTS.md, changes/spec-driven-development.md, TESTING.md, agent_docs/index.md and applicable Rust/error/maintainer guidance. No nested AGENTS.md applies to the changed source. Relevant architecture is wyrd-design.md:405-412 (server-owned Usage/current storage), bifrost-design.md Ingress accounting, and wyrd-security-posture.md:1306-1344 (tenant capabilities and narrow definer boundary). Prior source-backed acceptance is carried forward only where dependencies, authority and proof remain unchanged. No new product obligation is inferred.

The latest source change is confined to pg_card_declaration_route.rs: imports, historical fixture, real HTTP report assertions, and adjusted exact post-deletion total. Other latest-range paths are evidence/review/plan records merged from the change branch. There is no latest production SQL, route, wire contract, authorization or durable lifecycle change. Source navigation used CodeGraph first; exact ranges it did not surface were inspected directly.

## Both R2 observable-closure rows

R2 row 1, UIPERF-004-2 / audit:84-86 / R1 scenario 2 / REQ-016: CLOSED. The task's r2 closure table matches executable assertions in pg_card_declaration_route::deleted_objects_survive_completion_replay, pg_card_declaration_route.rs:6493-6579. ObjectIntake.accepted_at is set to 120 days ago. This is the supported production input: ObjectFact::row at inventory.rs:147-170 stamps that value as recorded_at. The real ObjectInventory::record/Scribe path is used, followed by flush_bifrost. The fixture inspects published storage.objects files, selects the old UTC day partition, and asserts exactly one row there. Thus an old timestamp is not merely an unused fixture label.

The exact ObjectInventory::stored_bytes assertion is 11 + 29 = 40: the existing deduplicated unowned path plus the historical live object. Omitting the historical object returns 11 and fails this assertion. The subsequent sibling-path tombstone leaves exactly 29 at pg_card_declaration_route.rs:6580-6597, preserving the old object while removing only the named path.

The same real server then receives authenticated GET /v1/usage requests for disjoint historical and current daily periods. Both must return HTTP 200; both storage values must agree and be at least 40. The historical window spans 30 days around the completion; the current source window spans approximately 15 days plus one hour, rather than a literal calendar month. That is sufficient to exercise a different selected ingress period excluding the old completion. The task's broad “30-day window ending now” wording is imprecise about that duration but does not alter the tested closure claim.

The HTTP assertion alone would not establish exact object bytes because real table storage also contributes. Its proof is combined with the exact inventory assertion, as R2 explicitly permits. UsageReports::read at service.rs:108-133 calls the same unfiltered inventory owner and returns tables + objects; the selected range is passed only to ingress rows. This verifies the actual report consumer without substituting incidental table bytes for the required exact historical-object contribution. No extra report-specific storage owner or framework was introduced.

R2 row 2, UIPERF-004-2 / hard rule 2: CLOSED. The unchanged preceding assertions at pg_card_declaration_route.rs:6451-6492 explain the actual stored_bytes_sql through ObjectInventory::explain_stored_bytes and its SYSTEM-authorized Oracle query path. They require exactly one logical TableScan for bifrost.storage.objects and physical (UnionExec, LiveScribeExec: storage.objects, DataSourceExec) counts of (1,1,1). This is one source in the provider's existing published-plus-live representation, not a SQL-text reference count. Existing exact replay/Card-deletion/late-completion/unowned-path assertions remain; the final path assertion is strengthened to distinguish the surviving historical object.

The task's second r2 closure row also cites unchanged real-server scribe tests. a_read_issues_two_queries_whatever_its_range_or_sources, scribe/usage.rs:687-751, counts actual oracle_query_profiles_total deltas and requires two queries for multiple ranges: ingress plus the one object-total statement. a_read_resolves_its_principal_state_and_pointers_once, usage.rs:276-334, pins one SYSTEM SELECT, one combined state SELECT, one pointer listing and at most two query cuts per read. Task evidence records the exact deletion/replay selector PASS and the scribe usage lane's seven passing tests. These assertions were inspected rather than accepted from their names.

## Other finding closure and affected invariants

UIPERF-004-1 remains CLOSED. BifrostCatalog::stored_bytes at bifrost_catalog.rs:1894-1925 reads one joined identity/pointer listing through olap_catalog::list_table_metadata_locations, commits its tenant transaction, then uses existing bounded snapshot-manifest work. No storage cut, nested scalar pointer lookup, hot candidate or revision-map read remains. The real pg_oracle_membership.rs:833-924 listing test captures one statement for two and fourteen tables, exact separate-tenant pointers with overlapping names, a NULL missing pointer, and installed definer ownership/EXECUTE/search_path plus absence of a scalar pointer call. Earlier rewrite/storage correctness evidence remains applicable.

UIPERF-004-3 remains CLOSED. service.rs:108-123 resolves SYSTEM once concurrently with tenant state and passes the identity to both readers, using existing ObjectInventory::executed_by. The scribe test counts one actual SYSTEM lookup per hourly/daily report. Each query still resolves its own table-specific SystemReadAuthority and runs through ScheduledQueryCaller; identity reuse does not reuse or widen permissions or suppress query audit.

UIPERF-004-4 remains CLOSED. UsageCustody::tenant_state at vala-sql/src/queries/usage.rs:424-495 combines backlog/projection/policy/cutoff in one tenant-bound statement with statement_timestamp(). The real pg_usage_custody test pins one actual statement and exact backlog plus canonical UTC horizon cutoffs for absent/default policy, 24-month custom policy, minimum clamping, deployment horizon, retained declaration and no-default tenant declaration. Prior physical-expiry and tenant-isolation evidence is unaffected.

UIPERF-004-5 remains CLOSED. The joined result carries each table's own pointer into its binding; there is no per-result bindings.iter().find. The fourteen-table listing pin remains. Work at this owner is linear in registered tables, with no additional request/statement or generic resolver.

Migration 20261126004000_bifrost_table_metadata_locations.sql:13-44 is a narrow SECURITY DEFINER bridge with empty search_path, qualified relations, no tenant/catalog/namespace input, tenant derived from wyrd.current_tenant(), and explicit authority.data_tenant_id equality. The join projects only namespace/name/pointer and preserves missing-pointer errors. Tenant isolation and existing table-local permission/audit ownership remain intact.

Index evidence: vala-sql migration 20260910000025_oracle_reader_authority.sql:20-29 defines the tenant/catalog/namespace/table authority PK; migration 20261125004000_usage_accounting.sql:53,66 defines tenant-leading contribution/projection keys and forced RLS; migration 20261125009000_table_expiration_policies.sql:15 defines the tenant/FQN PK with forced RLS; wyrd-sql migration 20260601000028_system_principal.sql:40-42 defines the unique partial tenant SYSTEM index. The listing's other join key is the runtime Iceberg catalog/namespace/table PK: prior independently inspected locked iceberg-rust e849bc4fa46430e6278a4c201106cdd68dc5b244, crates/catalog/sql/src/catalog.rs:377-384. Migration 20260619000000 creates the schema, not that runtime table/index; this distinction is preserved from r2 evidence.

Exact tenant-wide registered-table/current-object totals intentionally cover all relevant tenant tables/history. A truncating LIMIT or selected-month inventory filter would change the promised result. Backlog predicates remain tenant-qualified; the pending-only contribution index is not claimed to cover assigned unresolved rows. Ingress retains parameter-bound bounded time ranges and physical tenant binding. The latest remediation adds no production wait. Cumulative changes remove duplicate PG/cut/history work and retain required current-snapshot metadata/object-store reads. No new cache, materialized view, framework, durable measure or accounting owner appears.

No affected correctness, tenancy, audit, durability or user-journey regression was found. Latest test rustdoc includes intent and # Panics; the cumulative test-support EXPLAIN method has # Errors and returns existing WyrdError through the actual owner. Existing fallible SQL/catalog owners retain documented errors. No public/generated wire shape or SDK projection changed, so no new contract is misplaced outside wyrd-spec.

## Performance evidence and verification limits

The required task table is present at TASK-004-usage.md:520 onward. Its one backend HTTP request per period and zero Chart/Table/legend/CSV calls are unchanged. The cumulative implementation and count pins support direct PG data reads 7 to 4, corresponding tenant transaction/accounting wire trips about 15 to 10, two Bifrost statements unchanged, and one object source scan replacing three. Three serial state SELECTs followed by principal lookup become one state SELECT concurrent with one principal lookup. Cold authority work and required snapshot-manifest reads are disclosed exclusions.

The recorded five warmed HTTP-route samples have correct medians, 63.40 ms before and 55.58 ms after (12.3% decrease). Method: same fixture/machine/repository Postgres, ten small custom tables, two warmups, no objects. It is credible narrow route-latency evidence consistent with the reduced waits; it is not historical-object scale or browser-render timing and is not used to dispute any audit target. R2's proof-only change does not require another latency experiment.

Supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-004-r3-checks.log ends exit 0 and records workspace all-feature/all-target Clippy, server binary Clippy, UI checks with 168 passing tests and codegen consistency. It names the implementation worktree but embeds no candidate hash; it is supplied candidate-associated evidence. The original task records r2's exact old-object selector PASS, seven scribe Usage tests, test Clippy and format, preserving prior listing/custody/rewrite and journey execution evidence. No fresh successful runtime execution is claimed.

Local attempted command: mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E 'test(=pg_card_declaration_route::deleted_objects_survive_completion_replay)'. It exited 1 before test execution: mise could not create its trusted-config symlink under read-only /home/thorrester/.local/state/mise/trusted-configs. Owning tasks were located through mise tasks ls --hidden first. The maintainer authorizes supplied evidence plus source inspection for this sandbox limit; no bypass was attempted.

## Disposition and convergence

Prior UIPERF-004-2: REVISED to CLOSED. R1 lacked physical-plan proof; r2 supplied it but still lacked the explicitly required historical fixture. This candidate completes that original proof through existing owners, without production churn or fix-induced regression. The other four findings remain closed; no new blocking finding or unresolved boundary was identified. No remediation file is needed. Original acceptance outside this focused remediation scope remains carried forward from the prior records.

Only this validation record was written. Candidate HEAD remained 041f7e6063f460fcf408af8d09f54c6f50d6ec7f; source/tests were not edited, committed or pushed.
