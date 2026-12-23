---
id: TASK-004A
kind: implementation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 10
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009]
depends_on: [TASK-003A, TASK-003B]
---

# Correct and verify the Experiment SDK projections

## Outcome, authority and inputs

A scientist records a trial through an ordinary Wyrd SDK handle, publishes its
outputs, and reads typed results using that language's established API. Python
returns native objects such as `record.status` and `record.experiment_ref`, not
a dictionary dressed in a stub. TypeScript keeps its established classes over
N-API handles and generated structural read types. Both consume the same shared
Rust recording/publication/read implementation.

This is the maintainer-directed correction of TASK-004. The maintainer rejects
both current SDK integrations until their Wyrd conventions and contract fidelity
are demonstrated. Rejection does not require rewriting conforming TypeScript
wrappers or make historical runtime results disappear. Existing TASK-004 evidence
is regression context, not acceptance of the rejected API design.

Use approved spec revision 10, especially its public tracking interface and
REQ-001–009; root and SDK AGENTS; and TASK-004's existing scenarios. This task
implements that agreement, not a new interface design or new requirement IDs.
Input is the current TASK-004 implementation, recorded through `10d1d8e3a` at
planning, plus the existing working-tree parent-alignment documentation. Record
the actual starting revision/diff and preserve other work. No commit, push or
feature implementation is authorized by preparing this task.

TASK-004A is one correction of TASK-004's delivered boundary, not a second
recording feature. TASK-004 remains unaccepted until this correction passes
review. Complete it before dependent work consumes the rejected SDK surfaces.
The no-TDD exception applied to TASK-003B only: use the normal test-first
discipline for these corrections. Benchmarks remain waived by the packet.

## Ownership and selected approach

The architecture is:

```text
server: durable state and authorization
    ↕ typed contracts in IO-free wyrd-spec
shared wyrd-client: transport/auth, recording, buffering, sampling, publication
    ├─ Rust SDK: thin public projection
    ├─ Python SDK: PyO3 handles/results + Python-specific conversions
    └─ TypeScript SDK: N-API handles + TypeScript wrappers/generated types
```

Bindings call `wyrd-client`, not another language SDK, raw HTTP or server-tier
services. Do not add PyO3 features to `wyrd-spec` or move Python code there.
Do not replace or duplicate the shared recording engine, sampler, retry policy,
publication sequence, authorization, credentials or resource ownership.

Existing precedents: Python `src/observe/mod.rs` implements context protocol on
the native class and can call a Python-specific helper; public Cards modules
re-export native handles/results; SDK AGENTS define the six Python wiring layers.
TypeScript `src/index.ts::Cards` wraps `NativeCards`, and its TableDescription
overlay adjusts a generated wire type for a language representation. These are
scope-specific precedents, not a claim that every existing Python API is uniform.
Unrelated dictionary-returning APIs such as auth are not migration work here.

## Python: required final shape

1. `wyrd.experiment.ExperimentRun` is the SDK's PyO3 class, directly re-exported.
   Extend the existing native handle rather than adding another owning handle.
   Put `__enter__`/`__exit__` on that class; entry returns the existing handle and
   creates no Run. Preserve normal finished exit, failed exit with original
   exception plus visible cleanup failure, cancellation/killed behavior, explicit
   end inside a context, failed drain and sequential resume. Keep Rust IO on the
   existing runtime bridge with the GIL released; no runtime creation or blocking
   destructor. Native binding bookkeeping must not become a second lifecycle
   implementation alongside the shared client's handle.
2. Project the canonical Rust results as real SDK-local PyO3 objects:
   `RunRecord`, `RunSummary`, `MetricPoint`, `RunCardAssociation`, `RunArtifact`,
   `RunTableOutput`, `ExperimentSource`, `HardwareRecording`,
   `HardwareLimitation`, `ParameterValue` and paged results. Wrap existing
   Rust values rather than defining another authoritative field schema.
   Read-only properties preserve spec field names; RunRecord exposes the
   summary properties directly, as the published flattened read shape requires.
   Optional properties return `None`; empty collections remain empty.
3. Nested values must also be useful runtime values: exact Card references use
   the existing native `CardRef`; metric/hardware/source entries use their native
   result classes. Summary metric entries use the canonical `MetricPoint` too;
   the spec's MetricSummary label does not require a duplicate runtime class.
   Python times are timezone-aware `datetime` values; integers
   preserve signed-64-bit precision; bool/int/float/string/JSON parameter tags
   remain distinct. Expose parameter values with `.type` (the canonical tag) and
   `.value` (its corresponding Python value). Labels and arbitrary JSON payloads
   can remain ordinary Python containers; they are not alternate domain records.
4. Preserve the public `Page[T]` read shape using a real native page object whose
   `.items` contain the correct native record type, with `.next_cursor` and
   `.recording`. Its authored generic typing must match those runtime values.
   Concrete internal generic-erasure mechanics are implementation-owned; do not
   introduce a new paging API or return dictionaries behind a class-shaped stub.
5. `start_run`, `resume_run`, the read conveniences, handle publication returns
   and `end` return those native objects directly. Remove the generic full-record
   serde-to-JSON-to-dictionary result projection. Extract/project values at the
   PyO3 boundary; do not round-trip typed reads through JSON simply to wrap them.
6. Remove `_run.py` as a public handle/read facade. `experiment/__init__.py`
   re-exports native runtime definitions; there is no second Python ExperimentRun,
   redundant module-function forwarding layer, `_ended` controller or handwritten
   TypedDict replacement for read records. Keep the already-required Matplotlib,
   pandas/polars/Arrow and Python Card-holder conversions. Native methods may call
   small private Python conversion helpers where that is the established/best
   language boundary; reuse existing conversion/Card declaration owners before
   adding any helper. Such helpers own no transport, queue, status or workflow.
   Do not move framework implementations or implement serializers in Rust merely
   to delete a Python file.
7. Dictionary input conveniences remain supported where the spec promises them.
   Type-only input dictionaries/aliases may be authored in stubs; they cannot
   masquerade as runtime result classes. Update runtime imports accordingly.
   Wire every native type through registration, public imports, matching runtime
   and stub `__all__`, authored native/public `.pyi`, examples and tests. Reuse
   existing errors and constructors; do not add compatibility dictionary access
   or aliases for the rejected read results.

## TypeScript: required final shape

Keep the existing N-API/shared-client architecture. Review all TASK-004 additions,
not just the three places discussed, and correct demonstrated deviations:

- Experiments/ExperimentRun remain TS classes over native handles obtained from
  the existing WyrdClient. Native work delegates to shared Rust; withRun is Node
  ergonomics, not another recording engine. Preserve callback/cleanup
  AggregateError, cancellation, explicit end, failed drain and process shutdown.
- Read definitions originate in `wyrd-spec` through existing schema generation.
  Keep only the necessary language overlays; do not copy full result schemas or
  invent another generator. Audit every returned signed-64-bit field, including
  metric steps, integer parameters and output counts, so the actual number/bigint
  representation agrees with the public type. Floats stay numbers. A generic JSON
  conversion must not silently violate the generated/overlaid type of another
  field. Follow the spec's safe-integer versus explicit bigint input policy.
- Metric/Parameter are the required read-only TS value wrappers. Structural
  object inputs remain accepted. JS-to-wire tagging before JSON serialization
  may stay in TS; it is representation conversion, not a reason to duplicate
  Rust domain validation. Unknown fields, invalid/range values and mixed batch
  options still fail through the shared validation/error contract before enqueue.
- Native `index.d.ts`/`index.d.cts` are generated by the owning build, never
  hand-authored. Public generated read types, language overlays, wrapper return
  signatures, runtime values and the packaged entry point must agree. A passing
  declaration-generation check alone does not prove runtime/type parity.

## Ordered acceptance and execution record

Add actual assertions, exact selectors, observed RED/GREEN and limits below.
Reuse TASK-004's tests and extend their assertions rather than recreating suites.

1. **Python reads are native records** (public interface, REQ-003/007/009).
   Through the real SDK/server/Postgres/Bifrost journey, record typed and mapping
   inputs, finish and read via get/search/history/artifact inventory. Assert
   native class identity, attribute access, real CardRef/nested record types,
   aware datetime values, exact integers, typed parameter tags, optional `None`,
   page items/cursors and pending/complete meaning. Include native publication
   and end return types. Static tests must verify those exact signatures; dict
   casts or TypedDicts must not make the old implementation pass. Evidence (start `10d1d8e3a`; commit `d532aa3b3`):
   - Assertions:
     - `test_a_managed_trial_records_typed_and_dictionary_values`:
       - `type(record) is RunRecord` and `isinstance(record, RunSummary)`;
       - a CardRef `experiment_ref`, and `parent_run_id is None`;
       - aware `started_at` and `ended_at`;
       - ParameterValue `.type`/`.value` for int/float/bool/str/json, including the int64 bounds 2**63-1 and -(2**63);
       - MetricPoint timestamps;
       - the source read back from a mapping input;
       - empty `cards` and `table_outputs`;
       - `search_runs` returns a `Page` of `RunSummary`, also under an `ended_before` filter;
       - metric-history paging with `limit=2` and a cursor.
     - `test_a_trial_publishes_outputs_and_links_cards`:
       - a native `ExperimentSource` round-trips;
       - `log_table` returns a `RunTableOutput`, with `expected_rows is None` before end and 5 after;
       - `RunCardAssociation` entries;
       - `RunArtifact` entries are current and aware;
       - artifact history by uid and current flag;
       - `end()` returns a `RunSummary`.
     - Static: the journey's `assert_type` checks run under `mise run py:typecheck` (ty) against the authored `_wyrd/experiment.pyi`. There are no TypedDict read records.
   - RED, on the old `_run.py` facade:
     - the journey failed at collection: `ImportError: cannot import name 'ParameterValue'`;
     - ty reported 25 diagnostics on the old stubs, for example "`RunRecord` has no attribute `status`/`parameters`/`hardware`".
   - GREEN, at HEAD `578ee2acd` after `mise run py:setup`: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_experiment_tracking.py'` gives 7 passed. `py:typecheck` passes.
   - Limits:
     - Only Linux x86_64 was exercised.
     - No real Run produces a `HardwareLimitation` on this Linux host; the populated projection is proven by the R1 read fixture below, and the real hardware journey stays the end-to-end proof.
   - Remediation TASK-004A-R1 (start `08b8c340c`; commits `40c8f51db`, `37da297ee`):
     - Mappings (FIND-TASK-004A-1). `test_a_managed_trial_records_typed_and_dictionary_values` starts with `labels=MappingProxyType({"team": "growth"})`, calls `set_labels(MappingProxyType({"owner": "ml"}))`, reads back the same labels as the dict case, and refuses `set_labels(MappingProxyType({"owner": 1}))` as `WYRD_EXPERIMENT_422_INVALID_INPUT`. `test_a_trial_publishes_outputs_and_links_cards` registers `predictions` with `layout=MappingProxyType({"bloom_columns": ["actual"]})`, asserts `"actual"` among the described table's `bloom_columns` and the same rows/output as before, and refuses a Mapping layout with an unknown field as `WYRD_EXPERIMENT_422_INVALID_INPUT`; the single `table_outputs` entry shows the refused table was not bound.
       - RED (after `mise run py:setup`): start raised `WyrdError: start: invalid type: string "{'team': 'growth'}", expected a map`; `log_table` raised `table.layout: invalid type: string "{'bloom_columns': ['actual']}", expected struct PhysicalLayoutWire`; after the decode fix, `set_labels` raised `TypeError: 'mappingproxy' object is not an instance of 'dict'`.
       - Fix: `plain` in `src/experiment.rs` copies a non-dict `Mapping` into a dict (the `PyDict::update(PyMapping)` pattern of `src/verify/definitions.rs::table`) before the shared `pyobject_to_json`; `decode` and `decode_fields` (top level and one nested level) use it, and `set_labels` decodes through `decode`. The shared serializer and domain validation are unchanged.
       - GREEN: the journey runner in 1 gives 7 passed.
     - Limitations (FIND-TASK-004A-2). `mise exec -C sdks/wyrd-sdk-python -- uv run python -m pytest -q tests/unit/test_experiment_reads.py::test_a_run_read_returns_native_hardware_limitations` gives 1 passed. A local `ThreadingHTTPServer` (the `test_observe_surface.py` mechanism) answers `/auth/token` and `/v1/experiments/runs/{id}` with a canonical RunRecord; public `get_run(..., client=WyrdClient(...))` returns `HardwareRecording` with two native `HardwareLimitation`s, producer `"trainer-1"` and `None`, preserved measurement/reason, and `observed_at` equal to an aware 2026-11-23T12:30:15.25Z. It passed on first run: existing code was correct, so there is no RED and no production change.
     - Checks: `fmt`, `lints`, `py:format`, `py:lints`, `py:typecheck`, the export test (35 passed) and `git diff --check` pass. TypeScript is unchanged. Only Linux x86_64 was exercised.
   - Remediation TASK-004A-R2 (start `19995d107`; FIND-TASK-004A-3): `run_server` now enters `ThreadingHTTPServer` as a context manager, so the listener closes on exit, and calls `shutdown()` in `finally`, so serving stops on exceptional unwinding too. RED: `mise exec -C sdks/wyrd-sdk-python -- uv run python -X dev -W error::ResourceWarning -m pytest -q -W error::pytest.PytestUnraisableExceptionWarning tests/unit/test_experiment_reads.py::test_a_run_read_returns_native_hardware_limitations` against the `19995d107` fixture errored at teardown with `ResourceWarning: unclosed <socket.socket ... laddr=('127.0.0.1', ...)>`. GREEN: the same command, and the plain focused selector above, each give 1 passed; `py:format`, `py:lints`, `py:typecheck` and `git diff --check` pass. Test-only change; FIND-TASK-004A-1/2 closure, the historical TDD note and the platform limits are unchanged.
2. **One Python handle preserves managed behavior** (REQ-001–006).
   Assert the public ExperimentRun is the native class, `with ... as run` returns
   that same handle, and each existing success/error/cancel/end/resume/shutdown
   scenario still holds. Matplotlib/dataframe/Card-holder publication produces
   the same real content and exact references through existing owners. Preserve
   partial publication failure, retry, hardware and original-error assertions;
   no swallowing or weakening them to accommodate the refactor. Evidence (commit `d532aa3b3`):
   - `ExperimentRun` is the PyO3 class (`src/experiment.rs::PyExperimentRun`). It carries `__enter__`, which returns `self`, and `__exit__`.
   - `__exit__` ends the Run:
     - `finished` when the block returns;
     - `killed` on `KeyboardInterrupt` or `asyncio.CancelledError`;
     - `failed` otherwise, adding a cleanup failure to the original exception as a note;
     - not at all if the handle was already ended.
   - IO uses `crate::trace::block_on` (the shared runtime, with the GIL released). The ended state comes from the shared handle, so there is no second controller.
   - Figure and table conversion lives in the private `wyrd/experiment/_convert.py` (`plot_image`, `table_ipc`, which reuses `bifrost._client._batch_ipc`). It owns no transport or state.
   - Card holders are declared through `wyrd.cards.Cards(client).declare`.
   - `_run.py` is deleted.
   - Assertions:
     - `test_experiment_exports_the_native_handle_and_read_records` (`tests/unit/test_public_exports.py`): every `__all__` name is the native object, `RunRecord` subclasses `RunSummary`, and `find_spec("wyrd.experiment._run") is None`;
     - the seven journeys: the managed context, error/cancel/explicit end, failed drain with `("running", None, "pending")` and sequential resume, interpreter exit, hardware, the guide program, Matplotlib/dataframe publication, and `log_table(object())` raising `TypeError`.
   - RED: the export test failed with `AttributeError: module 'experiment' has no attribute 'CardRole'`.
   - GREEN:
     - `mise exec -C sdks/wyrd-sdk-python -- uv run python -m pytest -q tests/unit/test_public_exports.py` gives 35 passed;
     - the journeys as in 1.
   - Diagnosis:
     - Symptom: `log_table(object())` raised `AgentError: TypeError`.
     - Evidence: `From<PyErr> for WyrdPyError` (`crates/shared/wyrd-utils/src/py.rs:60`) re-catalogs every Python exception.
     - Cause: the conversion helper's `PyErr` went through `?` into `WyrdPyResult`.
     - Fix site: publication methods return `PyResult`, and only shared-client errors convert, through `edge`. No other caller changed.
   - Mechanical deviations:
     - `start_run`/`resume_run` and `get_metric_history` take `**options`/`**query`, because `#[allow(clippy::too_many_arguments)]` is forbidden. So an unknown keyword raises `WYRD_EXPERIMENT_422_INVALID_INPUT` rather than `TypeError`.
     - Stub-only aliases and TypedDict inputs are re-exported as `X as X` outside `__all__`.
3. **TypeScript follows its own standard and preserves values** (REQ-001–009).
   Run the existing scientist journey through client.experiments and native
   handles. Establish runtime/public-type parity at safe/unsafe integer and
   signed-64-bit bounds, float and bool distinctions, invalid inputs, exact
   generated read shapes and all managed lifecycle/publication/hardware paths.
   Use focused native-result/projection fixtures for bounds such as output counts
   that would otherwise require enormous datasets; retain real SDK/server journeys
   for ordinary recording and readback. Do not generate host load for a type test.
   Add focused type assertions under the existing tests/types owner where
   missing, plus observable runtime assertions; do not create native classes for
   every TS read record merely to imitate Python. Evidence (commit `578ee2acd`):
   - Deviations found and fixed:
     - (a) Read-only optional fields were generated as `| null`, though the shared client omits them. The fix adds `skipped_option` schemas in `crates/wyrd-spec/src/experiment.rs` and regenerates `card-types.ts` with `codegen:regen`.
     - (b) `RunTableOutput.expected_rows` was typed `number`, while `getRun` produced a `bigint` past 2^53 and `logTable` produced a lossy number. The fix overlays it as `number | bigint`, and `logTable` now uses `trackingValue`.
     - (c) The tracking reviver turned unsafe integers inside JSON parameter values into `bigint`, violating `JsonValue`. `runRead` now turns them back into JSON numbers.
   - Assertions:
     - `tests/types/experiment-tracking.test-d.ts` covers the read signatures, the int64 fields as `number | bigint`, float/bool/str/json value types, omitted optionals with no null, and bigint inputs.
     - `tests/unit/experiment-values.test.ts` uses a native-result fixture through `WyrdClient.fromNative`. It covers i64 max/min parameters and step, an `expected_rows` past 2^53, JSON numbers, `1e300` and `2.0` floats, and reads through get, search, history, `logTable` and `end`.
     - The journey test "a managed trial records typed and object values" covers:
       - the int64 bounds through bigint;
       - `MAX_SAFE_INTEGER + 1` tagged as float;
       - a step of 2n**63n-1n read back through summary and history;
       - refusals of 2n**63n, -(2n**63n)-1n, a step of 2n**63n and a step of 1.5, all as `WYRD_EXPERIMENT_422_INVALID_INPUT`;
       - `typeof` number for int and float values;
       - absent `parent_run_id` and `source`.
     - "a trial publishes outputs and links Cards" checks that `expected_rows` is absent from `logTable` and is 4 after end.
     - The other journeys are unchanged: AggregateError, abort/killed, failed drain and resume, Node exit, hardware.
   - RED:
     - `pnpm exec tsc --noEmit` gave 6 TS2344 errors, all "Actual: null", on `expected_rows`, `run_name`, `ended_at`, `description`, `parent_run_id` and `context`.
     - `pnpm exec vitest run tests/unit/experiment-values.test.ts` failed: the JSON parameter read back `9007199254740993n` and `9223372036854775807n` where numbers were expected.
   - GREEN:
     - `mise run ts:typecheck` passes;
     - the fixture test gives 1 passed;
     - `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/experiment-tracking.test.ts'`, after `mise run ts:build && mise run ts:build:testing`, gives 7 passed.
   - TDD: the journey's added bound assertions were written after fixes (a) to (c). They are regression proof; the type and fixture tests were the RED.
   - Note: an unsafe integer inside a JSON parameter (`{count: 2**60}`) is refused before enqueue by the TS SDK's shared exact-JSON snapshot with `WYRD_SPEC_400_VALIDATION`, not `WYRD_EXPERIMENT_422_INVALID_INPUT`. The journey asserts it as is. The snapshot is shared with Cards and `logJson`, so re-mapping it is left to a maintainer decision.
   - Limit: only Linux x86_64 was exercised.
4. **All consumers use the corrected contract** (TASK-004, SDK AGENTS).
   Update Python/TS examples, export tests, SDK docs and tracked consumers.
   Python reads use attributes; dictionaries remain only for supported input and
   actual map/JSON values. Rebuild both native modules before testing; verify
   actual public imports, authored stubs, generated declarations and packaged TS
   exports. Record a compact public-method-to-native/shared-client trace in this
   task's evidence so both rejected integrations are assessed end to end. No
   separate generic boundary checker or second obligations ledger. Evidence:
   - Consumers:
     - `examples/track-an-experiment/train.py` and `train.ts` read only handle attributes (`run.status`, `run.run_id` / `runId`). Both run in the guide journeys.
     - The guide `track-an-experiment.md` reads back through the CLI. No change was needed.
     - `rg` over `docs` and `examples` found no dictionary reads of experiment results.
   - Checks, after `mise run py:setup`, `ts:build` and `ts:build:testing`:
     - `ts:napi:check` passes, with no `index.d.ts` drift;
     - `ts:pack:check` passes ("packed wyrd-ai … imported compiled facade");
     - `codegen:check` passes;
     - the Python export test as in 2;
     - `fmt`, `lints`, `check:deps`, `py:format`, `py:lints`, `py:typecheck`, `check:py-wheel-no-testing`, `ts:format`, `ts:lints` and `ts:typecheck` pass;
     - `git diff --check 10d1d8e3a HEAD` is clean.
   - Trace:
     - Python:
       - `wyrd.experiment.start_run/resume_run` → `_wyrd.experiment.start_run/resume_run` (`src/experiment.rs`) → `wyrd_client::experiments::Experiments::start_run/resume_run` → `PyExperimentRun` holding the shared `ExperimentRun`.
       - `log_*` → the shared `ExperimentRun::log_*`. `log_plot`/`log_table` convert first through `_convert`.
       - `log_card/model/data` declare through `wyrd.cards.Cards`, then call the shared `log_card/log_data`.
       - `end`/`__exit__` → `ExperimentRun::end` → `PyRunSummary`.
       - `get_run/search_runs/get_metric_history/list_artifacts` → `Experiments::get_run/search_runs/get_metric_history/list_artifacts` → `PyRunRecord` / `PyPage` of native records.
     - TypeScript:
       - `client.experiments` → `NativeExperiments` (`native/src/experiments.rs`, over `WyrdClient::experiments()`).
       - `startRun/resumeRun` → `Experiments::start_run/resume_run` → `ExperimentRun` over `NativeExperimentRun`.
       - Synchronous `log*`/`set*` and async publication → the shared handle.
       - `withRun` is a Node `try`/`end` around those calls.
       - Reads → `get_run/search_runs/get_metric_history/list_artifacts` → JSON → `trackingValue` (lossless int64), then `runRead` (JSON parameters).
   - Non-goals held: no unrelated SDK migration, no shared-client change, and no benchmark. The user's `changes/` and `architecture/` working-tree edits are untouched.

## Verification and handoff

Existing journey owners are Python `tests/integration/test_experiment_tracking.py`
and TypeScript `tests/integration/experiment-tracking.test.ts`; public export
checks include Python `tests/unit/test_public_exports.py`. Add new type/native
assertions in those existing owners or the established type-test directory and
record their exact selectors before RED. Do not invent test names in advance.

Build sequentially from repository root:

```bash
mise run py:setup
mise run ts:build
mise run ts:build:testing
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_experiment_tracking.py'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/experiment-tracking.test.ts'
mise exec -C sdks/wyrd-sdk-python -- uv run python -m pytest -q tests/unit/test_public_exports.py
mise run fmt
mise run lints
mise run check:deps
mise run codegen:check
mise run py:format
mise run py:lints
mise run py:typecheck
mise run check:py-wheel-no-testing
mise run ts:format
mise run ts:lints
mise run ts:typecheck
mise run ts:napi:check
mise run ts:pack:check
git diff --check
```

Revalidate runner mechanics against mise.toml. Regenerate contracts/declarations
only through their owners. Run focused shared-client Rust tests if that owner
actually changes; preserve TASK-004's platform sampling limits and record any
platform not exercised. No full gate, benchmark or paid-provider run is required
for this SDK correction. Tests for Python/Node lifetime stay in their languages.

Return implementation and evidence against this task; do not claim acceptance
because tests of the rejected API previously passed. The maintainer initiates
review. No automatic commit, push, extra acceptance workflow, unrelated SDK
migration or production redesign is part of this handoff.
