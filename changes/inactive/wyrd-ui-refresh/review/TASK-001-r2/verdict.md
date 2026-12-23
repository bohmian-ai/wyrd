# TASK-001 focused re-review verdict

FIX_REQUIRED

The original findings are closed under current authority, and revision 4's Change Request removals are present. One newly introduced, independently validated mandatory-rule violation remains: FIND-TASK-001-17, Model Drift's per-owner Service Card reads. Its smallest correction can delete optional context enrichment and use the maintainer-approved last-30d presentation.

## Immutable subject and authority

| Field | Reviewed value |
|---|---|
| Checkout | /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-001-r2 |
| Candidate | 60d6749aa913f0851a594ed1de86ad44716f1559, detached |
| Cumulative base | 0fcf7c6daae6c28d482b2894379af68d754213e8 |
| Cumulative comparison | git diff 0fcf7c6da 60d6749aa |
| Prior candidate | a997f3a5a6e539013739f8e8c362852c005b801f |
| Remediation comparison | git diff a997f3a5a 60d6749aa |
| Task branch | task/wyrd-ui-refresh/TASK-001 |
| Original task | changes/active/wyrd-ui-refresh/tasks/TASK-001-core-pages.md |
| Approved specification | changes/active/wyrd-ui-refresh/spec.md, revision 4 |
| Assigned requirements | REQ-001, REQ-002, REQ-003, REQ-004, REQ-030 |
| Integrated predecessors | None |
| Prior records | review/TASK-001-r1/verdict.md and findings-validation.md |

The prior candidate is an ancestor of this candidate. Unchanged source-backed positive evidence is carried forward; changed behavior and current authority were checked against both comparisons. Revision 3's REQ-031 belongs to TASK-009. Revision 4 removes Home's New Change Request button, S01c and the Service Change Requests section; the prior C-01 ambiguity is resolved by that approved removal.

Authority: current user instructions; root and applicable nested AGENTS.md; approved spec and original task; implementation-plan.md including Orchestrator decisions, standing mock rulings and Maintainer hard rules; applicable Card, binding, artifact, client, visibility and Bifrost tenant/Oracle architecture sections; agent_docs guidance and the UI skill. The revised task-review skill, TESTING.md, changes/implementation-execution.md and changes/spec-driven-development.md were read from /home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh as instructed. Required behavioral proof governs acceptance; historical per-scenario TDD order creates no finding.

## Independent coverage

| Assignment | Boundary and record |
|---|---|
| Fresh remediation validation | Prior finding closure, assigned requirement/scenario coverage, inventory contracts and SDK/security assertions, proof provenance, and independent validation of the new domain proposal; findings-validation.md |
| Domain review | Actual Bifrost query counts, predicates, exact aggregation, attribution, concurrency, request fan-out and regression assertions; task-review-bifrost.md |
| Mock review | Enumerated composition/action differences, four approved mock sources, current exceptions and revision-4 removals; task-review-mock.md |

The orchestrator established identities, authority and execution limits, then reconciled independent reports. It did not discover or validate its own findings. Additional lifecycle, recovery and abstraction reviewers were omitted because this remediation introduces no material durable lifecycle or recovery protocol. Inventory's thin projections and public security proof were inspected by fresh validation; prior relevant repository-boundary evidence remains valid. Domain and mock specialists cover the material analytical and composition changes. All selected reports completed. The domain proposal for finding 17 received a separate source check by validation before retention.

Navigation: Home server load -> inventory/Service listing and overview reads -> authenticated SDK/Bifrost owners -> Home composition; detail header/tab gate -> service-host or subject-host -> overview reads -> specialized sections; inventory shared Cards -> HTTP authorization/service -> TenantConn SQL -> Rust/Python/TypeScript projections and principal-role journeys. Artifact download uses the session BFF and existing authorized storage owner. TASK-003 Charts and TASK-007 Query implementation remain excluded; exact handoffs are covered.

## Reconciled coverage matrix

Paths below are relative to crates/wyrd/wyrd-server/wyrd-ui unless otherwise named. Assertions and supplied execution records were inspected; passing builds alone are not treated as behavioral proof.

| Requirement / scenarios | Implementation and assertion/execution evidence | Result |
|---|---|---|
| REQ-001; S04b | Home and detail composition, Panel, CardFacts and CardHeader; focused mock report confirms the prior enumerated differences corrected. Existing browser checkLayout covers five widths in both modes and Home action-first ordering; task records renewed visual comparisons. | PASS, with independent rendering limit below |
| REQ-001; S04a | Header authorization gates dependent reads; source-specific Service telemetry projections retain successful sources. Focused unit assertions refuse logs while retaining spans/Gateway; real-browser missing/denied flows preserve declarations and independent sections. | PASS |
| REQ-002; S01a | Server inventory authorization -> TenantConn count/recent query -> shared Cards and first-class SDK projections -> Home. Home journey compares actual inventory and exact links. SDK principal-role journeys assert family/exact-version grants, no-read refusal and tenant exclusion. | PASS |
| REQ-002; S01b | Home loader schedules follow-on reads at their actual dependency; server-owned inventory order and SQL activity/verification summaries feed exact navigation. Query-count, scheduling, changing-count ordering and real-browser result assertions support closure. | PASS |
| REQ-002/003; removed S01c and Change Request portion of S02b | Spec revision 4 and the remediation diff remove the Home action and Service section rather than presenting invented or empty change work. | PASS for required removal; S01c is REMOVED, not an executed scenario |
| REQ-003; S02a | serviceSelection, exact detail load, Versions and YAML; existing real-browser assertions exercise distinct Service releases and exact component references. Valid prior positive evidence carried forward. | PASS |
| REQ-003; S02b | service-host, overview and ServiceOverview preserve workload/subject/Verifier occurrences. Twin-Service and multiple-subject browser assertions check distinct source rates and destination filters. Independent source results and exact SQL totals feed components and declared telemetry. | PASS |
| REQ-004; S03a | subject-host, readDrift, readSubjectTelemetry and SubjectOverview retain applicable drift before LIMIT, exact telemetry and authorized artifacts. Model journey proves drift survives 31 newer ordinary results, artifact bytes/refusals, and declaration/attribution. Component behavior passes, but the new owner-context fan-out violates the mandatory query rule. | FAIL; FIND-TASK-001-17 |
| REQ-004; S03b | Data baseline-Verifier selection, per-check latest feature reports and primary Query handoff. Interleaved checks retain distinct thresholds/verdicts; browser assertions cover explicit absence and exact-version switching without stale Query context. | PASS |
| REQ-030 | Inventory wire/schema, served HTTP contract, shared/client SDK projections and UI consumer are connected. Public journeys and supplied format/lint/codegen/type/native/OpenAPI/UI checks close findings 13–16. Other tasks' contracts remain excluded. | PASS |
| Maintainer hard rule 1 | Four mock sources and enumerated prior differences reconciled against current exceptions. No new mock defect is retained. Download and cadence omission are expressly allowed; optional restored context cannot waive the query rule. | PASS |
| Maintainer hard rule 2; S01b/S03a | Independent scan/predicate/tenant audit, exact percentile/Gateway numerical proof and fixed-count/concurrency assertions close findings 1–7. Model adds one Service GET per drift owner; the single-owner fixture misses scaling. | FAIL; FIND-TASK-001-17 |

Prior findings 1–16 are reconciled individually in findings-validation.md. Findings 8 and 10 are also relaxed by current standing maintainer rulings; a correction may use those accepted exceptions without reopening them. Retained findings are recorded once in validation, not duplicated here.

## Independent query inventory

| Route/state | Bifrost executions per load |
|---|---:|
| Home with listed Services | 3 |
| Home with empty/refused Service listing | 2 |
| Home without session | 0 |
| Exact readable Service Overview | 4 |
| Exact readable Model Overview | 2 |
| Data with baseline readers / without readers | 1 / 0 |
| Invalid, missing or denied detail | 0 |
| Selected Versions, YAML or Files tabs | 0 |
| Other Card-kind branches on touched detail route | 0 |
| Artifact download BFF | 0 |

Home also reads inventory and the Service listing; naming uses at most one set-filtered Verifier list. Model additionally performs up to five individual owner-Service GETs, the retained violation. Detail Card/header/declaration reads are not counted as Bifrost executions. The domain report traces loaders, executor, BFF and server owners, including every conditional state.

Hover, copy, scrolling, layout/mode changes and relative-time updates execute no additional overview query. Tab changes to Versions/YAML/Files execute zero; return to Overview, reload or exact-version selection repeats the destination count. Exact component navigation executes its destination count. Open in Query passes SQL/binds without executing another source-page query; the existing Query run/rerun executes once. Verify/Observe navigation adds no source-page query, and download adds no Bifrost execution. No polling was introduced.

Every introduced scan, including both drift join sides and every telemetry UNION branch, has lower-inclusive/upper-exclusive event-time bounds. Tenant binding is authenticated physical-table identity. Exact aggregates remain SQL-owned; duplicate Gateway scans and unrelated serial waits are removed. No new Oracle/Scribe/direct-verification/Gateway engine hot-path wait was introduced. No benchmark was requested or required.

## Verification and limits

The task records passing focused page, numerical Bifrost, inventory and public SDK journeys plus mandatory format/lint/generated/OpenAPI/UI/language checks. Independent identity checks confirm no production differences under crates, sdks, scripts or architecture between recorded code candidate 48f22e2633d1901be070d922a76a20dc0aff524a and this candidate. Earlier checks on 419aa9024c826d3c5604edaa788a8c94e5dbda7a precede only the shared Cards inventory transport correction; later lints and focused journeys cover that correction. Findings-validation.md assesses this provenance rather than assuming check names establish success.

Fresh runtime reruns were unavailable. The repository Postgres wrapper failed before tests because Docker socket access was denied. pnpm 11.20.0 is available, but the checkout has no UI node_modules; invoking the local runner triggered dependency setup and failed opening the pnpm store database. mise's state directory was redirected to /tmp to avoid its initial read-only state path. These are execution limits, not product findings. Supplied comparison images were not available for independent rerendering; mock closure therefore relies on inspected source, actual assertions and recorded comparisons. The cumulative git diff --check passed.

The reviewed HEAD and production tree remained immutable. Only this review directory contains new records. No production/test edits, commit, push or Git configuration changes occurred.

## Remediation and convergence

TASK-001-R2-model-drift-reads.md addresses only FIND-TASK-001-17 at the Model host/context owner and existing regression tests. The original defects are resolved; the remaining issue was introduced by optional context remediation. It does not expand approved requirements. Removing the optional enrichment is sufficient; no new public API, durable subsystem, benchmark or historical RED reconstruction is required. This is the first focused remediation re-review, not two unsuccessful remediation rounds.

FIX_REQUIRED

Records: verdict.md; findings-validation.md; task-review-bifrost.md; task-review-mock.md; TASK-001-R2-model-drift-reads.md.
