---
id: TASK-003A-R2
kind: remediation
status: ready
spec: SPEC-verification-agent-evidence-context
spec_revision: 8
original_task: TASK-003A
findings: [FIND-TASK-003A-6]
---

# Finish hardware and association query proof

Keep the five recording-integrity fixes and the passing query tests. Finish scenario 6 by proving the hardware sample page and populated association reads filter and scan as intended. This is missing verification of the maintainer-approved test scope supporting REQ-007/009, not a new product promise or an established production defect.

## Subject and diagnosed gap

Reviewed commit: `ecd0a9a2613ff706d5c97eb8e806eb7297551a9e` plus the submitted overlay identified in `review-subject.md`. Prior candidate: `036d5cef7cb2515fb27fdfa126db4e8d09bf5d46`. Approved spec: revision 8 in `../../spec.md`; original task `../../tasks/TASK-003A-experiment-storage-queries-table-outputs.md`. Prior remediation: `../TASK-003A-20261122-01/TASK-003A-R1-recording-integrity.md`, scenario 6. Independent evidence: `findings-validation.md` and `focused-validation.md`.

The tested DISTINCT hardware-name query is not the bounded hardware sample query: the latter projects values, producers/resources and time/sequence/ordinal continuation. Its existing SDK journey proves results but supplies neither required plan nor scan evidence. The new real Oracle fixture also leaves associations empty; aggregate readback savings do not establish selective scanning of populated associations. The Run handle's lack of hardware recording does not prevent using the existing RecordRunRequest fixture path.

## Smallest correction boundary

Extend the existing Oracle tracking fixture and existing plan-test support. Reuse accepted hardware recording through RecordRunRequest, existing association recording, ordinary authenticated Bifrost queries and Oracle telemetry. Do not change production behavior merely to supply proof. Equivalent operators may share assertions with an explicit mapping. Preserve all current successful assertions and the valid Bloom/Run-start-day limitations.

No benchmark, runner experiment, old-versus-new comparison, timing threshold, sampler implementation, endpoint, query engine or unrelated refactor is required.

## Observable closure

1. **Hardware sample paging.** Record target and irrelevant hardware samples, including distinct producers/resources and enough observations to exercise continuation. Execute the existing bounded hardware sample query through Bifrost and assert exact values, identity and page continuation. Inspect its actual execution plan for source predicates, required projection and time/sequence/ordinal ordering/keyset/LIMIT placement. Compare selective and broad reads over published data using query-scoped scan evidence; show reduced scanned work where the fixture supports it. Reuse existing history/query plan owners without adding a production query abstraction solely for this test.
   - Evidence (2026-11-22): PASS.
     - **Fixture:** `crates/wyrd/wyrd-testing/tests/bifrost/oracle/tracking.rs` records hardware through `Experiments::record` with a `RecordRunRequest` (the `sample` helper).
       - Target Run: host and core producers, a time tie broken by recorded position, and an unasked `memory.used` series.
       - Irrelevant Runs: 20 noise-Experiment samples and 10 samples on the other target Run.
     - **Query:** the existing bounded chart query (`HARDWARE_PAGE`, the SDK journey's query, unchanged) runs through authenticated `Bifrost::sql_as` with typed parameters.
     - **Results:** two-row keyset pages continue on `(observed_at, run_sequence, record_ordinal)` and return exactly host 0.25@0, host 0.5@1, core-1 0.75@1 and host 0.125@5, then an empty page. `get_run` names the measurements `[cpu.utilization, memory.used]`.
     - **Scanned work:** the first page against the same query without the Experiment and Run predicates:

       | | Files | Row groups pruned | Rows | Bytes |
       |---|---|---|---|---|
       | Selective | 3 | 2 | 4 | 840 |
       | Broad | 3 | 0 | 31 | 1442 |

     - **Plan:** `crates/wyrd/wyrd-server/src/components/experiments/history.rs` `a_hardware_sample_page_filters_and_stops_at_its_source` runs the same SQL through the history Warehouse. It asserts:
       - one source `FilterExec` carrying the Experiment, Run, measurement, lower bound and full keyset;
       - exactly six projected columns at that filter: `observed_at`, `value`, `producer_id`, `resource_key`, `run_sequence`, `record_ordinal`;
       - `TopK(fetch=2)` ordered on `observed_at`, `run_sequence`, `record_ordinal`.

       Oracle offers no `EXPLAIN` route, so the plan is read from the owning plan-test support.
     - **Commands:**
       - Plan: `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=components::experiments::history::tests::a_hardware_sample_page_filters_and_stops_at_its_source)'`, 1 passed.
       - Oracle: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test oracle -P journey --run-ignored=all -E 'test(=tracking::tracking_reads_scan_only_their_experiment_and_runs)'"`, 1 passed (13.0 s).
2. **Populated association readback.** Record accepted associations on target and irrelevant Runs. Assert the exact associations returned for the selected Run and demonstrate selective scan/projection behavior over the populated association table. Isolate that evidence from savings contributed only by other tracking tables; an existing shared operator assertion is sufficient where it directly establishes the same property.
   - Evidence (2026-11-22): PASS.
     - **Fixture:** `log_card` records accepted Experiment-Card input associations: one on the noise Run, two on the best Run (`baseline`, `reference`), and one on the other target Run.
     - **Readback:** `get_run(best)` returns exactly `[(scan-noise, baseline), (scan-target, reference)]`.
     - **Isolated scan:** the readback's association query (same projection `ASSOCIATION_COLUMNS` and Run predicate as `HistoryReader::associations_sql`) runs over `bifrost.experiments.associations` alone and returns exactly those two rows with role `input`. The control is the same projection over the whole populated table, which returns 4 rows:

       | | Files | Row groups pruned | Rows | Bytes |
       |---|---|---|---|---|
       | Selective | 3 | 2 | 2 | 752 |
       | Broad | 3 | 0 | 4 | 1985 |

     - **Shared plan assertion:** `every_read_shape_filters_and_projects_at_its_source` pins `associations_sql`'s source Run filter and identity-free projection.
     - **Command:** the Oracle command above.
3. **Record closure honestly.** Amend scenario 6's hardware omission and CLOSED claim with actual assertion locations, exact focused commands and passing results. Retain the proven five fixes and other query-family evidence. Test-only additions do not need invented historical RED; if a production defect is discovered, report it and follow the applicable test-first correction workflow.
   - Evidence (2026-11-22): PASS.
     - R1 scenario 6's hardware omission and its measured table are amended in place.
     - No production defect was found and no production code changed. This diff only adds tests: the history.rs plan test and the tracking.rs fixture and reads. All prior tracking reads still pass.
     - Checks: `mise run fmt`, `mise run lints`, `mise run check:deps`, `mise run check:tenant-isolation` and `git diff --check` pass. `-E 'test(/components::experiments::/)'` runs 14 tests, all passing.

Use the existing `wyrd-testing --test oracle` tracking test and narrow server plan test owner, through mise and the repository-managed Postgres wrapper as recorded in `verification.md`. Run named tests with exact selectors, Cargo sequentially, format/lints and applicable dependency/tenant checks for the actual diff. Broad unrelated journey suites remain change-review work. No commit or push is authorized.
