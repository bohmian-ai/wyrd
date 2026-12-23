# TASK-004 Python boundary review

Subject: `cebcf868973965e9d22880b7dfc973dd32711fcb...d951b2abe590bd1cb81a956d6ac4d2b21c669fe3`. HEAD remained the candidate; Python source has no working-tree differences from it. This is a fresh full TASK-004 review. Earlier review conclusions were not used.

Authority: root and Python SDK AGENTS; `changes/spec-driven-development.md`; `agent_docs/maintainer-style.md`; `TESTING.md`; `architecture/wyrd-design.md` Client model and Experiment sections; approved `SPEC-verification-agent-evidence-context` REQ-001–009 and public tracking interface appendix. The current approved working spec is revision 11; TASK-004's assignment remains revision 10, and its tracking requirements also exist in candidate revision 9. TASK-004A's committed implementation record is evidence, not replacement product authority.

## Boundary coverage

| Boundary | Source and assertions inspected | Result |
|---|---|---|
| Native handle and six-layer wiring | `src/experiment.rs::register_experiment`, `src/lib.rs`, public `experiment/__init__.py` and `.pyi`, authored `_wyrd/experiment.pyi`, export tests | Native types and functions are directly re-exported; the old Python handle facade is absent. Missing download convenience is PY-2 below. |
| Managed lifecycle and errors, REQ-001/002/004/005 | `PyExperimentRun::{new,queue,finish,__enter__,__exit__,end}`, start/resume functions, integration managed/error/drain/shutdown scenarios | Native handle retains shared Rust handle; context entry returns self. Exit selects finished/failed/killed, preserves original application exception and adds cleanup notes. Explicit early end skips later context cleanup. Failed drain consumes local writer but leaves durable Run resumable. Existing Python journeys exercise normal, application-error, KeyboardInterrupt, failed drain, sequential resume, and interpreter exit. asyncio cancellation is source-covered through the same killed branch; it has no distinct journey assertion here. |
| Typed inputs, REQ-003 | `PyMetric::{__new__,input,inputs}`, `PyParameter::{__new__,input,inputs}`, `parameter_value`, start options; managed typed/dictionary integration journey | Scalar int64/bool/float/str/JSON separation, unknown fields and competing batch options have concrete assertions. Arbitrary supported Mapping inputs fail: PY-1. |
| Native recorded reads, REQ-003/007/009 | `PyRunSummary`, `PyRunRecord::project`, `PyParameterValue`, metric/source/hardware/Card/table/artifact classes, `PyPage::project`, all native read entrypoints | Direct shared values become native records rather than full-record JSON/dict round trips. Integers use i64 and datetimes use UTC chrono projections. Journey assertions cover nested types, tags, int64 bounds, empty/None fields, source, native publication/end returns, history cursors and recording states. Populated hardware limitations have a separate real native HTTP-boundary fixture. |
| Publication/conversion, REQ-006 | `PyExperimentRun::{declared,log_artifact,log_plot,log_text,log_json,log_table,log_card,log_data,log_model}`, `_convert.py`, publication integration journey | Python-only conversion uses existing Arrow IPC helper and Cards declaration; transport/publication remains shared Rust. Actual journey assertions cover Matplotlib, pandas/polars/Arrow typed nulls, Cards, files/directories, output history, changed/unchanged content, existing Artifacts, malformed paths/images/layouts. Publication-success/association-failure proof is supplied by the shared owner, not independently rerun here. |
| Hardware/lifetime, REQ-005/008/009 | Hardware native projections; sampling and abandoned-child journeys; hardware limitation read fixture | Native hardware metadata preserved. Real producer paths use shared client sampler and existing Bifrost query. Fixture covers producer present/absent, measurement/reason and aware observation times. Real unavailable host measurement and non-Linux platforms were not exercised by this reviewer. |

## Proposed blocking findings

### PY-1 — INCORRECT: Python recording rejects supported Mapping inputs

- Authority: REQ-003 expressly permits plural name/value mappings. The authored `_wyrd/experiment.pyi:31–34,478–506` additionally types singular field inputs and plural mappings as `collections.abc.Mapping`.
- Location: `sdks/wyrd-sdk-python/src/experiment.rs:268–352` and `:409–452`: all four input converters only recognize `PyDict`. `plain` at `:62` already normalizes a read-only `PyMapping` for other experiment inputs, but these paths do not use it.
- Starting state/trigger: a running native ExperimentRun receives `run.log_metrics(MappingProxyType({"loss": 0.4}))` or `run.log_parameters(MappingProxyType({"seed": 42}))`. These are ordinary read-only Python name/value mappings, requiring no concurrency or malformed input.
- Expected: validate entries and enqueue exactly the equivalent dictionary records; allow mapping-only step/time options. Singular mappings advertised by the stubs should likewise accept valid fields.
- Actual: mappings are treated as sequences of their string keys; each key is passed to the field-dictionary parser, which raises `WYRD_EXPERIMENT_422_INVALID_INPUT`. The same error occurs for singular field MappingProxyType inputs.
- Evidence: fresh executable native-boundary reproduction below returned 422 for all four calls. The real managed journey tests read-only labels but passes ordinary dicts to these recording methods, so it does not exercise this promise.
- Consequence: a scientist passing an immutable configuration or metric snapshot accepted by the published types cannot record it.
- Smallest correction: reuse the existing Mapping normalization at the Python input boundary before dictionary-vs-sequence dispatch. Preserve typed records, sequence validation, batch-option refusal, scalar/JSON tags, and all-or-none enqueue. Extend the existing real Python journey with immutable plural mappings and supported singular field mappings; no shared writer redesign is needed.

### PY-2 — MISSING: tracking artifact-download convenience is absent

- Authority: REQ-007 requires artifact download conveniences through the tracking client. The public tracking interface read table explicitly specifies `download_artifact(RunId, logical path, destination, optional exact Artifact)` returning the existing DownloadOutcome, with matching top-level Python optional-client conveniences.
- Location: `sdks/wyrd-sdk-python/src/experiment.rs:1791–1813`, public `python/wyrd/experiment/__init__.py:8–52`, and shared `crates/shared/wyrd-client/src/experiments/mod.rs:235–285`. The entire published tracking read surface ends at list_artifacts; no download operation is registered, exported or implemented. Fresh runtime `hasattr(wyrd.experiment, "download_artifact")` is False.
- Starting state/trigger: scientist has a read-visible published plot/text/file under a Run and wants to download the current logical output or select an older exact Artifact from its history.
- Expected: tracking resolves the selected Run output and routes verified transfer through existing Cards/storage ownership, preserving exact selection and errors.
- Actual: `from wyrd.experiment import download_artifact` cannot succeed. Listing a Card identity is the end of the provided workflow.
- Evidence: source inventory and runtime absence check. Publication journey asserts identities/history and table contents, but never downloads the published Artifact through a tracking convenience.
- Consequence: an explicitly approved read workflow is unavailable in Python (and the shared owner appears missing rather than merely unwired).
- Smallest correction boundary: shared `Experiments` resolves current/explicit historical output and reuses the existing authorized Cards/storage download owner; Python projects it through native registration, exports and authored stubs. Do not put transfer/selection orchestration in Python. Add a focused real SDK/server/Postgres/storage journey proving downloaded current bytes and prior exact snapshot bytes, preserving denial/not-found behavior. Coordinate with the shared/Rust/TS reviewers to consolidate this common omission rather than create one finding per SDK.

## Fresh executable evidence

Command:

```sh
mise exec -- uv run --project sdks/wyrd-sdk-python python -m pytest -q sdks/wyrd-sdk-python/tests/unit/test_experiment_reads.py::test_a_run_read_returns_native_hardware_limitations sdks/wyrd-sdk-python/tests/unit/test_public_exports.py -k 'experiment or hardware'
```

Result: `3 passed, 33 deselected in 0.56s`.

The following command uses the installed candidate native module and a local auth/start response fixture. It exercises the actual public input boundary, then drops the handle before periodic delivery. It is a focused reproduction, not a substitute for the required real-server closure journey:

```sh
mise exec -- uv run --project sdks/wyrd-sdk-python python - <<'PY'
import json, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import MappingProxyType
from wyrd.client import WyrdClient
import wyrd.experiment as ex

class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        self.rfile.read(int(self.headers.get('content-length', 0)))
        value = {'access_token':'t','token_type':'Bearer','expires_in':3600} if self.path == '/auth/token' else {'run_id':'01a20b4a-0000-7000-8000-000000000001','experiment_ref':{'kind':'Experiment','name':'test','version':'1.0.0'},'status':'running','started_at':'2026-11-23T12:00:00Z','labels':{},'parameters':{},'metrics':[],'recording':'pending'}
        payload=json.dumps(value).encode()
        self.send_response(200)
        self.send_header('content-length',str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)
    def log_message(self,*args):
        pass

with ThreadingHTTPServer(('127.0.0.1',0),Handler) as server:
    threading.Thread(target=server.serve_forever,daemon=True).start()
    run=ex.start_run('test',client=WyrdClient(f'http://127.0.0.1:{server.server_port}','wyrd_sk_t_v_s'))
    for name,value in [('log_metric',{'name':'loss','value':0.4}),('log_metrics',{'loss':0.4}),('log_parameter',{'name':'seed','value':42}),('log_parameters',{'seed':42})]:
        try:
            getattr(run,name)(MappingProxyType(value))
            print(name,'ACCEPTED')
        except Exception as error:
            print(name,type(error).__name__,getattr(error,'code',None),str(error))
    print('download_artifact present:',hasattr(ex,'download_artifact'))
    del run
    server.shutdown()
PY
```

Observed output:

```text
log_metric WyrdError WYRD_EXPERIMENT_422_INVALID_INPUT metric: expected a Metric or a field dictionary
log_metrics WyrdError WYRD_EXPERIMENT_422_INVALID_INPUT metric: expected a Metric or a field dictionary
log_parameter WyrdError WYRD_EXPERIMENT_422_INVALID_INPUT parameter: expected a Parameter or a field dictionary
log_parameters WyrdError WYRD_EXPERIMENT_422_INVALID_INPUT parameter: expected a Parameter or a field dictionary
download_artifact present: False
```

`git diff --check cebcf8689 d951b2abe` was clean. No source, tests, fixtures, packages or credentials were changed for these checks.

## Evidence limits and TDD

I inspected the seven actual Python journey implementations and the TASK-004/TASK-004A committed execution records. I did not rerun Postgres/server journeys or rebuild the native wheel during this boundary review; the fresh focused checks used the installed native module. Candidate-bound source inspection and historical real-journey assertions remain distinct from fresh execution. The root review owns integrated evidence reconciliation.

TASK-004 records one initial missing-wrapper RED, then scenarios 1–5 implemented together rather than per-scenario RED. TASK-004A records collection/export RED and subsequent native read proofs. Its limitation fixture passed first run on already-correct production code; that is evidence-only proof, not historical test-first production development. Preserve the recorded TDD process deviations separately from behavioral acceptance. Do not demand production churn or retrospective RED to repair history.

Skipped: broad suites, rebuilds, benchmark and non-Linux execution. Material remaining risk: the two explicit Python workflow gaps above require independent validation before acceptance.
