# TASK-001 first-review validation

Subject: a997f3a5a6e539013739f8e8c362852c005b801f. Cumulative comparison: 5539f1bc5 to a997f3a5a; original base e262ec5d7. Approved spec revision 3 governs the unchanged TASK-001 obligations recorded with revision-2 metadata. No predecessors, earlier review, findings or remediation exist.

Fresh validation independently read the approved requirements and hard rules, traced the proposed failures through production callers and consumers, inspected assertions, and reconciled the four discovery reports. CodeGraph was consulted before direct inspection of uncovered source. The supplied images home-light-1440, service-dark-390, model-light-1440 and data-dark-1440 were also inspected; they corroborate source differences but are not fresh candidate-bound browser executions. No production source or tests were changed.

Path shorthand used below: `UI` is crates/wyrd/wyrd-server/wyrd-ui; `DETAIL` is UI/src/routes/t/[tenantKey]/cards/detail. References are plain source references, not additional authority.

## Proposal reconciliation

| Proposal | Disposition | Retained result or reason |
|---|---|---|
| B-01; BQ-6 Service branch | CONFIRMED, consolidated | FIND-TASK-001-2. Successful independently issued Service reads are discarded before either Signals or By component can use them. |
| BQ-6 Model UNION branch | REJECTED as a separate blocker | Model telemetry is one multi-source section; REQ-004 does not expressly promise independent per-source fallback inside that section. Its independent Drift/declaration sections survive. Service has the stronger concrete failure and required correction. Do not demand a second Model query design merely from this proposal. |
| B-02 | CONFIRMED | FIND-TASK-001-4. The Schema promises each applicable Verifier but selects only the first series for a column. |
| B-03 | CONFIRMED | FIND-TASK-001-16. Mandatory check success is absent from the supplied task evidence, distinct from unavailable independent reruns. |
| BQ-1 | REVISED | FIND-TASK-001-1. Binding occurrence attribution and drilldowns are definitely lost; correction must preserve selected workload and subject identity, without inventing a combined component health judgment. |
| BQ-2 | CONFIRMED | FIND-TASK-001-3. Thirty newer non-drift outputs can hide retained applicable drift. |
| BQ-3 | CONFIRMED | FIND-TASK-001-5. The conditional fallback is explicitly one request per unresolved UID. |
| BQ-4 | CONFIRMED with bounded correction | FIND-TASK-001-6. Two identical Gateway population scans, host aggregation of call totals, and unnecessary Home dependency waits violate the express query rules. No benchmark or new query framework is required. |
| BQ-5 | CONFIRMED | FIND-TASK-001-7. approx_percentile_cont does not satisfy this packet's explicit exact-aggregate rule. |
| MOCK-01 | Contract clarification, separately recorded | Unconditional absence does not implement REQ-003, but inventing Service applicability/grouping would create a material contract. See verdict clarification C-01. |
| MOCK-02 | CONFIRMED | FIND-TASK-001-8. Existing authorized artifact download owner exists; missing UI wiring is not an exception. |
| MOCK-03 | REVISED | FIND-TASK-001-9. Restore the approved Data Query action; do not require ingestion or an invented SQL table for file-backed Data. |
| MOCK-04 | CONFIRMED | FIND-TASK-001-10. A data-read range cannot replace actual binding context/cadence. |
| MOCK-05 | CONFIRMED for the enumerated source differences | FIND-TASK-001-11. Strict mock parity is an explicit maintainer rule; fixture populations, existing shell and obsolete mock field names remain excluded. |
| MOCK-06 | CONFIRMED | FIND-TASK-001-12. The page reorders the server result by count and differs from the mock legend. |
| CONTRACT-1 | CONFIRMED | FIND-TASK-001-13. Root AGENTS.md explicitly requires projection in each SDK; REQ-030 contains no exemption for this new inventory capability. |
| CONTRACT-2 | REVISED | FIND-TASK-001-14. Retain scoped/negative/multi-tenant endpoint proof; served OpenAPI/generated checks are consolidated under FIND-TASK-001-16. Source inspection found no tenant leak. |
| CONTRACT-3 | CONFIRMED | FIND-TASK-001-15. Mandatory Errors rustdoc is absent on the new fallible handler. |

## Retained findings

### FIND-TASK-001-1 — INCORRECT: Service verification loses binding occurrence context

Authority: REQ-003, TASK-001 S02b, architecture/wyrd-design.md:1948–1952 (one binding is one subscription on its subject/component occurrence). Locations: UI/src/lib/service-host.ts:129–147; UI/src/lib/overview.ts:116–129 and :152–159; DETAIL/ServiceOverview.svelte:169–180.

When two Services reuse an exact component, or one Service binds the same Verifier to two components, opening the selected Service should preserve its workload and each binding's subject. The query filters only subject UIDs; its Verifier summary then pools all subjects under one verifier_card_uid. Each displayed binding uses that same pooled entry and its Verify link filters only the Verifier. Different component occurrences can display the same incorrect rate and open unrelated results. Existing single-workload, single-occurrence assertions do not catch this.

Smallest correction: retain selected workload plus exact binding subject through the consolidated SQL aggregation, projection and drilldown. Reuse the existing verification read and URL-filter owners. Prove two Services sharing a component and one Verifier bound to two subjects yield distinct source-matching rows and destination filters; preserve legitimate explicitly distinguished evidence rather than inventing health status.

### FIND-TASK-001-2 — INCORRECT: an independent Service telemetry failure hides successful evidence

Authority: REQ-001/003 and TASK-001 S04a's partial-read preservation. Locations: UI/src/lib/overview.ts:306–309; DETAIL/ServiceOverview.svelte:36–63, :91–97 and :125–153; DETAIL/ServiceDeclared.svelte:24.

Open a Service when its span read succeeds but its independently issued logs or Gateway read fails. Expected: request/component evidence remains available and the failed source has an explicit local problem. Actual: the first failed read becomes the sole telemetry result before any successful rows are merged. Both Signals and By component lose valid spans; correlation also loses its receiving indication. All-telemetry-denied tests do not cover this supported partial failure.

Smallest correction: preserve successful source outcomes through the existing telemetry projection and consumers, with source-local stable problems and absent values rather than healthy zeros. A focused loader/component failure case must show populated spans beside one failed source; exercise the production route at the existing browser integration boundary where its fixtures support that condition.

### FIND-TASK-001-3 — INCORRECT: ordinary verification can crowd drift out of the bounded read

Authority: REQ-004, TASK-001 S03a/b. Location: UI/src/lib/overview.ts:390–403, called by UI/src/lib/subject-host.ts:43 and rendered by DETAIL/SubjectOverview.svelte:119–143.

A Model can have a qualifying drift result within 30 days followed by at least 30 ordinary verification outputs. SQL orders and limits all outputs before TypeScript discards those without detail.drift. The result can therefore be No drift reported while actual applicable drift exists inside the stated range. The added journey contains only the simpler drift population.

Smallest correction: select applicable retained drift reports at the query/read owner before applying the bounded history limit. Keep both join-side time predicates, current source permissions and recorded scores/verdicts. A focused real-server/browser scenario must retain the earlier drift window despite more than DRIFT_RESULTS newer non-drift outputs; unbounded fetching is not a correction.

### FIND-TASK-001-4 — INCORRECT: Data Schema silently drops additional checks on one column

Authority: REQ-004 and the approved Data mock's latest-window-of-each-Verifier wording; TASK-001 S03b. Location: DETAIL/SubjectOverview.svelte:42–54 and :146–159.

When two applicable Verifier/requirement identities judge the same column, features retains their identities but latest(column) returns only features.find(...). The first inserted series wins, even if a second has newer Drift evidence. The Schema displays one check as its Latest result and hides the other; separate charts do not repair that misleading primary summary.

Smallest correction: preserve each applicable verifier/requirement identity in the per-column latest projection and render its latest recorded report, without calculating an overall verdict. A focused component scenario with interleaved windows, distinct thresholds and differing verdicts must show both current checks. Preserve the existing per-check charts and explicit absence.

### FIND-TASK-001-5 — VIOLATION: Verifier naming retains conditional N+1 fan-out

Authority: implementation-plan.md Maintainer hard rule 2; TASK-001 S01b. Location: UI/src/lib/overview.ts:435–454; UI/src/lib/ui-pages.test.ts:1630–1646 and :1660–1692.

With more than 200 readable Verifier versions, failed groups or drift can name several UIDs beyond the first listing page. A failed listing also enters the fallback. After one listing, nameVerifiers issues one cards.get_by_uid per unresolved UID, up to 20. Concurrent execution does not remove the N+1. The regression test returns next_cursor:null and cannot reach this branch.

Smallest correction: resolve the bounded requested names through one set-oriented existing or minimally extended Card read owner, preserving visibility and unnamed inaccessible UIDs. Prove truncated/failed-listing paths with several distinct names do not issue per-row reads. Do not fetch every listing page.

### FIND-TASK-001-6 — VIOLATION: repeated scans, host aggregation and unrelated waits remain

Authority: implementation-plan.md Maintainer hard rule 2 and UI skill Product boundary. Locations: UI/src/lib/overview.ts:293–306 and :325–329; Home +page.server.ts:44–64.

Service reads gateway.calls twice using the same workload and time predicates: calls/currency cost and unnested token usage. It then adds currency-group call counts in TypeScript. Avoiding row multiplication does not establish that a SQL combination is impossible, nor permit host-owned aggregation under the explicit rule. Separately, Home waits for inventory and Observe alongside the Service listing before starting verification/activity that depend only on the listing. A slow independent summary therefore delays those reads.

Smallest correction: combine the Gateway population through the existing SQL owner, returning exact complete call/token totals and separate currency amounts without multiplying calls by usage entries. Schedule Home follow-on reads from actual dependencies. Query-count/concurrency assertions and a multiple-currency, multiple-usage-entry numerical case must protect the result. Preserve source failure isolation; no new query framework or benchmark is required.

### FIND-TASK-001-7 — VIOLATION: displayed p95 is approximate despite required exact aggregates

Authority: implementation-plan.md Maintainer hard rule 2; current mandatory review criterion 2. Locations: UI/src/lib/overview.ts:191, :224, :284–285 and :352.

For a distribution where the estimate differs from its exact percentile, Home/Service/Model show approx_percentile_cont as p95. Whole-range grouping avoids averaged percentiles, but the function remains approximate. No contradicting approved exception is recorded.

Smallest correction: use an exact server/SQL percentile computation for the same population and pruned range, with focused numerical proof. Merely labelling the estimate does not satisfy this explicit rule; changing the exactness requirement requires a maintainer decision. Keep the correction within the analytical owner rather than computing quantiles in the UI.

### FIND-TASK-001-8 — MISSING: Model artifacts cannot be downloaded through the approved page

Authority: REQ-001/004; mock Model.svelte:77–96; mock hard rule 1. Location: DETAIL/SubjectOverview.svelte:206–229.

For an exact Model with a completed artifact and current access, the approved table ends with Download. Production replaces that action with Size and has no download control. Missing host wiring is not a security/spec exception. Existing authorized storage planning and local byte routes are at server components/storage/routes.rs:501–523 and :577–631; shared Cards::download_init is at cards/handle.rs:505–523.

Smallest correction: reuse that owner through the session BFF and restore the approved table action/columns. Prove bytes for the exact selected version plus denied/unavailable outcomes without exposing credentials or hiding independent Card content. No new durable artifact subsystem is needed.

### FIND-TASK-001-9 — INCORRECT: Data's primary header action navigates to Observe

Authority: REQ-001/004; approved Data.svelte:32–38; mock hard rule 1. Locations: DETAIL/+page.svelte:131–134 and :154; UI/packages/ui/src/lib/components/CardHeader.svelte:105–113.

Opening an exact Data Card and activating the primary action should open Query as approved. No Data primary slot is supplied, so the generic Open in Observe action sets workload_card_uid to a Data UID. The supplied Data image and source both demonstrate the wrong action.

Smallest correction: use the existing primary slot and Query handoff, preserving authorized exact Data context where meaningful. Prove label/destination and version switching. This finding does not require a new Bifrost table, ingestion path, or invented SQL for file-backed Data; the approved navigation can use the existing Query workflow and actual available declaration/evidence context.

### FIND-TASK-001-10 — MISSING: Model Drift drops actual binding context and cadence

Authority: REQ-004; mock Model.svelte:115–119; mock hard rule 1. Location: DETAIL/SubjectOverview.svelte:119–143.

For a scheduled Verifier bound on a Service component, the approved Drift header names the Verifier, Service and cadence. Production substitutes a generic note and last 30d; its body names the Verifier/requirement but never supplies binding context or schedule. The read range is a different fact and no security/spec rule forbids authorized binding context.

Smallest correction: carry actual readable context/cadence from existing Service/component/Trigger/binding owners and present it in the approved region, retaining honest range information where appropriate. Prove distinct bindings/schedules and missing/denied context without hiding independent evidence. Never infer cadence from window spacing or fabricate a direct Model relationship.

### FIND-TASK-001-11 — DRIFT: page composition differs from the approved mock

Authority: REQ-001; mock hard rule 1; UI skill Matching an approved mock. Locations: Home +page.svelte:104–105, :139–170, :231 and :308–350; DETAIL/ServiceOverview.svelte:105–122, :129–151, :164–189 and :270–275; DETAIL/SubjectOverview.svelte:133, :146–172 and :207; DETAIL/+page.svelte:208; UI/packages/ui/src/lib/components/Panel.svelte:19–25 and :69–83; CardFacts.svelte:29–40.

The source and supplied comparisons establish these differences independent of fixture populations: Home actions have extra padded body/inset rules; wrapped tables lose Panel's flush treatment and gain a second inset; header note/query tools do not retain the mock grouping; Service graph body/node geometry differs and adds an Entry result pill; Home adds request numbers, Service version sublines and recent-registration @version text absent from the approved composition; Model artifacts changes its note, its drift plot adds a danger threshold line absent in the approved Model plot, and Data metadata appends generic rows absent from its specialized mock. No contradicting authority is cited for these changes. Passing page-overflow tests does not establish parity.

Smallest correction: reuse/extend the existing Panel and page treatment to reproduce the enumerated mock layout, wording and controls, deleting unnecessary extra presentation. Preserve labelled keyboard-reachable internal scrolling, real values, exact link identities, existing shell and legitimate missing/denied states. Compare equivalent states in light/dark at 320/390/768/1000/1440; resolve every remaining source-backed difference with cited contradicting authority. Download, Data action and Drift context are owned by findings 8–10, not duplicate work here.

### FIND-TASK-001-12 — INCORRECT: Home reorders the inventory in the browser

Authority: REQ-002's server-owned ordering; mock hard rule 1. Locations: Home +page.svelte:31 and :200–215; mock Home inventory legend.

When totals differ or change, the page sorts the server's counts by descending count. That contradicts server ordering ownership and moves legend/bar positions away from the mock's stable Verifier, Service, Agent, Prompt, Model, Data order. Equal totals do not eliminate the unsupported ownership.

Smallest correction: remove client sorting and make the authoritative projection express the approved display order, retaining exact authorized counts and additional kinds without fabrication. Prove equal, unequal and changing totals keep the intended owner-supplied order. Adjust the new projection's ordering documentation consistently if needed; do not change Card identity/count semantics.

### FIND-TASK-001-13 — MISSING: inventory is absent from first-class SDK projections

Authority: root AGENTS.md Code explicitly requires projection in each SDK; architecture/wyrd-design.md Client model; REQ-030. Locations: UI/packages/ui/src/lib/node.ts:97–101; crates/shared/wyrd-client/src/cards/reads/mod.rs and cards/handle.rs:499; sdks/wyrd-sdk-ts/wyrd/src/index.ts:2018–2025; unchanged Python Cards implementation/stub and Rust SDK exports.

SDK callers cannot request the new exact inventory that Home receives: the shared Cards owner has no operation/response export and thin Python/TypeScript projections are absent. Only a generated TS wire file has the response, while UI uses a raw GET. The cumulative diff does not add the required SDK owners. Generated types alone do not make an executable projection.

Smallest correction: extend existing shared Cards/read transport and thin Rust/Python/TypeScript surfaces with typed responses, exports and focused real journeys. Route UI through that capability. Preserve the wire, visibility, errors and bounded recent list. No MCP inventory tool or separate client transport is required.

### FIND-TASK-001-14 — EVIDENCE_GAP: inventory security is not proved through its public boundary

Authority: root AGENTS.md Testing; REQ-002/030; architecture/wyrd-security-posture.md:1012–1019 (visibility before counts). Locations: server components/cards/service.rs:4041–4105; routes.rs:422–429; UI/src/lib/ui-pages.integration.test.ts:4579–4671.

The internal Postgres test injects visibility directly and uses one tenant. The Home journey covers an administrator and broad cards:read. Neither proves authenticated family/exact-version grant extraction, no-Card-read refusal, or tenant separation at the new operation. Source correctly reuses TenantConn and filtering; this is not a claimed leak.

Smallest correction: focused client/server journeys with scoped family/version readers, a no-read caller and another tenant must assert exact counts/recent and WYRD_PERMISSION_403_DENIED_RBAC. Reuse existing principals/tenant fixtures and coordinate with SDK projection journeys. Change production only if proof exposes a defect; no broad journey aggregate is demanded.

### FIND-TASK-001-15 — VIOLATION: new fallible handler lacks mandatory Errors rustdoc

Authority: root AGENTS.md Code makes missing Rust item documentation a merge blocker. Location: crates/wyrd/wyrd-server/src/components/cards/routes.rs:402–425.

card_inventory_http returns Result and documents only its summary. Its OpenAPI responses do not provide the required rustdoc Errors section explaining authorization and registry failures. This is an explicit gate, not a subjective style preference.

Smallest correction: add bounded role/tenant/error rustdoc to this handler. No control-flow change or implementation-mirroring test is required.

### FIND-TASK-001-16 — EVIDENCE_GAP: mandatory scoped checks have no candidate-bound success record

Authority: UI skill Verification requires mise run ui:check; root AGENTS.md requires format/lints and clean generated outputs; TESTING.md requires served OpenAPI proof for an OpenAPI change; TASK-001 Verification and handoff; REQ-030.

The task records three focused browser successes, the query-count unit success and one internal inventory test. It names ui:check as its owning lane but records no execution, and supplies no changed Rust format/lint, generated-contract parity or new served-OpenAPI check result. Root found no additional candidate-bound output. Those narrower successes cannot establish the mandatory checks. This finding does not assert any check fails, and is separate from the review environment's inability to rerun tests.

Smallest correction: execute and record candidate, exact scoped commands and results for ui:check, applicable Rust format/lints, codegen:check and the existing served-OpenAPI contract lane/selector. Reuse repository owners and shared target/jobs; run Cargo commands sequentially. Production changes are needed only for actual failures. No gate aggregate or benchmark is required.

## Proof and coverage limits

Supplied GREEN claims were compared with meaningful real-server/browser assertions and the internal Postgres test, but were not independently rerun. The immutable checkout has no installed node_modules. A temporary exact-candidate archive could not install offline dependencies because the global pnpm store database is read-only. The exact inventory nextest attempt through the repository Postgres wrapper failed before tests because Docker socket access was denied. These limitations do not erase the supplied evidence or create an implementation finding by themselves.

The existing query-count regression is real and exercises the Home loader plus Service/subject helpers. It protects normal 3/5/2/1 reads; it does not protect truncated naming, conditional tab paths or numerical exactness. Independent source inspection confirms all introduced scans have both time bounds, including both drift join sides and all UNION branches; tenant binding is physical/authenticated and needs no SQL tenant column. No tenant escape or new hot-path engine wait was found. Full integrated suites and benchmarks are outside this bounded task review.

TDD is separate: S01a admits the inventory test was authored with implementation. Replacing current files with base versions demonstrates counterfactual missing behavior, not chronological RED-before-implementation. Preserve that admitted violation and chronology limit; do not fabricate historical RED or demand production churn to repair history.
