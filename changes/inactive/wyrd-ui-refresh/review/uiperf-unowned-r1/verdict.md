# UIPERF-UNOWNED focused remediation review

FIX_REQUIRED

## Immutable subject and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-unowned-r1`.
- Base: `ea8f60ea19f586a800f8f8a9b4e098ac030947d3`.
- Candidate: `a749d7b571dd830fde0ff65a31e956c5dd9c0e4d`, detached.
- Remediation range: `git diff ea8f60ea1 a749d7b57`.
- Approved spec: SPEC-wyrd-ui-refresh revision 4, `changes/active/wyrd-ui-refresh/spec.md`;
  last spec commit `7ac804408b8c96edbe75bfbaf6215ec7709a422f`.
- Original task/evidence: `changes/active/wyrd-ui-refresh/tasks/UIPERF-UNOWNED.md`,
  especially “UI performance remediation.”
- Prior findings: `changes/active/wyrd-ui-refresh/review/ui-performance-audit/UNOWNED.md`.
  The supplied path duplicated the directory; the existing audit is unambiguous.
- Review procedure: maintainer's revised skill at
  `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md`,
  superseding this checkout's copy.

Applicable authority includes root and SQL/SDK/docs AGENTS.md, the workflow and
maintainer-style guides, TESTING.md, the Card and Repository owners in
architecture/wyrd-design.md, resource visibility and tenant binding in
architecture/wyrd-security-posture.md, and the existing audit outbox contract.
The maintainer's explicit performance ruling and implementation-plan.md hard
rule 2 govern bounded requests/statements and evidence. The new lookup and
Repository read surfaces are explicitly included by the review request.

## Scope and independent coverage

This review checks closure of UIPERF-UNOWNED-1, -2, -7, -11 and -15 and affected
lookup/repositories contracts on HTTP, Rust, Python, TypeScript and MCP.
Findings -3, -4, -5 and -12 belong to verification; -8, -9, -13 and -14 to
principals/platform; -6 and -10 to TASK-001; -16 to TASK-002. They were not
raised or reopened here.

The orchestrator coordinated and consolidated reports without acting as a
source reviewer. Fresh independent roles supplied these boundaries:

- Remediation closure reviewer: assigned five prior findings, UI consumers,
  performance/assertion evidence, shipped language projections and journeys,
  and remaining repository-rule coverage.
- Domain specialist: new persistent SQL, tenant capabilities/RLS, indexes,
  scoped authorization, audit, errors and SQL contract behavior. Separate
  expertise was selected because the remediation adds durable read surfaces.
- Focused validator: independently checked the proposed relation cutoff,
  missing displayed-row labels, mandatory latency evidence and MCP negative
  proof against their authorities and consumers.
- Security validator: independently checked proposed inbound visibility and
  GitHub connection-permission concerns; confirmed the former and rejected
  the latter against the narrower Repository owner.

Separate lifecycle/recovery, broad repository and abstraction specialists were
omitted: no new write/recovery protocol, service topology, cache or framework
is introduced. The closure reviewer and SQL specialist retained those
applicable rules. Specialist evidence and independent validation are
consolidated in the two permitted reports rather than extra report files.

Navigation: wyrd-spec registry/lookup.rs → shared client cards/handle.rs →
server components/cards/lookup.rs and mcp/cards.rs → SQL queries/cards/lookup.rs;
Python state bindings and authored stubs; TypeScript native/public/generated
projections; UI cards.ts/repositories.ts/verifier.ts and server/profile.ts,
route loaders and shared support; SQL inline pg tests, SDK principal_roles and
repository_declaration journeys, MCP github journeys and UI library/page tests.
CodeGraph was consulted before source tracing.

## Reconciled acceptance matrix

UI paths below are relative to `crates/wyrd/wyrd-server/wyrd-ui`.

| Assigned requirement | Implementation and assertions/execution evidence | Result |
|---|---|---|
| UNOWNED-1: replace Repository per-family/version reads with connection plus one bounded projection | repositories.ts:137–171,289–295,321–334; ui-library.test.ts:3716 onward pins connection/projection operations. SQL lookup.rs:675–980 pins one SELECT, selected older versions, filters, undeclared existence, total and continuation across 500 families. Task records actual 50-family HTTP measurements, SQL and all SDK/MCP/UI journeys. | PASS for assigned structural fix; global performance-proof limits below remain explicit |
| UNOWNED-2: one bounded related page, no cutoff errors, exact pins and scoped rows | cards.ts:173–200,278–284,337–351; verifier.ts:272–284; SQL lookup.rs:132–139. Tests cover 0/1/50/51/duplicate edges but omit continuation/replacement cutoff and high inbound degree. | FAIL: FIND-UIPERF-UNOWNED-1; visibility also fails FIND-UIPERF-UNOWNED-3 |
| UNOWNED-7: one inventory continuation read, opaque cursor, no page replay | cards.ts:129–148; ui-library.test.ts:2256–2267,2280–2305 pins one operation per page, cursor URL and filter reset. Task records measured page-2 HTTP reduction 2→1 and median 12.7→5.5 ms. | PASS |
| UNOWNED-11: one lookup of the distinct Verifiers actually displayed | PR and activity loaders use returned row UIDs; Verify support.ts:35–47 only uses capped discovery leaders, separate from visible list. Existing >200 unrelated registrations integration test does not cross facet rank limits. | FAIL: FIND-UIPERF-UNOWNED-2 |
| UNOWNED-15: one request-local profile read/snapshot for layout and Account | server/profile.ts:14–19; shared layout and Account callers. ui-pages.test.ts:1353–1372 composes concurrent loads and asserts one /principals/me plus identical snapshot. No cross-request cache. | PASS for behavior; latency proof is covered by FIND-UIPERF-UNOWNED-4 |
| Lookup ownership, typed shared errors, combined 1000-entry limit | wyrd-spec/src/registry/lookup.rs:1–169; server components/cards/lookup.rs:102–109; existing derived RegistryListLimitOutOfRange error; typed HTTP and shared MCP owners. Thin Rust client, Python registrations/exports/stubs and TypeScript projections exist. Changed principal fallible methods have # Errors. | PASS structurally; MCP error proof fails separately |
| One tenant-bound lookup statement and index access | SQL takes TenantConn; caller tenant bound at server lookup.rs:113 and284; commits122/286. Lookup plan test622–664 checks identity and primary-key indexes/no Card Seq Scan with20,000 Cards,600 refs,50 UIDs. Repository statement-count/paging tests675–980. | PASS for checked structure/counts; no measured Repository EXPLAIN is claimed |
| Resource visibility and cards:read authorization/audit | Shared authorize_card_objects/audit owner; empty lookup still authorizes/audits. Returned targets scoped, but inbound sources bypass visibility. | FAIL: FIND-UIPERF-UNOWNED-3; no cross-tenant defect found |
| Real journeys on Rust, Python, TypeScript and HTTP/MCP | Rust principal_roles.rs:1609 and repository_declaration.rs:307; Python test_principal_roles.py:495 and test_repository_declaration.py:134; matching TypeScript tests; MCP github.rs:319–365. Task records successful real-server executions. MCP overflow accepts any error and lacks lookup-specific scoped/no-read assertions. | FAIL: FIND-UIPERF-UNOWNED-5 |
| Required before/after requests, statements, waves and measured median latency | Task table84–104 includes internally consistent raw medians for Repository index89.7→6.0ms, GitHub106.3→12.2ms, Declare87.4→8.3ms and page2 inventory12.7→5.5ms. Related panels, labels and Account remain unmeasured; Agent Prompts lacks its measured row. | FAIL: FIND-UIPERF-UNOWNED-4 |
| Conventional correction, no correctness/durability/audit regression or new framework | Ordinary SQL projections and existing SDK/authorization/audit paths; profile promise lives only on request locals. No cache, materialized view, new coordination protocol or durable write is introduced. Concrete correctness/security failures are retained above. | FAIL only for referenced findings; no additional durable-state regression identified |
| Generated projections and lint/check evidence | Supplied log ends exit0: workspace/server Clippy, TypeScript build, UI170 tests and codegen parity. Task records focused SQL/SDK/MCP/UI journey passes. | PASS for available checks; local execution limits below |

The reviewed permanent UI pins mostly assert executor operation arrays rather
than instrumented HTTP. The direct Node SDK mapping and task's actual HTTP
measurements corroborate the bounded common-case call claims; they do not
establish relation pagination or full label coverage. The SQL statement tests
are real Postgres seams, not request-name assertions. The task's latency
samples have consistent medians; their incomplete coverage is retained as an
evidence gap, not rejected as fabricated measurements.

## SQL, waits and invariant assessment

Migration evidence for existing indexes and isolation:

- `20261024000000_flat_card_identity.sql:16–18`: live Card tenant/kind/name/version identity.
- `20260601000006_cards.sql`: Card primary key, tenant/kind index69–70 and forced RLS103–113.
- `20260601000014_card_declaration_operations.sql:85`: tenant/UID uniqueness.
- `20260601000018_card_relationships.sql:19–49`: tenant-qualified relationships,
  forced RLS and `(data_tenant_id,target_uid)` target index.
- `20261110000000_github_installations.sql:24–52`: tenant singleton PK and forced RLS.
- `20261111000002_repository_cards.sql:31–33`: selected-family uniqueness.

These are under `crates/wyrd/wyrd-sql/migrations`. No new migration is added.
Exact identity/UID probes are index-backed; Repository aggregation uses the
existing family/selection/connection/binding owners, with bounded output and
exact count/version semantics. Its one-statement tests do not prove a measured
query plan, and none is claimed. Nested inbound aggregation remains unbounded
under FIND-UIPERF-UNOWNED-1.

The new read paths wait for tenant connection acquire/begin/bind, one data
SELECT, and commit. These replace repeated read/hydration waits using the
existing sanctioned TenantConn path. Audit stages through the existing
nonblocking process outbox; no synchronous Scribe, object-storage or Vault wait
is added. No Card blob hydration occurs on either new projection. Lookup
empty input still goes through permission/audit before skipping SQL.
Permissions block; audit failure remains nonblocking. Bifrost statement
producers are unchanged; label acquisition changes registry reads and scheduling.

The proposed restriction on declared Repository full_name/readiness was
independently rejected: the narrower owner permits derived Card status and
restricts undeclared inventory separately. It creates no remediation work.

## Verification limits and disposition

Checks evidence:
`/home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-unowned-r1-checks.log`
ends `exit 0`; it includes Clippy, TypeScript build, UI checks and codegen.
Focused database and SDK/MCP/UI runtime results are recorded in the candidate's
task evidence, not independently rerun here. Local mise execution fails before
pnpm/Docker invocation because it cannot create a trust symlink beneath the
read-only `/home/thorrester/.local/state/mise/trusted-configs` directory.
The maintainer explicitly permits reliance on source and supplied evidence.
Python lint/typecheck and dedicated N-API-check execution were not found in the
provided log and remain disclosed limits. No benchmark or broad gate was run.

Read-only diff whitespace validation also reports a trailing blank line in the
task evidence; it is not retained as a behavioral blocker. Source and tests
were not changed. HEAD was rechecked as the stated candidate, and only this
review directory contains review writes. No commit, push or git config ran.

Prior closure: -1, -7 and the behavioral portion of -15 are accepted; -2 and
-11 remain incomplete. Five retained findings are detailed once in
findings-validation.md. The new visibility issue is a missed invariant of the
new read contract; MCP and latency items are evidence gaps, not invented
production defects. This first named review round does not establish two
unsuccessful remediation rounds, so no round-limit/convergence ruling applies.

Return one cohesive remediation task:
`changes/active/wyrd-ui-refresh/review/uiperf-unowned-r1/UIPERF-UNOWNED-R1-close-bounded-reads.md`.
Acceptance requires closure of FIND-UIPERF-UNOWNED-1 through -5 on a new immutable
candidate. Review has not implemented, merged or completed the change packet.
