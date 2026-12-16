# UIPERF-PRINCIPALS remediation review

Verdict: FIX_REQUIRED

## Immutable subject and scope

- Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-principals-r1
- Requested comparison base: a749d7b571dd830fde0ff65a31e956c5dd9c0e4d
- Candidate: bf52bb0580b4ebd4de566f28488d24eb6fb1c4bc
- Approved contract: SPEC-wyrd-ui-refresh revision 6, changes/active/wyrd-ui-refresh/spec.md.
- Scope: UIPERF-UNOWNED-8, -9, -13 and -14 from review/ui-performance-audit/UNOWNED.md only.
- Branch-owned commits: afdca2754f8d3e09f4795b45e2f40654e5c7578d, f6b6edfb8c0270511e6ffb8dba6ae2205b1fdd63, bf52bb0580b4ebd4de566f28488d24eb6fb1c4bc, selected with git log --no-merges a749d7b57..bf52bb058 ^change/wyrd-ui-refresh.

The requested base is not an ancestor of the candidate; their merge base is ffd8dfa3a03864b2f44f0c2c8ff19f422dbe60e5. The direct requested diff was used for context, with acceptance restricted to the three own patches and their combined behavior at the candidate. Imported change-branch and UNOWNED implementation was not reviewed as new work. No source, tests or generated artifacts were changed.

No UIPERF-PRINCIPALS task/evidence section exists in the candidate. The own commits change no changes/ files. The original UIPERF-UNOWNED task still marks these four findings open. The current maintainer request and original audit settle the required behavior, so the absent implementation record is an evidence gap, not a reason to invent requirements or return BLOCKED.

## Authority and independent coverage

This review uses the revised skill at /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md, superseding this checkout's copy; root and nested AGENTS.md, changes/spec-driven-development.md, TESTING.md, agent_docs/maintainer-style.md, implementation-plan.md hard rule 2, applicable public-client authority in architecture/wyrd-design.md and security/tenancy/audit authority in architecture/wyrd-security-posture.md. The user explicitly requires parity for changed wire contracts and measured before/after evidence, and excludes benchmarks and nonconventional machinery.

Independent assignments:

- ponytail-rev: four prior findings, actual UI callers, HTTP/statement assertions, evidence strength, affected user journeys and residual People latency scope; writes findings-validation.md.
- contract-sql-rev: changed contracts and first-class client projections, persistent SQL, tenancy, indexes, authorization/audit and affected consumers; returned its boundary report for reconciliation.
- The two reviewers independently checked each other's proposed blockers. The issuer functional-test gap was corrected before retention: a real-Postgres handler test exists.
- Separate lifecycle/recovery and abstraction reviewers were omitted: these changes are read projections and pagination at existing owners, without new recovery protocols, retained shared state, caches, materialized views or frameworks. The assigned reviewers cover affected failure/refusal behavior and repository rules. The calling agent only orchestrates and records the reconciled result.

## Reconciled acceptance matrix

Paths below are relative to the repository; server means crates/wyrd/wyrd-server, SQL means crates/wyrd/wyrd-sql, UI means server/wyrd-ui.

| Existing scope | Implementation and source assessment | Assertions and execution | Result |
|---|---|---|---|
| UNOWNED-8: targeted account access; separately paged keys | SQL src/queries/auth/principal_directory.rs principal_access; server src/components/principals/access.rs principal_access; existing drawer uses principal-specific read. No tenant-wide access reconstruction on this path. | server tests/integration/pg_principal_roles.rs:1774–1905 pins one statement with 2,000 unrelated accounts. UI src/lib/ui-pages.test.ts:1376–1399 pins initial requests and two drawer reads. No supplied focused Postgres/journey execution or required measured table. | FAIL: proof incomplete; source fix present |
| UNOWNED-9: compact counts and no repeated full Settings collections | SQL access_counts; server read_access_counts; Settings layout consumes compact counts; People/Service-account layout shares role-choice data. | pg_principal_roles.rs:1102–1127 pins one counts statement. People request test covers its route, but does not cover every affected Settings initial load and interaction. No mandatory before/after evidence; new counts surface lacks client parity. | FAIL |
| UNOWNED-13: compact platform overview and bounded directories | Platform overview, workspace/admin page owners; source uses bounded keyset lists and server active count, with matching indexes. | platform_admin_e2e.rs:8412–8451 checks pages and captures overview only. Directory statement budgets and platform UI HTTP pins are missing; no representative new-order-index EXPLAIN or supplied focused execution. New overview/platform page surfaces lack required projection parity. | FAIL |
| UNOWNED-14: bounded Roles/Operator/issuer lists, SQL filtering and narrow projections | Existing owners implement cursor pages, issuer filter and member_counts flag. Roles flag/operator pages are projected through their existing client surfaces. Operator list still reads sealed ciphertext and discards it. | Role pagination/output tests exist but do not pin statement count or skipped member-count work. Operator continuation/count proof is missing. Trusted issuer real-PG handler test covers continuation, secret filtering and invalid limits, but lacks statement/plan and shipped-surface journey execution proof. | FAIL |
| Cross-surface contracts and repository invariants | Contracts are owned by wyrd-spec; supplied code generation check succeeds. Missing new client projections are retained separately from generated wire type availability. Source review found no new permission, tenancy, audit, durability or correctness regression. | Supplied lint/build/UI/codegen checks are credible for their reported boundaries; they cannot substitute for missing integration/journey proof. | FAIL: missing projections and proof |
| Conventional correction / SQL scope and indexes | Existing list/query owners; TenantConn with forced RLS for tenant data, OperatorPool for intentionally global platform reads. No new cache/materialized view/framework. Index references below. | Source establishes structural constraints, not measured plans or latency. | PASS for structure only |

SQL index references: principal binding/membership subject indexes in 20261119000000_scoped_authorization.sql:49–53,96–104; Role tenant/name identity in 20260601000001_auth.sql:49–61; Operator tenant/provider/name identity in 20261001000000_operator_connections.sql:30; issuer tenant/issuer key in 20260601000012_auth_cloud_issuers.sql:54 and filtered index in 20261126001000_settings_directory_pages.sql:12–14; live workspace cursor index in that new migration:6–8 and status index in 20260601000000_platform.sql:57–58; platform administrator/identity keys in 20260601000023_platform_identity.sql:86. These references establish available supporting indexes; no executed plan is claimed.

## Retained findings and closure

findings-validation.md records FIND-UIPERF-PRINCIPALS-1 through FIND-UIPERF-PRINCIPALS-4 once, with independent validation and correction boundaries. UIPERF-PRINCIPALS-R1-complete-projections-and-proof.md is the single bounded remediation task. Findings 8/9 are structurally improved, 13 is structurally bounded, and 14 remains incomplete. None has complete acceptance proof.

The reported approximately 700 ms People-initial residual is not retained as another defect under 8/9. The principal-list plus filter-count owner is unchanged by these three commits. Item 8 targets account access, and item 9 targets duplicated Settings collection reads; source now uses a compact shell count and a necessary filtered directory response. There is no approved numeric 700 ms threshold or candidate-bound measurement establishing this residual's cause. Further optimization of that unchanged endpoint is a separate investigation, not a prescribed redesign in this remediation. This does not waive the mandatory table or measured evidence for the scoped changes.

## Verification and limits

- Supplied /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-principals-r1-checks.log ends with exit 0. It records workspace/server Clippy, TypeScript addon build, UI Svelte checks (zero errors/warnings), 172 passing UI tests across 14 files, and codegen:check. It contains no focused real-Postgres or shipped-surface journey execution for this remediation and no required latency table. Build output references an external target directory; this is supplied evidence, not a fresh execution claim.
- Fresh mise run py:lints ::: py:typecheck could not acquire the read-only uv cache lock. Retrying with UV_CACHE_DIR=/tmp/wyrd-uiperf-review-uv failed downloading fonttools because network/DNS access was denied. No Python diagnostic or passing Python gate was obtained.
- The user-identified cards.lookup/cards.repositories stub/test failures remain assigned to UNOWNED 92a1d81fe. This branch does not change the Card stub; it does format the same principal_roles Python test file and Cards import ordering. Thus file overlap exists. No supplied Python diagnostic can establish a new scoped error, and fresh diagnostic attribution could not be reproduced here. This review neither assigns UNOWNED's known failures to PRINCIPALS nor claims independently verified Python cleanliness.
- No benchmark, load generation, broad journey suite or source-changing regeneration was run. Missing available assertions/execution are evidence gaps, not environment-only excuses for acceptance.
- This is the first scoped PRINCIPALS remediation review; no two-round convergence assessment applies.

FIX_REQUIRED
