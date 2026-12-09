# UIPERF-PRINCIPALS remediation validation

Verdict: FIX_REQUIRED.

Candidate: bf52bb0580b4ebd4de566f28488d24eb6fb1c4bc. Requested comparison base: a749d7b571dd830fde0ff65a31e956c5dd9c0e4d. The base is not an ancestor of the candidate; their merge base is ffd8dfa3a03864b2f44f0c2c8ff19f422dbe60e5. The review uses the requested direct comparison for context and the patches of afdca2754, f6b6edfb8 and bf52bb058 for ownership, selected by `git log --no-merges a749d7b57..bf52bb058 ^change/wyrd-ui-refresh`. Merged change-branch and UIPERF-UNOWNED work is excluded from findings.

Authority: SPEC-wyrd-ui-refresh revision 6, approved; implementation-plan.md hard rule 2; the current review instruction; root AGENTS.md, its Testing rule, applicable Python/TypeScript/SQL directory instructions; architecture/wyrd-design.md Client model and architecture/wyrd-security-posture.md Postgres tenant binding; the maintainer's revised wyrd-task-review skill and wyrd-ui product boundary. Original closure targets are UIPERF-UNOWNED-8, -9, -13 and -14 in review/ui-performance-audit/UNOWNED.md. No additional product requirements are inferred.

No UIPERF-PRINCIPALS task or evidence section exists in the candidate. The three owned commits change no file under changes/. The existing tasks/UIPERF-UNOWNED.md:58–64 still lists all four assigned items as open. The current instruction and audit provide settled scope, so the missing implementation record is an evidence gap rather than missing behavioral authority.

Independent review checked the closure implementation and assertions, and separately checked the SQL/contract boundary. The four retained groups below were source-checked independently; proof-gap reconciliation corrected the issuer test assessment to recognize its real Postgres handler test. There is no self-validated new blocker. Reviewer assignments and the single reconciled requirement matrix are recorded in verdict.md.

## Validated findings

### FIND-UIPERF-PRINCIPALS-1 — Required performance evidence is absent

Classification: EVIDENCE_GAP. Validation: CONFIRMED.

Requirement: the current review instruction requires the UIPERF-PRINCIPALS evidence section's before/after table of HTTP requests, SQL/Bifrost statements, sequential waves and measured median latency; hard rule 2 requires a page-to-query evidence record. The audit requires actual request/statement counts with overhead classified.

Location: changes/active/wyrd-ui-refresh/tasks/; tasks/UIPERF-UNOWNED.md:58–64. `git show --format= --name-only afdca2754 f6b6edfb8 bf52bb058 -- changes/` returns no paths. No candidate task section supplies measurements for these four findings. The supplied checks log contains no latency measurements or focused Postgres/SDK/browser-journey executions.

Scenario: a maintainer reviews the optimized account drawer, Settings initial loads, platform overview/directories and Roles/Secrets pages. Expected: a reproducible, candidate-bound comparison demonstrates the specified budgets and improved latency. Actual: the mandatory table, measurement method/results and executed behavioral evidence are absent. A temporary probe existed at an intermediate commit and was removed; its source is not execution or median evidence. The supplied approximate People latency is not a candidate-bound measurement record.

Consequence: neither the latency claim nor a measured dispute of an audit target can be accepted. Source-derived budgets and passing build checks do not supply the missing measurements.

Smallest correction: append the scoped implementation/evidence record to the existing change packet; identify before/after commits, fixture population, timing boundary, warm-up/sample count and medians, and record all four table columns for affected initial loads and interactions. Separate data statements from transaction/session/authentication overhead and Bifrost work; label zero Bifrost work where applicable. Record valid focused test executions and their actual assertions. Do not invent measurements or add a benchmark, cache or framework. This finding alone does not require production changes.

### FIND-UIPERF-PRINCIPALS-2 — Required request/statement and continuation assertions are incomplete

Classification: EVIDENCE_GAP. Validation: CONFIRMED, with issuer coverage revised to credit the real Postgres test.

Requirement: UIPERF-UNOWNED-9, -13 and -14 regression targets and Verification required before closing; current instruction to verify tests actually assert each target; AGENTS.md Testing rule. The required proof concerns observed budgets and supported continuations, not a test's name.

Locations and existing proof:

- UI src/lib/ui-pages.test.ts:1376–1399 records actual browserSession.api paths for People shell/list/drawer. It establishes four initial domain requests and two drawer requests when the loaders are invoked directly. It does not exercise real SvelteKit navigation or record initial loads for Service accounts, Roles, GitHub and Gateway, which -9 explicitly names.
- wyrd-server/tests/integration/pg_principal_roles.rs:851 installs capture for auth.access.counts only; :1102–1110 asserts one counts statement. Its :1129–1150 limit-one Roles traversal asserts returned names, absent member_count and invalid limits. It does not capture the Roles handler's statements or assert that member-count SQL work is skipped. An omitted response field alone cannot establish that performance property.
- wyrd-server/tests/integration/platform_admin_e2e.rs:8451 captures platform.overview only; :8503–8509 asserts one tenant count statement. The directory helper at :8414–8438 checks returned rows and continuation, but no directory statement count. The >200-row fixture and deleted/suspended assertions are useful functional proof, not one-SELECT-per-page proof. There is no new platform UI HTTP pin or representative EXPLAIN evidence for the new workspace ordering index.
- wyrd-server/tests/integration/pg_operator_connection_routes.rs:485–494 adapts the existing three-row result to the page envelope; wyrd-sql/tests/integration/pg_operator_connections.rs:119 and :146 adapt default-page calls. Neither supplies an over-page fixture, traversal/continuation assertion or statement budget.
- wyrd-server/src/components/admin/routes.rs:2352–2445 is a real PgFixture handler test: three issuers, limit-one traversal, both secret authentication variants, public-key exclusion and invalid limits. Credit that coverage. It does not capture SQL count, exercise authenticated WyrdTestServer routing or prove the new partial index's execution plan. The UI Secrets test at src/lib/ui-pages.test.ts:1401–1424 checks refusal/display results without pinning all request paths/counts or continuation.

Scenario: add a hidden second directory/list query, compute Role member counts then drop the field, break Operator continuation after the first page, or accidentally duplicate a non-People shell collection read. Those supported-use regressions can pass the relevant existing tests. Output bounds and correct results do not establish the required statement budget.

Smallest correction: extend existing owner tests with actual handler SQL capture and page-boundary assertions; add recording-upstream checks for the named Settings and platform loads and continuations. Reuse the existing capture/fixture owners and preserve useful current assertions. Add the missing Operator over-page traversal and focused SDK-to-WyrdTestServer journeys for changed shipped capabilities at the repository-required boundary. Provide representative EXPLAIN evidence for the new ordered workspace page and filtered issuer page, citing the migration. Do not duplicate owner SQL proofs in every caller, add broad suites, or demand production changes merely to satisfy this evidence gap. Execution evidence belongs to finding 1; assertion completeness belongs here.

### FIND-UIPERF-PRINCIPALS-3 — New read contracts are not projected across the required surfaces

Classification: MISSING. Validation: CONFIRMED, narrowed to this branch's new/changed contracts rather than preexisting unrelated capabilities.

Requirement: the current instruction explicitly requires the wire changes, including /v1/access/counts and the trusted-issuer page, to be projected on every surface and regenerated. AGENTS.md Client/server and Agent-first rules, architecture/wyrd-design.md:334–359 and wyrd-ui Product boundary require server behavior through the shared client and first-class SDKs. Generated wire types are not executable client methods.

Locations: wyrd-spec/src/auth/access.rs:217–232 defines AccessCounts; wyrd-server/src/components/principals/access.rs:146–193 implements it; UI Settings +layout.server.ts:14 consumes it. However shared/wyrd-client/src/principals/handle.rs has no counts method and principals/mod.rs:20–31 does not re-export AccessCounts; the Python/TypeScript public/binding facades and CLI/MCP do not expose this new read. TrustedIssuerQuery/TrustedIssuerPage in wyrd-spec/src/auth/admin.rs:140–173 reach HTTP and the adapted existing CLI, but no shared Rust client facade or Python/TypeScript SDK method exposes the new paging/filter contract. PlatformOverview in wyrd-spec/src/auth/tenant_admin.rs reaches HTTP/UI but has no shared Platform method/re-export; the changed platform list query contracts are only projected into the Rust Platform facade, not the Python/TypeScript facades.

Scenario: an SDK consumer or agent needs the same compact totals, filtered trusted-issuer page or bounded platform directory/overview used by the UI. Expected: the required public surfaces accept the new query and return its typed page/count contract through wyrd-client. Actual: these new contracts are available only on a subset of surfaces; generating their TypeScript wire declarations does not make the reads callable.

The paged Roles/member_counts and Operator connection contracts do have Rust/Python/TypeScript projections, with existing CLI/MCP adaptations. They are not reported as missing. No change to unrelated preexisting Platform or issuer features is required by this finding.

Smallest correction: complete only the new/changed contracts at the existing shared client owners and their public projections, preserving permission/error/cursor semantics and required tool-scope rules. Re-export the owned contracts, author Python stubs, regenerate generated declarations, and verify focused supported/refused/continuation journeys on the shipped surfaces. Keep durable behavior on the server and transport in wyrd-client; no alternate transport, compatibility alias or new framework.

### FIND-UIPERF-PRINCIPALS-4 — Redacted Operator list still reads sealed credentials

Classification: INCORRECT. Validation: CONFIRMED.

Requirement: UIPERF-UNOWNED-14 explicitly requires narrow redacted list projections and no unused sealed/large columns. This is the original scoped performance defect, not hypothetical secret disclosure.

Location: wyrd-sql/src/queries/operator_connections.rs:26–30 includes secret_ciphertext and secret_version in columns!(); the changed LIST_SQL at :50–59 embeds that full projection. list_connections at :178–188 decodes StoredConnection, including the sealed envelope. wyrd-server/src/components/operators/service.rs:186–193 then discards it by mapping each row to row.view.

Scenario: an administrator opens a populated Secrets Operator page or requests an Operator page through a client. Expected: one bounded SQL read transfers only redacted view fields. Actual: PostgreSQL also transfers each returned row's sealed secret and version, allocates/decodes them, then the service discards them. Pagination limits rows but does not close the mandated projection defect.

Consequence: unnecessary credential-envelope transfer and decoding remain on every list page. No plaintext exposure or tenancy bypass is alleged.

Smallest correction: narrow the existing SQL list projection/row to the redacted OperatorConnectionView fields and keep full stored rows for the existing get/find/mutation/delivery owners that require them. Add an owner-level assertion on the executed list projection and retain redaction, exact ordering, continuation and refusal behavior. Do not remove TrustedIssuerView's public mapping fields merely because the UI itself uses fewer fields; that would be a separate contract change.

## Reconciliation and verification limits

People's approximately 700 ms initial residual is not a separate retained blocker for items 8/9. Item 8 targets the selected account's access query, now a targeted SELECT. Item 9 targets shell duplicate collections/count-list overfetch, now one compact shell read without duplicate collection requests. The necessary People list plus filter-count handler remains unchanged by the three owned commits; its latency alone does not prove either target unclosed or authorize a new query redesign. The compact shell aggregate and filtered page counts can overlap in the unfiltered case, but the audit permits one counts projection for missing rail figures. Record measured timings under finding 1; any further directory-query latency investigation is separate scope, unless a measured dispute or specific regression changes the evidence.

Source supports the conventional implementation choices: no new cache, materialized view or framework. Tenant reads use TenantConn/RLS; intentional global platform reads use OperatorPool. Existing permission decisions and best-effort audit staging remain on the affected paths. No additional source-backed correctness, tenancy, audit or durability regression was established. Functional acceptance still lacks the required execution proof.

Index correspondence: targeted account binding/membership reads use 20261119000000_scoped_authorization.sql:49–53,96–104; Roles tenant/name identity uses 20260601000001_auth.sql:49–61; Operator order uses 20261001000000_operator_connections.sql:30; issuer identity uses 20260601000012_auth_cloud_issuers.sql:54 and secret filtering gains 20261126001000_settings_directory_pages.sql:12–14; workspaces gain its live newest-first index at :6–8, with existing active-count index in 20260601000000_platform.sql:57–58; administrators/identity use the primary keys in 20260601000023_platform_identity.sql, including :86. These establish available index correspondence, not measured execution plans.

Supplied check log: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-principals-r1-checks.log ends exit 0. It records Rust clippy, TS build, ui:check (172 unit tests, zero Svelte diagnostics) and codegen:check. It does not record focused Postgres, Python/TS/Rust SDK journeys or browser integration execution. Fresh Python checks could not run: first the uv cache was read-only, then the /tmp-cache retry could not download fonttools==4.63.0 because DNS/network access was denied. This is an execution limit, not a new Python diagnostic.

The supplied known Python lookup/repositories failures remain assigned to UNOWNED. Source attribution shows bf52bb058 changes the existing lookup test only by formatting and does not touch its cards .pyi contract; 92a1d81fe introduced that test. There is same-file overlap in test_principal_roles.py, so a claim that all diagnostic files are untouched would be false. No fresh diagnostic output was available to independently confirm every failing line; that limitation is not used as a new scoped blocker.

Candidate identity and clean source status were rechecked during review. Only review records were written. No benchmark, implementation, source/test change, commit, push or git configuration was performed.
