# TASK-001 review verdict

SPEC_REVISION_REQUIRED

The candidate does not yet satisfy its approved page and query obligations. Sixteen implementation, mandatory-rule and evidence findings are retained in findings-validation.md. In addition, REQ-003 promises applicable Service Change Requests, but the governing owners do not define their Service association or the grouped cross-repository identity shown by the mock. That material contract decision must be settled before a decision-complete remediation can cover the whole task. The current unconditional empty state is not accepted as completion.

## Immutable subject

| Field | Value |
|---|---|
| Repository/review checkout | /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-001-r1 |
| Candidate | a997f3a5a6e539013739f8e8c362852c005b801f, detached |
| Cumulative task comparison | git diff 5539f1bc5 a997f3a5a, 34 files |
| Original task base | e262ec5d7 |
| Merged change head | 5539f1bc5, plan notes only |
| Task branch | task/wyrd-ui-refresh/TASK-001 |
| Original task | changes/active/wyrd-ui-refresh/tasks/TASK-001-core-pages.md |
| Approved contract | changes/active/wyrd-ui-refresh/spec.md, revision 3 |
| Task metadata | spec_revision 2; revision 3 did not change this task's obligations except the recorded implementation-plan context |
| Assigned obligations | REQ-001, REQ-002, REQ-003, REQ-004, REQ-030 |
| Integrated predecessors | None |
| Prior review/findings/remediation | None; first review |

The reviewed implementation remained immutable. Only this review directory holds new repository records. No implementation, merge, commit or push was performed.

## Scope, authority and independent coverage

Authority: root AGENTS.md; nested wyrd-sql and wyrd-sdk-ts AGENTS.md; changes/spec-driven-development.md; agent_docs/index.md and applicable Rust/errors/agent-surface/maintainer guidance; TESTING.md; approved spec revision 3; original task; implementation-plan.md including Orchestrator decisions and Maintainer hard rules dated 2026-11-25; owning Card/Service/Repository/Verifier/relationship/artifact and client-model sections of architecture/wyrd-design.md; Bifrost physical identity/Oracle authority and security visibility/tenant boundaries; .agents/skills/wyrd-ui/SKILL.md. Existing tests and task completion claims are evidence, not authority.

Independent assignments were selected for distinct boundaries, not repeated votes:

| Assignment | Boundary and report |
|---|---|
| Primary behavior review | Assigned requirement/scenario coverage, consumers, exact navigation, negative states, assertions, general repository rules, maintainability and TDD; task-review-behavior.md |
| Mock specialist | Four approved page sources, shared composition, supplied light/dark and responsive comparisons, all seven claimed deviations; task-review-mock.md |
| Domain specialist | Bifrost query counts, predicates, physical tenancy/source authorization, aggregation, attribution, waits and regression proof; task-review-bifrost.md |
| Repository specialist | New inventory wire/HTTP/SQL/client boundary, visibility, audit, generated projections, rustdoc and journey proof; task-review-contracts.md |
| Fresh validation | Independent requirement/proof coverage and source validation of every proposal, consolidation and final matrix; findings-validation.md |

Additional invariant/system/maintainer specialists were unnecessary: no new lifecycle, shared mutable state, recovery protocol or substantial durable abstraction is introduced. Their applicable rules and failure paths were covered by primary/domain/repository assignments. One focused follow-up resolved the material Change Request interpretation conflict; it confirmed the missing contract rather than choosing new semantics. Every selected report and fresh validation completed.

Navigation map: tenant Home load → inventory/Service listing and overview reads → Home composition/actions; exact detail load → header permission/identity gate → Service selection/sections or Model/Data sections → specialized overview and shared facts/relationships/versions; node executor → authenticated SDK/BFF → Card service/SQL or Bifrost Oracle. The real browser journeys, helper query-count regression and inventory Postgres test are the proof owners. Charts persistence, Query implementation and other task-owned capabilities remain outside this task; current handoff context is inspected, not reimplemented.

## C-01 — Service Change Request applicability needs an approved contract

Relevant wording: REQ-003 requires selecting an exact Service version to show applicable Change Requests. REQ-030 says mock placeholders and old gating do not defer required consumers. The approved Service mock at design/mock/src/pages/Service.svelte:60–61 and :269–300 depicts an unverified change in Needs attention and grouped changes such as CR-142 spanning two repository PRs, with linked work and verification state.

The actual Service owner at architecture/wyrd-design.md:651–666 defines runtime composition and verification bindings. Repository at :3041–3085 defines one connected provider repository and its review policy; PR generation semantics at :2820–2899 pin that repository's current PR source and member verification. Typed relationship rules at :1598–1617 establish no Service-to-Change-Request association. Optional metadata.origin is code provenance, not an approved rule for change applicability. ServiceOverview.svelte:195–202 consequently always reports absence; S02b asserts that absence rather than the promised populated case.

These interpretations materially differ:

- List individual open PRs from the selected Service's origin repository.
- Include PRs from repositories associated with its exact component declarations.
- Introduce the mock's explicit grouped Change Request spanning several repositories/PRs, with its own linkage to a Service and aggregate verification state.

No supplied owner selects one, defines exact-version applicability, or defines grouped verification/current access for that identity. A review cannot infer associations from names, turn origin into authorization, introduce a durable grouped object, or fabricate a cross-repository verdict. Nor does absence of a mechanism justify deleting an agreed populated region.

Smallest required decision: revise and approve the Service Change Request behavior and owning contract to name the real work identity (individual existing PR/review set or explicit group), authoritative Service/version association, included linked work, and source/authorization of the displayed verification state. If the intended behavior is a narrower existing workflow, explicitly reconcile that choice with the approved mock and Needs attention row. Then have the task plan define the corresponding populated, genuinely empty, denied and exact-version navigation scenarios. This is contract clarification, not permission for implementation to choose one of the alternatives.

No executable TASK-001-R1 remediation is issued in this verdict: it would either omit this obligation or choose the unresolved contract. The settled corrections and observable proof boundaries for FIND-TASK-001-1 through FIND-TASK-001-16 remain recorded once in findings-validation.md and can be carried forward after the decision.

## Reconciled acceptance matrix

`FAIL` denotes a confirmed defect or insufficient required proof; `UNRESOLVED` denotes the material contract question. Source-backed positive evidence is preserved inside failed rows rather than claimed as full acceptance.

| Requirement / existing scenarios | Implementation and actual assertions/execution evidence | Result |
|---|---|---|
| REQ-001; S04b — mock/responsive completion | Home +page.svelte; DETAIL specialized overviews; shared Panel/CardHeader/CardFacts. ui-pages.integration.test.ts:4686 checkLayout asserts no document horizontal overflow at all five widths in both modes; Home asserts action-first narrow ordering. Supplied side images inspected. FIND-TASK-001-9/11/12 and required gate proof 16 remain. | FAIL |
| REQ-001; S04a — missing/denied/unavailable states | Header gate prevents dependent reads on denied Card; real journeys exercise broad cards-only and query-only refusals, explicit absent evidence. Service partial-source success is discarded at overview.ts:306–308; FIND-TASK-001-2. | FAIL |
| REQ-002; S01a — authorized inventory/recent | New inventory HTTP/service/TenantConn SQL; counts/recent compare against actual SDK listing in ui-pages.integration.test.ts:4586. Supplied GREEN Home journey and exact internal inventory test are meaningful. Public scoped/negative/multi-tenant proof and first-class projections are missing; FIND-TASK-001-13/14/15/16. | FAIL |
| REQ-002; S01b — actions/activity/Observe | Home loader and failedHref preserve exact Verifier/subject/workload; browser journey opens one expected execution and checks real span/result oracles. Normal query-count assertion exists. Owner ordering, fallback fan-out, dependency waits and exact-percentile rule fail findings 5/6/7/12. | FAIL |
| REQ-002; S01c — existing New Change Request entry | Home link and supplied browser journey reach the current tenant's Repositories workflow entry. This proves entry navigation, not an invented grouped-change creation flow. Related unresolved Service work is C-01. | PASS for the existing entry navigation |
| REQ-003; S02a — exact declaration/navigation | serviceSelection uses registered exact refs; supplied Service browser journey registers a different 2.0.0 population, checks component URLs, Versions and exact YAML. Those declaration-navigation assertions are credible. | PASS for exact declaration navigation |
| REQ-003; S02b — each component/binding's observed evidence | service-host.ts → readVerification/readServiceTelemetry → ServiceOverview/Declared; source-matching single-occurrence assertions exist. Multi-Service/multi-binding context, partial failure and query rules fail findings 1/2/5/6/7. | FAIL |
| REQ-003; S02b — applicable change work | ServiceOverview has unconditional absence; existing journey asserts that limitation. Source owners do not settle applicability/group identity. | UNRESOLVED; C-01 |
| REQ-004; S03a — Model declaration/artifacts/telemetry/drift | Real browser journey checks signature, artifact metadata, recorded drift output, attributed spans and denied states. Download, actual binding context and drift pre-limit applicability fail findings 3/8/10; exactness/fan-out also apply. | FAIL |
| REQ-004; S03b — Data schema/baseline windows | Actual inbound baseline Verifiers and output reports feed SubjectOverview; journey proves absent/then recorded drift and unaffected columns. Multiple checks on one column and Query primary action fail findings 4/9. | FAIL |
| REQ-030 — contracts and connected consumers | Typed inventory wire/schema/TS projection and mounted HTTP source exist; RLS/filter/audit ownership is reused. SDK capability/proof and mandatory checks fail findings 13–16. Other task-owned capabilities are excluded. | FAIL |
| Maintainer query hard rule 2; S01b audit | Normal 3/5/2/1 query-count regression exists; independent full scan pruning/tenant inspection passes. Conditional N+1, repeated Gateway reads, host call aggregation, serial independent waits and approximate p95 fail findings 5–7; attribution fails finding 1. | FAIL |

## Mandatory mock deviation decisions

| Declared deviation | Reconciled decision |
|---|---|
| No overall NEEDS ATTENTION header pill | Accepted: no server overall health judgment is established; REQ-003 and UI meaning ownership prohibit inventing one. Actual failed evidence remains required. |
| Empty Change Requests | Not accepted as completion; C-01 requires clarified approved applicability/grouping. |
| No artifact Download | Rejected; FIND-TASK-001-8. Existing download authorization/planning is available. |
| No space metadata | Accepted: no owning Card field; mock fixture/default cannot become fabricated server-managed data. |
| No direct Model verified-by edge for Service-bound Verifier | Accepted: typed server-derived relationship provenance belongs on the Service/component binding. Actual Drift binding context is still required by finding 10. |
| No p95 threshold colour | Accepted: no authoritative threshold/judgment exists; do not invent one. Exact percentile calculation is separately required by finding 7. |
| Drift last 30d replaces cadence | Rejected; FIND-TASK-001-10. Read horizon and schedule are distinct facts. |

Unlisted differences were also examined; retained source-backed composition/order/action differences are findings 9/11/12. Fixture identities/counts/times/prices, unsupported illustrative field names, existing shell/preview toolbar and TASK-003 Charts are not raised as defects.

## Independent Bifrost query inventory

Counts below are executed bifrost.query calls, not HTTP connections or Card reads. UI/src/lib/overview.ts:24–27 issues each through the authenticated node executor; existing source authorization binds physical tenant tables before IO. No browser-held credential was introduced.

| Route/state | Queries per page load | Actual population |
|---|---:|---|
| Signed-in Home with listed Services | 3 | Observe spans 1h; verification results 6h; selected Service workload root-span activity 6h |
| Home with empty/denied Service listing | 2 | Observe and verification; empty activity UID set short-circuits |
| Home without browser session | 0 | Early return |
| Readable exact Service Overview | 5 | verification.results; traces.spans; logs.records; gateway.calls twice, all 6h |
| Readable exact Model Overview | 2 | Drift results/execution_outputs join, both 30d; telemetry UNION scans spans/logs/metrics, 6h |
| Readable exact Data with baseline Verifier UID | 1 | Drift join, 30d, baseline Verifier UIDs |
| Data without a baseline Verifier UID | 0 | Explicit empty before query |
| Invalid/missing/denied exact Card | 0 | Reference/header gate |
| Versions/YAML/Files selected tabs | 0 | Tab-specific Card/artifact reads only |
| Other Card-kind branches on the touched detail route | 0 | Existing declaration/relationships/Prompt/Verifier loaders perform Card reads; no overview Bifrost query |

Additional reads: Home inventory plus Service listing; naming adds a Verifier listing when needed and conditionally up to 20 UID requests (finding 5). Service/Model names already resolved by bound/related Cards avoid that listing. Detail header exact Card/version reads and shared facts/relationship memoization are not Bifrost queries. Model/Data artifact metadata is a Card read.

Per interaction: copy/hover/focus/scroll/responsive layout and Home relative-time updates issue zero queries. Tab switch to Versions/YAML/Files issues zero; returning to Overview, reload or selecting another exact version repeats that target's count. Component/relationship navigation runs the destination detail count. Open in Query carries SQL/binds with zero additional source-page execution; Query's existing run action executes one query when submitted and one per rerun. Verify, Observe, Cards, Repositories and other workflow links issue zero further source-page queries and navigate to existing destination owners; no added polling/BFF refresh loop exists.

All introduced scan occurrences have their correct lower/upper event-time predicates; both drift join sides and every Model UNION branch were independently checked. Tenant isolation is authenticated physical-table binding, not a missing SQL data_tenant_id filter. Verification count/filter grouping is SQL-owned; currency amounts retain separate decimal sums; no averaged-quantile path exists. Failures of exactness, call-total ownership, duplicate scans and unnecessary waits are retained separately. No new wait was added inside Oracle/Scribe/direct verify/Gateway execution itself. No benchmark was authorized or required.

The actual regression at ui-pages.test.ts:1625–1693 is present and supplied as GREEN. It asserts normal counts and at least one time predicate per query. It does not cover the conditional naming branch, actual detail-tab conditional paths, all scan predicates or numerical exactness. Do not call it missing; extend it only for the confirmed paths and preserve the source audit above.

## Behavioral verification, TDD and execution limits

Supplied candidate evidence: exact internal inventory nextest reports one pass; three focused real-server/SDK/browser journeys report GREEN; the focused overview query-count test reports GREEN. Actual assertions cover real results, OTLP data, selected releases, source permissions and responsive states. They are useful but do not exercise the confirmed counterexamples or substitute for mandatory checks.

Independent reruns did not execute tests. Initial mise trust-state creation was denied outside the writable roots; temporary MISE_STATE_DIR and trusted-config configuration allowed mise commands. The checkout has no node_modules. An exact-candidate temporary archive's offline pnpm installation stopped with ERR_SQLITE_ERROR unable to open database file in the read-only global store. The exact inventory nextest command, using the specified CARGO_TARGET_DIR, CARGO_BUILD_JOBS=8 and scripts/postgres/with-test-postgres.sh, stopped before tests because the Docker socket was inaccessible. No assertion failure or successful rerun is claimed from those setup failures. These limits do not alone determine this verdict; inadequate supplied mandatory proof is finding 16 and implementation findings are source-backed.

TDD compliance is separate from behavior: the task explicitly admits the inventory Postgres test was authored alongside implementation, so test-first discipline was violated. Later base-file substitutions demonstrate missing behavior under a counterfactual implementation but do not prove historical RED-before-production chronology. Preserve that record and limit after eventual behavioral acceptance; no fabricated RED or production churn is requested.

There is no prior closure or remediation-round convergence history. Once C-01 is approved and the task corrected, carry forward valid positive evidence and focus review on the clarified obligation, findings 1–16 and their affected paths rather than restarting discovery without cause.

SPEC_REVISION_REQUIRED
