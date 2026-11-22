---
id: TASK-003A
kind: implementation
status: in_progress
spec: SPEC-verification-agent-evidence-context
spec_revision: 8
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009]
depends_on: [TASK-003]
---

# Revise experiment storage, queries and native table outputs

A scientist records trials, finds them by configuration or result, compares them,
and queries their tabular outputs directly in Bifrost. Replace TASK-003's affected
schemas and read paths with the agreed relational design; do not add a second
tracking store or a maintained summary service.

## Contract prerequisite

The maintainer agreed this design and requested TASK-003A through `wyrd-plan`.
The spec and owning Experiment/Bifrost architecture now record the agreed
replacement. The maintainer explicitly approved spec revision 8 on 2026-11-21
before implementation; do not implement this replacement under revision 7's
semantics.
No material design decision remains open. The requirement IDs below map revision
8's amended obligations. Preserve TASK-003 and its remediation/review evidence as historical records. This successor
is not a review-finding remediation task and does not overwrite their verdicts.

## Agreed flow and scope

Use [storage schemas, relationships, layouts and six SQL journeys](../design/experiment-storage.md),
[public inputs and native log_table](../design/experiment-public-interface.md),
[Python recording example](../design/python-run-example.md) and
[handoff boundaries](../design/handoff-proposal.md#proposed-task-003a-experiment-storage-queries-and-table-outputs).

1. **Record relational tracking facts.** Replace the four built-ins with `runs`,
   `parameters`, `metrics`, `hardware`, `associations`. Preserve managed identity,
   attribution, tenant binding, append-only fencing and single-writer lifecycle.
   Runs carry readable Experiment/source descriptors; associations carry readable
   exact Card descriptors. Parameters use native typed scalar slots and JSON
   fallback; preserve full Int64 and JSON-null semantics. Metrics are Run/name
   observations; remove Model/Data context from metric writes, reads, predicates
   and sort inputs. Model/Data remain Run associations. Hardware retains its own
   producer/resource/unit/scope series and a separate terminal expected total.
   Emit Run revisions for lifecycle/metadata changes, not every metric append.
2. **Declare physical layouts.** Use the storage design's daily partition columns,
   Experiment/series/Run physical sort keys and complete targeted Bloom lists.
   Keep generic writer geometry and pruning owners. Physical UID sorting groups
   equality matches; it does not define user-visible order. No bucket partition
   or Service-first tracking sort is added.
3. **Read with ordinary composable SQL.** Rework HistoryReader to use typed binds,
   requested columns, safe source predicates, conditional joins/semijoins and
   narrowed ordered latest-metric aggregation. Mutable Run predicates follow
   latest-revision selection; metric-value comparisons follow latest selection.
   Optional independent Run start/end and metric observation bounds are half-open;
   no hidden date range or inferred observation range. Observation bounds select
   latest within that interval; absent bounds retain lifetime latest. Apply
   complete-only eligibility and requested ordering before LIMIT, then hydrate
   only page Run IDs. Hardware chart samples use the existing authenticated
   Bifrost query API/UI executor, with exact Experiment/Run, optional observation
   and series filters, narrow projections and bounded ascending observed_at/
   sequence/ordinal keyset pages. get_run supplies enabled/limitation metadata;
   no hardware-only endpoint or browser-side store is added. Preserve missing-metric
   semantics, exact timestamp cursor
   keys and query/Experiment-version binding. Keep labels as Variant with existing
   nested-query support. Direct Query UI uses the same tables and meanings.
4. **Publish native table rows.** Shared client log_table accepts tabular data,
   logical name and optional schema/layout. Infer/validate the initial Arrow
   schema and register one destination per Experiment name/output, reused across
   versions and Runs. Retain automatic identity Blooms on experiment_card_uid,
   experiment_name, experiment_version and run_id even with optional user layout;
   union eligible added columns under existing limits. Other omitted layout
   settings retain ordinary Bifrost defaults. Stamp validated Experiment
   UID/name/version, managed Run ID
   and internal Run sequence. Extend existing batch correlation as needed; bare
   bulk write_batch does not already supply it. Reuse table registration, Arrow
   transport/admission, Scribe WAL/fences, Forge and Oracle. Do not serialize the
   dataframe through row JSON or upload client-produced Parquet Artifacts.
5. **Discover and close table outputs.** Run metadata carries a typed table_outputs
   list: one logical output name and resolved table identity per output. Terminal
   revisions additionally retain each output's accepted row total; running totals
   remain unknown. Repeated appends reuse the entry; typed empty input registers
   an output with zero expected rows at close. Existing coordination holds the bindings,
   accepted counts and close state, never dataframe values. Fence close against
   accepted output writes using existing lifecycle/acknowledgement owners. Readers
   discover outputs from Bifrost Run revisions and count visible dataset rows for
   the exact Experiment/Run through closed_sequence. Missing/degraded output reads
   cannot establish complete recording. Preserve partial accepted batches and
   expose delivery failure; failed delivery cannot silently become successful
   finished completion. Return the ordinary resolved Bifrost table reference.

TASK-003 supplies the existing lifecycle, writer, server projection and shipped
Rust/HTTP/MCP/CLI surfaces to revise. Existing Bifrost catalog/ingest/query owners
supply registration and row delivery; no placeholder infrastructure task is needed.
TASK-004 consumes this revised core for full Python/TypeScript recording wrappers,
framework conversions, other publication helpers and portable sampling. TASK-005
consumes revised Run discovery while retaining actual Artifact readers. TASK-006
owns production UI integration, including native tables through Oracle rather than
pretending they are JSON files. Revise affected contracts, existing projections,
stubs, fixtures, examples and reference docs together; retain the Python example.

No new Data Card requirement, publication_id, table routing override, per-call
snapshot, publication metadata table, projection worker, public flush or general
Bifrost engine redesign. Full SDK experience and UI implementation remain in
their existing tasks. No benchmark or latency/capacity target is part of this task.
Unbounded searches still aggregate qualifying history; do not claim page-sized
work or that every completed-Run recount disappears.

Changed built-ins follow the existing creation-only rebuild policy, not backfill,
aliases or an automatic warehouse reset. Do not perform destructive data actions
as part of task implementation. Remove the unused PostgreSQL
experiment_runs_by_experiment index through a forward migration after confirming
its callers; never edit its applied creation migration.

## Acceptance scenarios, in test-first order

Each entry is the implementation evidence record. Add actual assertion locations,
focused commands, observed RED, GREEN and limitations here. Approval of draft revision 8
is a document prerequisite, not a manufactured failing test. Start behavioral
implementation with scenario 1, then add the following variants. Existing correct
invariants need regression proof, not a claim of new RED evidence.

1. **Record and query the revised facts** (REQ-001, REQ-003–005, REQ-008–009).
   Start one Run through the real Rust SDK/server, record typed scalar/JSON
   parameters, named metrics, hardware records and exact Card associations, then
   end and query Oracle through the public Bifrost client. Observe all five
   declared schemas, readable identities, lossless Int64/JSON values and correct
   Run/Experiment joins. Hardware is absent from user metric history/ranking;
   Model/Data survive as associations. New metric context fields are refused,
   invalid input inserts nothing, and parameter immutability survives resume.
   Tier 1 SDK → server → Bifrost; owner schema/layout tests prove partition/sort/
   Bloom definitions. The old four-table/Variant/context shape is the initial RED.
   - Journey: `sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs::revised_tracking_facts_read_back_through_bifrost`.
     Command (S1): `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai -P journey --run-ignored=all -E 'test(=experiment_tracking::revised_tracking_facts_read_back_through_bifrost)'"`.
   - RED (2026-11-21, before production changes): the Run revision read failed with
     `QueryInvalidSql { "Schema error: No field named experiment_name ... Valid fields are
     bifrost.experiments.runs.experiment_card_uid, ..." }`: the old runs table has no readable
     Experiment descriptors.
   - GREEN (2026-11-21): S1 passes (1 passed). The journey asserts the current runs revision
     (Experiment/source descriptors, expected totals 6/2/2/2), typed parameter slots including
     `i64::MAX` and JSON null (`to_json(value_json) = "null"`), metrics joined to
     `current_runs` on `experiment_card_uid` + `run_id` with no context/producer/unit
     columns, associations with readable `card_name`/`card_version`, two hardware rows with
     producer/scope/resource/unit/interval, and hardware absent from `summary.metrics` and
     `get_metric_history("cpu.utilization")`. Hardware enters through
     `RecordRunRequest.hardware_measurements` (the TASK-004 sampler is its producer).
   - Regression (same wrapper, `-E 'test(/^experiment_tracking::/)'`): 10 passed.
     `refused_records_leave_history_unchanged` proves invalid records never queue/insert and
     parameter immutability across resume; `trials_are_compared_by_latest_metric_and_exact_identity`
     (renamed from the context variant) proves comparisons on the Run/name series.
   - Owner tests: `cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/tables::/)'`
     (57 passed, incl. `tables::experiments::tests::tracking_tables_match_the_approved_schema`
     and `tracking_tables_declare_the_approved_layouts`);
     `cargo nextest run --locked -p wyrd-spec --lib -E 'test(/experiment::tests/)'` (4 passed;
     `a_decoded_batch_cannot_bypass_validation` refuses metric `model`/`data` fields,
     `typed_records_validate_values_steps_and_hardware` covers hardware validation);
     `cargo nextest run --locked -p wyrd-server --lib -E 'test(/experiments|scribe_outbox/)'`
     (39 passed); `cargo nextest run --locked -p wyrd-client --lib -E 'test(/experiments/)'` (7 passed).
   - Removed with the metric context (spec rev 8): `Metric.with_model/with_data`, `ResumedRun`
     (resume now answers `RunSummary`), the CLI `metrics --model/--data` flags, and the client
     unit tests that only exercised context admission. Reads name Cards from recorded
     descriptors, so get/search/history/artifacts no longer query the registry.
   - Migration `20261121000000_experiment_hardware_rows.sql` adds `hardware_rows` and drops the
     uncalled `experiment_runs_by_experiment` index (grep: no callers); applied by
     `db:migrate:all:inner` (`pg_migration::pg_tests::migrations_apply_and_are_idempotent` passed).
   - Status: behavioral PASS; TDD PASS (RED recorded before production code).
2. **Use all six relational journeys** (REQ-007, REQ-009).
   Record several Runs across Experiments with differing parameters, labels,
   parentage, Card associations and source, including missing metrics. Use real
   tracking search and direct bound SQL to discover recorded Experiments, search
   Runs in one Experiment, search metrics, search parameters, compare selected
   Runs and return top 10 by an explicitly directed metric. Returned values and
   ordering agree; missing values cannot satisfy comparisons; child joins neither
   multiply observations nor combine different Runs. Preserve cross-Experiment
   search and existing optional filters. Tier 1 real recordings/readback plus
   HistoryReader SQL integration using its actual query builder and decoders.
   - Journey: `experiment_tracking.rs::relational_questions_agree_between_search_and_sql`.
     Command (S2): S1's wrapper with `-E 'test(=experiment_tracking::relational_questions_agree_between_search_and_sql)'`.
   - No new RED: the first run passed (2026-11-21, 1 passed) on scenario 1's tables; recorded as
     regression proof per this section's rule. It asserts, through both `search_runs` and
     bound SQL (`QueryParam` `$n`): Experiment discovery (churn 1, ranking 3), Runs in one
     Experiment, metric selection by latest value (`bare` without auc never satisfies even
     `ne`), typed parameter selection (`value_type = 'int' AND value_int = $3`), a side-by-side
     comparison whose aggregated child joins give wide 2 observations/1 association and never
     mix Runs, and cross-Experiment top 10 by `auc` DESC (only, wide, child; search puts
     `bare` last). HistoryReader builder/decoder coverage: the server
     `components::experiments::history::tests` (S1 owner command).
3. **Bound dates and paginate exact latest values** (REQ-005, REQ-007, REQ-009).
   From those recordings include boundary timestamps, repeated/tied steps,
   late observations, missing sort values and Runs inside/outside a cohort.
   Independently supply lower/upper Run and observation bounds, then omit them.
   Observe inclusive lower/exclusive upper, interval-latest versus lifetime-latest,
   deterministic accepted-order ties, explicit history ordering and no invented
   bound. Reject reversed supplied ranges. Page by dates and metrics with exact
   timestamp precision; publish another Experiment version between pages and keep
   the original membership. Changed query/cursor combinations are refused.
   Query hardware through the same public Bifrost path used by the UI: bounded
   observation pages retain producer/resource dimensions, gaps and exact keyset
   continuation; get_run does not embed sample history. Tier 1 search/history/
   hardware-query journeys with focused query-projection/cursor tests.
   - Journey: `experiment_tracking.rs::bounded_searches_page_exact_latest_values`.
     Command (S3): S1's wrapper with `-E 'test(=experiment_tracking::bounded_searches_page_exact_latest_values)'`.
   - RED (2026-11-21, contract fields added and the server not yet reading them): the
     panic at the first started-bound assertion, `left: ["early", "middle", "late"]`,
     `right: ["middle"]`. Bounds were ignored.
   - GREEN (2026-11-21, 1 passed). The test asserts the following:
     - Run start and end bounds use the returned instants: lower bound inclusive, upper
       exclusive, each side independent. A running Run matches no end bound.
     - `run_ids` selects only the named Runs, and omitting every bound selects the
       whole cohort.
     - Equal or reversed started and observation pairs are refused with 422.
     - Inside `metric_observed` [0, 60 min), early's latest is 0.5. Its lifetime latest
       is 0.8, the later accepted of two step-2 samples at one instant. The bound
       drives predicates, metric sort and the returned summaries; `get_run` stays lifetime.
     - Limit-1 pages equal the unpaged order for start time and for metric sort, with
       and without bounds. An old cursor on a changed query is refused.
     - Metric history pages in recorded order, step descending and observed_at, with
       half-open observation bounds. A cursor carried into another order is refused,
       and so are reversed bounds.
     - Hardware is paged through `Bifrost::sql_as` on exact
       `(observed_at, run_sequence, record_ordinal)` keyset binds. Each sample keeps its
       producer and resource, and the gap between minute 1 and minute 5 stays a gap.
     - `get_run` names the measurements (`cpu.utilization`, `memory.used`). Its
       hardware JSON has only `enabled` and `measurements`, with no samples.
   - Version membership across pages: the existing
     `a_named_search_continues_the_version_it_began_with`, which passed in the regression run.
   - Search orders start and end times as exact i64 microseconds (`SortKey::Micros`) and no
     longer as f64. The cursor test `a_cursor_round_trips_and_a_forged_one_is_refused` carries
     an odd-microsecond key.
   - Focused unit test: `cargo nextest run --locked -p wyrd-server --lib -E
     'test(=components::experiments::history::tests::history_pages_continue_in_any_order_within_bounds)'`
     passed.
   - Diagnosis during GREEN:
     - Symptom: step-descending history returned [0.9, 0.5].
     - Evidence: a limit-1 page returned 0.9 with key `[2,…,1,1]`.
     - Cause: `metric_history` re-sorted the rows into recorded order after the SQL.
     - Fix site: the same function now sorts by the requested order's key. It has one
       caller (`service.rs` metric history).
   - Regression (S1 wrapper, `-E 'test(/^experiment_tracking::/)'`): 12 passed.
     `cargo nextest run --locked -p wyrd-server --lib -E 'test(/components::experiments::/)'`:
     9 passed.
   - Status: behavioral PASS; TDD PASS (RED recorded before production code).
4. **Keep filters selective and data tenant-bound** (REQ-007, REQ-009; security
   authority). Query the preceding recordings with time/Run/name selections and
   values containing quotes/SQL-looking text. Bound values remain data and a
   foreign principal cannot read matching Run IDs or output tables. Source/plan
   inspection establishes direct timestamp predicates, narrow projections,
   conditional child scans and ordered latest aggregation rather than a mandatory
   whole-history window. Preserve valid results as filters are omitted. Tier 1
   two-tenant SDK/HTTP journeys plus owning SQL/plan integration assertions where
   needed; no benchmark or brittle complete physical-plan snapshot.
   - Journey: `experiment_tracking.rs::quoted_values_stay_data_and_tenants_stay_apart`.
     Command (S4): S1's wrapper with `-E 'test(=experiment_tracking::quoted_values_stay_data_and_tenants_stay_apart)'`.
   - No behavioral RED: the first run passed (2026-11-21, 1 passed), because the old reader
     escaped quotes in its literal SQL. It is recorded as regression proof, and the reader
     moved to typed binds afterwards. The test asserts:
     - A string parameter holding `it's'; DROP TABLE …; --` or `x' OR '1'='1` matches only
       the Run that recorded exactly that text, and a prefix matches nothing.
     - A metric named `auc' OR name <> '` selects both Runs and reads its own history, while
       `auc` matches nothing. Omitting the filters keeps both Runs.
     - Labels cannot carry quotes: `RunQuery` refuses such a value on decode, before any
       request.
     - A second tenant records a Run with the same Experiment, name, label and metric. It finds
       only its own by search and nothing by `run_ids`. `get_run` and `get_metric_history`
       both answer `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`. Public `Bifrost::sql_as` over
       `runs`, `metrics` and `parameters` with the first tenant's ids returns only its own
       Run.
     - Output-table isolation is part of scenario 5's journey, since output tables
       arrive there.
   - Structure (source, `history.rs`):
     - Every requested or recorded value reaches Bifrost as a `QueryParam` through
       `Binds` (`$n`), and `BifrostQueryRequest.params` carries them. No
       `ObservationWindow::text` literal remains. The Oracle binds each `$n` as a literal
       before optimization (`oracle/mod.rs::plan_logical`), so pruning and coercion are
       unchanged.
     - A scope is bound once per statement (`BoundScope`).
     - Time bounds are direct `column >= to_timestamp_micros($n)` predicates.
     - Child tables are read only through conditional `IN (SELECT …)` filters. `series` is
       built only for a metric predicate or metric order, and ranks only the named series
       (`observation.name IN (…)`), never the whole history.
   - Plan assertion (unit, real DataFusion over the fixture tables):
     `cargo nextest run --locked -p wyrd-server --lib -E
     'test(=components::experiments::history::tests::a_search_scans_only_the_tables_and_series_it_reads)'`
     passed. It checks the optimized plan, not a full snapshot:
     - A start-ordered search scans no metrics table and projects none of `table_outputs`,
       `hardware_limitations` or `description`.
     - A metric search filters metrics to `auc` and `loss`.
     - Mutation check: passing `None` for the series names fails the test at the name assertion.
   - The unit fixture binds `$n` like the Oracle (`with_param_values`). All 10
     `components::experiments::` unit tests passed, including the JSON-parameter match
     through `parse_json($n)`.
   - Regression (S1 wrapper, `-E 'test(/^experiment_tracking::/)'`): 13 passed.
   - Status: behavioral PASS. TDD: regression proof only for the journey (no behavioral
     RED existed). Typed binds and narrowing are structural, proven by the source and the
     plan test.
5. **Register and reuse a native table output** (REQ-006–007, REQ-009).
   On a real Run call the shared Rust log_table core with typed Arrow data and a
   logical name; query the returned destination through Oracle. The inferred
   registered schema and values agree, the accepted Run stamps match, and the
   Bifrost Run read discovers that output. Inspect the registered definition:
   identity Blooms remain present with both omitted and user-supplied layout.
   Append again, use another Run and a
   newly published version of the same Experiment name: all use one destination
   with independently filterable Run/version rows. A typed empty output remains
   discoverable with zero rows and a zero expected total at close. No Artifact/Data Card or per-call metadata table
   is created. Tier 1 client → registration/ingest → Oracle/Run readback.
   - Journey: `experiment_tracking.rs::table_outputs_append_to_one_destination_per_experiment_output`.
     Command (S5): S1's wrapper with `-E 'test(=experiment_tracking::table_outputs_append_to_one_destination_per_experiment_output)'`.
   - RED (2026-11-22): the journey compiled against a `log_table` signature whose body only
     refused, and failed at its first call: `the first rows append: Internal { message:
     "log_table" }` (experiment_tracking.rs:3125).
   - GREEN (2026-11-22, 1 passed). The test asserts:
     - The returned output names `bifrost.datasets.*` without the version. A repeated call and
       another Run return the same output. So does a Run of a newly published version, whose
       rows carry the new version (`d` keeps 1.0.0, `e` the new one).
     - Oracle reads back the inferred `label`/`score` values in order. Each row carries the
       Experiment UID, name and version and the managed `run_id`. Its `run_sequence` lies in
       `1..=closed_sequence` of the terminal revision.
     - `get_run` discovers both outputs, with `expected_rows` 3 for `predictions` and 0 for
       the typed empty `rejected`.
     - Both registered definitions Bloom the four identity columns. The user layout's `label`
       is added, and `run_sequence` is not a Bloom.
     - `bifrost.datasets` holds exactly the two destinations. No Data or Artifact Card exists.
     - Another tenant's same-named output is its own table (other uid). Neither tenant's reads
       return the other's rows.
   - Reuse: `TableConfig::from_arrow` → `bind_table` → `register` (catalog idempotence),
     `write_batch` (resolves on durability), the existing `/records` operation for bindings and
     acknowledged counts, and the already-declared `runs.table_outputs` column. Gap closed:
     `RecordRunRequest.table_outputs`, `RecordRunResponse.sequence` (row stamp),
     `RunRecord.table_outputs`, and the coordination-state binding (`BoundOutput`) projected
     on revisions (`expected_rows` only once closed). The destination is
     `<experiment>_<output>` plus an 8-hex SHA-256 digest of the pair. The repository had no
     derivation helper to reuse, so distinct pairs never share a name and the name fits 63
     characters.
   - Unit: `cargo nextest run --locked -p wyrd-spec --lib -E
     'test(=experiment::tests::table_output_reports_validate_names_and_rows)'` passed (bad,
     long or duplicate names and negative rows refused).
   - Diagnosis during GREEN:
     - Symptom: `wyrd-client` `experiments::tests::deferred_batch_is_resent_under_the_same_identity`
       and `invalid_description_is_refused_before_it_is_queued` failed with `missing field
       \`sequence\``.
     - Cause: their wiremock `/records` bodies still had the old `{run_id}` shape.
     - Fix site: the four fixtures in `experiments.rs` tests. A read-only diagnostician
       confirmed this and found no other stale fixture.
     - Result: `cargo nextest run --locked -p wyrd-client --lib -E 'test(/experiments::/)'`, 7 passed.
   - Regression (S1 wrapper, `-E 'test(/^experiment_tracking::/)'`): 14 passed. Server
     `components::experiments::` unit tests: 10 passed. Clippy on spec/client/server/SDK: clean.
   - Status: behavioral PASS; TDD PASS (RED recorded before production behavior; the
     signature stub only made the journey compile).
6. **Reject incompatible table definitions without forks** (REQ-004, REQ-006,
   REQ-009). Reuse scenario 5's destination with explicit compatible initial
   schema/layout, unsupported input, reserved-column collisions, ambiguous untyped
   input and conflicting registered definitions. Initial identical registration
   reuses the table; invalid/conflicting input returns an error without silent
   alteration, extra version-named destination or inserted invalid rows. Concurrent
   identical first registration uses existing catalog idempotence. Tier 1 public
   core journeys plus existing catalog validation/registration integration tests;
   Python dataframe adaptation itself remains TASK-004.
   - Journey: `experiment_tracking.rs::incompatible_table_outputs_are_refused_without_forks`.
     Command (S6): S1's wrapper with `-E 'test(=experiment_tracking::incompatible_table_outputs_are_refused_without_forks)'`.
   - RED (2026-11-22): every refusal already held. The journey failed afterwards, at
     `the Run still appends: Vala { error: FingerprintMismatch { table: "resolved ingress table" } }`.
     A batch Bifrost refused outright had stopped the Run's recording.
   - GREEN (2026-11-22, 1 passed). The test asserts:
     - An identical explicit schema and layout from another Run reuses the table. Two Runs
       registering a new output concurrently (`tokio::join!`) get one table, through the
       existing catalog idempotence.
     - The refusals carry exact codes. UInt64 and an untyped all-null (`Null`) column:
       `WYRD_VALA_400_BIFROST_UNSUPPORTED_TYPE`. A `run_id` column:
       `WYRD_VALA_400_BIFROST_RESERVED_COLUMN`. An `experiment_name` column:
       `WYRD_EXPERIMENT_422_INVALID_INPUT`. Another schema: `WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH`.
       Another layout: `WYRD_VALA_409_BIFROST_LAYOUT_MISMATCH`.
     - Restating a different layout for an already bound output is refused with
       `WYRD_VALA_409_BIFROST_LAYOUT_MISMATCH`. RED first: the bound branch ignored the layout and
       appended (`another layout for a bound output is refused: RunTableOutput { … }`). A
       restated definition now re-registers, and the catalog's idempotent registration checks it.
     - A batch outside a bound output's schema is refused. The Run then still appends and finishes.
     - `bifrost.datasets` holds only the two destinations, with no forked or version-named table.
       The predictions rows are exactly a, b and f. The terminal totals are predictions 2 and
       calibration 1.
   - Fix (`wyrd-client` `experiments.rs`): a definitive refusal (`refused`: a 4xx other than
     429) returns the error and leaves recording open. A write with an unknown outcome, or a
     written batch whose count report fails, still stops recording.
   - Owner tests (Postgres wrapper, `cargo nextest run --locked -p vala-bifrost-redux --lib -E
     'test(/catalog::bifrost_catalog::/)'`): 13 passed. Without the wrapper,
     `production_pin_tests` refuses to run (`WYRD_TEST_DATABASE_ADMIN_URL` unset). That is an
     environment prerequisite, not a defect.
   - Regression (S1 wrapper, `-E 'test(/^experiment_tracking::/)'`): 15 passed. `wyrd-client`
     experiments units: 7 passed. Clippy clean.
   - Status: behavioral PASS; TDD PASS for the new refusal-keeps-recording behavior. The other
     refusals are regression proof of existing catalog and mapper validation.
7. **Account for retries and partial output delivery** (REQ-002, REQ-004–006,
   REQ-009). Submit multi-batch output through the actual shared delivery path;
   replay an accepted transport batch, fail a later batch, and attempt cleanup.
   Replay preserves accepted counts; a separate log_table invocation is a new
   append. Accepted rows remain queryable, failure is exposed and close cannot
   report successful finished completion after failed delivery. Table registration
   alone does not assert row delivery. Tier 1 recording/readback with deterministic
   faults at the existing ingest/acknowledgement seam; no whole-call atomicity or
   implicit whole-call replay is promised.
   - Journey: `crates/wyrd/wyrd-testing/tests/bifrost/server/experiment_tracking.rs::partial_table_output_delivery_keeps_accepted_batches`.
     It sits beside the scribe `ambiguous_retry` journey in wyrd-testing because the fault seam
     (`Bifrost::with_sink` + `BifrostIngestSink` over the real `BifrostGrpcTransport`) needs the
     `internal`/`test-support` features that only wyrd-testing enables. This is a mechanical deviation.
     Command (S7): S1's wrapper with `cargo nextest run --locked -p wyrd-testing --test server --run-ignored=all -E 'test(=experiment_tracking::partial_table_output_delivery_keeps_accepted_batches)'`.
   - Faults: `FaultingTransport` loses the first batch's first acknowledgement after the server commits it,
     and refuses the third batch. The run hands that writer to the client through `ExperimentRun::with_bifrost`
     (internal feature).
   - RED (2026-11-22): `[WYRD_CLIENT_413_PAYLOAD_TOO_LARGE] payload too large` at the `injected ingest failure`
     assertion. A 200,000-row output went out as one frame over the ceiling, so there was no multi-batch delivery.
   - GREEN: 1 passed. `log_table` slices the stamped batch into transport batches of about 2 MiB
     (`OUTPUT_BATCH_BYTES`). Each slice goes through the existing `write_batch`, which uses `SealedBatchSender`
     with one UUIDv7 per batch across resends. Each slice is reported only after it is acknowledged.
     A failure after the first slice stops recording.
   - Assertions:
     - The output spans at least 3 batches. The replayed batch was attempted twice under one identity.
     - The refusal surfaces, `log_metric` and `end(Finished)` are refused, and cleanup `end(Failed)` succeeds.
     - Visible rows equal distinct labels, so there are no duplicates, and lie strictly between 0 and the total.
       `expected_rows` equals the visible rows.
     - A repeated `log_table` of 3 rows appends 6 rows, and `expected_rows` is 6.
     - A registration-only output closes with `expected_rows` 0 and 0 rows. This already held at GREEN.
     - 950 small rows followed by 50 rows of about 400 KB each are all delivered (1,000 rows, 1,000 labels).
       The encoder refuses an oversized slice before it is sent, and the slice is halved and retried.
   - Mutation (assertion strength only): with halving disabled the journey fails with `ClientPayloadTooLarge`.
   - Regression: SDK tracking journeys (Summary [ 44.108s] 15 tests run: 15 passed, 220 skipped); wyrd-testing tracking journeys
     (Summary [ 7.263s] 2 tests run: 2 passed, 66 skipped); client experiments units (Summary [ 0.059s] 7 tests run: 7 passed, 287 skipped);
     clippy (-D warnings) clean.
   - Status: PASS.
   - TDD: VIOLATED for the clustered-rows halving only. The commit review found the gap, and the production code
     preceded its assertion. Everything else in S7 was test-first.
8. **Establish completion entirely from visible Bifrost facts** (REQ-002,
   REQ-005–007, REQ-009). Close a Run containing all four child kinds and native
   output rows, withhold one accepted source, then restore visibility. Its terminal
   snapshot has stable counts and output references; recording remains pending
   until all exact counts through closed_sequence agree, then becomes complete.
   An empty output counts as zero, not absent metadata. Degraded/truncated reads
   never certify complete; complete-only selection precedes LIMIT. Same-status
   end replay preserves the snapshot and post-end appends fail. Remove the
   PostgreSQL coordination row after recording: Bifrost discovery/get/history/
   outputs remain readable without fallback. Tier 1 real server/Bifrost journeys
   plus owning missing-source/count negative tests.
   - Owning test: `crates/wyrd/wyrd-server/src/components/experiments/history.rs::tests::table_outputs_are_complete_only_when_every_output_row_is_visible`.
     Command (U8): `cargo nextest run --locked -p wyrd-server --lib -E 'test(=components::experiments::history::tests::table_outputs_are_complete_only_when_every_output_row_is_visible)'`.
   - RED (2026-11-22): the Run read as `(true, [run])` in all four states (missing row, delivered, withheld table, restored).
     Expected `[(false, []), (true, [run]), (false, []), (true, [run])]`. Output rows were not counted.
   - GREEN: 1 passed. `HistoryReader::recorded` now runs `output_checks`, then `output_sql`, then `settle_outputs`:
     - It counts rows per output table for the exact Experiment and Run through `closed_sequence`.
     - It reads under a SYSTEM grant resolved for those tables, with names validated by `TableRef::parse_fqn` and limited to `bifrost.datasets`.
     - An unregistered, unreadable or degraded table leaves the Run pending.
     - `select` with complete-only drops output-pending Runs before the page is cut and refills it from the cursor.
   - Journey: `crates/wyrd/wyrd-testing/tests/bifrost/server/experiment_tracking.rs::completion_is_established_from_bifrost_alone`.
     Command (S8): the S7 command with `-E 'test(=experiment_tracking::completion_is_established_from_bifrost_alone)'`.
     Result: 1 passed.
     - All four child kinds plus a 3-row output and an empty output read Complete.
     - The totals are 3 and 0, and the uids match.
     - Ending again with the same status keeps the snapshot, and a later record is refused.
     - A forged 2-row claim with no rows stays Pending, and a complete-only search with limit 1 returns the complete Run.
     - After DELETE of the `wyrd.experiment_runs` row: get, metric history, search and the output rows still read.
   - Mutations (assertion strength only):
     - With output counting off, the journey fails with `Complete` != `Pending`.
     - With the page refill off, the search returns the pending Run.
   - Diagnosis: `missing_or_invalid_completion_evidence_stays_pending` failed with a SQL `ParserError`.
     - Cause (confirmed by a read-only diagnostician): the test harness `Warehouse::settled(&[])` built `run_id IN ()`. Production `recorded` guards against empty input.
     - Fix site: the harness guard. No production caller was affected.
   - Regression after the harness and clippy fixes (2026-11-22): `mise run lints` passed; server tracking journeys `-p wyrd-testing --test server --run-ignored=all -E 'test(/^experiment_tracking::/)'` 3 passed; SDK tracking journeys `-p wyrd-ai --test integration --run-ignored=all -E 'test(/experiment_tracking::/)'` 15 passed; experiments units 11 passed.
   - Complete-only refill cost: each refill round reads `recorded` for that page's Run IDs only (one Run-revision read, plus one count per output table present). The work is page-sized, not history-sized. Accepted as is.
   - Status: PASS.
   - TDD: PASS for output counting (unit RED first). VIOLATED for the complete-only page refill and the coordination-row removal: the journey came after the code. Mutants show the assertions bite.
9. **Deliver the revised contract to its consumers** (REQ-003, REQ-006–009).
   Drive the affected existing HTTP, MCP and CLI recording/search/history flows
   against the revised server and compare results with Rust readback. Update
   existing Python/TS wire/type projections without introducing duplicate durable
   behavior; run their appropriate export/type checks. Exercise native table core
   through shared Rust in this task; full wrapper and UI journeys stay with
   TASK-004/006. Update the six SQL examples, Python example and downstream
   handoffs so they express the same metric, hardware, table-output and time-bound
   contract. Real consumer journeys, generated-contract checks and documentation
   inspection establish this; a disconnected fixture does not substitute.

   - CLI journey: `crates/wyrd/wyrd-cli/tests/experiment_journey.rs::experiment_commands_record_and_read_a_trial`.
     Command (C9): `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-cli --test cli -E 'test(=experiment_journey::experiment_commands_record_and_read_a_trial)'"`.
     - RED (2026-11-22): `error: unexpected argument '--observed-from' found`. The earlier steps passed: later scores, a hardware sample, and a three-point history.
     - GREEN: 1 passed. `wyrd experiment metrics` gained `--observed-from`, `--observed-before`, `--order` and `--direction`. They map one-to-one onto `MetricHistoryQuery`, the fields that replaced `--model`/`--data`.
     - What it proves:
       - The half-open window returns step 2 only, and `--order step --direction desc` puts step 3 first. An unknown order is refused.
       - `get` shows the hardware state and an empty `table_outputs`, and equals the shared Rust client's `get_run` readback, serialized.
       - The `list` bounds `ended_from`/`ended_before`/`started_from` select 1/0/0 Runs.
       - `metric_observed_before` makes the earlier latest (0.9) satisfy `auc < 0.91`, while the lifetime latest (0.95) does not.
   - MCP journey: `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/experiments.rs::pg_tests::an_agent_records_and_reads_a_trial`.
     Command (M9): the C9 wrapper with `cargo nextest run --locked -p wyrd-mcp --test mcp --run-ignored=all -E 'test(/experiments::pg_tests::an_agent_records_and_reads_a_trial/)'`. Result: 1 passed.
     - It checks the same hardware, window/order and search-bound cases as C9, plus Rust readback equality.
     - It also checks that the removed `model` history argument is refused as an unknown field.
     - No production change was needed. This is regression proof, not RED.
     - My first run asserted the wrong refusal code. MCP argument decoding reports `WYRD_SPEC_400_VALIDATION` ("unknown field `model`"), so I corrected the assertion I had just written.
   - HTTP and native table core: covered by the SDK and server journeys over HTTP and gRPC (scenarios 1–8) and by `a_plain_http_caller_records_and_reads_a_trial`. The S8 regression command shows 3 + 15 passed.
   - Python/TS projections: none carry experiment tracking types. `rg` finds no tracking types in `card-types.ts`, `index.ts` or the `.pyi` stubs, and TASK-004 owns those wrappers.
     - `mise run codegen:check` passed with no drift. `ts:test:unit` passed (111, including `telemetry.test.ts`), as did `ts:napi:check` and `ts:typecheck`.
     - `py:typecheck` passed, and `py:test:unit` gave 700 passed.
   - Docs (content review): `docs/src/content/docs/reference/experiment-commands.md` and `mcp-tools.md` were updated.
     - Resume now answers RunSummary. The Model/Data metric context and `ResumedRun` are gone.
     - The new metric-history options are documented, and `get_run` lists hardware state and table outputs.
     - `mise run docs:generate` refreshed `llms-full.txt`, and `docs:check` passed.
   - SQL examples, Python example and handoffs (inspection):
     - The six SQL examples in `design/experiment-storage.md` use only the revised columns (`run_sequence`, `run_started_at`, `value_type`/`value_int`, `record_ordinal`, half-open `observed_at` bounds), the same shapes `relational_questions_agree_between_search_and_sql` executes.
     - `design/python-run-example.md` uses `log_table` and hardware with no metric Model/Data context.
     - TASK-004/005/006 reference the revised table-output and hardware core, and `rg` finds no removed Model/Data metric context, `ResumedRun` or `contexts` in them.
   - Status: PASS.
   - TDD: PASS for the CLI flags (RED first). NOT_APPLICABLE for MCP (already correct), and for docs and projections.

## Closeout (2026-11-22)

All nine scenarios have evidence. Spec history now reads "Revision 8 (approved 2026-11-21)".
Final gates: `mise run fmt`, `lints`, `check:deps`, `check:tenant-isolation`, `test:sql`, `docs:check`, `codegen:check`, the TS and Python checks above, and `git diff --check` all passed.
TDD violations remain recorded under scenarios 7 and 8.

## Owners and verification

- Contracts: crates/wyrd-spec/src/experiment.rs and the existing Bifrost query/
  schema contracts. Keep Arrow/DataFusion out of wyrd-spec.
- Storage: crates/vala/vala-bifrost-redux/src/tables/experiments.rs, existing table
  registration/default layout wiring, catalog/layout.rs and writer properties.
- Reads/writes: crates/wyrd/wyrd-server/src/components/experiments/{service,history}.rs;
  crates/shared/wyrd-client/src/experiments.rs and existing bifrost/{facade,table}.rs.
  Registration remains in catalog/bifrost_catalog.rs; do not duplicate its lock/
  definition checks. Extend shared correlation/acknowledgement owners for Arrow
  output writes instead of separate publication orchestration.
- Journeys: sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs;
  crates/wyrd/wyrd-testing/tests/bifrost/server/experiment_tracking.rs; existing
  wyrd-mcp and wyrd-cli experiment journey modules. HistoryReader SQL tests remain
  with the server; storage/catalog tests remain with vala-bifrost-redux.

Existing environment-owning runners: `mise run test:rust-sdk:journey`,
`mise run test:bifrost:journey:server`, `mise run test:bifrost:journey:mcp`,
`mise run test:cli:journey`, `mise run test:bifrost:integration:redux`.
Use the narrowest applicable runner and record exact focused commands after
confirming actual test names, before RED. This task invents no test selectors.
Run `mise run fmt`, `mise run lints`, `mise run check:deps`,
`mise run check:tenant-isolation`, `mise run codegen:check` and affected Python/TS
projection checks from mise.toml. Validate any forward coordination migration
through the existing SQL lane. Full change review owns broad aggregate proof.
