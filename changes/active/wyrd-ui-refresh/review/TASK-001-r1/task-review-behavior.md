# TASK-001 behavior review

## Subject and scope

Candidate: a997f3a5a6e539013739f8e8c362852c005b801f. Cumulative task comparison: `git diff 5539f1bc5 a997f3a5a`; original task base: e262ec5d7. Task branch: task/wyrd-ui-refresh/TASK-001. No integrated predecessors or prior findings. Approved contract: spec.md revision 3; TASK-001 metadata still says revision 2, but its assigned REQ-001–004 and REQ-030 obligations are unchanged by revision 3.

This report covers the assigned behavior, consumer paths, scenario assertions, failure isolation, exact references, and evidence/TDD discipline. Detailed mock comparison, Bifrost SQL/query attribution and cross-tier inventory/security coverage have separate boundary reports. They remain required inputs to reconciliation; this report does not replace them.

Authority read: root AGENTS.md; changes/spec-driven-development.md; agent_docs/index.md and maintainer-style.md; TESTING.md; approved spec assigned requirements and delivery boundaries; original TASK-001; implementation-plan.md Orchestrator decisions and Maintainer hard rules; .agents/skills/wyrd-ui/SKILL.md; architecture/wyrd-design.md cardinal rules, Service, Drift checks, Card inventory and Heavy artifacts sections. CodeGraph was consulted before source tracing; actual cumulative diff and omitted source ranges were then inspected directly.

## Navigation and acceptance evidence

The tenant Home loader invokes inventory, Service listing, Observe summary, verification and activity reads; Home composes action links, exact Service links, Observe, inventory and recent registrations. The detail loader gates dependent sections on the exact CardHeader read, preserves exact references for Versions/YAML, then composes Service selection/sections or Model/Data sections. ServiceDeclared consumes the same selection as ServiceOverview. SubjectOverview consumes registered declaration, drift and attributed telemetry. Existing CardFacts, CardHeader and RelationshipList remain shared rendering owners, with narrow additional host presentation inputs.

The three added production-browser journeys use the existing judged fixture, a real server and SDK, real verification execution and actual OTLP ingest. Their assertions establish meaningful populated, empty, restricted-permission, exact-release and responsive paths rather than disconnected mock-only success. They do not establish the missing multi-source failure or multiple-Verifier cases below. Root reported that independent execution is unavailable: immutable candidate has no node_modules, and an exact-candidate runtime archive could not install offline dependencies because the pnpm store database is read-only. Supplied task execution claims were assessed with their actual source assertions, not represented as newly executed results.

| Requirement / scenarios | Implementation and assertion evidence | Assessment within this scope |
|---|---|---|
| REQ-001; S04a | Detail loader gates unauthorized Card content. Home and detail render stable problems in sections. Browser journeys assert Cards-only and Bifrost-only refusals beside independently available declaration/evidence. | FAIL: Service telemetry source failures discard successful independent source reads; B-01. |
| REQ-001; S04b | checkLayout at ui-pages.integration.test.ts:4686 tests document horizontal overflow at 320/390/768/1000/1440 in both modes; Home journey checks actions precede summary sections on a phone. Scroll regions are labelled and keyboard reachable for main dense regions. | Layout assertions provide useful evidence; full mock fidelity is assigned to the separate visual report. Mandatory UI gate proof is missing; B-03. |
| REQ-002; S01a | Home uses the new inventory owner. Browser journey at ui-pages.integration.test.ts:4586 compares per-kind inventory and recent registrations against actual SDK listing. | Source and supplied browser proof support counts and recent registrations in the tested population. Inventory authorization/public contracts are covered separately. |
| REQ-002; S01b | Home failedHref preserves exact Verifier, subject and workload filters; real browser journey follows an action and asserts one resulting execution. Service rows use exact UID links. | Tested path supported. Detailed population, ordering, truncation and query correctness belong to the Bifrost boundary report. |
| REQ-002; S01c | Home primary control links to the tenant Repositories index; browser journey follows it and asserts tenant path/Repositories. | Proves navigation to the existing repository workflow entry point; does not claim actual Change Request creation. Mock/action completeness is covered by the visual report. |
| REQ-003; S02a | serviceSelection uses exact registered Service relationships. Browser journey declares 2.0.0 with a different component population, checks exact component hrefs, Versions and YAML. | Exact declaration navigation supported by source and supplied proof. |
| REQ-003; S02b | ServiceOverview uses section verification, spans and gateway reads. Real journey asserts Agent failure, no Model result, per-component telemetry, restricted telemetry, and second-release absence. | Attribution flaws and missing Change Request capability are addressed in boundary reports. Partial failure handling fails B-01. |
| REQ-004; S03a | SubjectOverview renders actual Model signature, artifact manifest, subject-attributed telemetry and recorded drift output; browser journey compares drift score/threshold/verdict against actual execution_outputs and checks denied content. | Tested single-Verifier path supported. Artifact mock parity and SQL drift applicability are covered separately. |
| REQ-004; S03b | loadSubjectSections resolves inbound baseline Verifier references; SubjectOverview groups returned drift windows and shows explicit missing evidence. Browser journey checks before/after drift, unaffected tier column and exact Data YAML. | FAIL: multiple applicable reports on one column are silently collapsed by first-match lookup; B-02. |
| REQ-030 | Existing component owners reused; no new package/dependency or UI-owned durable workflow added by host composition. Inventory extends server contracts and generated TS consumers. | Cross-tier projections and security are assigned separately. Mandatory gate proof missing; B-03. |

## Proposed findings

### B-01 — INCORRECT: one Service telemetry source failure removes successful independent reads

Requirement: REQ-001 applicable denied/unavailable presentation, REQ-003 signals/component evidence/telemetry correlation, and TASK-001 S04a explicitly requiring partial/unavailable reads to preserve independently available sections. The overview module's own stated invariant is that a refusal stays in its own section.

Location: crates/wyrd/wyrd-server/wyrd-ui/src/lib/overview.ts:306–308; consumers ServiceOverview.svelte:36–37, 91–97 and 125–153; ServiceDeclared.svelte:24.

Starting condition and trigger: a viewer can read the selected Service and its spans; its span query succeeds with nonempty results, while the independently executed logs query fails or its gateway source is unavailable. Open the exact Service overview.

Expected: successful span request/error/p95 and component evidence remain available; the failed source receives its own unavailable/denied presentation, without inventing zero values. Correlation continues to reflect the successful observed span evidence.

Actual: the four queries run concurrently, but reads.find chooses any non-populated read and immediately returns it as the sole telemetry read. Successful span rows are discarded before merging. ServiceOverview renders that refusal for both Signals and By component, and ServiceDeclared loses its receiving indication. A log/gateway failure therefore removes unrelated working span content.

Evidence: direct early return precedes all successful-row parsing. Added browser journeys only exercise all telemetry denied together with cards:read; no one-channel failure assertion exists. This is an implementation defect, not merely lack of an independent rerun.

Consequence: an engineer investigating a telemetry-source incident loses available Service request/component evidence precisely when needed.

Smallest correction: retain read status per existing telemetry source at readServiceTelemetry and its two consumers. Render available values and isolate unavailable source values using existing stable-problem presentation. Do not create healthy zeros or add new durable capabilities. Add focused failure-isolation coverage with successful spans and one failed independent source, plus a browser-level negative path at the existing integration boundary when the runner can expose source-specific denial/failure. The expected observable property is surviving successful source content, not a prescribed helper design.

### B-02 — INCORRECT: Data schema hides applicable drift checks for a shared column

Requirement: REQ-004 applicable baseline/feature drift windows, with actual bound Verifier evidence. TASK-001 S03b covers applicable windows. The rendered Schema note explicitly promises the latest window of each Verifier using the Data as baseline.

Location: crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/cards/detail/SubjectOverview.svelte:42–54 and 146–159.

Starting condition and trigger: two applicable Verifiers or two drift requirements report the same Data column, such as latency. The earlier series reports NoDrift and another series has a newer Drift window. Open that exact baseline Data Card.

Expected: the Schema's Drift check/Latest cells preserve the applicable check identities and their latest recorded evidence. One check cannot silently stand in for another.

Actual: features correctly distinguishes verifier UID, requirement ID and feature in its map key, but latest(column.name) immediately drops those identities and returns only features.find(...). Because windows are processed oldest first, the first series inserted wins even when another applicable series has newer failure evidence. Only that report and one Verifier are rendered in the schema row. Separate charts below may still exist, but the primary per-column latest summary omits the other applicable checks and can show NoDrift beside a currently drifting column check.

Evidence: direct first-match lookup at line 54 and single report at lines 153–159. Existing real Data journey uses one latency-drift Verifier and one requirement, so it cannot detect this loss.

Consequence: the engineer inspecting schema drift can miss a relevant failed check or attribute one check's verdict to the column's complete set of applicable checks.

Smallest correction: keep verifier/requirement identity through the per-column projection and show each applicable check's latest reported window in the existing schema treatment, without inventing an overall verdict. Add a focused component case with two check identities for one column, distinct thresholds/verdicts and interleaved window times; prove both current check reports remain represented. Keep existing per-check charts, absent evidence states and exact Data identity.

### B-03 — EVIDENCE_GAP: mandatory UI and changed-contract check execution is not recorded

Authority: .agents/skills/wyrd-ui/SKILL.md Verification requires mise run ui:check for any UI change. Root AGENTS.md Changes requires format, lints and targeted lanes; generated outputs must regenerate cleanly. TASK-001 Verification and handoff calls out applicable format/lint/typechecks and changed storage/SQL/dependency boundaries. REQ-030 ships typed contracts and projections.

Location: changes/active/wyrd-ui-refresh/tasks/TASK-001-core-pages.md execution evidence and Verification and handoff; affected new inventory wire/projection files and host/package UI files in the cumulative diff.

Expected evidence: candidate-bound successful execution for the mandatory UI lane and applicable changed Rust/generated contract checks, or actual output demonstrating what remains failing.

Available evidence: the task records three focused production-browser journey successes, one focused query-count unit test and one inventory pg test. It names ui:check as an owning lane but supplies no execution/result. It supplies no format/lint/codegen execution result for this candidate. Root found no additional candidate-bound gate output and could not independently run the UI tests because offline dependency installation failed against a read-only pnpm store.

Consequence: browser journeys do not establish the typecheck/package-test gate, and the supplied records do not establish consumed generated-contract parity or changed Rust lint/format gates. This does not assert that any of those checks fails.

Smallest correction: run the mandatory scoped checks in a supported environment and record exact candidate, command and results. Add or change production only if those checks expose a defect; do not create tests mirroring the implementation to repair an evidence-only gap. Use the repository's ui:check and codegen:check owners and applicable format/lint checks, with the shared Cargo cache/jobs and sequential Cargo commands. Full integrated gate and benchmark runs are not required by this finding.

## TDD compliance, separately from behavioral acceptance

S01a explicitly records that the inventory PostgreSQL test was written with the implementation rather than RED-first: this is an admitted process violation and should remain in the verdict even after behavior is accepted.

The Home, Service and subject RED records replace current production files with base versions and then observe missing behavior. Those are useful counterfactual assertions, but the records do not establish that the assertions failed before production implementation. They cannot retroactively establish test-first chronology. Query audit similarly names a previous-loader RED but does not preserve chronological output beyond the claim. No historical RED or production churn should be demanded as remediation; preserve the evidence limits honestly.

## Assessment

Behavioral acceptance cannot pass while the proposed defects/evidence gap remain, subject to fresh independent validation. There is no proposed architecture redesign, benchmark, new dependency, or speculative hardening work. Detailed mock, Bifrost and inventory reports must be reconciled before a final task verdict.
