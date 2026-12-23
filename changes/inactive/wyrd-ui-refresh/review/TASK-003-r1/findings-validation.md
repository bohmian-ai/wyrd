# TASK-003 independent findings validation

Subject: base d2b87ea153f82be189d8532e2d4bd497cbc58010; candidate f5aef60f6f2b62f9100d371046f2615957550040. Original task: changes/active/wyrd-ui-refresh/tasks/TASK-003-saved-analytics.md. Approved SPEC-wyrd-ui-refresh revision 4. First review round; no previous findings to close.

Recommendation: SPEC_REVISION_REQUIRED. One material population contract conflict requires a maintainer decision. Sixteen separately validated defects or proof gaps also remain under settled behavior. No correction below chooses the unresolved population semantics.

## Validation method and coverage

Read the revised task-review skill, TESTING.md, implementation-execution.md and spec-driven-development.md from the maintainer-designated wyrd-ui-refresh worktree. Applied root and owning SQL/Python/TypeScript AGENTS.md, the UI skill, maintainer style, approved spec, original task, implementation plan rulings, and owning saved-analytics, security and Oracle architecture sections. Examined the cumulative diff and actual callers, production SQL, schema consumers and assertions. CodeGraph was consulted first; targeted reads covered source its capped responses did not return.

Validated the completed behavior, UI, domain and repository reports, including the domain authority follow-up. These reports provide complementary behavioral, presentation/query, persistence/authorization and machine-projection coverage. Domain coverage includes lifecycle and concurrency invariants; primary coverage includes ordinary failure propagation and proportionality. No additional specialist is required for a distinct unexamined boundary. No finding below relies on agreement alone.

The canonical reconciled requirement/scenario matrix belongs in verdict.md. Source and execution reconciliation supplied for that matrix includes immutable persistence/reopen, typed structural validation, revision conflicts/draft retention, pinned updates/copies, current viewer execution, dependency sharing, archive/creator recovery, Service declarations/handoff, dashboard layout/bindings, bounded deduplication and failure isolation, public projections and mock closure. Generic expiration implementation remains integrated TASK-009 ownership: this task adds no expiration lookup or coordination to ingest/query. TASK-003's stale frontmatter and historical RED/pending prose are not new authority or independent defects. Actual creator-deactivation and four-read-cap assertions exist.

## Contract conflict requiring approval

REQ-010 and finalized design/observe-rum-dashboards.md:189–195 describe scan membership as matching workload_card_uid or a directly declared exact component subject_card_uid. Candidate-added architecture/bifrost-design.md:1243–1251 instead chooses workload matching whenever that column exists, using component matching only when the workload column is absent. Oracle mod.rs:4106–4118 implements that precedence; managed tables carry both columns.

The observable decision is whether an otherwise authorized row with a matching declared component subject belongs when its workload is null or belongs to another Service release. Union includes it; workload precedence excludes it. Exact identifiers do not settle the choice because two releases can declare the same exact component. The accepted mock difference 7 and implementation-plan.md:476 approve real dimension names, not an explicit change in row-selection semantics. The task's 2/4-span assertion proves the implementation's choice, not approval. The fallback architecture sentence is absent from the base, so it cannot silently change the already approved behavioral contract merely by being narrower architecture text.

Independent inspection and the focused domain follow-up found no explicit approved precedence ruling. The maintainer must settle this behavior and align the governing spec and architecture. This is routed as SPEC_REVISION_REQUIRED, not an implementation finding prescribing wider access, and not a request for another query or coordination mechanism.

## Retained findings

### FIND-TASK-003-1 — unsafe relative-range parsing

Validation: CONFIRMED B-02. Classification: VIOLATION. Authority: REQ-007 structural validation, REQ-030 stable errors and AGENTS.md input-safety rules.

Location: crates/wyrd-spec/src/analytics.rs:421, RangeSpec::resolve; reached by DashboardDefinition::validate at :810 and server Analytics::range at service.rs:1221. RangeSpec deserialization accepts a String without an ASCII constraint.

Starting condition/trigger: an authenticated client creates a dashboard with default_range.last equal to "é", or submits it as an execution selection. Expected: the existing stable invalid-definition/range problem, no mutation or execution. Actual: split_at(len - 1) splits the two-byte character at byte 1 and panics before returning DefinitionError. Public body decoding does not make this path unreachable. Consequence: malformed repairable input fails the request through a panic instead of the documented error.

Smallest correction/proof: safely recognize the existing ASCII suffixes in RangeSpec and return the current error for other input. Pure empty/ASCII/multibyte cases plus a focused real-server rejection/no-mutation assertion suffice; preserve valid ranges and the one parser owner.

### FIND-TASK-003-2 — server chart outcomes omit type and cardinality drift

Validation: CONFIRMED B-01. Classification: INCORRECT. Authority: REQ-007 actual-schema validation, REQ-030 shared typed semantics; Visualization's temporal/numeric/string roles.

Location: crates/wyrd/wyrd-server/src/components/analytics/service.rs:1705–1736, conform; compare shared UI shapeChart in packages/ui/src/lib/loaders.ts:198–226.

Starting condition/trigger: run a saved chart after a named numeric stat column becomes Utf8, or its timeseries x becomes Utf8; a multirow numeric stat is another supported mismatch. Expected: schema_mismatch for that panel with its definition retained. Actual: conform checks only column-name membership and, for a stat without y, the count of distinct names. It ignores actual data_type and stat row cardinality. Machine execution can return populated while the shared UI rejects the same result. Existing missing-column assertions do not test this drift.

Smallest correction/proof: complete type/cardinality checks at the existing server conform owner using the current chart contract. Preserve empty/valid outcomes, immutable definitions, dedup and per-panel isolation. Add focused real-server same-name type-drift and multirow-stat assertions plus pure shape cases; use valid temporal fixtures in affected journeys.

### FIND-TASK-003-3 — revision saves omit the required query capability

Validation: CONFIRMED D1. Classification: VIOLATION. Authority: architecture/wyrd-security-posture.md:1062 explicitly requires bifrost_query:read for every save.

Location: crates/wyrd/wyrd-server/src/components/analytics/service.rs:756–837, update; create at :573–585 and copy at :867–873 already use the audited capability check.

Starting condition/trigger: an analytics-only editor/manager with no bifrost_query:read updates an editable dashboard or inline-query chart using its current revision. Expected: permission refusal and unchanged revision. Actual: update checks definition edit access, structure and references but not this capability, then appends a revision. The role combination is shipped and expressly grants no source query right. This finding concerns the explicit save gate, not telemetry disclosure.

Smallest correction/proof: use the existing audited save-capability check in update. Extend the real-server permission/recovery journey to assert refusal and unchanged revision while preserving separate definition-management and execution rights.

### FIND-TASK-003-4 — archive validation loses placement multiplicity

Validation: CONFIRMED D2. Classification: INCORRECT. Authority: REQ-008 and S02e block new placements while preserving existing pins.

Location: crates/wyrd/wyrd-server/src/components/analytics/service.rs:792–809 builds kept as asset/revision pairs; :398 accepts any archived reference whose pair is present.

Starting condition/trigger: dashboard panel p0 already pins C revision 1; archive C, then save p0 plus a newly duplicated p1 pinning the same revision. Expected: preserve p0 but refuse the new placement. Actual: both pass the same kept-set membership check and the new revision persists. The existing archive test creates a wholly new reference and misses this normal duplicate operation.

Smallest correction/proof: distinguish retained placements from newly added placements in current reference validation without extra durable state. A focused HTTP journey should retain/rearrange p0, reject adding or duplicating the archived placement, and verify the stored definition is unchanged after refusal.

### FIND-TASK-003-5 — sharing traverses asset identity instead of exact revisions

Validation: CONFIRMED D3. Classification: INCORRECT. Authority: REQ-008 exact pins, REQ-009 explicit private dependencies, security-posture.md:1063–1068 transitive pinned dependency checks.

Location: crates/wyrd/wyrd-server/src/components/analytics/service.rs:1073–1087, seen.insert(dependency).

Starting condition/trigger: dashboard D pins C revisions 1 and 2, whose saved queries are Q1 and Q2 respectively. Share with a recipient who can read C and Q2 but not Q1, with revision 2 visited first. Expected: PRIVATE_DEPENDENCY and no new grant without inclusion; explicit inclusion covers both query trees. Actual: visiting C revision 2 marks C seen and skips revision 1/Q1. Sharing can succeed incompletely, leaving a panel denied. Viewer execution still checks Q1, so this is not a source-data disclosure claim.

Smallest correction/proof: traverse distinct exact pins while avoiding duplicate grant writes through the current transaction/role-binding owner. Extend the real-server sharing journey with both revisions and different query dependencies; assert atomic refusal and complete authorized inclusion.

### FIND-TASK-003-6 — declared-chart title edits rewrite typed binds

Validation: REVISED UI-1; defect confirmed, correction narrowed. Classification: INCORRECT. Authority: REQ-007 typed definitions and REQ-010 declaration edits through a new version; S03b.

Location: ServiceCharts.svelte:44–63 under cards/detail; lib/service-charts.ts:176–190, editedChart; cards/detail/+page.server.ts:149–150 and :198.

Starting condition/trigger: a valid declared query binds $1 to an integer variable with default 10; open Edit, change only the title and save. Expected: preserve that parameter declaration in the new Service version. Actual: fields preserve SQL but discard parameter declarations; editedChart rebuilds $1 as range_start. The new execution receives a timestamp instead of integer 10. Service validation permits the original binding; the existing no-parameter journey does not detect the rewrite.

Smallest correction/proof: retain existing typed bindings for unrelated edits and keep supported SQL/binding edits structurally valid, refusing unsupported edits without silently rebinding. A new generic binding editor is not required by this finding. Prove a title-only edit, reopen and execution through the real declaration journey while the old version remains unchanged.

### FIND-TASK-003-7 — accepted declared charts are silently truncated

Validation: CONFIRMED UI-2. Classification: MISSING. Authority: REQ-010 and S03b; REQ-011 limits each dashboard execution, not Service declarations.

Location: lib/service-charts.ts:110–120 slices declarations to 20; cards/detail/ServiceCharts.svelte:151–160 renders every declared entry; wyrd-spec/src/card/service.rs:75–91 imposes no matching chart-count cap.

Starting condition/trigger: open a valid Service with 21 distinct valid declared charts. Expected: every accepted declaration is rendered or accessible through a bounded page. Actual: the last entry has an Edit control but no execution, chart or explanation because four built-ins consumed the first execution's capacity. Consequence: an accepted declaration silently disappears from the usable Charts view.

Smallest correction/proof: ordinary bounded paging/batching that makes all accepted charts accessible while retaining the 24-panel execution cap. Verify the twentieth/twenty-first boundary; do not invent a new registration limit to hide the omission.

### FIND-TASK-003-8 — repeated saved pins cause serial metadata N+1 reads

Validation: CONFIRMED UI-3. Classification: VIOLATION. Authority: REQ-011 resolve pinned references once per request; maintainer hard rule 2 repeated reads.

Location: server components/analytics/service.rs:1568–1600, chart_query at :1266–1280, load at :229 and revision_of at :332. SQL ASSET_SQL and REVISION_SQL are separate reads in wyrd-sql/src/queries/analytics.rs.

Starting condition/trigger: execute a dashboard with P placements of the same saved chart pinning one saved query. Expected: each exact pin resolves once within this request/caller context. Actual: every placement serially rereads chart asset/revision and query asset/revision before Bifrost starts. Including the dashboard pair gives 2 + 4P metadata SELECTs; P=2 gives ten instead of six unique definition reads. Later SQL execution deduplication does not fix this. Saved charts with inline queries use 2 + 2P.

Smallest correction/proof: reuse resolved exact pins locally within the request through existing owners, preserving current authority and required audit decisions. No cross-request cache or durable state. Add focused repeated-pin resolution-count proof beside query deduplication.

### FIND-TASK-003-9 — independent family execution is unnecessarily serialized

Validation: CONFIRMED UI-4. Classification: VIOLATION. Authority: maintainer hard rule 2 independent reads run concurrently.

Location: cards/detail/+page.server.ts:118–131, loadCharts, especially :128–130.

Starting condition/trigger: open Charts with a family dashboard and a slow built-in/declared read. Expected: family execution begins when its list is available. Actual: Promise.all waits for the complete built-in execution as well as the list, then starts family execution. The two executions have no such data dependency, so family charts inherit the whole first execution's latency.

Smallest correction/proof: chain family selection/execution from the list while the unsaved execution remains in flight. A deterministic held-first-execution test should prove family execution starts before that hold is released; preserve the existing per-execution concurrency cap.

### FIND-TASK-003-10 — cost grand total is computed outside SQL

Validation: CONFIRMED UI-5. Classification: VIOLATION. Authority: maintainer hard rule 2 SQL aggregation/exact aggregates; UI skill server-owned aggregation; TASK-003 single-currency total ruling.

Location: lib/service-charts.ts:153–165, costTotal, and usage SQL at :70–77.

Starting condition/trigger: Model usage returns several costed buckets sharing one currency. Expected: the same SQL read derives the same-currency total; the UI formats it. Actual: SQL returns bucket sums after casting cost to DOUBLE and the browser converts/sums them again with Number/reduce. Passing the currency fixture does not waive the explicit aggregation boundary. The ruling specifies the same grouped read, not browser-owned aggregation.

Smallest correction/proof: derive the total and its currency eligibility within the existing SQL read, retaining appropriate source precision until formatting. Use a conventional aggregate/window expression, not another query or durable measure. Assert multiple buckets and mixed-currency omission against real query results.

### FIND-TASK-003-11 — declared-panel layout has an unapproved mock deviation

Validation: CONFIRMED UI-6. Classification: DRIFT. Authority: maintainer hard rule 1, UI skill mock priority, S05a.

Location: design/mock/src/pages/ServiceCharts.svelte:283 onward gives the first declared panel flex 2 with minimum 320px and the stat panel flex 1 with minimum 200px; production cards/detail/ServiceCharts.svelte:151–160 and :284–288 use equal 300px-minimum grid columns.

Starting condition/trigger: open the desktop Charts view/editor with the mock's timeseries followed by a stat. Expected: approved proportions and wrapping. Actual: equal columns. Task mock difference 9 records it, but neither the accepted differences 1–7 nor another ruling authorizes it. This concerns available layout, not missing server data. The selected outline is implemented and is not alleged missing.

Smallest correction/proof: use the mock's declared-panel proportions/wrapping with the shared Chart, removing the conflicting equal-grid treatment for those panels. Compare matched-width light/dark view/editor captures. No new layout engine is needed.

### FIND-TASK-003-12 — Service editor lacks the ruled schema preview

Validation: CONFIRMED UI-7. Classification: MISSING. Authority: implementation-plan TASK-003 ruling, edit Shape checks from structural validation plus one preview.

Location: cards/detail/ServiceCharts.svelte:170–210 and cards/detail/+page.server.ts actions.chart/declare. The existing dashboard editor's preview path already uses shared analytics execution.

Starting condition/trigger: edit SQL or column mappings in a Service chart. Expected: the ruled preview exposes the actual schema outcome under current viewer authority and Service population. Actual: editor fields, YAML text and binds lead directly to save; no query preview action/outcome exists and the actions do not execute a preview. YAML text is not result-schema verification. Accepted omission of the original mock checklist does not remove its ruled replacement.

Smallest correction/proof: reuse shared analytics preview and show its outcome in this editor. Preserve structural save semantics; do not make preview success a new prerequisite to persistence. Prove a mismatched edit's preview without changing the old Card.

### FIND-TASK-003-13 — required page query-count and obsolete-read proof is incomplete

Validation: CONFIRMED UI-8. Classification: EVIDENCE_GAP. Authority: maintainer hard rule 2 actual query-count regression; REQ-011 cancellation; S04c/S04d.

Location: ui-pages.integration.test.ts:4539–4646 and :5233–5381; dashboards-host.test.ts; BFF dashboards/[id]/run/+server.ts; server run_panels.

Expected proof: actual production page paths assert Bifrost query counts for load/range/layout interactions, and superseding an in-flight execution settles obsolete real backend reads while the new selection remains useful. Available assertions: analyticsTap records HTTP routes; host tests abort a mocked Execute; separate pg_analytics fixtures measure isolated server dedup. The browser changes range after the previous execution has finished. One POST can execute many Bifrost queries, and a mocked abort cannot prove SvelteKit/fetch/Axum disconnect settlement.

The existing deterministic four-read-cap test at server analytics/service.rs:1811 has no supplied candidate-bound execution result. A separate focused evidence check confirmed the recorded integration 5/5 command excludes library tests; spec/Oracle tests and Clippy do not execute this server-library test. This is an execution-only subgap, not missing test implementation.

Consequence: explicit performance and cancellation claims lack their required connected runtime proof; this does not establish that cancellation implementation is wrong.

Smallest correction/proof: extend the focused production browser/BFF/server journeys with actual query-count and deterministic in-flight settlement assertions, reusing existing test support. Assert fixed Service queries plus distinct declared/family reads, no query from editor/layout-only changes, and obsolete read settlement after supersession. Execute and record the existing cap test with mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=components::analytics::service::tests::panel_reads_never_exceed_the_concurrency_cap)'; that subgap needs no source/test edit. Production changes are needed only if the behavioral proof exposes a defect; no new cancellation protocol is prescribed.

### FIND-TASK-003-14 — Python cannot request exact-version asset-list context

Validation: CONFIRMED REPO-1. Classification: MISSING. Authority: REQ-010 version-only definition reads, REQ-030 first-class clients, wyrd-design Saved analytics service_uid listing contract.

Location: sdks/wyrd-sdk-python/src/analytics.rs:73–82 and python/wyrd/analytics/__init__.pyi:95; server list at components/analytics/service.rs:513–552 uses service_uid to establish exact viewed Card authority.

Starting condition/trigger: a reader authorized only for one Service release lists its family charts/dashboard through Python. Expected: send the existing exact service_uid filter and discover authorized placements without family-wide rights. Actual: Python list accepts only include_archived and hardcodes service_uid, service_family and kind to None. The only available call cannot establish the version context, so the server omits those family assets. Other projections can send it.

Smallest correction/proof: expose existing list filters through the Python native boundary and authored signature, preserving current include_archived calls and shared-client delegation. A focused Python journey should list as a release-only reader, see its family placement, and refuse another release; verify the other existing filters are forwarded.

### FIND-TASK-003-15 — Python stubs erase closed contract shapes

Validation: CONFIRMED REPO-2. Classification: VIOLATION. Authority: REQ-030 typed schemas; Python AGENTS.md precise authored types, Any only for open input; maintainer style.

Location: sdks/wyrd-sdk-python/python/wyrd/analytics/__init__.pyi:11, :21–75, :186 and :254–296.

Starting condition/trigger: a typed Python consumer authors or consumes saved analytics. Expected: existing closed discriminants, required fields, pin/binding shapes and result branches are represented accurately. Actual: AnalyticsDefinition and execution requests/results are dict[str, Any]; all fields in create/update TypedDicts are optional. create({}) and structurally invalid nested definitions satisfy the declarations, and result branches become Any. Server validation still exists; this is projection loss, not absent runtime validation.

Smallest correction/proof: author precise TypedDict/tagged unions with correct required/optional fields for existing wire shapes, keeping truly open result cells/values open. Use existing typing/lint checks and narrow compile-time valid/invalid shape fixtures. No runtime model framework or dependency is required.

### FIND-TASK-003-16 — new Rust items miss the mandatory rustdoc gate

Validation: CONFIRMED REPO-3. Classification: VIOLATION. Authority: AGENTS.md every changed Rust item requires rustdoc and fallible items require Errors; implementation-plan pre-review rule repeats it.

Location/evidence: server components/analytics/service.rs:1686 kind_of is undocumented, with its description displaced onto run_bounded at :1666. New fallible helpers stored :93, wire :98, on_asset :103, access :192, require :263, summary :290, asset :315, revision_of :332, require_family_write :345, check_references :368, insert :621, check_declaration :661, service :697, grants :993, bind :1130, range :1221, population :1234, chart_query :1266 and prepare :1288 lack Errors sections. Also wyrd-spec/src/analytics.rs:623 column and wyrd-sql/src/queries/analytics.rs:221 insert_revision. New test helpers at spec analytics.rs:1480/:1487 and server analytics/service.rs:1744 have no rustdoc; variable's expect also has no Panics documentation.

Trigger/consequence: this candidate is submitted with an explicit merge-blocking documentation gate unmet. Clean Clippy does not inspect this textual requirement. This is a required bounded documentation correction, not subjective refactoring.

Smallest correction/proof: document actual roles/error/panic conditions at their owners, restore the displaced description and audit the task's changed Rust items for the same rule. Source inspection plus formatting/applicable existing checks establish closure; no behavior change is required.

## Rejected and revised proposals

- D4: REJECTED as a blocking finding. Its trigger is direct asset GET/list after Service authority revocation. Security-posture.md:1049–1056 expressly lists maintainer access separately from family authority; REQ-010's current exact-version-view check does not by itself require revoking that independent direct definition access. Scoped execution calls service with the selected UID before loading the asset and checks current Service authority. Removing the shortcut would choose a stronger unapproved denial from conflicting general wording. No remediation is created for D4.
- UI-1: retained as FIND-TASK-003-6 with the correction narrowed to preserving declared typed bindings. Requiring a new general binding editor/control would exceed the demonstrated defect and the approved mock boundary.
- UI report's additional metrics-semantics observation: not retained. It is not a validated proposal with a settled required interpretation; no optional redesign is added.
- Population: routed as the explicit contract conflict above, without an implementation finding selecting either population.
- Historical RED order, stale frontmatter/pending notes, absence of a Dashboard mock, benchmark absence and sandbox setup failures: not findings.

## Query-audit reconciliation

The UI report's counts were checked against fixed SQL, loadCharts, dashboard page/BFF and server run_panels, chart_query, load and revision_of. Its distinction between requests, Bifrost queries and scans is correct: without declarations the Service executes four queries with five source scans, not one query. Every fixed scan has lower/upper time predicates, with tenant authority supplied by Oracle. User-authored SQL may choose its own binds and scan range; its absence of a time predicate is not silently represented as automatic pruning.

Let D be included declarations, U be distinct prepared SQL/bind/population reads and P be saved placements. Service load/range uses U(three built-ins + metrics + D), normally 4 + D, plus U(family panels) in a separate request when a family dashboard exists. Opening its editor executes zero queries. Saving reloads and performs associated-definition EXPLAIN planning, which reads no result rows. Scoped or unscoped Query Run submits one query. Dashboard library executes zero Bifrost queries; opening/range executes U(panels), at most four concurrently; preview executes one; layout/drawer/access mutations execute zero before any save reload. Arbitrary authored queries can contain several scans.

Metadata counts remain separate: a saved execute starts with two dashboard SELECTs; repeated saved charts with inline queries add 2P, or charts with saved queries add 4P. A scoped execute adds its Service read. Opening a dashboard additionally uses two asset GET SELECTs and one chart-list SELECT. Duplicate exact SQL reads are request-local; different requests/callers share no result cache. Metric discovery uses one grouped query, not per-name queries. Findings 8–10 and 13 retain the actual violations/proof gaps; no speculative equivalence rewrite of arbitrary SQL is requested.

## Verification limits and final reconciliation

No new runtime execution is claimed by this validation. Inspected actual assertion bodies and the task's supplied execution records. The supplied candidate lint log ends with Finished and exit 0, and the orchestrator's cumulative diff whitespace check passed. The task records server analytics 5/5, MCP/discovery 3/3 and dashboard browser PASS 1/1, with scoped commands for shipped language/browser proof. Older rows saying HTTP-only or creator-deactivation pending are superseded by actual later surfaces/assertions, not treated as missing implementation solely from prose.

The four-read cap has a deterministic source test at server analytics/service.rs:1811, and existing server fixtures assert real query deduplication. The independently checked absence of a cap-test execution result and the missing actual page-count/obsolete-query settlement assertions are the bounded proof subgaps in finding 13. Initial mise trust-state failure was an environment limitation and was recovered with temporary state/trusted-path configuration. No Cargo/browser rebuild or source/test modification was performed here, no benchmark was authorized or run, and no per-scenario TDD-order judgment was made.

All retained corrections use existing owners and conventional validation, revision, sharing, SQL, layout or test behavior. None requires a new coordination protocol, extra durable state, exactly-once extension, generic framework, cross-viewer cache or replacement execution engine. Source remains the immutable candidate; only review records are changed.
