# UIPERF-PRINCIPALS r2 remediation review

Verdict: FIX_REQUIRED

## Immutable subject

Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-principals-r2.
Base and prior candidate: bf52bb0580b4ebd4de566f28488d24eb6fb1c4bc.
Candidate: f66167adf9b4c2f01ae5d044ffb73b485d4a90e6.
Contract: SPEC-wyrd-ui-refresh revision 6, approved.

Reviewed the direct remediation diff and the branch-owned patches selected by
git log --no-merges bf52bb058..f66167adf ^change/wyrd-ui-refresh:
c842f26c9565e58f9bdadd08d03cd0b6d47c8cb7,
da10ca665b6f5fcd90bd6c1503a3022d29ea997d,
636ddbdd406da8e6a6012d7843ae71db96ffd101 and the candidate.
Base is an ancestor of candidate. Imported review records in the direct diff
are context, not new implementation. Scope is FIND-UIPERF-PRINCIPALS-1..4
and the r1 verdict, validation and UIPERF-PRINCIPALS-R1-complete-projections-and-proof.md.
Original targets are UNOWNED-8, -9, -13 and -14 in
review/ui-performance-audit/UNOWNED.md. No unrelated findings are reopened.

## Authority and independent coverage

Used the maintainer's revised skill from
/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md.
Applied root and applicable SQL/SDK/docs directory instructions,
changes/spec-driven-development.md, agent_docs/maintainer-style.md,
TESTING.md, architecture/wyrd-design.md client ownership and
architecture/wyrd-security-posture.md authorization/tenant boundaries.
Implementation-plan.md hard rule 2 and the current maintainer instruction
require bounded, index-backed reads and prohibit per-row work even within a
bounded page. A dispute needs measurements showing the target worsens latency.

Independent assignments: ponytail-rev checked prior closure, changed callers,
assertions, evidence and requirement coverage and wrote findings-validation.md.
contract-sql-rev independently checked first-class projections, SQL plans,
tenant/authorization/audit boundaries and credential projection, and checked
the proposed retained findings against source. The calling agent orchestrated
and recorded their reconciled result. Separate recovery/shared-state and
abstraction reviewers were omitted because these are conventional read
projections/pages at existing owners without new caches, lifecycle protocols,
materialized views or frameworks. These two assignments cover the affected
failure and public-contract boundaries. CodeGraph was used for source tracing;
stale indexed material was checked against the immutable checkout.

Navigation: shared client Principals/Platform -> server access/platform/admin
owners -> SQL principal_directory/roles/platform tenants/operator_connections;
UI Settings/platform loaders and ui-pages.test.ts; Rust/Python/TS bindings,
CLI/MCP and their existing journey tests.

## Reconciled acceptance matrix

Paths are repository-relative; SQL is crates/wyrd/wyrd-sql, server is
crates/wyrd/wyrd-server, UI is server/wyrd-ui.

| Existing requirement | Implementation and assertions/evidence | Result |
|---|---|---|
| UNOWNED-8 targeted account access | Prior targeted principal_directory query retained. pg_principal_roles::account_access_reads_only_its_own_grants_in_one_statement and UI drawer request pin retained; task records focused execution and 4 -> 1 access SELECT, 93.6 -> 2.99 ms. Keys remain separately authorized/paged. | PASS |
| UNOWNED-9 compact shell and named initial Settings loads; findings 1/2 | Compact counts now projected through shared client, Python, TS, CLI and MCP with focused assertions. UI pins shell/People/services/Roles; missing GitHub/Gateway initial and full Secrets request/measurement proof remains. Table establishes shell 3 -> 1 HTTP and 5 -> 1 SELECT; it does not establish omitted whole-page totals/medians. | FAIL |
| UNOWNED-13 overview/directories; findings 2/3 | Platform::overview and CLI added. platform_admin_e2e::the_overview_counts_and_the_directories_page_past_the_largest_page pins count, continuation, one data command/page and refusal. UI pins compact overview and cursor requests. Python/TS projections remain missing. Recorded first-page plan scans/sorts 19,002 live rows at 21,000 workspaces despite ordering index. | FAIL |
| UNOWNED-14 Roles | Choice query skips correlated member-count work; pg_principal_roles::directory_projects_names_methods_roles_and_counts pins this. Counted LIST_ROLES_SQL still performs correlated count per role; one command assertion does not exclude per-row subplans. Recorded 29.2 -> 87 ms (35 after ANALYZE) is no measured dispute of grouped counting. | FAIL |
| UNOWNED-14 Operator projection; finding 4 | SQL view_columns/ViewRow list excludes sealed material; service consumes views. listing_pages_every_connection_in_one_redacted_statement_each checks page traversal, one statement, view parity and limits; listing_never_selects_the_sealed_secret and SQL tenant tests support redaction/isolation. Full stored get/update/execution paths remain. Task records focused passes and 7.78 -> 3.88 ms. | PASS |
| UNOWNED-14 issuer paging/filter | Existing filtered bounded SQL retained. Real-PG list_pages_every_issuer_and_filters_secret_issuers now pins one SELECT/page alongside completeness/filter/limit behavior. Shared SDK issuer facade and CLI secret_only remain missing. Secrets caller proof remains incomplete. | FAIL |
| Contract rules and conventional correction | Canonical wire contracts remain in wyrd-spec; new shared methods preserve WyrdError and rustdoc # Errors; bindings use existing error bridges. Supplied codegen check succeeds. No new cache/framework/materialized view. No additional correctness, tenancy, audit, durability or credential-storage regression established. Missing projections are retained under finding 3. | PASS for implemented paths; FAIL for parity |

Supporting indexes: 20261119000000_scoped_authorization.sql:49–53,96–104
(targeted subjects); 20260601000001_auth.sql:59–60 (Role tenant/name);
20261001000000_operator_connections.sql:30 (tenant/provider/name);
20261126001000_settings_directory_pages.sql:6–8 (live workspace cursor),
12–14 (secret issuer filter), with issuer identity in
20260601000012_auth_cloud_issuers.sql:54 and admin/identity keys in
20260601000023_platform_identity.sql. Tenant reads retain TenantConn/RLS;
intentional global platform reads retain OperatorPool. Available indexes do not
establish that the first workspace page uses a bounded indexed plan.

## Closure and convergence

findings-validation.md retains FIND-UIPERF-PRINCIPALS-1 (narrowed missing
whole-page measurements), -2 (read-budget defects and remaining caller proof),
and -3 (incomplete projections). FIND-UIPERF-PRINCIPALS-4 is closed.
The table, one-wave prose, fixture/method and reported focused passes receive
credit. A scratch measurement harness need not be committed, and missing raw
output is not treated as fabricated evidence.

The declared missing Platform/issuer SDK operations and CLI secret filter are
required by r1 finding 3. Absence of an old facade does not waive the required
new projections. Counted Roles per-row work and workspace scan are required
corrections under the read-budget ruling; neither residual has a sound measured
dispute. Preserve exact counts and RLS while correcting their existing owners.
The approximately 700 ms People residual remains separately tracked and excluded.

This second unsuccessful review primarily finds incomplete original corrections,
not fix-induced regressions or expanding expectations. Operator projection,
access-count parity and many budget assertions now converge. The next bounded
scope is the remaining query/plan corrections, explicitly required projections,
and full named Settings proof in UIPERF-PRINCIPALS-R2-finish-read-budgets-and-projections.md.

## Verification and limits

Supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-principals-r2-checks.log
ends exit 0: workspace/server Clippy, TS build, UI Svelte checks with zero
diagnostics, 173 UI tests and codegen:check. It contains no Python diagnostics
or raw focused PG/SDK journey output; those passes are reported in the task
record and were assessed against actual assertions. No fresh Docker/PG, pnpm,
mise regeneration, benchmark or broad journey suite was run in this immutable
review. Supplied evidence and source inspection are the verification basis.
The direct diff passes git diff --check.

Known py:lints/py:typecheck diagnostics concern the UNOWNED cards stub and
test_repository_declaration.py. Neither file is changed by the branch-owned
r2 patches. Those patches change the auth stub, principals binding and
test_principal_roles.py only on the Python side. The UNOWNED fixes occur in
50d501c896, an ancestor of bc8c0d1a9. No supplied diagnostic is attributable to
a PRINCIPALS r2 changed file; this does not claim a freshly passing Python gate.

HEAD and source immutability were rechecked. Only this review directory was
written; no source/tests, commits, pushes or Git configuration changed.

FIX_REQUIRED
