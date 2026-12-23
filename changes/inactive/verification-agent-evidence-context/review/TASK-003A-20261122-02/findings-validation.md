# TASK-003A remediation validation

**Recommended verdict: FIX_REQUIRED. All five original findings are closed; one independently confirmed evidence gap remains in the maintainer-approved scenario 6 verification.**

## Subject and scope

Candidate `ecd0a9a2613ff706d5c97eb8e806eb7297551a9e` plus the maintainer-submitted content-addressed overlay in [review-subject.md](review-subject.md), against prior candidate `036d5cef7cb2515fb27fdfa126db4e8d09bf5d46`; cumulative base `2fd4f9c77c7b704ad904b8676993a6a1bfc399e5`. Approved specification revision 8, original TASK-003A and prior TASK-003A-R1 remain the authority/context. The prior candidate is an ancestor, so patch correspondence needs no rebase reconstruction.

Fresh remediation reviewer independently read the prior validated findings, revised remediation, assigned spec requirements, current affected source/callers/assertions, root AGENTS, maintainer style, TESTING and applicable Experiment/Bifrost/security authority. No nested AGENTS applies to the changed client/server/testing/Rust-SDK directories. No CodeGraph index exists. This review carries forward unaffected original acceptance rows rather than reopening completed task work. Scope includes all five corrections and the maintainer-approved scenario 6 test expansion; benchmarks, baseline comparisons and new timing targets remain excluded.

## Prior findings: closure decisions

| Stable finding | Decision | Source and proof |
|---|---|---|
| FIND-TASK-003A-1 | CLOSED | `HistoryReader::series_cte` now uses grouped ordered `first_value(value)` after series/observation/start-cohort narrowing. `latest_sql` uses one ordered struct aggregate, preserving fields from one observation. The production EXPLAIN test requires the aggregate/order/cohort and optimizer-propagated Run filter; result assertions cover tie fields. Existing SQL/search parity and bounded/latest SDK journeys remain applicable. Recorded RED catches old metric windows and GREEN covers both owner tests; filter mutation checks support assertion strength. |
| FIND-TASK-003A-2 | CLOSED | `Tracking::get`, `search`, `metric_history` and `artifacts` reconcile final `reader.degraded()` after their dependent queries; complete-only search returns visibility unavailable. The real Postgres/server `a_later_degraded_read_answers_nothing_complete` fault starts after completeness listing and exercises each response path, preserved partial rows and recovery. Recorded expected RED and individual mutation failures establish each assertion's relevance; GREEN is recorded. The test-support-only listing-count seam reuses Oracle discovery failure handling. |
| FIND-TASK-003A-3 | CLOSED | Resume opens an unrestored output cache; first unbound `log_table` reads recorded bindings and continues the bound/catalog-described destination. `a_resumed_run_appends_to_its_custom_layout_output` exercises immediate sequential drop/resume, same UID/name, omitted layout, explicit incompatible-layout refusal, exact rows/totals and retained custom plus identity Blooms. Recorded RED is the original layout conflict and GREEN passes. Eventual binding visibility remains honestly documented, without promising synchronous analytical visibility. |
| FIND-TASK-003A-4 | CLOSED | `Writer.sending` owns the unresolved batch across periodic sends and `log_table`; `settle` retains it through cancellation until settled. Output reports hold the same slot after deferred settlement, preventing the old replay-key overtaking. The real forwarding-proxy journey accepts a metric request then surfaces retryable failure and calls `log_table` while deferred. Assertions require one observation, one retry identity across attempts, exact output counts and Complete. Recorded RED produces two observations; GREEN passes. Existing changed-content refusal is preserved. |
| FIND-TASK-003A-5 | CLOSED | New output binding admission resolves UID/name through tenant-scoped `SystemReadAuthority::table_uid`; existing replay/bound equality stays intact. Completion compares retained UID with the same catalog identity as well as closed-sequence row totals. The real HTTP journey rejects wrong registered UID, nonexistent UID and nonexistent name before recording; correct empty output completes. Owner unit rejects inconsistent retained identity. Both expected REDs and GREEN results are recorded. No cross-tenant escape or new permissions contract is asserted. |

No new product contract, persistent registry, replay ledger or replacement query engine was introduced by these corrections. Changes to existing Oracle fault plumbing are confined to test support. Authenticated tenant authority and typed query bindings remain on the inspected paths.

## Reconciled coverage

| Existing requirement/scenario | Evidence retained or rechecked | Result |
|---|---|---|
| Original S1; REQ-001–005/008–009 | Prior schema/layout/typed-recording/lifecycle journeys; new resume coverage above | PASS |
| Original S2–4; REQ-005/007/009 | Prior six relational questions, bounds/cursors/tenant tests; new ordered aggregation and source-filter plans | PASS |
| Original S5–7; REQ-001/004/006/009 | Prior native outputs/definition/refusal/partial delivery; resumed layout, deferred replay and exact identity journeys | PASS |
| Original S8; REQ-002/005–007/009 | Prior Bifrost-only completion/refill; later-degradation response and retained-identity tests | PASS |
| Original S9; shipped projections/docs | Unchanged CLI/MCP/wire/readback/docs/SDK projection evidence remains valid; full wrapper/sampler/UI work stays in later tasks | PASS |
| R1 S6: discovery/selection; metric/parameter search/top-N | Production EXPLAIN assertions plus real selective/broad Oracle reads with exact results; existing six-question and interval/tie tests | PASS |
| R1 S6: readback/hydration | Production latest/parameter/association/hardware-name plan assertions; real Run readback with exact summary/output results and less decoded work than broad control | FAIL for missing populated-association physical-scan proof: FIND-TASK-003A-6 |
| R1 S6: metric history/hardware samples | Metric-page source/order/keyset plan plus bounded/unbounded published-day scan comparison and live-history check. Existing SDK hardware page journey establishes correctness only. | FAIL for missing hardware-page plan/scan proof: FIND-TASK-003A-6 |
| R1 S6: complete-only/native outputs | Real complete-only discovery/search/readback execute counts; output identity/Run/close plan, selective/broad native output and typed empty output assertions | PASS for exercised child kinds; populated-association proof is included in FIND-TASK-003A-6 |
| Affected checks | Implementer records fmt/lints/dependency/tenant checks; source changes do not alter public generated schemas. Prior unchanged projection/docs evidence carried forward. | PASS within recorded scope |

## Retained finding

### FIND-TASK-003A-6 — EVIDENCE_GAP: hardware pages and populated association reads lack the required optimization proof

**Source-local proposal:** remediation closure reviewer S6-COVERAGE. **Independent decision:** CONFIRMED by a fresh focused reviewer in [focused-validation.md](focused-validation.md). This finding records incomplete **maintainer-added verification scope**, not a newly discovered product defect or a sixth original implementation defect.

**Authority:** R1 scenario 6 and its six-family table require production plan plus real Oracle scanned-work tests, including hardware sample pages and association/current or historical Artifact hydration, supporting existing REQ-007/009. The approved spec's shared hardware query path fixes the distinct sample-page semantics. No benchmark, historical-candidate comparison, new sampler or numerical target is required.

**Starting conditions/trigger:** A scientist reads bounded hardware samples with producer/resource dimensions and keyset continuation, or reads a Run with recorded Card/Artifact associations. Acceptance relies on scenario 6 to establish those queries' intended filtering/projection/pruning over irrelevant recorded history.

**Expected proof:** Actual sample-query semantic plan assertions and real-provider selective/broad evidence over populated relevant and irrelevant hardware/association data, alongside exact results. Equivalent common shapes may share proof with an explicit credible mapping.

**Missing proof and exact locations:** `history.rs:3270–3281` EXPLAINs `hardware_sql`, whose definition at `:1273–1279` returns distinct measurement **names**, not samples. The metric page plan at `:3294` queries user metrics. The real hardware page at `sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs:2822–2847` instead projects time/value/producer/resource and uses timestamp/sequence/ordinal continuation; that journey asserts results without plan or physical-scan facts. `oracle/tracking.rs:137–170` and its complete fixture contain no hardware or associations. Its readback comparison at `:360–412` names empty child tables in the broad UNION; aggregate savings from populated metric/Run/output files cannot establish narrowing of nonempty association history. Association plan coverage exists at `history.rs:3282–3290`, but populated real-provider scan proof does not.

**Why the omission is not inapplicable:** The SDK's high-level handle recording no hardware does not prevent fixture recording: the existing SDK journey submits `RecordRunRequest.hardware_measurements` at `:2535–2551`. A hardware-name aggregate and a metric page are materially different from the direct hardware sample query. The packet permits shared proof, but no provided execution evidence establishes that equivalence. Bloom/Run-start-day exclusions remain valid and are not added to this finding.

**Consequence:** Scenario 6's CLOSED claim overstates query-optimization verification. This does not establish wrong runtime answers, slow production behavior, or a failing implementation.

**Smallest testable correction:** Extend the existing Oracle tracking fixture through accepted recording/association owners with hardware samples and associations for target and irrelevant Runs. Exercise the ordinary bounded hardware sample SQL including continuation, and association-bearing readback. Add semantic plan assertions for the actual hardware page; assert exact results and applicable stable selective/broad scanned-work or projection savings. Existing fixture/common operators can share proof where mapped. Record focused passing commands and correct only the unsupported closure/omission claim. No production edit is required unless these tests expose a defect; no benchmark or exhaustive filter enumeration is requested.

## Executed evidence and limitations

The orchestrator reran the exact new real-Oracle test via repository Postgres/migration setup: **1 passed**, 11.792 seconds, nextest run `d5b7a6ec-44fa-462f-bfb7-dbcfb1a9922d`. It also reran exactly `components::experiments::history::tests::every_read_shape_filters_and_projects_at_its_source`: **1 passed**, 0.430 seconds, nextest run `4d048000-07b0-4d36-a4e8-05e784d1ff00`. These fresh passes establish execution of the inspected candidate assertions; they do not extend what those assertions cover.

The Oracle fixture uses real SDK/server recordings and published hot Parquet with noise Experiments/Runs/series. Query-scoped telemetry checkpoints compare files/row-group pruning and decoded rows; byte comparison is disabled for the intentionally narrower-column readback control. No latency claim follows. Live observations are separately asserted with zero decoded Parquet rows. Bloom exclusion and Run-start-day partition pruning are legitimately unexercised dimensions of this fixture: the revised packet permits applicable mechanisms rather than requiring all mechanisms for every query. Their absence alone is not a blocker.

Recorded implementation evidence additionally covers 16 SDK tracking journeys, five server journeys, four Postgres tracking tests and 13 owner units. The reviewer inspected their relevant assertions and uses dated execution records; it did not rerun those entire groups or the broad release gate.

## Process and review independence

Remediation RED/GREEN records for findings 1–5 support **TDD PASS for these corrections**; verification-only scenario 6 adds no changed behavior needing artificial historical RED. Original TASK-003A scenario 7 and 8 TDD violations remain **VIOLATED** and are not erased by remediation.

One fresh remediation reviewer owns prior closure and affected caller/invariant coverage, as the skill prescribes. Prior invariant/domain specialist evidence remains applicable; no new public contract or distinct production boundary warrants repeating those specialists. The new scenario-6 coverage concern received a separate focused independent source check in `focused-validation.md`; its confirmation supports the retained evidence gap. Neither reviewer validates its own new finding.

At the end of this source pass HEAD and all four overlay hashes still match the recorded subject. No source, tests, staging, commit, push, benchmark or services were changed by this reviewer.

Skipped: broad suites, fresh historical RED reproduction and numerical benchmarks. Remaining risk is incomplete hardware/association query-optimization proof, not a demonstrated new runtime defect.
