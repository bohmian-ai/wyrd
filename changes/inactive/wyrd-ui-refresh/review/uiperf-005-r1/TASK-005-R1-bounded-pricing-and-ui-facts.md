---
id: TASK-005-R1
status: ready
spec: SPEC-wyrd-ui-refresh
spec_revision: 5
original_task: TASK-005-gateway.md
findings: [FIND-TASK-005-9, FIND-TASK-005-10, FIND-TASK-005-11, FIND-TASK-005-12]
---

# Finish bounded Gateway reads and coherent saves

## Subject and outcome

Reviewed base c76e32a839ecbeb143a008643963148abf5ad9a8; candidate a4504099ea84a5847f8fee5ceaca6156fd41e449. Original task: changes/active/wyrd-ui-refresh/tasks/TASK-005-gateway.md. Approved spec revision 5, especially REQ-018/019; current performance review instructions and implementation-plan.md hard rules 1–2 govern these corrections. Detailed validated evidence is recorded once in findings-validation.md in this directory.

An administrator can inspect Pricing without work proportional to retained version history, choose any permitted deployment/principal through bounded interactions, and save a budget without seeing the preceding configuration's facts presented as current. Overview must also close the audit's selective-percentile requirement or substantiate the precise dispute with measurements.

This is one bounded remediation at existing SQL, BFF and Svelte owners. It does not authorize caches, materialized views, new catalogs/frameworks, benchmark infrastructure, a TASK-010 cache redesign or changes to settled pricing semantics. Implementer owns private helpers, signatures and fixtures. Preserve other contributors' changes.

## Correction boundaries and observable closure

### FIND-TASK-005-9 — bounded model enumeration

Diagnosed gap: PRICING_VIEW_SQL in crates/wyrd/wyrd-sql/src/queries/gateway.rs:337-341 applies DISTINCT and LIMIT to retained version entries. A tenant with one inactive-only model and many versions still traverses that history on an ordinary Pricing load. The current one-statement and 200-result assertions do not bound work within the statement. This leaves UIPERF-005-3 and hard rule 2 incomplete.

Correct the existing pricing listing query to seek successive distinct addresses through the existing tenant-prefixed indexes, with work bounded by the requested address page rather than versions per address. Preserve the union with deployed models, inactive-only models, exact in-force selection, tenant isolation, stable order and after/next semantics. Reuse the existing single-statement view and migrations' index owners; no new persistent model directory is needed.

Closure scenario: seed highly skewed retained history for an inactive-only model together with other deployed/history-only model addresses and a neighbor tenant. Read first and subsequent Pricing pages. Assert exact ordered model membership and cursors, in-force prices and tenant separation. Keep one HTTP view call and one domain SQL statement. Use focused PostgreSQL executed-plan/work evidence to demonstrate that growing versions for one address does not cause the listing to consume that entire history; do not treat LIMIT or statement count as that proof. This is focused query verification, not a benchmark.

### FIND-TASK-005-10 — reachable bounded selector pages

Diagnosed gap: Gateway +page.server.ts discards Overview/Controls deployment cursors and principal choice next. Overview.svelte and Controls.svelte expose only the first 200 plus already selected/stored entries. With 201 permitted choices an administrator cannot select a new last-page deployment or principal. The task's disclosed Overview limit has no approved mock/spec exception; UIPERF-005-8 requires bounded choice interactions.

Consume existing bounded choice paging through the BFF and corresponding selectors, using continuation/search as supported by the owner. Preserve selected deployment URL state, stored-subject ID batch resolution, tenant permissions and typed errors. Do not fetch every page during initial load, issue per-row requests, or add client sorting/meaning.

Closure scenarios: with at least 201 deployments, select the final deployment in Overview through rendered controls and assert the resulting analytics filter and retained selection. With at least 201 assignable principals and deployments, create a new policy for choices beyond page one through Controls and read back the saved targets. Preserve suspended/hidden/foreign choice rules and existing stored-choice labeling. Pin a bounded page request per continuation/search interaction and unchanged initial request bounds. Extend the existing production BFF/browser journey for actual selection and policy creation; use the existing loader tests for precise operation-count assertions.

### FIND-TASK-005-11 — close the precise percentile dispute

Diagnosed gap: gateway.ts:84-90 still computes both percentile aggregates for grouping sets whose percentile results are unused. The task's one-versus-two scan evidence and whole-page historical medians do not show that the audit's one-scan selective-percentile target worsens latency. Overall timing samples are accepted; do not replace or erase them.

Either perform only the displayed groups' percentile work using a conventional query at the existing Overview owner, or supply a targeted measured latency comparison that supports retaining this precise additional work under the maintainer's dispute rule. Preserve one logical source scan, exact decimal costs, interpolated percentiles, call counts despite multiple usage entries, refused/failed/empty usage behavior, deployment pruning, separate currencies and empty bucket gaps. No approximation or new framework is authorized.

Closure evidence: inspect and pin the executed query/plan and existing functional aggregates. If disputing, compare the one-scan selective target with the retained query under the same declared fixture and method, record samples and median latency plus request/statement/wave counts, and explain the result. Measuring only the old two-scan implementation does not answer the dispute. A focused timing comparison satisfies this review request; no benchmark lane or new benchmark is required.

### FIND-TASK-005-12 — coherent budget facts after save

Diagnosed gap: Controls.svelte:105-112 updates stored/draft sections with invalidateAll false but leaves data.quotas untouched. enforced matches old quota facts by subject/period. After saving a budget amount from 100 to 200 at consumption 20, the saved row can show amount 200 beside Limit 100 and 80 left. A timestamp does not disclose the known obsolete configuration. This regresses REQ-018 while implementing no page refresh.

At the existing mutation-response/card owner, reconcile affected facts with enforcement-owned values or explicitly mark the obsolete facts unknown. A bounded owner read is permissible where needed; keep the fewest necessary requests, and do not restore full-page/layout invalidation or compute durable budget semantics in the browser. Preserve the rule that unsaved draft edits do not change enforcement facts.

Closure scenario: use a real server with an existing same-subject/same-period budget and nonzero known usage. Load it, change the amount and save. Assert the saved amount and owner-current facts or explicit unknown state, with no previous limit/allowance represented as current and no __data.json page reload. Also assert the unsaved edit still leaves current enforcement facts intact. Extend the existing browser journey and loader operation-count assertions at the cheapest boundary for each claim.

## Verification and evidence

Use repository mise tasks; inspect their current definitions before running. Reuse the current tests rather than duplicating shared machinery. Focused existing selectors include:

- mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=components::gateway::pg_administration_tests::gateway_views_and_section_writes_cost_fixed_statements)'
- mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=components::gateway::pg_administration_tests::gateway_governance_retains_referenced_pricing)'
- mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=components::gateway::pg_invocation_tests::a_price_change_values_only_calls_admitted_after_it)'

For changed browser scenarios reuse TASK-005's BJ lifecycle and ui-pages.integration.test.ts Gateway selection. Use mise run ui:check for the affected UI checks; mise run fmt and the relevant lint checks; mise run check:tenant-isolation for changed SQL; mise run codegen:check if a contract/projection changes. Register exact selectors for any new focused assertions in the task evidence. No broad journey suite or gate aggregate is requested at task remediation.

Preserve the accepted F6 assertions (legacy entry bytes, insert-only version contents, stable conflicting-resend WyrdError, active-only retirement, original in-flight cost/version), and the separate answered/refused recording and peer timing fixes. Do not weaken these to close performance findings. Run a focused adjacent check only when a correction affects that path.

Update the original task's evidence with immutable candidate identity, actual commands/results, count assertions and execution limits. Retain historical measurements with their original revisions and distinguish new measurements. Include post-commit warming and follow-up view reads explicitly in the accounting; the domain-mutation counts alone are not complete end-to-end SQL totals. Return for independent focused review; this remediation does not authorize committing, merging or publishing.
