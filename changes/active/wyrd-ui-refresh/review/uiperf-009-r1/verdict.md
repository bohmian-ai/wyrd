# TASK-009 focused UI performance remediation review

Verdict: FIX_REQUIRED

## Immutable subject and authority

- Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-009-r1.
- Base: ea8f60ea19f586a800f8f8a9b4e098ac030947d3.
- Candidate: 8dcddef24edceffcd3caffe0650d626573310dae.
- Review range: direct `git diff ea8f60ea1 8dcddef24`; base is an ancestor. The two remediation commits change 13 files. HEAD and tracked source remained unchanged throughout review.
- Contract: SPEC-wyrd-ui-refresh, approved revision 4, REQ-031; original task: changes/active/wyrd-ui-refresh/tasks/TASK-009-expiration.md. The task's revision-3 assignment remains applicable: revision 4 removes Change Requests from other requirements and does not change REQ-031.
- Scope: close UIPERF-009-1 through UIPERF-009-3 from changes/active/wyrd-ui-refresh/review/ui-performance-audit/TASK-009.md, assess the remediation's affected consumers and invariants, and check the task's UI performance remediation evidence. This does not restart acceptance review of unchanged Forge expiration behavior.
- Governing references: root AGENTS.md; changes/spec-driven-development.md; agent_docs/maintainer-style.md; TESTING.md; architecture authority for Bifrost policy persistence, public contracts, tenancy and audit; implementation-plan.md hard rule 2 and the current maintainer ruling. The revised task-review skill from the maintainer's wyrd-ui-refresh worktree supersedes this checkout's copy.

## Independent coverage and navigation

The remediation reviewer covered prior closure, UI and CLI consumers, wire contracts, SQL, migrations, assertions, performance evidence, and affected invariants. A fresh focused validator separately checked every proposed remaining gap against source and authority. The calling role only orchestrated and reconciled these records. Separate discovery and broad specialists were omitted because this is a bounded remediation, the persistent-data boundary was covered directly, and no new lifecycle or framework was introduced. The focused validation supplied independent SQL and journey proof checks where gaps arose.

Navigation: expiration Settings loader/actions and enhanced forms → authenticated server expiration handlers → vala-sql table_expiration queries and TenantConn → registration/policy migrations. Side consumers: CLI expiration list and wyrd-spec pagination types. Proof: SQL integration, real server expiration, CLI journey, and UI page integration tests. This map establishes review scope, not proof by itself.

## Reconciled acceptance matrix

| Requirement / prior target | Implementation and proof inspected | Result |
| --- | --- | --- |
| UIPERF-009-1: one bounded joined listing per displayed page, eligibility before limit, stable continuation | wyrd-spec TableExpirationListQuery/page constants/next_cursor; server list; SQL list_expirable_page; UI cursor forwarding and links; CLI limit/cursor. SQL and HTTP cursor walks assert bounds/order/tenant and inactive exclusions; browser pins cursor forwarding. Actual access-plan inspection remains missing. | FAIL: UIPERF-009-1, evidence only |
| UIPERF-009-2: consume authoritative mutation row without reload; preserve refusal, local validation and native fallback | UI actions return TableExpirationView; enhance updates the row and applies action without invalidation. Browser counts pin enhanced success/refused set and clear with no list/layout reload. Browser-invalid zero-call and successful native fallback assertions are missing; native refusal coverage exists. | FAIL: UIPERF-009-2, evidence only |
| UIPERF-009-3: atomic locked mutation, exactly one domain statement at HTTP→SQL boundary | put/clear use locked registration CTEs; overwrite/repeated clear, missing/cross-tenant, and concurrent deactivation covered at SQL boundary. Current count assertions wrap leaf functions rather than handlers and cannot detect the original handler-level preliminary SELECT. | FAIL: UIPERF-009-3, evidence only |
| REQ-031 affected correctness, tenancy, audit and durability | Tenant-qualified reads/writes, TenantConn and forced RLS; registration lock retained through commit, repeated clear remains successful, not-found precedence maintained. Existing authorization/audit owner remains in use. No Forge, ingest, query, or cleanup behavior changed. | PASS within remediation scope |
| Contracts and proportionality | New pagination contract lives in wyrd-spec; typed handler query/error projection and Rust documentation inspected. HTTP/CLI/UI are the approved policy surfaces; no new SDK/MCP projection is required. Conventional paging, form enhancement and SQL CTEs; no cache, materialized view or framework. | PASS |
| Required before/after evidence and checks | Task table supplies requests, domain/transaction statements, sequential waves and measured route medians. Numbers agree with current source topology and SQL leaf counts, subject to the handler-level pin gap above. Supplied lint/check log ends exit 0. | PASS for stated measurement scope; count proof remains incomplete |

## SQL, waits and measurement limits

Index evidence: migrations 20260619000001_olap_minimal.sql (tenant/FQN registration uniqueness and forced RLS), 20261125009000_table_expiration_policies.sql (tenant/FQN policy primary key, registration FK and forced RLS), and 20261126009000_bifrost_tables_active_fqn.sql (active-row tenant/FQN partial index). Queries explicitly bind tenant identity; writes are unique-key bounded. Listing has cursor ordering and LIMIT, but returned-row bounds do not prove scan bounds. No demonstrated production scan defect is claimed; the missing requested plan inspection is retained under UIPERF-009-1.

Successful writes remove the preliminary PostgreSQL read wait and move the existing registration-lock acquisition inside the DML statement. Tenant binding, transaction acquisition and durable commit remain sanctioned existing waits. Refused writes retain one registration read to preserve not-found precedence. Listing remains one PostgreSQL read. No new Scribe, object-storage or Vault wait is introduced; audit staging remains asynchronous. No benchmark lane is required by this review.

The reported five-run medians are listing 6.78→4.33 ms, set-plus-list 10.60→3.79 ms and clear-plus-list 9.22→3.12 ms, with isolated PUT 4.37→3.79 ms and DELETE 5.25→3.12 ms. The stated seed is 150 datasets plus built-ins, 153 expirable rows, on repository Postgres. These are in-process server-route measurements, not full browser timings; the table says so. The temporary measurement test/raw samples are unavailable for reproduction. This limitation alone is not a retained blocker or evidence of fabrication. Unmeasured refusal/invalid-form cases are labelled honestly. Shared hook/layout costs are excluded explicitly; no finding is disputed using these medians.

The provided 173-line checks log contains workspace/server clippy, UI checks with 168 passing tests, codegen checks and related checks, ending `exit 0`. Focused SQL/server/CLI/browser executions are reported in the committed task evidence, rather than supplied as raw functional logs. Local `mise exec -- docker info` failed before reaching Docker because mise could not write its trusted-config symlink outside the writable sandbox. No dependency-backed rerun is claimed. Source inspection and supplied evidence were used as authorized. Direct remediation whitespace checking passed.

## Disposition

All three conventional implementation corrections are present, but their mandatory proof targets are only partially closed. The original human-scoped UIPERF IDs are preserved without relabeling them as newly discovered defects. Detailed validation is in findings-validation.md. This is the first focused remediation review in this directory; no two-round convergence assessment applies.

Remediation: TASK-009-R1-performance-proof.md. Complete the three narrow proof gaps; change production SQL only if the requested plan inspection demonstrates an actual defect. No source or tests were edited by review, and no commit, push or Git configuration action was performed.
