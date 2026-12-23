---
id: UIPERF-PRINCIPALS-R2
spec: SPEC-wyrd-ui-refresh
spec_revision: 6
status: ready
---

# Finish the existing read budgets, projections and page proof

Administrators and SDK consumers must be able to read the same compact counts
and bounded directories without per-row work or population-sized page scans.
Finish the remaining r1 corrections at their existing owners; preserve the
closed Operator redaction and targeted access work.

## Subject and settled scope

Base/prior candidate: bf52bb0580b4ebd4de566f28488d24eb6fb1c4bc.
Reviewed candidate: f66167adf9b4c2f01ae5d044ffb73b485d4a90e6.
Original task: changes/active/wyrd-ui-refresh/tasks/UIPERF-PRINCIPALS.md.
Predecessor: review/uiperf-principals-r1/UIPERF-PRINCIPALS-R1-complete-projections-and-proof.md.
Findings: FIND-UIPERF-PRINCIPALS-1, -2, -3 in findings-validation.md.
FIND-UIPERF-PRINCIPALS-4 is closed and requires no new production work.
Authority remains original UNOWNED-8/9/13/14, approved revision 6,
implementation-plan.md hard rule 2 and repository client/read-budget rules.

## Corrections

1. At SQL auth/roles and its server caller, compute exact counted-page member
   totals without a correlated read for every returned role. Reuse existing
   assignable-principal and holder semantics; preserve distinct membership,
   tenant scope, built-ins, ordering, cursors and exact zero/nonzero counts.
   Keep the member_counts=false choice page free of member-count work.
   One wire command alone is insufficient proof of this correction.

2. At the platform tenant query and owning RLS/policy/index boundary, make the
   first workspace page use the intended bounded indexed cursor access.
   Current evidence reports a scan/top-N over 19,002 live rows at 21,000
   workspaces, despite tenants_live_newest_first. Correct the query/planning
   cause using conventional SQL/index/policy mechanisms; preserve the exact
   operator authorization and RLS security boundary. Do not bypass RLS, weaken
   tenant checks, cache the directory or add a framework. Preserve the already
   bounded continuation and active-count semantics.

3. Complete finding 3's explicitly required new/changed operations at shared
   wyrd-client and first-class SDK projection owners: Platform overview and
   workspace/admin page operations in Python and TS; trusted-issuer filtered
   cursor page in the shared Rust client and Rust/Python/TS projections; expose
   secret_only through the existing CLI issuer list. Carry limit/after/next
   and typed contracts through callers without hidden full-page traversal.
   Add only the facade needed for these approved reads, not unrelated admin
   capabilities. Retain existing permission/refusal semantics, WyrdError,
   canonical wyrd-spec types, re-exports, authored Python stubs, generated TS
   output and rustdoc including # Errors.

4. Extend existing recording-upstream UI tests for initial GitHub and Gateway
   Settings loads with their parent layout, and Secrets initial/continuation
   behavior. Pin actual request paths/counts and no duplicate badge collections;
   keep different owner refusals observable. Preserve existing owner SQL pins
   rather than duplicating their machinery. Complete the task's before/after
   record for these whole-page journeys: HTTP, data SQL/Bifrost statements,
   sequential waves and measured median latency with comparable fixtures and
   stated measurement boundaries. Credit the existing shell/owner table;
   whole-page medians cannot be inferred by adding concurrent owner medians.

## Observable closure and narrow verification

| Finding | Closure scenario | Proof at existing owner |
|---|---|---|
| 2 | Counted Roles page with many roles and direct/provider/group overlaps returns exact totals, without per-role subplans; choice pages omit all count work. | Extend pg_principal_roles::directory_projects_names_methods_roles_and_counts and focused SQL/plan evidence; retain one data-statement/page assertion and cursor/refusal cases. |
| 2 | Representative 21,000-workspace first and continuation pages remain complete, correctly ordered and bounded by index access; suspended/deleted rows and unauthorized callers retain behavior. | Extend platform_admin_e2e::the_overview_counts_and_the_directories_page_past_the_largest_page; EXPLAIN ANALYZE both pages, cite migrations, distinguish output LIMIT from input scan bounds. |
| 3 | Each mandated SDK reads overview/directories and filtered issuer pages, follows continuation, handles invalid limit and authorization refusal. CLI secret_only excludes non-secret issuers before paging. | Focused real SDK -> WyrdTestServer + repository Postgres -> SDK journeys on changed shipped surfaces; extend existing CLI issuer tests. Reuse server/SQL proof for shared mechanics. |
| 1/2 | Initial GitHub/Gateway/Secrets and Secrets continuation issue the declared request budgets without duplicated rail reads; results/refusals remain correct. | Existing UI recording-upstream assertions plus candidate-bound focused measurements of each complete journey. Record statements/transaction/auth overhead and waves explicitly. |

Find owning lanes in mise.toml and TESTING.md. Run exact focused nextest
selectors for changed Rust tests through mise exec --
scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked, with
the existing integration binary or --lib as appropriate. Run relevant SDK
journey selectors and UI request tests, affected format/lints, codegen:check,
tenant-isolation and binding/stub/type checks. Record exact commands/results
and candidate identities. Missing runtime output alone does not demand new
production scaffolding; obtain credible execution evidence for changed claims.

Do not reopen the separately tracked People latency, UNOWNED Python failures,
unrelated pages or any additional product surfaces. No benchmark, cache,
materialized view, generic framework, compatibility alias, security bypass,
weakened test or broad refactor is authorized. A dispute of a conventional
optimization requires comparable measurements showing that target worsens
latency. This review does not authorize implementation in the review checkout.
