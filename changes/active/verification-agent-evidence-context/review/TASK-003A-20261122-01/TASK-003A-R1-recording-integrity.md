---
id: TASK-003A-R1
kind: remediation
status: ready
spec: SPEC-verification-agent-evidence-context
spec_revision: 8
original_task: TASK-003A
findings: [FIND-TASK-003A-1, FIND-TASK-003A-2, FIND-TASK-003A-3, FIND-TASK-003A-4, FIND-TASK-003A-5]
---

# Preserve recording integrity and honest recorded reads

A scientist must be able to resume an output, survive ordinary delivery retries, and trust that complete evidence refers to the exact recorded destination. Correct the five validated gaps within the existing shared Run writer, server admission and HistoryReader owners. Preserve revision 8 behavior and the already verified normal recording journeys. Verify that every distinct TASK-003A query shape follows the approved query design and demonstrates its intended filtering, projection and pruning behavior.

## Subject and authority

Original task: `../../tasks/TASK-003A-experiment-storage-queries-table-outputs.md`.
Approved contract: `../../spec.md`, revision 8, REQ-001/004–007/009 and its read/query/native-output appendices.
Reviewed base: `2fd4f9c77c7b704ad904b8676993a6a1bfc399e5`.
Reviewed candidate: `036d5cef7cb2515fb27fdfa126db4e8d09bf5d46`.
Finding definitions, exact locations and source evidence are authoritative in this review's `findings-validation.md`; `verdict.md` contains the acceptance matrix.

On 2026-11-22, after the review, the maintainer explicitly approved expanding this remediation to require optimization verification for all distinct task-related query shapes. The required verification below is a maintainer scope addition supporting REQ-007/009, not an independently discovered sixth finding or a new latency/capacity promise. The original five finding IDs and their validated evidence remain unchanged.

Owning authority remains architecture/wyrd-design.md (Experiment), architecture/bifrost-design.md (Experiment tracking history and existing catalog/ack/query boundaries), architecture/wyrd-security-posture.md (tenant binding), applicable AGENTS.md and TESTING.md.

## Correction boundary

| Finding / diagnosed gap | Existing owner and smallest required correction | Preserve / affected consumers |
|---|---|---|
| FIND-TASK-003A-1; REQ-009: latest-metric relation still ranks observations with row_number instead of the agreed narrowed ordered aggregation | HistoryReader's shared latest-metric SQL construction. Use approved ordered latest-value aggregation and safe source narrowing where applicable. Prove the production query shape as well as results. | Exact step/time/sequence/ordinal ties, half-open bounds, missing values, conditional joins, query-bound cursors. Affects search/ranking and hydrated latest summaries. No numerical performance target. |
| FIND-TASK-003A-2; REQ-005/007/009: a later degraded hydration query can leave an earlier complete flag in the response | Existing HistoryReader visibility state and Tracking response assembly after all required queries. Make final recording state reflect degradation consistently, preserving complete-only eligibility. | Get/search/metric history/artifact inventories; existing Failed/truncated execution errors. Do not turn component degradation into a shared-service outage. |
| FIND-TASK-003A-3; REQ-001/009: sequential resume discards bound output registration context and omitted layout becomes conflicting defaults | Shared ExperimentRun resume/output owner, reusing persisted output binding and existing catalog description/validation. Resume normal append without requiring the caller to reconstruct initial layout. | Same destination UID/name, accepted totals, custom and mandatory identity Blooms; explicit incompatible schema/layout refusal and initial-registration rules. |
| FIND-TASK-003A-4; REQ-004/005/006/009: output reports bypass the periodic writer and can replace its deferred request's sole server replay key | Existing shared Run delivery/retry owner. Serialize or route output reports through its unresolved retry lifetime, so an accepted metric request cannot become a new operation after a later report. | Bounded buffering/periodic delivery, local enqueue semantics, Arrow batch retry identity, partial accepted output rows, explicit delivery failure. No new replay ledger or multiwriter protocol. |
| FIND-TASK-003A-5; REQ-006/009: direct HTTP output admission trusts an unresolved UID/name pair and completeness counts by name while ignoring stored UID | Existing server output-binding admission plus tenant catalog authority and output completeness owner. Validate exact resolved identity before accepting a binding and retain it when granting/counting reads. | Direct HTTP and Rust paths agree; valid typed-empty outputs, correct binding replay, tenant-bound grants. Invalid or unresolved identity cannot certify Complete. |

Do not add endpoints, registries, projection workers, durable replay ledgers, SDK wrapper/UI work, benchmark targets, schema backfills or destructive resets. Do not repair TDD history by undoing correct code. Follow test-first execution for new correction scenarios and record actual RED/GREEN evidence against the closure entries below.

## Observable closure scenarios

1. **Aggregate the selected latest series** (FIND-TASK-003A-1; original scenarios 2–4). Use the production HistoryReader builder with named metrics, selected Run IDs/cohort and repeated/tied observations. Inspect its generated/optimized query shape for narrowed ordered aggregation and assert unchanged latest values, missing-metric behavior and interval-versus-lifetime results. Owning server unit/SQL integration tier; reuse existing latest/projection fixtures. Retain focused SDK search/SQL parity coverage where observable behavior changes.
2. **Do not certify later degraded reads** (FIND-TASK-003A-2; scenario 8). With a terminal Run initially complete, make the completeness query succeed and a subsequent hydration/history query return a validated Degraded terminal with partial rows. Assert no successful complete response across the affected response owners, including complete-only search. Keep Failed/truncated execution error assertions. Use the existing query terminal/fault seam at the owning tier; add a focused real server journey where needed to establish wire-visible recording state.
3. **Append after sequential custom-layout resume** (FIND-TASK-003A-3; scenarios 5–6/8). Log an output with an extra eligible Bloom, stop the handle unfinished, resume the same Run and append with omitted layout. End and read through Bifrost: same table UID/name, both batches once, preserved layout, exact terminal total and Complete. An explicit incompatible layout is still refused. Tier 1 real Rust SDK/server/Bifrost.
4. **Retry one accepted recording while publishing a table** (FIND-TASK-003A-4; scenario 7). Deterministically accept a metric records request and surface retryable acknowledgement failure. While its automatic retry is deferred, exercise log_table on that one handle; settle and close. Assert one metric observation, one accepted-count increment, correct output rows/totals and Complete. Preserve unchanged retry identity and changed-content refusal. Use owning real transport/server acknowledgement fault seam; no sleeps, unsupported multiwriter scenario or disconnected mock substitutes.
5. **Refuse mismatched resolved output identity** (FIND-TASK-003A-5; scenarios 6/8/9). A plain HTTP caller reports a valid registered output name with a different UID, including a zero-row claim. Assert refusal before binding acceptance and unchanged recorded output inventory. A retained mismatched/unresolved output cannot establish Complete. Valid zero-row output still completes; correct tenant binding remains enforced. Tier 1 HTTP/server/Bifrost plus focused completeness-owner test for inconsistent retained evidence.


6. **Verify every distinct task query shape** (maintainer-approved verification expansion; REQ-007/009; original scenarios 2–5/8–9). Complete the query-family coverage and evidence below before remediation acceptance. Group equivalent builders/operators and identify their callers; cover meaningful variants without enumerating every filter combination. Existing result tests may be reused when their assertions, dependency boundary and execution remain valid, but they do not substitute for plan or real-provider evidence.

## Required query optimization verification

Use the approved SQL construction in `../../design/experiment-storage.md#sql-construction-and-execution`. Verify production-generated queries and the six relational journeys, including their downstream read paths. Record test/assertion locations and actual execution results under closure scenario 6 for each family:

| Query family | Required variants and properties |
|---|---|
| Recorded Experiment discovery and Run selection | One exact Experiment and cross-Experiment discovery; supplied/omitted Run IDs and independent date bounds; current-state predicates after latest revision selection; requested child semijoins without row multiplication. |
| Metric/parameter search, comparison and top-N | Named metric predicates and metric ordering, shared latest relation where applicable, typed parameter filters, safe candidate/cohort narrowing, ordered latest aggregation before value predicates, missing values and deterministic ties. Cover all six approved relational journeys. |
| Run readback and page hydration | Latest summaries, parameters, associations/current or historical Artifact outputs and hardware metadata; hydrate returned Run IDs only, project needed fields and omit unrequested dependencies. |
| Metric history and hardware sample pages | Exact Experiment/Run and optional observation/series bounds, narrow projections, supported ordering and exact keyset continuation. Preserve separate hardware dimensions and interval-versus-lifetime metric semantics. |
| Recording completeness and complete-only search | Four child-kind counts plus every native output, exact Experiment/Run through closed sequence, independent of chart bounds, eligibility before returned-page selection and refill. Preserve legitimate history aggregation and recounts; no page-proportional-work claim. |
| Native table-output reads | Discovered exact table identity and Experiment/Run selection, requested columns and applicable bounds, including empty outputs; preserve identity Blooms and ordinary Oracle behavior. |

For each distinct shape, require all three evidence layers:

1. **Correctness and plan regression tests.** Exercise the production builder/executor, assert approved aggregate/operator properties, safe source predicates, narrow projections, conditional joins and correct filter/order/cursor/LIMIT placement. Pair these assertions with results covering ties, missing values, omitted/supplied independent bounds and paging where relevant. Prefer focused semantic plan assertions to full plan snapshots or spelling-only SQL checks; do not force DataFusion join algorithms or assume a CTE is materialized. The existing HistoryReader EXPLAIN test uses MemTables and can prove logical/operator properties, not production storage pruning.
2. **Real Oracle execution and scanned-work tests.** Use real server/Bifrost recordings with published Parquet arranged across relevant partitions/files/row groups, including irrelevant Runs/Experiments/metric names. Compare selective and broad controls with known expected results; use equivalent-result controls when comparing alternative query formulations. Assert query-scoped scanned rows/bytes and relevant file/row-group/Bloom pruning or projection savings using existing Oracle telemetry/test owners. Demonstrate reduced work where the fixture and supported access path should prune; identify inapplicable pruning dimensions rather than demanding every mechanism on every query. Include live or mixed visibility where it materially changes a task query's provider path, and distinguish live rows examined from physical Parquet scan facts. A correct result, MemTable plan or LIMIT alone is insufficient evidence of storage efficiency.
3. **Controlled comparative measurements.** Reuse existing benchmark/measurement owners to compare candidate and reviewed-candidate query paths on identical representative datasets and requests. Record exact source identities, data cardinality/distribution/layout, host, cache conditions, warmup/repetitions and validity/omissions; measure latency and scanned work, plus peak memory/spill evidence where supported, explicitly identifying unavailable measurements. Compare results before performance: preserve the approved semantics, and explain any baseline variant that cannot represent them. Keep wall-clock thresholds out of routine regression tests; assert stable structural and scan-reduction properties there. Record measured improvements, regressions and unresolved results honestly. No fixed speedup, latency/capacity target or universal optimality claim is introduced. An unexplained regression or absent required evidence leaves this verification incomplete.

Reuse `HistoryReader::a_search_scans_only_the_tables_and_series_it_reads` for builder-plan coverage and existing real Oracle journeys in `crates/wyrd/wyrd-testing/tests/bifrost/oracle/{published,distributed}.rs` for query-scoped scan facts, selective/broad controls and projection/pruning assertions. Follow `benchmarks/README.md` for controlled measurements and validity. Keep detailed measurement artifacts in the existing runner's artifact location, with references in scenario 6; this review directory holds reports/remediation only. Extend the narrow existing owners as needed; do not create another query engine or benchmark framework.

## Runners and evidence

Read the owning mise task before execution. Existing environment-owning lanes: `test:rust-sdk:journey`, `test:bifrost:journey:server`, `test:bifrost:journey:mcp`, `test:cli:journey`; use focused selectors for affected corrections rather than these complete suites. Reuse the original task's repository-managed Postgres wrapper and migration setup through mise. Confirm actual test names before recording commands.

For unit tests use `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=<actual owning test>)'` or the corresponding wyrd-client owner. For real journeys use the repository-managed Postgres lifecycle and `cargo nextest run --locked -p wyrd-ai --test integration` or `-p wyrd-testing --test server --run-ignored=all` with exact named-test selectors, wrapped in mise as in the original task. Do not overlap Cargo commands sharing target.

Record assertions, exact commands, observed RED/GREEN and limitations beneath these closure entries. Run format/lints, dependency and tenant-boundary checks, and affected contract/documentation checks required by the actual diff. Run codegen/export/type checks if projections change. The required query-family plan, real-provider and controlled-comparison evidence above belongs to this remediation; broad aggregate and unrelated full journey suites remain final change-review work. No historical TDD repair, unrelated refactor, commit or push is authorized by this task.
