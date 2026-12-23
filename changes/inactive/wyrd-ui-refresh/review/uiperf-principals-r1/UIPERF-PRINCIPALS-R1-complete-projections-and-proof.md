---
id: UIPERF-PRINCIPALS-R1
spec: SPEC-wyrd-ui-refresh
spec_revision: 6
status: ready
---

# Complete the scoped list projections and their performance proof

An administrator should open Settings, inspect one account, and page configuration or platform directories without population-sized payloads or repeated collection reads. Finish the existing conventional fixes and prove their request/statement budgets; do not redesign the unchanged principal directory endpoint.

## Subject and requirements

Reviewed candidate: bf52bb0580b4ebd4de566f28488d24eb6fb1c4bc. Requested comparison base: a749d7b571dd830fde0ff65a31e956c5dd9c0e4d. Own commits: afdca2754, f6b6edfb8, bf52bb058; exclude merged change/wyrd-ui-refresh and UNOWNED work as described in verdict.md.

Original requirement source: changes/active/wyrd-ui-refresh/review/ui-performance-audit/UNOWNED.md, items UIPERF-UNOWNED-8, -9, -13 and -14; original umbrella task tasks/UIPERF-UNOWNED.md. No separate PRINCIPALS task/evidence was present in the candidate. Current user instructions, implementation-plan.md hard rule 2, AGENTS.md Testing and client/wire ownership rules govern this correction. Do not create new product obligations to compensate for the missing implementation record.

Findings: FIND-UIPERF-PRINCIPALS-1, -2, -3 and -4, recorded in findings-validation.md.

## Corrections at existing owners

1. Restore reviewable implementation evidence (finding 1). Add the PRINCIPALS evidence section to the authoritative task record, identifying candidate, compared baseline, fixture/population, environment, exact commands and outcomes. Include each affected page/interaction's before/after actual HTTP requests, SQL/Bifrost statements, sequential waves and measured median latency. Distinguish data SELECTs from auth/transaction/session overhead, and measured results from source-derived counts. A source estimate or passing UI unit suite is not measured latency. Keep measurement runs focused; no benchmark or synthetic host load is authorized. Missing proof alone requires no production changes.

2. Pin remaining budgets and behavior (finding 2). Extend existing route/UI/SQL tests rather than inventing a new framework. For Settings initial loads and drawers, include the applicable parent layouts in the actual request observation; pin that lists are not fetched a second time to compute shell counts. Preserve the existing one-statement access and compact-count tests. Pin platform overview HTTP and data-statement budgets, and one bounded directory data SELECT for each continuation. Extend Roles coverage to pin one list statement and absence of correlated member-count work for member_counts=false. Exercise Operator pages beyond their limit, every continuation, row contents and one bounded statement per page. Preserve the existing real-PG issuer continuation/filter/invalid-limit test and add the missing statement-budget/plan proof. Check the new workspace/issuer indexes with representative plans. Assert user-visible results, refusals, tenant boundaries and continuation completeness, not only SQL text.

3. Project the changed contracts (finding 3). Use the canonical wyrd-spec contracts and existing shared client/platform/principals/admin owners. Complete typed client methods, re-exports and Rust/Python/TypeScript projections for new compact access counts, platform overview and changed platform/trusted-issuer page contracts; carry query options, returned pages and continuation through applicable CLI/MCP consumers. The counts/overview workflow must be usable through the mandated machine surfaces. Generated TypeScript wire interfaces alone do not provide an SDK operation. Roles/member_counts and Operator paging already have existing-surface projections: preserve these rather than reimplementing them. Regenerate at the owning generator and run codegen:check; provide rustdoc including # Errors for fallible changed items and stable WyrdError behavior.

4. Narrow Operator list SQL (finding 4). At crates/wyrd/wyrd-sql/src/queries/operator_connections.rs, stop selecting/decoding sealed secret_ciphertext on the list path. Reuse the existing redacted view contract with the minimum list-row projection. Keep full stored rows for exact retrieval/update/execution paths that actually require the sealed material. Prove listing still returns all advertised non-secret metadata and pages correctly; list SQL must omit sealed payload. Do not change public semantics or encryption/storage behavior.

## Observable closure scenarios and verification

| Existing requirement / findings | Scenario and result | Narrowest credible proof |
|---|---|---|
| UNOWNED-8; findings 1/2 | Open a populated account drawer with many unrelated accounts: targeted access remains one data SELECT, keys are separately paged, no full-tenant access reconstruction. | Preserve pg_principal_roles targeted statement test plus the existing UI drawer request pin; execute the focused real-server journey through shipped client surfaces. |
| UNOWNED-9; findings 1/2/3 | Initial People, Service accounts, Roles, Secrets, GitHub and Gateway loads use the shared compact shell counts and relevant bounded section data; no collection is read again for badges. Consumers can read the counts contract through required client surfaces. | Actual loader/layout HTTP observation; real-Postgres statement counter; focused SDK/HTTP/MCP journeys for the surfaces shipped. |
| UNOWNED-13; findings 1/2/3 | Populations larger than one directory page: overview has constant-size payload and one workspace count; workspace/admin continuation is complete and each page has one data SELECT. Suspended/deleted workspaces do not inflate active total; non-platform callers remain refused. | Existing platform_admin_e2e fixture and statement capture extended to each operation; UI HTTP pin; representative EXPLAIN for the new live workspace index; required client journeys. |
| UNOWNED-14; findings 1/2/3/4 | More than a page of Roles, Operators and mixed-auth issuers: each matching row is reachable once, each visible page is one bounded list statement; SQL filters secret issuers; role choices skip member counts; Operator list never retrieves ciphertext. | Existing real-Postgres query/handler tests and caller-facing journeys; existing list SQL projection assertion at its owner; representative filtered-issuer plan. |
| All four; finding 1 | Compare identical journeys/populations before and after, including total requests, statements and sequential waves, with reproducible medians. | Task evidence table plus focused execution results tied to the reviewed candidate; explain remaining overhead without presenting estimates as measurement. |

Find owning runners in mise.toml/TESTING.md. Use mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked with exact test selectors for the existing SQL/server tests, including --lib for inline tests and the owning integration binary where appropriate. UI request pins run in the existing ui:check lane; actual UI journeys use the existing WyrdTestServer integration lane with WYRD_UI_INTEGRATION=1 and a focused selector. Exercise public Rust, Python, TypeScript and MCP/HTTP journeys only for changed shipped surfaces, including edge/negative flows; a direct handler test does not replace a required journey. Record exact test selectors and execution results in the evidence section.

Required affected checks: Rust format/lints, ui:check, codegen:check, tenant-isolation checks for changed SQL/contracts, and Python/TypeScript binding/stub/type checks as applicable. Apply AGENTS.md Testing: use the cheapest sufficient tier for each invariant, share machinery tests at their owner, no tests that merely mirror implementation, no benchmarks or broad gate as a substitute for focused proof. If the environment blocks execution, record the exact failure and obtain valid external candidate-bound evidence; do not label missing execution PASS.

## Preserved behavior and non-goals

Keep tenant isolation, platform authorization, per-owner permissions/refusal states, permission auditing, stable errors, exact counts, bounded cursor semantics, redaction and existing credential storage unchanged. No cache, materialized view, framework, per-row request, hidden all-page traversal, source-of-truth move into the UI, new authorization bypass, or broad refactor is authorized.

The reported People-initial approximately 700 ms list/filter-count residual is a separate investigation at an unchanged owner, not a new production correction demanded here. UNOWNED's cards.lookup/cards.repositories Python failures remain with UNOWNED; do not reopen them as PRINCIPALS behavior. Do accurately report overlapping files and any new diagnostics from the changed bindings. The reviewed checkout remains immutable; implementation occurs in its own authorized task checkout, followed by a maintainer-initiated review.
