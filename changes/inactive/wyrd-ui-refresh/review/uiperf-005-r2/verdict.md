# TASK-005 focused UI performance remediation review, r2

FIX_REQUIRED

## Immutable subject and authority

Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-005-r2.
Base: 3956b39c8eb2146dd4f852bcab58ddf03ca5c412.
Candidate: 358f13dfc95aa4345119689d7f4cb0076df429a4.
Reviewed range: git diff 3956b39c8 358f13dfc. The base is an ancestor of the candidate. Source remained unchanged. The approved spec is revision 6, unchanged across this range (blob ed0578a551feacaa589fa0e16c027f5473281699); its Verifier amendment does not change the revision-5 Gateway obligations used by r1.

Scope is FIND-TASK-005-9 through -12 only. Requirements are the r1 verdict, validation and TASK-005-R1-bounded-pricing-and-ui-facts.md, the original UI performance audit, original TASK-005, REQ-017–019/030, and implementation-plan.md hard rule 2. The current review instructions, revised skill in the maintainer worktree, AGENTS.md and nested SQL rules, changes/spec-driven-development.md, agent_docs/maintainer-style.md, TESTING.md, and owning Gateway/security architecture govern acceptance. The explicitly invoked read-budget rule in the maintainer worktree's AGENTS.md:203–210 applies, although absent from this checkout's copy.

## Independent coverage

A fresh remediation validator checked closure, UI consumers, requests, assertions, timing evidence and affected repository rules. A separate domain specialist covered persistent SQL, forced RLS, bounds, indexes, pricing correctness and Rust contracts; the validator independently reconciled that evidence. A separate focused validation checked the retained percentile evidence gap and the budget-save measurement gap. No finding is retained solely on its discoverer's judgment. General architecture, recovery and cache specialists were omitted because the diff introduces no such owner or mechanism; affected invariants remained in the assigned review scopes.

Navigation: Gateway Overview/Controls/More and +page.server.ts → lib/gateway.ts → administration service/views.rs and service.rs → wyrd-sql queries/gateway.rs. Proof owners are gateway.test.ts, ui-pages.integration.test.ts, SQL inline pg_tests and existing pg_administration_tests. Review made no source or test changes and added no caches, materialized views or frameworks.

## Reconciled coverage matrix

| Requirement / finding | Implementation and proof | Result |
|---|---|---|
| FIND-9: bounded, tenant-separated Pricing addresses | gateway.rs:329–354 uses strict successor index seeks instead of DISTINCT over history. Inline pg test at :1301–1417 seeds 10,000 inactive versions, deployed/history-only addresses and a foreign tenant; exact pages, active selection and cursors are asserted. EXPLAIN ANALYZE runs the production query under TenantConn and requires indexed pricing access and fewer than 50 rows touched. | PASS |
| Read-budget gate for changed Pricing read | Existing pg_administration_tests.rs:2199–2205 and :2237–2253 capture one SQL statement for 200-row and 2-row pages. These two returned sizes catch per-row reads. Large-history EXPLAIN proves bounded indexed access. Required bounded union/page ordering is distinguished from an unbounded retained-history sort. | PASS |
| FIND-10: choices beyond first page | +page.server.ts:84–111 preserves cursors; More appends one bounded page without invalidation. gateway.test.ts:310–334 asserts one owner request per continuation and no eager page loop. Browser journey at ui-pages.integration.test.ts:5198 onward selects beyond 200, filters Overview to the selected deployment and persists beyond-page policy targets without __data.json reloads. | PASS |
| FIND-11: selective percentile work or measured dispute | gateway.ts:84–90 retains percentile work for unused grouping sets. New samples are credible but compare selective two-scan aggregation against retained one-scan aggregation. They do not establish that the audit's one-scan selective target worsens latency. See findings-validation.md. | FAIL: EVIDENCE_GAP |
| FIND-12: coherent enforcement facts after budget save | +page.server.ts:181–186 follows PATCH with bounded Controls GET limit=1; Controls.svelte updates quotas from the answer, with unknown state on read failure. Browser proof uses nonzero consumption, preserves facts during unsaved edits and checks the saved limit and remaining amount without page refresh. Existing PATCH returns policy only. The bounded owner read is explicitly permitted by r1 and is a conventional, proportional correction; no public contract expansion is required merely to move these facts into PATCH. | PASS for implementation |
| FIND-12: mandatory final-path performance evidence | Task evidence discloses two HTTP requests and eight Gateway statements, including post-commit warming. It omits current sequential-wave accounting and a measured median for the changed PATCH→GET path. The older 179 ms sample measures the declared historical path. See findings-validation.md. | FAIL: EVIDENCE_GAP |
| SQL tenancy/indexes and affected invariants | Migration 20260924000000_gateway_administration.sql:74, :84–90, :126–136 supplies tenant-prefixed deployment/pricing keys and forced RLS; 20261125005100_gateway_active_pricing.sql:8–10 supplies partial active-price indexes. Production views use audited TenantConn and bounded page probes. No new public contract/generated projection/error or fallible production Rust item was introduced. Changed SQL/test items have documentation. | PASS |
| Prior closed acceptance | F6, cost pinning and FIND-TASK-005-1–8 remain closed. Their owners are unchanged except the bounded listing and affected UI paths reviewed here. Recorded adjacent immutability, in-flight cost, fixed-statement and inventory checks are carried forward; no regression was found. | PASS, carried forward |

## Evidence and limits

The historical before/after table is present and explicitly bound to ea8f60ea1 and 05ea14902; its measurements remain accepted. The added r1 table improves final request/SQL accounting, but does not complete final budget-save latency/wave evidence. The percentile samples were independently corroborated from pct2.json and executed scan fragments: retained median approximately 100.8 ms, no-percentile 89.3 ms and selective split 109.6 ms, with one/one/two scans. These are valid measurements of those forms, not proof of the specified dispute. Temporary measurement SQL is not retained for equivalent-query inspection.

The supplied review-uiperf-005-r2-checks.log ends exit 0 and records successful workspace all-feature/all-target Clippy, default server Clippy, UI checks with 172 tests and codegen synchronization. Focused PostgreSQL/browser success is recorded in the task; independent source review checked the assertions and available timing artifacts. The supplied checks log itself does not contain those runtime executions. No new runtime rerun, broad suite or benchmark was performed, and no Docker/pnpm/mise denial is claimed. git diff --check passed. These limits do not turn available but inadequate measurements into blocked access.

## Disposition and convergence

FIND-TASK-005-9 and -10 close. FIND-TASK-005-11 remains an evidence gap against the original target. FIND-TASK-005-12's correctness defect closes; only mandatory performance evidence for its changed path remains. Detailed retained findings are recorded once in findings-validation.md.

This second unsuccessful round has converged on two bounded evidence obligations, not expanding product scope: substantiate the precise percentile dispute or implement the existing target, and finish current budget-save accounting/measurement. No fix-induced correctness regression or missed original defect is retained. Remediation is TASK-005-R2-performance-evidence.md. No commit, push or Git configuration change was made.
