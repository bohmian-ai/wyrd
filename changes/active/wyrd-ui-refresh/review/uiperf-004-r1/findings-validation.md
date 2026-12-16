# TASK-004 UI performance remediation validation

Recommendation: FIX_REQUIRED. UIPERF-004-1, UIPERF-004-3, UIPERF-004-4 and UIPERF-004-5 are closed. UIPERF-004-2 has the conventional implementation correction, but its expressly required physical-plan regression assertion is absent. No new implementation defect is retained.

## Subject and authority

Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-004-r1.
Base: ea8f60ea19f586a800f8f8a9b4e098ac030947d3.
Candidate: e0d665e94dd3b06af5a9942718f33eb7fa21eabb.
Reviewed direct remediation diff: git diff ea8f60ea1 e0d665e94. Source remained unchanged.

Applied the maintainer's revised skill at /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md. Governing behavior is SPEC-wyrd-ui-refresh approved revision 4, especially REQ-016 and REQ-030; TASK-004 S05 and the UI performance audit supply the focused scenarios and closure targets. Implementation-plan.md hard rule 2 and the current review request require request/statement count pins and measured performance evidence. Read the repository instructions, changes/spec-driven-development.md, TESTING.md and agent_docs/maintainer-style.md; no nested AGENTS.md applies to the changed source trees. Applicable architecture references are bifrost-design.md Ingress accounting, wyrd-design.md Usage ownership and wyrd-security-posture.md tenant database and audit boundaries.

This is a focused remediation review. Unchanged original acceptance is carried forward from review/TASK-004-r3, whose candidate was 7a936a5abbb2e9c3114bc0e2d145c62c42e26172; its original behavior and replay rulings are not reopened. Current changes to query composition, storage measurement, retention SQL and their actual assertions were independently inspected, using CodeGraph before direct fallback reads of uncovered source. No broad rediscovery or product requirement was added.

## Closure analysis

### UIPERF-004-1 — CLOSED

BifrostCatalog::stored_bytes, crates/vala/vala-bifrost-redux/src/catalog/bifrost_catalog.rs:1894-1921, now obtains the tenant's table identities and metadata pointers through list_table_metadata_locations in one statement. It neither lists full registry rows nor calls read_cut_cached. The migration 20261126004000_bifrost_table_metadata_locations.sql:13-44 performs one set join over authority and runtime catalog rows. It projects no hot candidates or publication revision map and calls no scalar pointer helper. The statement shape, rather than an outer SQLx count alone, establishes removal of the nested T SELECTs.

pg_oracle_membership::pg_tests::table_pointers_list_in_one_tenant_scoped_statement:832 onward checks a real tenant connection, exactly one SQLx statement, exact pointers for tenant A and B with overlapping names, a NULL pointer, and 14 rows after growing tenant A from two tables. It checks the definer's ownership, execution availability, pinned empty search_path and absence of the old scalar pointer call in the installed function body. A hot row is seeded, but never projected by the production query. The new listing has no cut-cache branch, so warm/invalidated cuts do not change its work. The scribe read test additionally pins one listing per report and at most the two analytical cuts; source establishes no storage cut. Existing exact stored-byte/deletion/rewrite evidence remains applicable because live_file_bytes still reads the pinned metadata and snapshot manifests and validates file bindings. No file_list sum substitutes for live storage.

### UIPERF-004-2 — PARTIALLY CLOSED; EVIDENCE_GAP CONFIRMED

ObjectInventory::stored_bytes_sql, crates/wyrd/wyrd-server/src/components/storage/inventory.rs:441-458, uses the conventional one-reference window/group query. Card deletion is propagated by subject_card_uid; NULL Card ids are explicitly exempted; path grouping deduplicates completion sizes and path deletion dominates. It has no month filter and no new accounting state, cache or materialized view. Existing Card-deletion/replay assertions and the added unowned-object replay/path-deletion assertions at pg_card_declaration_route.rs:6411 onward provide real execution-boundary correctness scenarios. The existing scribe query-count test pins two Oracle queries for a report, one ingress aggregate and one object aggregate.

The mandatory missing proof is retained below. A textual table-reference assertion does not inspect the optimized physical plan. This review does not infer that the rewrite actually performs multiple scans.

### UIPERF-004-3 — CLOSED

UsageReports::read, service.rs:108-123, resolves the SYSTEM principal concurrently with tenant state, passes it to rows, and uses the existing ObjectInventory::executed_by mechanism for the object aggregate. Each table retains its own SystemReadAuthority resolution and scheduled query, preserving the query-specific authorization and audit boundaries. The read test a_read_resolves_its_principal_state_and_pointers_once, scribe/usage.rs:272-329, uses the real HTTP/client/server path and counts exactly one occurrence of the actual SYSTEM SELECT for both a one-hour hourly read and a 366-day daily read. It follows setup of three written custom tables and a warm read. The request's result cardinality does not produce additional principal lookups. Existing denial and tenant-isolation journeys are unchanged.

### UIPERF-004-4 — CLOSED

UsageCustody::tenant_state, vala-sql/src/queries/usage.rs:424-495, combines the backlog, singleton projection state, optional policy and cutoff into one statement. Explicit tenant predicates cover every tenant-owned relation. It uses statement_timestamp() in UTC for exact days and calendar months and preserves the earliest bounding horizon semantics, including an absent default yielding no cutoff. UsageReports no longer calls stored_horizon and earliest_cutoff sequentially.

pg_usage_custody::pg_tests::one_statement_reads_backlog_and_retention_cutoff:369 onward asserts exactly one executed SQLx statement for absent policy, retained declaration, no default, 24-month policy, deployment override, and shorter-than-minimum policy. It asserts pending backlog and compares each computed cutoff with ExpirationHorizon::cutoff around database time. This tests SQL's calendar-month derivation against the canonical domain calculation at execution time, rather than a nominal day approximation. Existing tenant backlog tests are redirected to the new owner and retain cross-tenant assertions; physical expiry evidence is unchanged.

### UIPERF-004-5 — CLOSED

stored_bytes constructs a binding and location together from each listing row, then directly passes that pair to live_file_bytes. There is no per-cut search across a second collection. SQL authority/runtime catalog uniqueness supplies one joined row per identity; the first two listing rows have exact identity/pointer assertions and the expanded fixture asserts 14 registrations produce 14 rows. The association is now constructed once per row rather than matched by a potentially quadratic search. No benchmark is required to establish this structural removal.

## SQL boundary and index verification

The new listing definer accepts no tenant, physical namespace or arbitrary catalog input. It takes wyrd.current_tenant(), restricts a.data_tenant_id and catalog_name, validates the logical namespace shape and derives the tenant-qualified namespace on the parameter side of the catalog join. It is STABLE, uses SECURITY DEFINER with an empty search_path, and qualifies relations/functions. The existing RLS authority owner and the explicit tenant restriction remain in effect; the changed SQL creates no generic bypass or named-role grants.

Index evidence:

- vala-sql/migrations/20260910000025_oracle_reader_authority.sql:20-29 defines authority PRIMARY KEY (data_tenant_id, catalog_name, namespace_name, table_name), with one authority per registered table and a tenant-qualified registry foreign key. Lines 44 onward enable and force RLS. The listing is bounded by the tenant's registered tables; a LIMIT would make exact storage incorrect.
- vala-sql/migrations/20260619000000_iceberg_catalog.sql creates the runtime catalog schema; it does not define its table index. The actual locked dependency, iceberg-rust revision e849bc4fa46430e6278a4c201106cdd68dc5b244 (Cargo.toml:270-273), creates iceberg_tables with PRIMARY KEY (catalog_name, table_namespace, table_name) in crates/catalog/sql/src/catalog.rs:377-384. Inspected the local checkout /home/thorrester/.cargo/git/checkouts/iceberg-rust-a48518f2dbe5117a/e849bc4 at that source. All three keys appear as equalities in the new join. The SQL fixture uses the same PK; fixture DDL alone was not treated as production proof.
- vala-sql/migrations/20261125004000_usage_accounting.sql:55 defines the tenant-leading usage_contributions PK; :67 defines the projection-state tenant PK. The combined backlog aggregate still reads the caller tenant's unresolved contributions, including assigned deliveries. Its exact count/min is inherently proportional to that backlog; the pending partial index alone does not cover assigned rows and is not represented as doing so.
- vala-sql/migrations/20261125009000_table_expiration_policies.sql:15 defines the tenant/FQN policy PK, with forced RLS at :21-22. The new policy join supplies both equalities. Accounting start remains an intentional deployment singleton, not a tenant data scan.
- The existing SYSTEM lookup is supported by wyrd-sql/migrations/20260601000028_system_principal.sql:40, the unique partial tenant index. The ingress query keeps its raw hour_start range predicates, bounded API range and tenant physical binding. Exact current object inventory remains necessarily all-history; the correction must reduce repeated scans without filtering away old live objects.

No separate specialist was selected: this remediation uses the existing tenant-derived catalog bridge with a set join, changes no authorization model or write lifecycle, and its sensitive SQL boundary was directly covered here. The new migration adds no GRANT or REVOKE and does not change default function privileges. PostgreSQL functions retain default PUBLIC execution; the repository fixture setup, scripts/postgres/test-database-setup.sql:13-17, grants tenant schema usage and default table/sequence access but no iceberg_catalog access. The listing test checks actual EXECUTE availability for wyrd_tenant, platform ownership and search_path as well as exact cross-tenant isolation. Existing deployment bootstrap remains responsible for login grants. The function accepts no tenant-switching argument and exposes only bound tenant pointers. This concrete evidence supports the default single-reviewer remediation scope; no unresolved sensitive boundary needs another vote.

No public wire type, route, SDK or generated contract changes in this remediation. New helpers remain in their existing owners and changed fallible production methods have rustdoc with # Errors. Public error handling remains through existing SqlError/BifrostCatalogError conversion and WyrdError. No durable writes, publication protocol, audit staging, ingest waits, or retention policy mutation are introduced by these read corrections. Source inspection found no new correctness, tenancy, audit, durability or user-journey regression in the affected flow.

## Performance table and execution limits

The task's UI performance remediation section contains the required before/after table. Four direct post-fix PostgreSQL reads are accounted for: accounting start, tenant state, SYSTEM principal and pointer listing. Three tenant transactions contribute open/read/commit and accounting start is autocommit, matching the stated ten corresponding wire round trips. Cold query-authority SQL is explicitly excluded, as in the original audit. Two Bifrost statements and one Usage backend request remain; local Chart/Table, legend and CSV changes continue to make no additional requests. The unchanged UI/BFF path is consistent with the prior UI acceptance; no new per-row requests exist.

The samples sort to the stated medians, 63.40 ms and 55.58 ms, an approximately 12.3% reduction. The recorded method uses the same seeded fixture/machine/Postgres, two warm-ups and five timed HTTP-route reads with ten custom tables. This is credible bounded server-route evidence; it is not browser-render timing and the five-sample, empty-object fixture does not measure large object-history performance. It does not dispute any audit target. The source and count assertions support the direct read/wave reductions. The table's physical scan claim still lacks the mandatory physical-plan assertion below.

The implementation section records passing focused real-Postgres custody/listing tests, inventory owner unit, deletion/replay and identity UI journeys, scribe usage/retention journeys, and rewrite storage test. These are supplied execution records, not independently rerun here. The supplied review-uiperf-004-r1-checks.log shows successful workspace/all-feature/all-target Clippy, server binary Clippy, UI checks (168 tests), generated projection checks and exit 0. It names the implementation worktree without embedding a commit hash; this is supplied evidence associated with the pinned candidate, not independent cryptographic run provenance. The coordinator's exact unit-test and Docker attempts stopped before execution because mise could not create its trusted-config symlink in read-only state. No bypass, local test success or fresh Docker/pnpm run is claimed. This permitted execution limit does not itself create a new blocker.

## Retained finding

### UIPERF-004-2 — EVIDENCE_GAP — physical source-scan target is not pinned

Validation: CONFIRMED, partially closed prior audit finding. This keeps the maintainer's existing audit ID; it is not a newly discovered product obligation.

Authority: current review request requires the pinning request/statement-count tests to actually assert each target; ui-performance-audit/TASK-004.md:84-86 explicitly requires one object-total statement and a physical-plan scan-count assertion for exactly one objects source scan. Implementation-plan.md hard rule 2 requires query-count regression protection and measured performance evidence.

Location: crates/wyrd/wyrd-server/src/components/storage/inventory.rs:669-676; changes/active/wyrd-ui-refresh/tasks/TASK-004-usage.md, UI performance remediation row UIPERF-004-2.

Starting condition and trigger: an administrator opens Usage or chooses another month for a tenant with old live objects and deletion/replay inventory history. The report invokes the current object-total aggregate through Oracle.

Expected proof: the production aggregate's optimized physical plan has exactly one objects source scan, and the report issues one object-total statement while preserving the exact current-storage total across month selection.

Actual proof: stored_bytes_reads_the_inventory_once asserts only ObjectInventory::stored_bytes_sql().matches(OBJECTS).count() == 1. The task explicitly states no physical-plan scan count was added and substitutes the assertion that one table reference implies one source scan. Existing two-Oracle-query assertions count analytical statements, not their physical scans. A source-text match cannot establish or protect physical-plan behavior through the query owner and optimizer.

Consequence: the required physical performance property can regress while the submitted pin stays green; available evidence cannot close the expressly requested target. No duplicate physical scan or incorrect total is alleged from this absence alone.

Smallest correction: add a focused assertion through the existing Oracle/query planning owner using the actual production object-total SQL and existing plan inspection/test mechanisms. Pin one logical objects source's scan in the optimized physical plan, accounting for the existing provider's ordinary published/hot representation without introducing a new framework. Keep the existing report query-count pin. Exercise old-partition completions, duplicate paths, path and Card tombstones and unowned objects with exact totals, and demonstrate that selected month does not redefine current storage. Reuse existing fixtures and relevant deletion/Usage journeys; no production rewrite is required unless the plan test demonstrates an implementation defect. Run the exact focused selector for the added assertion and the affected existing owner/journey checks through mise and the repository dependency setup. Update the performance evidence row with its actual result. No cache, materialized view, benchmark suite, full browser suite or full SDK suite is required.
