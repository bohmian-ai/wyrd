# TASK-001 round-three focused validation

Recommended verdict: PASS.

Candidate: 4b9e734238d8076c1cef9a42a149fc9d6e4898fe, detached. Cumulative base: 621524e7aaa19ed9a22b56bb66ec286841484c25. Previous reviewed candidate: 60d6749aa913f0851a594ed1de86ad44716f1559. Original task: changes/active/wyrd-ui-refresh/tasks/TASK-001-core-pages.md. Approved spec: revision 4. No integrated predecessors.

Scope is FIND-TASK-001-17 closure and affected Model/Data loading, presentation, query-count assertions and real-server journey. The previous candidate is an ancestor. Comparing it directly with this candidate changes production/test code only in subject-host.ts, SubjectOverview.svelte, ui-pages.test.ts and ui-pages.integration.test.ts. Other changes are packet evidence, rulings and review records. No broad rediscovery is justified.

Authority applied: AGENTS.md; maintainer-designated revised wyrd-task-review skill, TESTING.md, changes/implementation-execution.md and changes/spec-driven-development.md from the wyrd-ui-refresh worktree; current spec and original task; implementation-plan.md Orchestrator decisions and Maintainer hard rules; local wyrd-ui skill; maintainer-style.md; wyrd-design.md Model/Data declarations; bifrost-design.md authenticated physical-table tenant identity; wyrd-security-posture.md authentication and tenant principles. Code navigation started with CodeGraph. No nested server AGENTS.md applies. Required behavioral proof governs acceptance; historical RED order is not a gate.

## Finding closure and affected proof

FIND-TASK-001-17: CLOSED. The earlier VIOLATION was optional Model binding-context enrichment issuing one cards.get_by_uid for each drift owner, capped at five. UI/src/lib/subject-host.ts removes driftBindings, DRIFT_OWNERS, DriftBinding and the bindings projection. loadSubjectSections at lines 34–51 now concurrently performs the existing drift and telemetry reads, then names unknown Verifiers through the unchanged one filtered listing. No Service owner lookup remains. Owner count cannot increase these reads, and removed owner authorization/error states cannot blank either evidence section.

UI/src/lib/ui-pages.test.ts:1625–1730 uses seven distinct owner Services, including more than the old cap, and two Verifiers: D1 named by relationships and tail requiring lookup. Its actual assertions require exactly two Bifrost operations, exactly one cards.list, the Verifier kind, the exact UID filter and limit 1; all seven workload UIDs survive decoding, and both Verifier names resolve. The Data leg requires one Bifrost operation and no Card operations. Any residual owner GET would fail the exact operation list. Existing refused/truncated Verifier-list assertions at lines 1732 onward remain intact; there is no fallback N+1.

DETAIL/SubjectOverview.svelte:120 restores the explicit note, reported by the Verifiers judging this Model · last 30d. The approved mock names its fixture binding and daily cadence; implementation-plan.md expressly permits the horizon note and specifically restores it for FIND-17. This difference is authorized, not a reopened FIND-10. The changed consumer deletes only optional owner/cadence text. Verifier links, per-Verifier/requirement feature series, recorded score, threshold, verdict, source SQL and exact-version behavior are unchanged.

The real Model/Data browser journey at UI/src/lib/ui-pages.integration.test.ts:4995 asserts the restored text. Surrounding assertions compare the rendered score, threshold and verdict to actual execution_outputs, retain latency-drift by name, reject a threshold line, and check the Model UID in the Query handoff. The journey still generates and counts 31 newer ordinary results before checking retained drift, verifies attributed Model telemetry, exact artifact bytes and missing/refused downloads, Data baseline/feature reports, explicit unjudged-column absence, and the unbound Data version's cleared Query context. The sole changed journey assertion replaces superseded optional cadence with the maintainer-approved text; required assertions were not weakened.

No new blocking finding was proposed. No additional independent validation of a new finding is required.

## Query inventory and source audit

Counts below are logical Bifrost executions per page load, not Card reads or SQL scan branches. The revised subject loader and exact-detail route were independently traced; unchanged Home/Service paths were checked against the prior source-backed boundary report and their production orchestration. The existing rows helper issues one executor bifrost.query, and nodeExecutor issues one viewer-bound SDK stream per operation. The generic ui/load BFF uses that same session executor and does not introduce another overview query. No new overview-specific BFF or backend handler was introduced.

| Route/state | Bifrost executions per load | Other overview reads |
|---|---:|---|
| Home, Services listed | 3 | Inventory, Service list, at most one filtered Verifier list |
| Home, empty/refused Service list | 2 | Inventory and Service list; conditional Verifier naming |
| Home, no session | 0 | None |
| Exact readable Service Overview | 4 | At most one filtered Verifier list |
| Exact readable Model Overview | 2 | At most one filtered Verifier list; zero owner-Service reads |
| Data Overview, baseline readers | 1 | At most one filtered Verifier list if returned reports name an unresolved Verifier; none in the normal relationship-resolved case |
| Data Overview, no baseline readers | 0 | None |
| Invalid/missing/denied exact Card | 0 | Header/validation gate prevents dependent reads |
| Versions/YAML/Files tabs | 0 | Existing Card/artifact reads only |
| Other Card kinds on touched detail route | 0 | Existing non-overview reads |
| Artifact download BFF | 0 | Existing authorized artifact owner |

Reload, return to Overview and exact-version selection repeat the destination count. Versions/YAML/Files selection adds zero Bifrost executions. Component/relationship navigation invokes its destination count. Copy, hover, scroll, mode/layout changes and time formatting add none. Open in Query constructs SQL/binds without running another source-page query; explicit Query run/rerun executes once through its existing owner. Verify/Observe navigation adds no source-page execution; download adds none. No polling was introduced.

The Model's two independent reads run in Promise.all. Drift uses a 30d interval, subject_card_uid binding, both r.ended_at and o.ended_at lower-inclusive/upper-exclusive bounds, and the pre-LIMIT drift-output filter. Data reuses that owner with baseline Verifier UIDs; an empty baseline set returns before SQL. Model telemetry is one UNION ALL execution with each spans/logs/metrics branch bounded on its own time column and subject UID. Counts and exact percentile_cont are SQL-owned; TypeScript decodes and presents the aggregates. Unknown Verifier naming depends on the drift output, so its later scheduling is necessary, not an unrelated serial wait.

Home retains three reads for distinct populations/ranges; follow-on verification/activity start as soon as Services arrive, independent of inventory/Observe completion. Service retains one verification execution plus three concurrent telemetry executions; its Gateway scan and exact aggregates are unchanged. Prior source-backed tenant, pruning, exact aggregate and duplicate-read closure remains valid because these owners and their backend dependencies are unchanged. Bifrost tenant is the authenticated physical-table identity, not an omitted tenant row predicate. No new SQL, migration, authorization boundary or engine hot-path wait was added. No benchmark is required.

## Evidence provenance and execution limits

Task S01b explicitly records the focused query-count selector, ui:check and focused real-server Model/Data journey passing on ad9a0b8bf31966c230471929877d6d4a7ee13d6f. Independent git comparison finds no changes from that commit to this candidate under crates, sdks, scripts or architecture; the coordinator also confirmed unchanged mise.toml, Cargo.toml and Cargo.lock. Those supplied executions therefore cover the exact current implementation/test inputs. Prior round-two closure and execution provenance for FIND-TASK-001-1 through FIND-TASK-001-16 remain valid. Revision-4 Change Request removal remains closed; REQ-031 expiration remains TASK-009 scope.

Fresh focused unit invocation through mise failed before Vitest: pnpm 11.20.0 tried dependency setup in this checkout without UI node_modules and failed opening its store database with ERR_SQLITE_ERROR. Fresh focused Model/Data journey invocation through scripts/postgres/with-test-postgres.sh failed before tests because access to the Colima Docker socket was denied. Both attempts used the exact supplied selectors; the journey used WYRD_UI_INTEGRATION=1 and WYRD_LOG=info. These are environment limits, not test failures or product findings. Fresh ui:check was not repeated after the same dependency setup limitation. Runtime acceptance uses the inspected assertions and candidate-equivalent supplied passing evidence, not these failed setup attempts. Fresh visual rendering was unavailable; affected mock acceptance is source-based and covered by the explicit maintainer ruling.

## Coverage recommendation

REQ-001, S04b: PASS for affected Drift presentation; authorized note exception, existing visual/layout evidence carried forward. REQ-004, S03a/S03b: PASS for actual drift/telemetry and unchanged Model/Data journey assertions. Maintainer hard rule 2, S01b/S03a: PASS for removal of per-owner reads, seven-owner regression, fixed logical-query counts, pruning and SQL ownership. REQ-002/003/030 and unchanged S01/S02/S04 acceptance rows carry forward from round two; no changed dependency invalidates their proof.

The sole remaining blocker from round two is resolved by deletion at its existing owner. This is convergent remediation without added product expectations. No remediation record is needed. Only this review report was written; production source, tests and candidate identity remain unchanged.
