# TASK-003A R2 independent remediation validation

**Recommended verdict: PASS. FIND-TASK-003A-6 is CLOSED; all five prior implementation findings remain CLOSED. No new blocking finding was identified.**

## Subject, authority and scope

Reviewed `ecd0a9a2613ff706d5c97eb8e806eb7297551a9e` plus the exact maintainer-submitted overlay in [review-subject.md](review-subject.md). The prior subject is the same commit plus review02's recorded overlay; cumulative base is `2fd4f9c77c7b704ad904b8676993a6a1bfc399e5`. HEAD and every submitted overlay hash matched at the end of this independent source pass. Reports in review03 are excluded from the submitted overlay.

Authority: approved spec revision 8, original TASK-003A, R1 scenario 6's explicit maintainer-added verification scope and R2 closure scenarios, root AGENTS, changes/spec-driven-development.md, TESTING.md, agent_docs/index.md, rust.md and maintainer-style.md; architecture/wyrd-design.md Experiment, architecture/bifrost-design.md Experiment tracking history, and wyrd-security-posture.md tenant/data isolation. No nested AGENTS applies to these server/testing/Rust-SDK paths. No CodeGraph index exists.

This review checks the remaining test-only correction and affected query/assertion paths. The prior five production fixes, original task acceptance rows, and original specialist evidence carry forward: the submitted production source is unchanged apart from an added inline test in the existing cfg(test) module. Neither a benchmark nor a new production abstraction is required. No contract, SDK wrapper, sampler, schema, transport or authorization behavior changed.

## Finding closure

### FIND-TASK-003A-6 — EVIDENCE_GAP — CLOSED

**Hardware fixture and real execution:** `oracle/tracking.rs:71–98` submits accepted hardware through `Experiments::record` and `RecordRunRequest`; fixture lines 339–383 populate a noise Experiment, another target Run, and the selected Run. The selected Run contains host/core producers, the `core-1` resource, a tied observation time and an unrequested measurement. Every terminal Run is ended, flushed, checked Complete, and followed by Oracle snapshot refresh before scanned-work measurements. This supplies real server/Bifrost publication rather than MemTable-only proof.

**Actual sample-query correspondence:** `tracking.rs:35–43` is the same parameterized SQL shape as the existing SDK chart query at `sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs:2820–2828`: identical projection, exact Experiment/Run/name, observation lower bound, time/sequence/ordinal continuation, ascending order and LIMIT 2. The new plan test at `history.rs:3369–3450` uses the same query with EXPLAIN and Binds in the existing Warehouse. It is not the distinct measurement-name query. Source comparison establishes correspondence for this candidate.

**Plan proof:** the new test requires the source filter carrying exact identity, measurement, observation lower bound and continuation fields; exactly six projected result/continuation columns; and TopK(fetch=2) on observed time, sequence and ordinal. Source inspection confirms the full keyset predicate and ascending tuple order. This MemTable test proves operator/projection properties; it is paired with the real-provider scan test, not used as a substitute for storage evidence.

**Hardware results and scans:** `tracking.rs:586–647` connects authenticated Bifrost using the test reader and executes typed QueryParams. The first page is measured against the same query with only Experiment and Run filters removed. `scans_less` requires fewer files opened or more row groups pruned, fewer decoded Parquet rows, and fewer bytes for matching projections. Paging consumes the last tuple until an empty page and asserts exactly four ordered observations with their producer/resource/value identities. The tied-time samples straddle the two-row page boundary, exercising ordinal continuation rather than merely disjoint timestamps. Recorded selective/broad work is 4/31 decoded rows and 840/1442 bytes, with 2/0 row groups pruned.

**Populated associations:** fixture lines 339–383 record four accepted Card associations across three Runs using `log_card`; `get_run` assertions at lines 495–507 require exactly the selected Run's baseline/reference associations. Lines 549–582 isolate the association table, using the same ten columns as production `HistoryReader::associations_sql` (`history.rs:1285–1292`) and the selected Run predicate. The selective query adds only result ordering; it returns the exact two name/role/context tuples. Its broad control uses the same projection over all four associations. Recorded work is 2/4 decoded rows and 752/1985 bytes, with 2/0 row groups pruned. Existing production-builder EXPLAIN assertions at `history.rs:3282–3290` cover its Run filter and narrow projection. Savings no longer depend on an empty association table or work contributed by other tables.

**Evidence correction:** R1 scenario 6 now explicitly corrects its earlier hardware-inapplicability claim, references R2's plan/results/scans, and updates the scan table for the larger fixture. R2 records assertion owners, focused commands and passing results. The valid Bloom-exclusion and same-Run-start-day fixture limits remain disclosed. The old review02 verdict remains a historical record, not a current closure assertion.

## Reconciled acceptance matrix

| Existing requirement/scenario | Implementation/assertion and execution basis | Result |
|---|---|---|
| Original S1; REQ-001–005/008–009 | Prior schema/layout/typed-recording/lifecycle evidence and accepted resumed-output correction; unaffected production paths | PASS, carried forward |
| Original S2–4; REQ-005/007/009 | Prior relational questions, bounds/cursors/tenancy and ordered latest aggregation with production plans | PASS, carried forward |
| Original S5–7; REQ-001/004/006/009 | Accepted native-output, resumed-layout, deferred replay and exact-identity fixes and journeys | PASS, carried forward |
| Original S8; REQ-002/005–007/009 | Accepted Bifrost-only completion, refill, later degradation and retained-identity assertions | PASS, carried forward |
| Original S9; shipped surfaces/docs | Prior unchanged CLI/MCP/wire/readback/documentation/projection evidence; later wrapper/sampler/UI tasks stay excluded | PASS, carried forward |
| R1 S6: discovery/selection and metric/parameter search/top-N | Existing production plans and real selective/broad Oracle test; expanded fixture preserves exact results and scan assertions | PASS |
| R1 S6: readback/hydration | Prior latest/parameter/association/hardware-name plans; real get_run assertions now include populated associations/hardware; isolated populated-association scan control | PASS |
| R1 S6: metric history/hardware samples | Existing metric plan/day-bound/live tests plus actual hardware sample plan, exact tied-time keyset results and published selective/broad scan test | PASS |
| R1 S6: complete-only/native outputs | Prior production completion/output plans and real complete-only/output reads; expanded fixture now exercises all populated child kinds | PASS |
| R2 S1–3; FIND-TASK-003A-6 | Hardware actual-query correspondence, plan, results and scans; isolated populated associations; corrected evidence records | PASS |
| Affected checks | Implementer records 14 experiment units, fmt/lints/dependency/tenant checks and whitespace pass; exact new tests freshly rerun by orchestrator | PASS within recorded scope |

## Execution and limits

The orchestrator reran the exact new hardware plan test: **1 passed**, 0.022 seconds, nextest `3f25e68f-f6a0-4e23-9b3f-d747b0829ef1`. It reran the exact Oracle tracking journey through the repository-managed Postgres wrapper and `db:migrate:inner`: migration **1 passed**, Oracle **1 passed**, 13.213 seconds, nextest `7e133be6-4b93-4aae-8056-884ecbad784d`. Commands match R2's recorded exact selectors. Whitespace checks pass. The reviewer inspected assertions and recorded checks; it did not run Cargo or duplicate the orchestrator's runs.

The hardware SQL is currently copied between the SDK journey, Oracle fixture and plan test because no production hardware-page builder owns it. Their current semantics match by direct source inspection; automatic cross-copy synchronization is not asserted. This is a disclosed maintenance limitation, not an unresolved acceptance requirement or reason to introduce a new production owner. Storage evidence is scoped to the exercised hot published Parquet fixture and stable scanned-work reductions; no universal-optimality, latency or page-proportional-work claim follows.

## Process and independence

One fresh remediation reviewer covered prior closure, all affected assertions and consumers, repository rules and proof strength as the skill prescribes. No new finding requires focused validation. Additional domain/invariant/system reviewers are unnecessary for a test-only diff within previously reviewed boundaries; their prior production evidence remains applicable.

R2 and scenario 6 are verification-only: TDD is **not applicable** to these additions, with no production correction to demand historical RED for. Prior remediation findings 1–5 retain their recorded TDD PASS; original TASK-003A scenario 7/8 TDD **VIOLATED** history remains unchanged. The second remediation round closes the remaining agreed evidence gap; no expanding expectation or further remediation is proposed.

Skipped: broad aggregate suites, repeated original journeys and benchmarks. Remaining limitation: copied chart SQL needs coordinated updates if that supported query changes; no material runtime defect or acceptance gap remains identified.
