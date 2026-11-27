# R2 SDK, dtype and deletion review

Subject: base `fc92e09b240376abe909276141663b95d487f7b2` → candidate
`67861a593376a481ff10e64ac16a2ce9000ebdee`. Reviewed source remained unchanged.

Scope: Rust/Python/TypeScript adapter ownership; dtype extraction and its
Data/interface consumers; public signatures/stubs/declarations; mandatory stale
implementation sweep. Canonical queue admission and shared lifecycle concurrency
are assigned to the owner reviewer, not repeated here.

Authority: root and SDK AGENTS.md; spec revision 11 REQ-006/009; approved
`design/log-table-remediation.md`; R2 required implementation sections 1–5 and
acceptance 2–4; architecture/wyrd-design.md Experiment and Bifrost ownership;
architecture/bifrost-design.md declared-type ownership; agent_docs/index.md,
maintainer-style.md and Rust guide; task-review skill and TESTING.md. Inspected
actual base→candidate diffs and traced CodeGraph source before targeted searches.

## Finding: explicit Python schema casting silently loses values

Classification: REGRESSION. This independently confirms the closure validator's
newly discovered candidate; final stable numbering belongs to findings-validation.

Locations:

- `crates/shared/wyrd-client/src/experiments/table.rs:218–237`, especially the
  `cast_with_options` numeric conversion at 226–234.
- `crates/shared/wyrd-client/src/experiments/mod.rs:939–961`: Python stream
  conversion now reaches this shared casting path.
- `sdks/wyrd-sdk-python/src/experiment.rs:1634–1657`: explicit schema is passed
  to shared `log_table_ipc`, replacing the old Python `table.cast(schema)`.

Starting condition: a scientist supplies a supported Arrow Table containing a
fractional measurement and an explicit integer schema. Trigger:
`run.log_table(pa.table({'value': [1.5]}), name='values', schema=pa.schema([('value', pa.int64())]))`.
Previously `pyarrow.Table.cast` (default safe conversion) refused the value.
The candidate accepts it, stores integer `1`, and ends the Run as finished.

Expected: preserve the existing refusal of lossy explicit conversion while
moving semantic validation to the shared Rust owner. The approved task requires
preserving existing supported input/value behavior and shared schema
compatibility/casting; REQ-006 requires typed input preservation and refusal of
incompatible input without silent alteration. The task's documented exception
class change to a shared 422 does not authorize silently accepting altered data.

Evidence: executed the minimal public SDK → WyrdTestServer → Bifrost readback
below against the candidate testing wheel, with repository-managed database
lifecycle. The baseline helper call raised `ArrowInvalid: Float value 1.500000
was truncated converting to int64`; the candidate printed:

```text
CANDIDATE_LOG_ACCEPTED bifrost.datasets.review_lossy_cast_values_cd104ee9
CANDIDATE_ROWS [{'value': 1}]
CANDIDATE_STATUS finished
```

Exact runner (temporary script outside the repository; no source or test files
were modified):

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python /tmp/wyrd-r2-schema-cast-review.py'
```

The script:

```python
import pyarrow as pa
from wyrd.testing import WyrdTestServer
from wyrd.experiment import start_run, get_run
from wyrd.bifrost import Bifrost

source = pa.table({'value': [1.5]})
schema = pa.schema([('value', pa.int64())])
try:
    source.cast(schema)
except pa.ArrowInvalid as error:
    print('BASELINE_PYARROW_REFUSED', str(error), flush=True)
else:
    raise AssertionError('baseline cast must refuse fractional truncation')
with WyrdTestServer():
    with start_run('review-lossy-cast') as run:
        run_id = run.run_id
        output = run.log_table(source, name='values', schema=schema)
        print('CANDIDATE_LOG_ACCEPTED', output.table_name, flush=True)
    rows = Bifrost.connect().sql(
        f'SELECT value FROM {output.table_name} WHERE run_id = $1', [run_id]
    ).to_arrow().to_pylist()
    print('CANDIDATE_ROWS', rows, flush=True)
    print('CANDIDATE_STATUS', get_run(run_id).status, flush=True)
    assert rows == [{'value': 1}], rows
    assert get_run(run_id).status == 'finished'
```

Runner exited 0, including both migration prerequisites. Reading installed
arrow-cast 58 source corroborates the mechanism: `cast_numeric_arrays` uses
`try_numeric_cast`/`NumCast` when Rust `CastOptions.safe` is false. This flag
chooses error versus null for failed conversions, unlike PyArrow's safe cast;
simply flipping it does not prevent fractional truncation.

Consequence: scientific measurements change without any refusal or incomplete
recording signal. Smallest correction boundary: retain one shared Rust casting
owner, reject lossy conversions there, and extend the existing publication
journey's explicit-schema negatives to cover fractional input and successful
lossless conversion. If a lossy later chunk follows accepted rows, keep the
existing whole-call failure/completion fence. No Python-specific cast or new
transport is needed.

## Boundary coverage and mandatory deletion sweep

| Area | Assessment | Evidence |
|---|---|---|
| TS Arrow tables | PASS structural reuse | Native `table_batches` collected Vec and outer append loop are deleted. Public `logTable` encodes the complete Arrow stream once; native log_table passes it to shared log_table_ipc. Typed empty streams reach shared schema registration. |
| Python framework inputs | PASS structural reuse | `_convert.table_ipc`, local framework dispatch, Python schema cast and combine_chunks are deleted. New SDK-boundary `table_stream` uses existing `detect_data_source`/`is_framework_class`, exports the original chunks to IPC, and handles RecordBatch explicitly. It never sequences durable writes or tracks accepted rows. |
| Portable rows | PASS structural reuse | Python `PyTableData` and TS `TableRows` extract representation and call the existing shared TableData::to_batch. Shared ExperimentRun::log_table delegates to log_table_batches. TS finite-JSON checking remains its existing common JSON boundary. |
| Rust SDK | PASS structural reuse | Native shared handle is already re-exported; single and multi-batch methods use the same shared operation. No Rust SDK delivery implementation was added. |
| Dtype extraction | PASS structural reuse | Pure normalization/parsing and its tests moved from interfaces into wyrd-types::dtype. All six interface consumers import that owner; no compatibility alias or second normalization implementation remains. The canonical DataCard dtype string and Bifrost DataTypeSpec remain distinct contracts. |
| Former experiment transport sizing | PASS structural deletion | OUTPUT_BATCH_BYTES and the experiment halve-on-413 transport policy are gone. New bounded delivery lives on existing Bifrost/queue owners; their semantics are audited separately. |
| Public surface | PASS structural preservation | Python method signature, package registration and exports stay unchanged; authored stub explains shared 422 conversion errors. TS signatures stay unchanged and generated native declaration documentation follows changed Rust docs. Runtime declaration/generator gates are reported by implementation, not independently rerun in this boundary review. |

Searched symbols and equivalent behavior in affected SDK/native/shared/interface
paths, plus reviewed deletions and surviving callers. Remaining names
`log_table_ipc` and `log_table_batches` are the new authoritative shared methods,
not stale language loops. Unrelated `_convert.plot_image`, `_convert.schema_ipc`
and the canonical single-batch Bifrost decoder still have live callers and
should remain. No new dependency from client/queue to interfaces or PyO3 exists.

## Dependency gate reconciliation

The diff adds an unconditional interfaces → wyrd-types edge and widens the
Skald foundation allowlist in `scripts/checks/deps.sh:64`. This reaches Arrow
through the existing skald-prompt → interfaces edge; the dtype import itself is
under interfaces' existing `python` feature. The approved design explicitly
requires interfaces → wyrd-types and no new crate/feature. No newly forbidden
server/Vala edge was found. Arrow reachability alone does not establish an
unapproved product behavior or a separate architecture defect.

The independent validator reconciled the root rule against widened boundary
globs with the explicit approval of interfaces → wyrd-types: this exact owner
addition reflects the approved dependency extraction, rather than circumventing
a forbidden edge. No separate dependency finding is retained. The Arrow build
footprint remains a disclosed tradeoff, not new remediation work. A green
check:deps alone would not have established that authorization.

## Proof inspected and limits

Inspected the actual Rust/Python/TS publication and portable journey assertions:
accepted-first-chunk then oversized chunk; accepted rows then oversized row in
one batch; refused-first chunk followed by successful recovery; readback of the
accepted prefix exactly once; failed end and server Run still running. Equivalent
chunked inputs include nulls and typed empties, one output binding and terminal
row totals; Python additionally drives installed pandas and polars.

The chunk-equivalence SQL assertions sort by values, so they establish values,
nulls and totals rather than source ordering by themselves. Source iteration and
the queue-order proof cover ordered delivery; this is not a separately retained
finding. The new independent reproduction above is executable evidence of the
lossy-cast regression. Other implementation-reported dtype/interface/DataCard,
SDK lint/type, generator and packaging results were inspected as task evidence;
this reviewer did not rerun them. Root owns fresh focused journey execution.
Cancellation behavior and canonical bounded memory are outside this assigned
boundary. Historical TDD violations remain recorded and cannot be repaired by
later mutations or test runs.
