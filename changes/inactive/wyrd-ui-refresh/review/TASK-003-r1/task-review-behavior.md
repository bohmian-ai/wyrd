# TASK-003 behavioral review

Subject: base d2b87ea153f82be189d8532e2d4bd497cbc58010; candidate f5aef60f6f2b62f9100d371046f2615957550040; approved SPEC-wyrd-ui-refresh revision 4; original task changes/active/wyrd-ui-refresh/tasks/TASK-003-saved-analytics.md. Reviewed the cumulative two-commit diff. HEAD remained the candidate and production source/tests were not changed.

Authority: AGENTS.md; revised wyrd-task-review skill and TESTING.md, changes/implementation-execution.md, changes/spec-driven-development.md from the maintainer-designated wyrd-ui-refresh worktree; agent_docs/index.md, rust.md, errors.md, maintainer-style.md and agent-surfaces.md; specification REQ-001, REQ-007–011 and REQ-030; architecture/wyrd-design.md Saved analytics, architecture/wyrd-security-posture.md Saved analytics access, architecture/bifrost-design.md immutable planning and source authority. The current specification assigns generic physical expiration to TASK-009; TASK-003 must preserve its integrated predecessor rather than add a second expiration owner. Superseded TDD order and old task frontmatter do not determine acceptance.

## Scope and navigation

This report covers primary behavior, scenario/assertion strength, execution ownership, schema validation, ordinary failure isolation and proportionality. Separate selected reports own detailed UI/mock/query auditing, authorization/persistence lifecycle, and machine projections/rustdoc. Their results remain necessary for acceptance.

Contracts and pure bindings: crates/wyrd-spec/src/analytics.rs and card/service.rs. Behavior: crates/wyrd/wyrd-server/src/components/analytics/service.rs and routes.rs. Execution: query/collect.rs → query/service.rs → vala-bifrost-redux Oracle planning, with request-local population carried in AuthorizedQueryContext. Consumers: shared client Analytics and thin SDK/MCP/CLI adapters, ServiceCharts, dashboard routes, dashboards-host.ts and shared Chart shaping. Proof owners: server integration pg_analytics.rs, SDK saved_analytics journeys, UI ui-pages.integration.test.ts, dashboards-host.test.ts and in-module tests. CodeGraph was consulted before tracing source; targeted source reads covered material not returned by its capped responses.

## Coverage evidence for reconciliation

These rows identify inspected evidence, not a substitute for the final reconciled verdict matrix.

| Requirements / scenarios | Inspected implementation and assertions | Assessment within primary scope |
|---|---|---|
| REQ-007; S01a–e | analytics contracts and server create/get/revisions/copy; pg_analytics::saved_assets_persist_as_pinned_immutable_revisions saves all three resource kinds, gets immutable r1 after r2, checks stale-base conflict and pinned dashboard layout, lists resources and copies onto an independent identity; start_replica reopens persisted state. | Credible positive persistence/revision evidence; machine parity remains specialist-owned. |
| REQ-007; S01b/f | QueryDefinition::validate and structural save before insert; pg_analytics invalid binding assertion and missing-column schema_mismatch while stored definition remains unchanged. | FAIL for complete schema validation: B-01. No requirement for historical RED. |
| REQ-008–009; S02a/b | update uses base revision; explicit pins and copy provenance; browser stale-save draft preserved and retry over current revision verified through real TS client. | Core persistence behavior supported. Explicit update of one placement and other UI assertions remain UI report-owned. |
| REQ-009; S02c/d | sharing_never_publishes_a_private_dependency asserts non-enumerating 404 before share, private dependency refusal, explicit dependency sharing, viewer edit refusal and revocation. archive/recovery journey asserts execution denied for definition-only manager. | Positive/negative seam evidence present; domain specialist decides lifecycle and permission defects. |
| REQ-008–009; S02e/f | archive_blocks_new_placements_and_recovery_grants_no_data archives query, refuses new placement, executes existing pinned chart, actually revokes creator through principals HTTP, retains recipient execution and maintenance history, refuses an unshared reader, reassigns maintainer with analytics_manager, denies source execution/create. | Current source covers creator deactivation despite stale task prose saying pending. No stale-prose-only finding. |
| REQ-010; S03a–d | ServiceSpec validation; population resolves selected readable exact Service; Card declaration writer binds exact reference UIDs before persistence; Oracle inserts scan-local restrictions before optimization, including CTE/join/subquery paths. Browser Service journey seeds two releases and asserts 2/4/0 spans after new declaration, family save refusal for version-only writer and Query handoff UID/SQL/binds. | Source and connected journey support exact-population design. UI mock fidelity and query count remain specialist-owned. |
| REQ-011; S04a/b | DashboardDefinition bounds read-only closed panel enum to 24 and 12-column grid; QueryDefinition::bind uses typed values/defaults; server dashboard journey asserts one resolved range, variable 42/default 3, unknown-variable refusal, selected-panel result and unchanged revision. Browser journey moves, places, saves, conflicts and duplicates persisted dashboard. | Structural validation has malformed-range defect B-02. Detailed arrange/resize and UI variants remain UI report-owned. |
| REQ-011; S04c | run_panels resolves definitions before committing metadata transaction, serializes exact ExecutedQuery as request-local dedup key; run_bounded uses buffer_unordered(4). Dashboard server journey asserts read-decision delta 1 for four identical reads plus planning failure. Current source includes deterministic panel_reads_never_exceed_the_concurrency_cap, exercising 12 reads and asserting peak 4 and correct outcome slots. | Source and dedup assertions support bounded scheduling. Concurrency test exists despite stale pending prose; no new execution was obtained in this report. Validator must reconcile recorded execution strength. |
| REQ-011; S04d | Per-panel prepare/read failures are outcomes; conform failure does not remove definitions. CancellationToken drop guards wrap request-local execution and BoundedQuery consumes the token. dashboards-host test checks obsolete request abort; browser journey counts one run per range. | Failure isolation has credible positive evidence. Browser-to-backend cancellation propagation and its proof remain UI specialist-owned, rather than inferred solely from a drop guard. |
| REQ-001/030; S05a | Shared renderer/WyrdView, generated contracts, Rust client and language projections, architecture updates and browser assertions inspected in cumulative diff. | Final acceptance needs selected specialist findings; UI/source authority is the approved mock and recorded rulings, not baseline component convenience. |

## Proposed findings

### B-01 — INCORRECT: execution does not detect chart type or shape drift

Requirement: REQ-007 requires execution to validate the actual schema and report drift without deleting the asset; REQ-030 preserves typed, shared semantics across shipped consumers. The visualization contract describes temporal timeseries x, numeric y/stat and string bar x/series. Existing shared renderer shape rules are the consumer semantics.

Location: crates/wyrd/wyrd-server/src/components/analytics/service.rs:1705–1736, conform. Affected existing consumer: crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/loaders.ts:198–226, shapeChart, called from src/lib/dashboards-host.ts:76.

Starting conditions and trigger: a saved timeseries references a source whose x column changes from Timestamp to Utf8 while retaining its name, or a stat's numeric n changes to Utf8. Preview/run that saved chart through POST /analytics/execute or a saved/unsaved dashboard. An equivalent deterministic real-source case is a stat y=n over SELECT CAST('changed' AS VARCHAR) AS n FROM bifrost.traces.spans LIMIT 1 with an existing span.

Expected: the execution reports schema_mismatch for that panel and leaves its immutable definition intact. Every consumer sees the same valid/invalid chart classification.

Actual: conform builds only a set of column names and checks for missing names; its sole additional test is the number of distinct names for stat without y. It never reads columns[].data_type or stat row cardinality. These examples return populated from HTTP/SDK/MCP/CLI even though the UI's shapeChart rejects them. A multirow numeric stat similarly passes the server while the renderer rejects it. Source-backed corroboration: the Rust SDK journey uses COUNT(*) AS t as a timeseries x and asserts populated, although t is Int64 and cannot meet the existing temporal x rule.

Consequence: machine previews incorrectly certify a chart that cannot render, and actual source type drift is not reported by the server execution owner. Current missing-column tests cannot expose it.

Smallest correction: complete validation in the existing server conform owner against the already supported visualization type/cardinality rules. Preserve definitions, per-panel isolation, valid/empty results and identical-read sharing. Add focused real-server saved-chart execution proof for same-name type drift and a multirow stat, plus bounded pure validation coverage; update affected journey fixtures to valid temporal chart input rather than weakening the chart contract. No new validation framework or durable state is required.

### B-02 — VIOLATION: malformed non-ASCII relative range panics instead of returning a stable validation problem

Requirement/authority: REQ-007 structural definition validation, REQ-030 stable errors, AGENTS.md prohibition on unchecked parsing/input panics, and agent_docs/errors.md repairable validation failures. RangeSpec's documented public contract explicitly returns DefinitionError for malformed relative spans.

Location: crates/wyrd-spec/src/analytics.rs:421, RangeSpec::resolve. Reached from DashboardDefinition::validate at 802 and server create/update/execute-dashboard-definition; also from Analytics::range on execution selections.

Starting conditions and trigger: an authenticated client submits a dashboard whose default_range is {"last":"é"}, or submits that relative range in execution selections. Deserialization accepts String, and the server calls the public resolver.

Expected: reject with the ordinary stable invalid-definition/range problem, with no persisted mutation or execution.

Actual: last is two UTF-8 bytes; split_at(last.len() - 1) splits at byte 1, which is not a character boundary, and Rust panics before DefinitionError can be returned. The same failure applies to a duration ending in an unsupported multibyte unit. This is a direct malformed-input path, not an unspecified business semantic.

Consequence: a normal public validation path produces a panic/failed request instead of its documented repairable error; affected task-local pure tests cover only ASCII examples.

Smallest correction: parse the supported ASCII suffix safely in the existing RangeSpec resolver and return its current invalid error for all other input. Add focused pure cases for empty, unsupported ASCII and multibyte ranges and one real server rejection assertion proving stable error/no mutation. Do not change valid range semantics or introduce another range parser owner.

## Verification and limits

Inspected actual assertions and recorded commands/results rather than accepting scenario names as proof. Supplied orchestrator lint log at /home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-003-r1-lints.log ends with Finished and exit 0. The task records server analytics 5/5, MCP/discovery 3/3 and the dashboard browser journey PASS 1/1, with scoped commands for the other language and UI journeys. Some individual rows retain historical pending limitations despite later implementation; those are not treated as defects by themselves.

This report did not run Cargo, Docker, pnpm or browser verification. Initial mise trusted-config writes were sandbox-denied; a /tmp MISE_STATE_DIR recovery was supplied by orchestration. Existing warm target is outside writable roots and no second build/cache was invented. Proposed defects above are source-proven; missing fresh review execution is a verification limit, not a product failure. Final proof status and other selected boundaries require independent reconciliation.

No new coordination protocol, persistent state, cache, generic framework or benchmark is requested. Correct schema validation and safe range parsing belong in current owners and follow conventional chart/dashboard behavior.

## Focused addendum — four-read cap execution evidence

Independently checked the validator's new evidence subgap using only the original task's final evidence and supplied lint log; no test/build was executed for this addendum.

The deterministic test exists at crates/wyrd/wyrd-server/src/components/analytics/service.rs:1811, panel_reads_never_exceed_the_concurrency_cap. It calls the actual run_bounded owner with 12 reads, tracks in-flight/peak reads, asserts peak exactly MAX_CONCURRENT_PANEL_READS (4), and verifies every returned outcome lands in its corresponding slot. Its assertions are appropriate narrow deterministic proof for REQ-011's scheduler bound alongside the recorded real-server scheduling/dedup journey.

The supplied evidence does not establish that this test executed. TASK-003 S04c still states that the four-concurrent cap has no deterministic test yet. S05a records the server command with --test integration and filter pg_analytics, yielding 5/5; that target excludes the service.rs library unit test. Other recorded --lib commands select wyrd-spec analytics tests or vala-bifrost-redux population tests, not wyrd-server. The supplied lints log contains Checking/Finished and exit 0; mise.toml:55–60 identifies its all-targets action as cargo clippy, which compiles/checks test targets but does not run test assertions. No supplied log or task entry names a completed execution of the cap test.

Assessment: CONFIRMED EVIDENCE_GAP under REQ-011 and S04c, available-but-inadequate proof, not an assertion that the cap implementation is defective and not merely the absence of a reviewer rerun. The implementation ships an adequate focused test but the submitted execution evidence excludes it. The smallest closure is valid candidate-bound execution evidence for the existing exact test, recorded in the existing S04c evidence; no production change or new test machinery is required. The focused runner is:

    mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=components::analytics::service::tests::panel_reads_never_exceed_the_concurrency_cap)'

Use the canonical owning feature configuration if required by the existing server test lane. Preserve the existing real-server journey proof; the deterministic test supplements that proof rather than replacing it.
