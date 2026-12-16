---
id: TASK-004-R1
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 11
requirements: [REQ-002, REQ-003, REQ-005, REQ-006, REQ-007, REQ-008]
depends_on: [TASK-004]
parent_task: TASK-004
remediates: [FIND-TASK-004-1, FIND-TASK-004-2, FIND-TASK-004-3, FIND-TASK-004-4, FIND-TASK-004-5, FIND-TASK-004-6, FIND-TASK-004-7]
---

# Complete the approved scientist recording workflow

A scientist can record supported immutable inputs and portable result tables,
publish plot files, retrieve a selected result, and safely repeat completion.
Ending after a valid metric burst also preserves an honest hardware observation
or recorded limitation. Complete these missing branches through existing owners;
retain the passing ordinary recording, publication, query and recovery flows.

## Inputs and authority

Original task: `../../tasks/TASK-004-experiment-recording-sdks.md`, revision-10
assignment under the now-approved revision-11 spec. Revision 11 leaves these
tracking requirements unchanged. Review subject:
`cebcf868973965e9d22880b7dfc973dd32711fcb` →
`d951b2abe590bd1cb81a956d6ac4d2b21c669fe3`.
Use [validated findings](findings-validation.md), [verdict](verdict.md), and the
linked independent reports for exact locations, diagnoses and reproductions.
Record the actual implementation starting commit and preserve unrelated work.

## Correction boundaries and observable closure

| Findings / existing requirement | Diagnosed gap and smallest correction owner | Closure scenario and credible proof | Evidence (start d951b2abe) |
|---|---|---|---|
| 1 / REQ-007 | Shared `Experiments` has no tracking Artifact download operation; every SDK omits it. Resolve the selected Run/logical path and optional exact historical association once in this owner; reuse the same client's authorized Cards/storage verified download and existing outcome type. Project native/public/stub/type surfaces thinly. | Publish bytes, replace that path, then download current and explicitly selected prior bytes through each real SDK. Assert exact contents/identity, no writer or new publication, and established missing/denied/non-associated-selection behavior. Focused Rust/Python/TS SDK → WyrdTestServer/Postgres/storage journeys. | Shared `Experiments::download_artifact` (`crates/shared/wyrd-client/src/experiments/mod.rs`) resolves the exact-path association once (current, or `artifact` via history) and reuses the Cards materializer (now ungated, progress hidden) returning existing `DownloadOutcome`; projected as Python `wyrd.experiment.download_artifact`/`DownloadOutcome` (+stubs) and TS `Experiments.downloadArtifact`. GREEN: Rust `experiment_tracking::a_recorded_artifact_downloads_current_and_earlier_bytes`, Python `test_a_recorded_artifact_downloads_current_and_earlier_bytes`, TS 'a recorded Artifact downloads current and earlier bytes' — current/prior/replaced/directory bytes and counts, no new associations, path-without-output/prefix/other-path Artifact → 422 INVALID_INPUT, unknown Run and other tenant → 404 RUN_NOT_FOUND, no-scope key → 403, refused writes nothing. Mutation `history: false` failed the Rust journey. Destination is a directory (a file keeps its basename). TDD: VIOLATED (code preceded tests). e9cb11059, 2b64b7daf, ad7ad3cf2. |
| 2 / REQ-003 | Python Metric/Parameter converters recognize PyDict only while published inputs support Mapping. Reuse existing Python Mapping normalization before mapping/sequence dispatch. Preserve batch options, typed values and all-or-none validation. | Existing Python managed-input journey accepts MappingProxyType for plural name/value mappings and advertised singular field mappings; read exact values back. Preserve invalid-field/value and competing-option refusals with no partial enqueue. Native Python real-server journey, plus focused boundary checks if useful. | `plain()` now precedes PyDict casts in `PyMetric`/`PyParameter` `input(s)`. RED observed: `log_metrics(MappingProxyType, step=4)` read as records. GREEN: `test_a_managed_trial_records_typed_and_dictionary_values` (MappingProxyType plural/singular inputs read back; unknown field, inf, empty name refused). TDD: PASS. cd39976b4. |
| 3 / REQ-006 | TS serializes a complete Arrow Table as one IPC stream, but consumed native decoder accepts exactly one batch. Adapt the experiment table boundary to reuse shared registration/append for supported batches; retain typed empty input and explicit partial-failure semantics. | One actual two-batch Table logs both batches, with exact values/nulls, one output binding and correct end total read through Bifrost. Preserve single-batch/RecordBatch, zero-row registration, layout and incompatible-definition refusal. Focused real TS journey; deterministic boundary fault proof where needed for approved partial failures. | TS native `log_table` appends each IPC batch through shared `log_table` without copying (layout with the first; typed empty → one empty batch). RED observed: `one write carries exactly one Arrow batch`. GREEN: TS 'a trial publishes outputs and links Cards' (two-batch Table, exact values/nulls, one binding, total 6; typed empty `holdout` registers 0). Limitation: no injected fault for a later batch refused after earlier ones; that partial failure is the shared client's existing per-append semantics, not separately proven. TDD: PASS. e77aa7e4c. |
| 4 / REQ-006 | Shared Rust and TS plot surfaces accept bytes only, omitting approved PNG/JPEG files. Complete file input through existing plot publication/validation ownership; retain Python file/figure behavior. | Rust and TS publish actual PNG/JPEG files and read their association/contents through existing owners; malformed file or content/extension mismatch is refused before malformed publication. Preserve byte inputs and exact ordinary Artifact returns. Focused language journeys and existing pure image validators. | Shared `ExperimentRun::log_plot_file` reads the file and delegates to `log_plot` validation; TS `logPlot(string)` routes to it. RED observed (TS): `plot.image: the bytes do not decode`; Rust RED was compile-only. GREEN: Rust `a_trial_publishes_outputs_and_links_cards` (PNG file equals bytes publish, JPEG file, mislabeled/text/missing/.gif refused, nothing published), TS same-named case. TDD: PASS (TS), VIOLATED (Rust). 8845ca7b2. |
| 5 / REQ-005/008 | Final sampler runs before drain, and its enqueue silently discards observations/state when accepted metrics fill capacity. Correct existing shared sampler/writer handoff/end ordering so final measurement or honest limitation survives capacity recovery while optional hardware remains nonfatal. Keep bounded admission and ordinary training metric delivery. | Deterministically fill the supported queue, end, and observe all accepted metrics plus the approved meaningful final observation or recorded limitation after recovery; no silent loss or surviving sampler. Small shared-owner negative/boundary test plus focused real SDK/server readback. Inspect initial enabled/limitation handoff for the same cause without adding a separate collector or lifecycle engine. | Sampler `record` queues measurements all-or-none and, when refused, records one QUEUE_FULL limitation per measurement; state always replaces the queued state (bounded +1). RED observed at `hardware.rs:447`. GREEN: unit `experiments::hardware::tests::a_sample_a_full_queue_refuses_is_recorded_as_a_limitation`; journey `a_full_queue_at_end_records_the_final_sample_as_a_limitation` (every accepted metric counted in Bifrost; limitation for memory/process measurements) written after the fix, mutation `.take(0)` failed it; `a_trial_samples_its_hardware` preserved. Python/TS use the same shared sampler; no separate language journey. TDD: PASS (unit), VIOLATED (journey). e4d8a72bd. |
| 6 / REQ-006 | All table inputs require Arrow/dataframes; approved ordered columns/scalar-null rows representation is missing. Complete portable input conversion using existing schema/Arrow mechanisms and shared log_table owner. Project all SDKs and provide explicit typing for ambiguous untyped input. Do not add redundant schema arguments to already-typed Rust RecordBatch merely for syntax parity. | Each real SDK records portable scalar/null rows; Bifrost reads exact column order/types/values. Refuse duplicate columns, unequal widths, nonfinite values and ambiguous empty/all-null input without explicit typing. Explicitly typed empty/all-null input registers correctly. Preserve Arrow/dataframe/layout/native output behavior. Focused language journeys plus pure validation tests. | Shared `TableData` (`experiments/table.rs`): ordered unique columns, equal widths, scalar/null cells; infers Bool/Int64/Float64/Utf8 or uses an explicit schema; decodes through Arrow's JSON decoder into shared `log_table`. Python `TableData` (non-finite and >int64 refused at the boundary; `schema` types it); TS `TableData` with optional Arrow `Schema`. GREEN: unit `experiments::table::tests::*` (4), Rust `portable_rows_record_a_typed_table`, Python `test_portable_rows_record_a_typed_table`, TS 'portable rows record a typed table' — exact order/types/values/nulls read through Bifrost, typed all-null and empty outputs register, duplicate/short/NaN/inf/untyped-null/untyped-empty/mixed refused. TS refuses NaN/inf as `WYRD_SPEC_400_VALIDATION` (its JSON boundary) and takes exact int64 beyond 2^53 only as Arrow input. TDD: VIOLATED (tests written with code). a8e52c452, 479998a32, 5042f3f18. |
| 7 / REQ-002 | Python/TS native end consumes its Option and rejects any second request before durable replay. Preserve one-time drain/shutdown and local write closure while routing successful same-status repetition through existing terminal-result/replay semantics. Do not reopen writers or turn failed delivery into success. | End the same public Python/TS handle twice with one terminal status; both return the same Run identity/status/ended_at. A different terminal status conflicts; writes remain refused and history is unchanged. Preserve early-end managed exit, original-error cleanup, failed-drain running state and explicit resume. Focused real native-language lifecycle journeys. | Python/TS keep the ended `Experiments` and send a same-status end again through `Experiments::end_run` (server replay); set only on success. RED observed (Python, TS): second end raised RUN_CLOSED. GREEN: Python `test_ending_a_handle_again_returns_the_same_run`, TS 'ending a handle again returns the same Run' (same summary, STATUS_CONFLICT, later writes RUN_CLOSED), failed-drain cases preserved. TDD: PASS. cd39976b4. |

The finding numbers in this table abbreviate `FIND-TASK-004-<n>`. They are one
cohesive completion task, not new product scope. Helpers, signatures, private
state and fixture mechanics remain implementation-owned within the approved
contract. Missing APIs require implementation; do not satisfy them with tests
alone. No authority clarification is required by the validated findings.

## Runners and affected checks

Discover the existing owning mise tasks before execution. Add/select one closure
scenario at a time, record its exact focused command and expected missing-behavior
RED, then implement and run GREEN plus relevant existing regressions. Use exact
test selectors once names exist; do not invent future test names in this packet.

- Shared pure/boundary owner: `mise exec -- cargo nextest run --locked -p
  wyrd-client --features internal --lib -E 'test(=<actual_test>)'`.
- Rust journey: repository Postgres wrapper and `db:migrate:all:inner`, then
  `cargo nextest run --locked -p wyrd-ai --test integration -P journey
  --run-ignored=all -E 'test(=<actual_module_test>)'`, all through `mise exec`.
- Python journey: same managed Postgres/migration lifecycle, then the exact
  `uv run python -m pytest -q -m integration
  tests/integration/test_experiment_tracking.py::<actual_test>` from the Python
  SDK. Rebuild native code through the existing setup task when changed.
- TS journey: same lifecycle, then exact `pnpm exec vitest run
  tests/integration/experiment-tracking.test.ts -t '<actual_case>'` from its wyrd
  package. Rebuild affected native modules using existing tasks first.

Evidence commands (run as written; selectors in the table): Rust journeys
`mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=experiment_tracking::<name>)'"`;
Python `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_experiment_tracking.py::<test>"` after `mise run py:setup`;
TS same wrapper, then `cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/experiment-tracking.test.ts -t '<case>'` after `mise run ts:build`;
unit `mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(/experiments::|cards::handle/)'` (25 passed).
Final regressions at ad7ad3cf2: the six Rust journeys named above 6/6, seven Python
experiment journeys 7/7, the TS experiment file 10/10. Checks: `mise run fmt`,
clippy `-D warnings` for wyrd-client (with and without `internal`), wyrd-ai tests,
wyrd-sdk-python and wyrd-sdk-ts; `py:format`, `py:lints`, `py:typecheck`,
`ts:format`, `ts:lints`, `ts:typecheck`, `ts:napi:check`, `git diff --check`.
No dependency, contract schema or generator change (`DownloadOutcome` only gained
`Serialize`), so `check:deps`/`codegen:check` were not run. Platform coverage:
Linux x86_64 only.

Coordinate shared-target Cargo commands sequentially. Run changed Rust format/
lint/dependency checks; Python format/lint/type/export/wheel boundary checks;
TS format/lint/type/native-declaration/package checks; codegen checks if contracts
or projections change. Use focused affected tests rather than full journey suites
or aggregate gates. Contract changes must use generators, not hand-edited generated
outputs. Update public declarations and bounded docs/examples only where affected.

## Preserved behavior and exclusions

Reuse one shared recording/publication/sampling owner, the existing auth client,
Cards/storage materialization and Bifrost ingestion/query. Preserve exact signed64
values, JSON numbers, native Python records, typed optionality, immutable parameters,
snapshots, accepted retries, tenant isolation, negative validation and bounded queues.
No new transport, credential policy, durable store, public flush, GPU collector,
plotting adapter, per-Run table, inspection UI or recovery topology. No benchmark or
synthetic host load; report actual platform coverage. Do not alter unrelated dirty
authority/packet files to fit implementation.

Historical TDD violations remain recorded. This task repairs behavior and adds
credible closure evidence; it does not manufacture historical RED, require
production churn for already-correct paths, implement automatically, or initiate
the next review. Return actual candidate identities, assertions and execution
results to the maintainer.
