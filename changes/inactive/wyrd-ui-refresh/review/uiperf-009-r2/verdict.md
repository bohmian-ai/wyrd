# TASK-009 focused UI performance remediation review r2

Verdict: PASS

## Immutable subject and authority

- Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-009-r2.
- Base: ea8f60ea19f586a800f8f8a9b4e098ac030947d3.
- Candidate: b29c3d5977f59228ffc4dc411740ac57ccecd2ce.
- Prior candidate: 8dcddef24edceffcd3caffe0650d626573310dae; prior review: review/uiperf-009-r1, FIX_REQUIRED.
- Reviewed ranges: direct git diff ea8f60ea1 b29c3d597 and remediation git diff 8dcddef24 b29c3d597. Base is an ancestor. The intervening merge carries review records and maintainer plan rulings; the latest production change is the policy-side cursor seek predicate. Tracked source remained immutable.
- Approved contract: SPEC-wyrd-ui-refresh revision 4, REQ-031. Revision 4 preserves TASK-009's revision-3 expiration assignment.
- Scope: UIPERF-009-1, UIPERF-009-2 and UIPERF-009-3 closure, mandatory performance proof and affected consumers/invariants. Unchanged Forge expiration acceptance is carried forward narrowly, not restarted.

Authority: current maintainer instructions, including the explicit exclusion of the successful no-JavaScript fallback journey; the revised task-review skill at /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh/.agents/skills/wyrd-task-review/SKILL.md; root AGENTS.md; changes/spec-driven-development.md; agent_docs/index.md and applicable topic guides; TESTING.md; architecture/wyrd-design.md, architecture/bifrost-design.md generic partition expiration and architecture/wyrd-security-posture.md tenancy/audit rules; implementation-plan.md hard rule 2; original TASK-009 and prior performance audit/r1 records. The duplicated audit path in the request does not exist; its canonical review/ui-performance-audit/TASK-009.md contains the specified findings and is the same source used by r1.

## Independent coverage and navigation

One fresh ponytail-rev independently covered prior closure, latest and cumulative affected source, SQL/tenant/index/lock boundaries, HTTP and browser assertions, CLI/wire consumers, measurements and repository rules. Its complete report is findings-validation.md. The calling role orchestrated and reconciled that report; it did not substitute its own discovery or validate its own findings. No new blocker was proposed, so no separate focused finding validator was needed. Additional discovery, domain, lifecycle, system and broad repository specialists were omitted because this bounded remediation introduces no new durable owner, state machine, framework or recovery path; the selected review directly covered the sensitive SQL/tenancy boundary. No applicable nested AGENTS.md adds conflicting rules.

Navigation: Settings expiration loader/actions/enhanced forms → authenticated server bifrost expiration handlers → vala-sql table_expiration queries and TenantConn → registration/policy migrations. Side consumers: CLI expiration list and wyrd-spec pagination contracts. Proof owners: SQL pg_table_expiration integration tests, real-server expiration journeys, CLI journey and ui-pages.integration.test.ts. This map describes coverage, not proof by itself.

## Reconciled acceptance matrix

| Requirement / prior target | Implementation and assertions / execution evidence | Result |
| --- | --- | --- |
| UIPERF-009-1: one bounded joined listing, eligibility before LIMIT, cursor seek and active pruning | table_expiration.rs:38–58; server expiration.rs:137; active-row index migration. SQL pagination at pg_table_expiration.rs:202 pins one statement, bounds and exact eligible traversal; HTTP expiration.rs:509 pins one statement per page; UI cursor forwarding and CLI pagination remain covered. TASK-009:643 records representative first/continuation EXPLAIN inspection and the corrected policy seek. | PASS |
| UIPERF-009-2: authoritative mutation row without reload; locally invalid input makes zero requests | expiration page actions return TableExpirationView and enhance updates only that row. ui-pages.integration.test.ts:6505 submits empty/zero inputs, asserts the exact empty request array, unchanged visible row and durable null policy. Surrounding success/refusal/clear arrays pin one mutation and no reload. Task records one focused real browser journey passing. Successful native fallback proof is excluded by current maintainer disposition. | PASS |
| UIPERF-009-3: exactly one atomic domain statement at real HTTP→SQL seam | server expiration test StatementCapture at :22 observes sqlx events inside actual handler spans; :557 asserts exactly one statement and locked CTE shape for authenticated set, overwrite, clear and repeated clear. A preliminary get_registered would count as a second statement. Leaf counts and deactivation-race proof remain. Task records three HTTP journeys and five SQL tests passing. | PASS |
| REQ-031 affected correctness, tenancy, audit and durability | Explicit tenant predicates, TenantConn and forced RLS; exact-key locked mutation; repeated-clear success; declaration/missing-table precedence; commit before response. Existing permission, tenant, refusal, persistence and deactivation tests remain applicable. No Forge/ingest/query/custody behavior changes. | PASS within focused scope |
| Repository contracts and proportionality | Pagination lives in wyrd-spec; typed query/results, existing WyrdError mapping, fallible production rustdoc Errors sections. REQ-031 excludes SDK/MCP projections; runtime OpenAPI and supplied codegen check apply. Conventional keyset paging, form enhancement and locked CTEs; no cache, materialized view or framework. | PASS |
| Required before/after table and checks | TASK-009:612 records HTTP/domain/transaction counts, waves and route medians, consistent with source and tests. Supplied 104-line log ends exit 0, with workspace/server Clippy, clean UI checks, 168 default UI tests and codegen checks. Focused runtime results are separately recorded in task evidence. | PASS with execution limits below |

## SQL and waits

The new p.fqn > cursor predicate is equivalent for matched policies: p.fqn = t.fqn and t.fqn > cursor already hold. Keeping it in the LEFT JOIN condition preserves rows without policies. It supplies an explicit policy-side seek boundary without changing results.

Index evidence: crates/vala/vala-sql/migrations/20260619000001_olap_minimal.sql:24 defines registration tenant/FQN uniqueness and forced RLS; 20261125009000_table_expiration_policies.sql:15 defines policy tenant/FQN primary key, registration FK and forced RLS; 20261126009000_bifrost_tables_active_fqn.sql:7 supplies the active-row tenant/FQN partial index. Listing is tenant-qualified, cursor-ordered and limited after eligibility; writes are tenant-qualified unique-key operations. No per-row request, page-draining loop or count query remains.

The recorded production-query EXPLAIN uses TenantConn/forced RLS, actual built-in/prefix/limit bindings and two tenants with 30,000 mixed-status datasets each. Both corrected scans seek from the cursor: registrations 101 rows/9 buffers; policies 21 rows/3 buffers. The prior continuation policy scan visited 1,736 rows/45 buffers. Reported corrected first/continuation execution is 0.209/0.202 ms, versus prior continuation 0.869 ms. Eligibility remains a residual filter; the evidence establishes the requested representative inspection, not a universal optimizer guarantee.

Wait audit: listing retains its PostgreSQL read and tenant binding/read transaction lifecycle. Successful writes remove the preliminary SELECT and move the registration-lock wait inside the one DML statement. Existing tenant binding/BEGIN and durable COMMIT remain sanctioned boundaries; declaration refusals retain a registration lookup to preserve not-found precedence. Enhancement removes the subsequent listing/layout reload. No synchronous Scribe persistence, object-store, Oracle or Vault wait is added or moved; existing audit staging stays nonblocking.

## Measurement and execution limits

The five-run route medians remain listing 6.78→4.33 ms, set-plus-list→set 10.60→3.79 ms and clear-plus-list→clear 9.22→3.12 ms. Isolated PUT is 4.37→3.79 ms and DELETE 5.25→3.12 ms. Those initial-remediation measurements use 153 expirable rows and exclude unchanged authentication/layout costs; they are not full browser timings or fresh candidate route measurements. The later representative EXPLAIN separately measures the cursor correction. Temporary harnesses, raw samples and full plans are unavailable here; the committed concrete inspection record is internally consistent with source and assertions. No finding is disputed using measurements.

The user-designated /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-009-r2-checks.log contains no embedded candidate hash and is accepted as supplied implementer evidence, not an independently hash-bound run. Its 168 default UI tests do not include the gated real browser journey; that passing journey and focused HTTP/SQL runs are recorded separately in TASK-009's r1 remediation section. Earlier CLI evidence remains applicable to unchanged CLI code.

Local mise tasks discovery succeeded, but mise exec -- docker info failed before Docker: mise could not create its trusted-config symlink under the read-only /home/thorrester/.local/state/mise directory. No dependency-backed rerun is claimed. This review relies on supplied/committed execution evidence plus independent source inspection as authorized. Cumulative git diff --check passed. No benchmark was requested or required.

## Disposition

All three prior evidence gaps are closed within the revised performance scope. Plan inspection found and corrected a conventional policy-side seek inefficiency; the invalid-input and HTTP-seam assertions now protect their actual targets. No validated blocking finding or remediation task remains. This round converges on the existing findings without adding expectations. Only the two r2 review records were written; no source/tests, commit, push or Git configuration changes were made.
