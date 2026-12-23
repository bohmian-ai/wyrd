# TASK-004 independent findings validation

## Subject and method

Base `cebcf868973965e9d22880b7dfc973dd32711fcb`; candidate
`d951b2abe590bd1cb81a956d6ac4d2b21c669fe3`. This validates the full original
TASK-004 implementation, including its correction commits, rather than carrying
forward earlier TASK-004A verdicts. The exact range contains 13 commits and 50
files (+9147/-155). The supplied commit identities control its scope.

Authority is approved SPEC-verification-agent-evidence-context REQ-001–009 and
its tracking appendix, root/SDK/docs AGENTS, owning architecture, the original
TASK-004 and spec-driven review rules. Current approved working spec revision 11
retains TASK-004's revision-10 assignment; candidate revision 9 already contains
the material recording/publication requirements below. Uncommitted authority
changes are inputs and are not attributed to the candidate. No reviewed product
source was changed. CodeGraph preceded targeted source inspection.

Independently reconciled reports:

- `task-review-behavior.md`: all requirements, original scenarios, Rust journeys,
  docs and proof provenance.
- `task-review-python.md`: native Python input/read/lifetime/export boundary.
- `task-review-typescript.md`: N-API/public/type/exact-number boundary.
- `task-review-shared.md`: publication, sampling, bounded writer and shutdown.
- `task-review-table-inputs.md`: separate focused source check of the additional
  portable-input coverage gap, requested before retaining it.
- `task-review-repeat-end.md`: separate focused source check of the public
  same-handle completion promise, requested before retaining it.

Each proposal was checked against its governing text, actual producer/consumer
path and existing assertions. Findings are consolidated by missing owner or
failure cause; corroboration from several reviewers does not produce duplicate
remediation. The concrete corrections preserve existing auth/storage/ingest
owners. No optional refactor, aesthetic preference, historical review demand or
new product promise is retained.

## Retained findings

### FIND-TASK-004-1 — MISSING — tracking artifact download is absent

**Validation: CONFIRMED.** Consolidates B-001, PY-2 and TS corroboration.

**Requirement:** REQ-007 (`spec.md:244–246`) and the public read-method table
(`:775–786`) explicitly require `download_artifact(RunId, logical path,
destination, optional exact Artifact)` through Experiments, returning the
existing DownloadOutcome, with matching optional-client Python conveniences.

**Location:** shared `crates/shared/wyrd-client/src/experiments/mod.rs:235–284`;
Python `python/wyrd/experiment/__init__.py:8–52`, native registration and authored
stubs; TS `wyrd/src/index.ts:4503–4550` and native Experiments facade.

**Supported failure:** after publishing and replacing a Run output, a scientist
can list its current and historical exact Artifact references but cannot invoke
the promised tracking download for either selection. The operation is missing
from Rust, Python and TS. Python runtime absence was independently confirmed with
`hasattr(wyrd.experiment, "download_artifact") == False`; complete read-owner
source inventory confirms the omission. Existing journeys test identity/history,
not this missing operation. A separate Cards API is an existing implementation
owner, not an implementation of the tracking convenience.

**Consequence:** the specified discovery-to-consumption workflow stops after
listing. **Smallest correction:** select the current or exact historical Run
association once in shared Experiments, then reuse existing authenticated,
integrity-verified Cards/storage materialization and result types with the same
client. Project it through native/export/stub/type layers; do not open a writer
or create another downloader. Focused real SDK/server/Postgres/storage journeys
must download and compare current and prior bytes and exercise invalid selection
and existing denial/not-found behavior.

### FIND-TASK-004-2 — INCORRECT — Python recording rejects supported mappings

**Validation: CONFIRMED.** PY-1, with the explicit plural mapping promise as the
principal authority; singular Mapping inputs are also advertised by the authored
types and follow the same converter defect.

**Requirement:** REQ-003 accepts name/value mappings for plural logging;
`_wyrd/experiment.pyi:31–34,478–506` advertises Mapping inputs.
**Location:** `sdks/wyrd-sdk-python/src/experiment.rs:268–352,409–452`.

**Supported failure:** on an open native handle, `log_metrics` with
`MappingProxyType({"loss": .4})` and `log_parameters` with
`MappingProxyType({"seed": 42})` should enqueue the same records as dicts. Both
dispatchers recognize only PyDict, iterate the mapping's keys as a record
sequence, then reject each string as an invalid field dictionary. The validator
independently ran these public native calls against a local start/auth fixture;
both raised `WYRD_EXPERIMENT_422_INVALID_INPUT`. The specialist additionally
reproduced the two singular field-mapping calls. Existing read-only labels/layout
assertions do not cover these converters.

**Consequence:** immutable metric/configuration snapshots accepted by the stated
API cannot be recorded. **Smallest correction:** normalize supported mappings at
the Python boundary using the existing `plain`/PyMapping mechanism (`:62`), before
mapping-versus-sequence dispatch. Preserve typed records, unknown-field checks,
all-or-none enqueue, JSON/scalar distinction and competing batch-option refusal.
Extend the actual Python managed journey with read-only plural mappings and the
advertised singular forms, then read back unchanged values and timestamp/step
semantics. No shared writer change is justified.

### FIND-TASK-004-3 — INCORRECT — TS rejects a supported multi-batch Arrow Table

**Validation: CONFIRMED.** TS-1. The failure is the experiment adapter's use of an
existing single-batch dependency, not a defect to fix by weakening that dependency.

**Requirement:** REQ-006 supports typed Arrow input and explicitly defines
multi-batch partial-failure behavior; public `logTable` advertises Table.
**Location:** `sdks/wyrd-sdk-ts/wyrd/src/index.ts:4749–4756`;
`native/src/experiments.rs:554–572`; consumed decoder
`native/src/lib.rs:539–550`.

**Supported failure:** a scientist concatenates two same-schema batches into one
Arrow Table and calls `run.logTable`. The wrapper emits the entire Table as one
IPC stream and makes one native call; native `decode_batch_ipc` explicitly rejects
a second batch with `one write carries exactly one Arrow batch`, before shared
registration/append. The validator independently ran the public wrapper with a
native-boundary capture: the one call contained two rows and two batches.
Inspected decoder source completes the failure trace. Existing journeys exercise
one-batch Table and separate RecordBatch calls, so their PASS does not cover it.
No real-server failure reproduction is claimed for this representation probe.

**Consequence:** ordinary chunked/concatenated Arrow results cannot be logged.
**Smallest correction:** adapt Table batches through existing shared table
registration/append with preserved binding/layout/counts and explicit partial
failure. Keep typed empty registration and the ordinary single-write decoder's
contract. A focused actual TS journey must pass one two-batch Table and read both
rows, one output binding and the exact terminal total.

### FIND-TASK-004-4 — MISSING — Rust and TS plot helpers omit file input

**Validation: REVISED.** TS-2 is retained and consolidated with the shared
reviewer's independent Rust confirmation. Python already supports files.

**Requirement:** REQ-006 states portable plot inputs are PNG/JPEG bytes **or
files**; the handle appendix repeats rendered bytes/file. This is present in the
candidate requirement, not inferred from a preferred API. The publication design
also explicitly mentions Rust/TS rendered bytes/files.

**Location:** shared `experiments/publish.rs:150` accepts only `&[u8]`; TS
`wyrd/src/index.ts:4712–4713` accepts only Uint8Array, and native
`experiments.rs:500–510` accepts Buffer.

**Supported failure:** a scientist with an existing PNG/JPEG file cannot pass it
to the plot helper in Rust/TS. TS types reject the path; untyped JS encodes the
path string itself with Buffer.from rather than reading the image. The validator
independently captured `/tmp/roc.png` arriving as exactly those text bytes.
Rust's shared API exposes no file variant/helper. Reading a file manually or using
`log_artifact` does not implement the promised plot-file input with its image and
extension validation. Current byte-only journeys miss it.

**Consequence:** an explicitly supported publication input is unavailable.
**Smallest correction:** extend existing plot publication/projection to accept
files, reusing image validation and ordinary Artifact publication. Keep file IO
off async workers, preserve byte input, and add no rendering adapter. Focused
Rust/TS journeys must publish a real PNG/JPEG file and inspect bytes/association,
including malformed file or extension refusal before malformed publication.

### FIND-TASK-004-5 — INCORRECT — a full queue discards final hardware evidence

**Validation: CONFIRMED.** SHARED-1; retain the executed final-sample scenario.
Initial-enabled/changed-limitation losses are corroborating source risks, not
additional independently executed findings.

**Requirement:** REQ-008 requires a final meaningful sample before drain or an
inspectable limitation when unavailable, nonfatal optional sampler failures in
`RunRecord.hardware.limitations`, and inspectable enabled state. REQ-005 requires
explicit capacity/delivery failure. **Location:** shared
`experiments/mod.rs:1259–1282` and `:1084–1098`;
`experiments/hardware.rs:311–336`.

**Supported failure:** after ordinary initial sampling/delivery, enqueue 10,000
valid metrics (the configured capacity) and immediately end the Run. End awaits
the sampler before initiating final drain. Its final sample cannot fit; enqueue
rejects the entire sample/state and `queue_hardware` only logs, returns nothing,
and discards it. The sampler exits; capacity recovery cannot retry it. End drains
the metrics and succeeds without final hardware rows or a recorded limitation.

The validator independently reran the shared report's actual native SDK/HTTP
transport fixture (`mise exec -C sdks/wyrd-sdk-python -- uv run python
/tmp/task004-hardware-saturation-proof.py`). It returned:

```json
{"status":"finished","metric_rows_after_full_queue":10000,"hardware_rows_after_full_queue":0,"hardware_states_after_full_queue":[],"initial_batches":2}
```

This proves producer requests/completion, not Wyrd readback; the report contains a
reconstructable fixture. No synthetic host load was generated. Existing final
sample unit proof covers a roomy queue only.

**Consequence:** finished recording hides a supported final-observation loss.
**Smallest correction:** preserve/retry required hardware state and make the
final-sample/drop outcome inspectable in the existing shared writer/sampler end
handoff, without failing training or removing the queue bound. Preserve ordinary
metrics and delivery errors. Add deterministic saturation proof and a focused
SDK/server/read journey showing final data or an explicit recorded limitation
with all accepted training metrics preserved. No alternate collector or endpoint.

### FIND-TASK-004-6 — MISSING — portable table input is not implemented

**Validation: CONFIRMED, with scope revised by a separate focused check.** Primary
coverage identified the omitted branch; the validator traced it; the separate
`task-review-table-inputs.md` independently confirmed the source and authority.
Do not turn this into a blanket claim that typed Rust schema validation is absent.

**Requirement:** REQ-006 (`spec.md:211–235`, already in candidate revision 9)
explicitly preserves portable TableData with ordered unique columns, equal-width
rows, scalar/null cells and finite numbers, separately from Arrow/dataframe
inputs; ambiguous untyped empty/all-null inputs require explicit types. The
appendix includes optional schema/layout.

**Location:** shared `experiments/mod.rs:827–832`; Python
`python/wyrd/experiment/_convert.py:50–85` and `src/experiment.rs:1473–1499`;
TS `wyrd/src/index.ts:4749–4756` and native `experiments.rs:554–572`.

**Supported failure:** a scientist has a small ordered result matrix of JSON
scalar/null cells and uses the approved portable input rather than constructing
an Arrow/dataframe object. No SDK adapter accepts that branch: Rust requires
RecordBatch, Python's closed dispatch accepts only Arrow/pandas/polars and rejects
everything else, and TS accepts only RecordBatch/Table. Source inventory is
structural absence proof; no runtime failure or particular public type spelling
is necessary to establish it. Existing native-table journeys cannot prove the
omitted portable input. This is distinct from an already-supported TS Arrow Table
failing at its batch encoding boundary (finding 3).

**Consequence:** the portable scientist input and its validation/explicit-type
path are unavailable. **Smallest correction:** convert the agreed portable input
through the existing Arrow/schema boundary and shared table registration/append,
then project across Rust/Python/TS. Preserve native Arrow/dataframe behavior and
ordinary output binding/layout/partial-failure ownership. Prove ordered values
and nulls via actual Bifrost reads; reject duplicate names, wrong widths and
nonfinite cells; refuse ambiguous empty/all-null inference and accept explicit
types. Python already supports schema casting and typed Rust batches carry a
schema; no parallel Rust schema argument is required merely for syntactic parity.
TS's missing optional typing path belongs to completing this omitted portable
branch rather than a second blanket schema finding.

### FIND-TASK-004-7 — INCORRECT — Python/TS same-handle end is not idempotent

**Validation: CONFIRMED after separate focused source validation.** The validator
identified this coverage mismatch; `task-review-repeat-end.md` independently
checked its authority, scope and consumer path. It is not the consuming-Rust
ownership API being asked to permit a second call on a moved value.

**Requirement:** REQ-002 explicitly states same-status repeated end is idempotent
and a different terminal status conflicts. The public handle-method appendix
includes end with REQ-002 terminal behavior; the design's explicit-start/end
workflow (`design/experiment-public-interface.md:280`) corroborates that public
scope. No lower-level-only exemption exists in the approved text.

**Location:** Python `src/experiment.rs:1165–1170,1580–1585`; TS
`native/src/experiments.rs:612–628` and `wyrd/src/index.ts:4804–4808`.

**Supported failure:** a scientist explicitly ends a handle successfully, then
its ordinary final cleanup repeats end with the same terminal status. Both
foreign-runtime handles take their shared Option on the first call; every later
call fails locally with `WYRD_EXPERIMENT_409_RUN_CLOSED`, without reaching the
existing shared/server replay operation. The validator independently ran the
native Python public method twice against a local start/end transport fixture:
first returned `finished`; second returned `WYRD_EXPERIMENT_409_RUN_CLOSED`.
TS's matching Option-take path was source-traced. Existing Rust durable-replay
tests use different handles, and Python/TS explicit-end-plus-context-exit tests
skip the second end; neither establishes this promise.

**Consequence:** repeatable public cleanup fails after successful completion,
and a different terminal status also misses the promised conflict semantics.
**Smallest correction:** preserve one-time drain/sampler shutdown and write
closure while routing subsequent Python/TS terminal calls through the existing
terminal result/replay semantics. Do not reopen a writer or resume a terminal
Run. A failed first drain must remain a failure, not become local success on
repeat. Focused actual Python/TS lifecycle journeys must repeat the same handle's
successful end, compare identity/status/ended_at, reject a different status and
new writes, and preserve no-duplicate-history plus failed-drain/resume assertions.

## Reconciled requirement coverage

This is input to the single verdict matrix, not a replacement contract. PASS
means the identified unaffected promise has credible implementation and proof;
FAIL identifies a retained blocker above.

| Existing requirements / TASK-004 scenarios | Reconciled implementation and evidence | Disposition |
|---|---|---|
| REQ-001, scenarios 1/4 | Exact shared start/resume/parent identity; Rust19 journey run; Python/TS native handle and sequential resume assertions. | PASS for these paths |
| REQ-002, scenarios 1/4 | Managed success/error/killed, original+cleanup failures, failed drain/resume, process-exit tests; shared end/drop source. Same-handle terminal replay fails before the durable owner. | FAIL, finding 7 |
| REQ-003, scenario 1 | Shared validation; native Python read types/int64/datetimes; TS lossless tagged integers, JSON numbers and optional types. Fresh boundary proof plus actual journeys. | FAIL, finding 2 |
| REQ-004, scenarios 1/3/4 | Shared retry identities/immutable parameters; Rust refused records, sequential resume and publication-success/association-failure readback. | PASS for these paths |
| REQ-005, scenarios 1/4/5 | Bounded writer, sparse periodic visibility, honest terminal completeness and failed drain source/assertions; fresh Rust/client/TS execution. | FAIL at hardware final-capacity boundary, finding 5 |
| REQ-006, scenarios 2/3 | Ordinary snapshot/history/reference reuse and failed association recovery; native table reuse/layout/typed null/empty/close-count journeys; Python framework conversions. | FAIL, findings 3/4/6 |
| REQ-007, scenarios 1–3 | Shared Bifrost reads/search/filters/ordering/cursors/provenance, tenant assertions; native read projections/type fixture. | FAIL, finding 1 |
| REQ-008, scenario 5 | Shared portable sysinfo semantics, units/resources/interval tests and actual Linux hardware readback; disabled/resume/shutdown; native limitation fixture. | FAIL, finding 5 |
| REQ-009, scenarios 2/5 | Existing Bifrost table/coordination owners retained; dedicated hardware and native output tables; real predecessor outputs/close counts queried. | PASS for inspected ownership/completeness paths; does not waive finding 5 |
| Original docs/examples and governing rules | Guide embeds public journey programs; Rust/Python/TS assertions inspect published results; no public flush, GPU collector, model helper on Rust/TS or new storage engine. | PASS for inspected content and existing examples; missing API forms remain findings |

## Expertise, evidence and process limits

Primary plus Python, TS and shared lifecycle/publication reviewers cover the
material changed boundaries. Focused portable-input and same-handle-end
confirmation close the additional coverage questions. A separate security/SQL reviewer is unnecessary:
this SDK slice introduces no new persistent authorization/SQL owner, and shared
review traced same-client permission/storage/ingest use. There is no UI change.
Another full repo/maintainer/system reviewer would duplicate the assigned primary
and shared owner work; the validator checked those omissions rather than treating
four votes as coverage.

Fresh execution in selected reports: Rust SDK real-server/Postgres 19/19
(`00e9f40c-6d31-45ae-b69b-9b88189e5dec`), client experiments16/16 and exact named
sampler/publication8/8, TS real-server/Postgres7/7, TS boundary fixture1/1 and tsc,
Python focused native read/export3/3. The validator independently reran the
Mapping reproduction, TS wrapper IPC/file representation probes, native hardware
saturation reproduction and Python same-handle repeated end. These fixtures isolate client behavior;
they do not substitute for real-server closure journeys. No native rebuild or
full Python journey rerun is claimed here. Historical execution/gate records were
inspected; original TASK-004 temporary logs are unavailable, as primary reports.

Only Linux x86_64 execution is established. Task evidence explicitly records
maintainer acceptance of reused portable sampling without separate macOS/Linux
arm64 runs; this is a limitation, not a fabricated multi-platform PASS. Populated
limitation reads use the native HTTP fixture; no real host limitation was induced.
Shared source wait audit identifies awaited Card publication and client lifecycle
work, not new waits in verification/gateway/Oracle/Scribe hot handlers. No
benchmark was authorized, and no benchmark/broad aggregate/paid provider ran.

TDD: **VIOLATED**, separately from behavioral acceptance. Initial Python/TS work
batched scenarios after one missing-wrapper RED; some TS boundary assertions
followed fixes. Already-correct hardware limitation projection needed proof, not
manufactured production churn or historical RED. Fresh green tests establish
present behavior and cannot repair test-first history. No finding demands that.

## Validation status

Seven retained blockers establish **FIX_REQUIRED** under the settled contract.
All selected reports, including separate confirmation of the two additional
coverage findings, are present. No proposal was retained merely on reviewer
agreement: the paths and existing authority above establish each one. No
SPEC_REVISION_REQUIRED ambiguity remains for these bounded corrections. No
implementation, merge, push or deployment is authorized by this validation.
