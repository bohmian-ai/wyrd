# Focused independent validation: scenario 6 query coverage

Subject: `ecd0a9a2613ff706d5c97eb8e806eb7297551a9e` plus the content-addressed overlay in `review-subject.md`. Read-only source validation; no Cargo execution or source changes.

## Outcome: CONFIRMED, bounded to missing verification

Scenario 6 cannot be closed on the available proof. This is an **EVIDENCE_GAP**, not a demonstrated production defect. The requirement comes from the maintainer-approved scenario 6 expansion (R1 lines 98–99, 142–150), supporting REQ-007/009; it is not a new benchmark or product requirement.

### Hardware sample pages are not an equivalent tested shape

- `history.rs:1207–1214` explicitly defines `hardware_measurements` as measurement names, **never samples**. Its production `hardware_sql` at lines 1273–1279 is `SELECT DISTINCT name ... WHERE run_id ... ORDER BY name`.
- The plan assertions at `history.rs:3270–3281` check that name-only query's Run filter, one-column projection and distinct aggregate. The history-page assertions beginning at line 3294 invoke `metric_history_sql`, over user metrics. They do not explain or assert the hardware sample page.
- The shipped hardware sample query exercised through ordinary Bifrost is different: `sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs:2822–2847` projects observed time/value/producer/resource/sequence/ordinal, scopes Experiment/Run/name/time, applies the timestamp/sequence/ordinal continuation predicate and orders with LIMIT 2. It does not use either `hardware_sql` or `metric_history_sql`. The SDK journey asserts the sample values, distinct producers/resources and gap at lines 2859–2892, but no plan or physical-scan facts.
- `oracle/tracking.rs:137–170` records parameters, user metrics and native outputs; there are no hardware recordings anywhere in this file. Its measured history call at lines 415–449 is `get_metric_history`, not the hardware query. Consequently neither new evidence layer covers the hardware sample shape.
- The stated omission at R1 line 130 (the Run handle records none) is a fixture choice, not inapplicability: the existing SDK journey already records hardware through `RecordRunRequest.hardware_measurements` at lines 2535–2551. No hardware sampler or new API is needed.

Shared proof remains permissible. However, the tested name aggregate and metric history page cannot establish the materially different sample query's projection, timestamp keyset, and physical hardware-table filtering merely because all use Oracle.

### Nonempty associations lack real-provider scan proof

The production association projection/filter is checked by `history.rs:3282–3290`, so its layer-1 shape is covered. The new real Oracle fixture records no association or Artifact (`oracle/tracking.rs:137–170`, full-file inspection). Its `get_run` comparison at lines 360–412 sums all work, including a broad UNION naming the empty associations/hardware tables at line 401. Empty tables and aggregate savings from metrics/Run files do not show that those nonempty child scans narrow as intended. No cited alternative real-provider proof or explicit equivalent populated association fixture closes this variant. This is part of the same scenario-6 proof gap, not a separate implementation defect.

## Smallest closure

Extend the existing real Oracle tracking fixture with accepted hardware samples and associations for target and irrelevant Runs, using the established record/association owners. Exercise the ordinary bounded hardware sample query, including continuation, and association-bearing readback. Assert exact results and stable query-scoped scan/projection reduction with selective/broad controls where the path supports it. Add semantic execution-plan assertions for the actual hardware sample query. Existing common operators/fixtures may share proof, with the mapping recorded; do not demand every filter combination, a sampler, a new query owner, a benchmark, or fixed timing thresholds.

Keep existing scenario 6 successes and valid Bloom/Run-start partition limitations. Replace only the unsupported hardware omission/closure claim and record the focused passing commands. This validation makes no judgment on the five original finding closures.

Not rerun: runtime tests. Risk identified: acceptance currently overstates query-optimization verification; no runtime correctness defect is alleged.
