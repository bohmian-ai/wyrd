# TASK-004 shared-client boundary review

Subject: `cebcf868973965e9d22880b7dfc973dd32711fcb...d951b2abe590bd1cb81a956d6ac4d2b21c669fe3`.
This is fresh discovery across the original TASK-004 implementation, not closure
review of TASK-004A. No earlier review conclusions were used. Candidate HEAD and
the reviewed shared-client source remained unchanged throughout inspection.

## Boundary and authority

Scope: shared publication/Card association ownership, bounded writer additions,
hardware sampling and lifecycle cleanup, failure/retry behavior and affected Rust
SDK consumers. Python/TypeScript surface details belong to their specialists;
the primary reviewer owns the complete acceptance matrix.

Authorities read: root AGENTS, task-review skill, agent_docs/index and maintainer
style, changes/spec-driven-development, TESTING, spec REQ-001–009 and tracking/
hardware appendices, architecture/wyrd-design.md Experiment section,
architecture/bifrost-design.md Experiment tracking history, and security posture
current-authority/permission-check sections. No nested AGENTS applies to the
changed shared-client files. Working approved spec is revision 11; TASK-004's
revision-10 assignment remains unchanged by the revision-11 REQ-021 addition.
Candidate spec is historical revision 9. None of these differences changes the
publication or hardware obligations evaluated here.

CodeGraph was consulted before tracing source. Navigation examined the renamed
experiments module and its existing writer, new publish.rs/hardware.rs,
authoring CardDefinition kind projection, exact Artifact declaration and
association consumers, and Rust experiment_tracking journeys. Full rename-aware
base-to-candidate diff was inspected, including dependencies and changed callers.

## Coverage

| Assigned boundary | Source and proof | Assessment |
|---|---|---|
| REQ-001/002/005: explicit end/drop and failed delivery | experiments/mod.rs end drains after sampler completion; Drop aborts tasks and performs no blocking completion; existing failed-delivery/resume mechanisms retained. Client suite passes; primary owns real-server lifecycle journeys. | No additional lifecycle defect found outside hardware saturation below. |
| REQ-004/006: publication, exact identity, retry and snapshot history | publish.rs reserves bounded association capacity before shared Cards upload/declaration; Reservation releases abandoned capacity; publication returns exact reference before asynchronous association delivery. Rust journey at experiment_tracking.rs:3913 checks refused association, unchanged Artifact version and attach-after-resume. | Source supports reuse and recovery; no new duplicate publication owner. |
| REQ-006: plots and safe paths | publish.rs validates path, matching PNG/JPEG extension and decoding off async workers; text/JSON/file/directory use existing upload activation. Naming is stable per Run/path. | Bytes work. Direct Rust plot file input is absent: log_plot takes only &[u8] at publish.rs:151. Primary should consolidate with the TS file-input finding under REQ-006, rather than treating log_artifact's unchecked file path as equivalent plot validation. |
| REQ-006/009: table outputs and server ownership | Existing native Arrow registration, reserved identity fields, reports and output replay remain in existing shared client; changed shared code does not introduce SQL or analytical storage. | No new ownership boundary defect found. Primary owns broader table journey coverage. |
| REQ-008: portable fields and semantics | hardware.rs uses sysinfo for CPU/core, host memory, interface/host interval bytes, process resident memory and disk deltas; baseline, units, intervals and counter-reset handling inspected. | Ordinary sampling source and client tests support Linux behavior. Queue refusal loses final sample without durable limitation: SHARED-1 below. |
| REQ-008: disabled/resumed/stop lifecycle | Default start/resume disables sampler; enabled resume loads recorded limitations; no-sampling resume leaves server state untouched. Final sample happens before writer close; Drop aborts the owning task. | Eight exact focused sampler/publication/lifetime tests pass. Saturated final-sample path is untested by those existing assertions and fails executable review proof. |
| REQ-007/009: sample reads | Rust journey reads separate hardware table using existing authenticated Bifrost client; existing query paging tests scope and continue samples. Server hydration derives measurement names from hardware rows and enabled/limitations from recorded revision (service.rs:1158–1182). | No new hardware endpoint, sample-array projection or client SQL store. Full read/search proof belongs to primary. |

## Proposed blocking finding: SHARED-1

Classification: INCORRECT. Requirement: REQ-008 requires optional sampler failures
to be exposed in RunRecord.hardware.limitations, a meaningful final sample before
drain (or a limitation when unavailable), and REQ-005 prohibits silent queue drops.
TASK-004 scenario 5 explicitly retains those promises.

Locations: experiments/mod.rs:1256–1282, hardware.rs:312–336 and
experiments/mod.rs:1084–1098.

Supported starting state: a running hardware-enabled handle has delivered its
initial hardware state and an ordinary sample. The scientist queues a burst of
10,000 valid metrics, which the configured bounded queue accepts, and then ends
the Run. No synthetic machine load or concurrency misuse is involved.

Expected: completion preserves the final hardware observation, or exposes the
observation/publication limitation through the approved recorded hardware state;
optional sampling must not turn into a training failure. Capacity recovery during
the drain must not leave the failure permanently invisible.

Actual: end cancels and awaits the sampler before it starts the final drain.
Sampler collects its final measurements, then queue_hardware refuses the entire
sample because the metric burst occupies the queue. queue_hardware logs a warning
and discards both measurements and any changed limitations; it returns no
failure/state to the sampler. The sampler exits. Drain then delivers all metrics
and end returns finished. No final measurement or limitation is ever delivered
after the queue recovers.

Executable proof used the real installed native Python SDK/shared client with a
local HTTP server accepting start/record/end requests. The server is a transport
fixture, not Wyrd/Postgres: this establishes the producer's actual requests and
completion behavior, not server readback. The server receives two initial batches;
after saturation it receives all 10,000 metrics, zero hardware rows, zero hardware
state updates, and the terminal end request. Output:

```json
{"status":"finished","metric_rows_after_full_queue":10000,"hardware_rows_after_full_queue":0,"hardware_states_after_full_queue":[],"initial_batches":2}
```

Exact execution: `mise exec -C sdks/wyrd-sdk-python -- uv run python /tmp/task004-hardware-saturation-proof.py`.
Reconstructable fixture below (review-only script; no subject source was changed):

```python
import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from wyrd.client import WyrdClient
from wyrd.experiment import Metric, start_run

run_id = "01a20b4a-0000-7000-8000-000000000001"
summary = {
    "run_id": run_id,
    "experiment_ref": {"kind": "Experiment", "name": "churn", "version": "1.0.0"},
    "status": "running", "started_at": "2026-11-23T12:00:00Z", "recording": "pending",
}
batches = []
initial = threading.Event()

class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length", 0)))
        body = json.loads(raw or "{}") if self.path != "/auth/token" else {}
        if self.path == "/auth/token":
            answer = {"access_token": "t", "token_type": "Bearer", "expires_in": 3600}
        elif self.path.endswith("/records"):
            batches.append(body)
            if body.get("hardware", {}).get("enabled"):
                initial.set()
            answer = {"run_id": run_id, "sequence": len(batches)}
        elif self.path.endswith("/end"):
            answer = dict(summary, status="finished", ended_at="2026-11-23T13:00:00Z")
        else:
            answer = summary
        payload = json.dumps(answer).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, *args):
        pass

with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        client = WyrdClient(f"http://127.0.0.1:{server.server_address[1]}", "wyrd_sk_t_v_s")
        run = start_run("churn", record_hardware=True, client=client)
        assert initial.wait(5)
        time.sleep(1.2)  # Allow the first sample's periodic batch to drain.
        before = len(batches)
        run.log_metrics([Metric("loss", .5, step=i) for i in range(10000)])
        result = run.end()
        tail = batches[before:]
        assert result.status == "finished"
        assert sum(len(b.get("metrics", [])) for b in tail) == 10000
        assert sum(len(b.get("hardware_measurements", [])) for b in tail) == 0
        assert not [b["hardware"] for b in tail if b.get("hardware")]
    finally:
        server.shutdown()
        thread.join()
```

The script's initial fixture attempts failed on parsing the form-encoded auth
request, then on trying saturation while an initial sample was still queued.
Correcting fixture auth parsing and waiting for the normal initial drain produced
the result above. Those setup failures were not product defects or TDD RED.

Smallest correction boundary: the existing shared sampler/writer handoff and end
ordering. Keep optional hardware nonfatal, bounded queue admission and training
metrics unchanged. Retain/retry necessary hardware state until it queues, and
make final observation/drop outcome inspectable before terminal completion;
do not add another collector, endpoint or SDK recording engine. Closure needs a
small deterministic saturated-queue boundary test and a focused SDK→server→read
journey showing the approved final-sample/limitation result with training metrics
preserved.

Related source inference, not separately executed proof: initial enabled state is
sent only once, and limitations are retried only when a newly seen limitation
changes sampler state. Queue refusal can likewise permanently lose enabled or
limitation metadata. The final-sample reproduction does not by itself prove those
different starting states; no separate finding is claimed for them.

## Verification and limits

Fresh client execution:

```sh
mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(/^experiments::/)'
```

PASS 16/16, nextest `af68f22a-4aaf-4d0e-a5d9-4855d6a116c6`.
Exact named assertions additionally executed together:

```sh
mise exec -- cargo nextest run --locked -p wyrd-client --features internal --lib -E 'test(=experiments::tests::end_takes_a_final_hardware_sample_before_the_drain) | test(=experiments::tests::drop_leaves_no_sampler_running) | test(=experiments::tests::a_handle_without_hardware_recording_samples_nothing) | test(=experiments::hardware::tests::a_sample_too_soon_reports_cpu_unavailable_never_zero) | test(=experiments::hardware::tests::a_sample_over_an_interval_accounts_for_every_portable_field) | test(=experiments::hardware::tests::a_resumed_sampler_keeps_recorded_limitations) | test(=experiments::publish::tests::output_names_are_stable_per_run_and_path) | test(=experiments::publish::tests::images_decode_only_as_their_own_encoding)'
```

PASS 8/8, nextest `730da4e9-bdd2-444b-ab8f-ef1887f771be`.
Existing final-sample test proves only a roomy queue; it does not exercise SHARED-1.
Primary separately reran Rust SDK real-server experiment journeys: defer to its
candidate-bound report, not historical task summary alone.

Source-based wait audit: the change adds Cards connection/declaration and upload/
activation waits within explicitly awaited publication calls, filesystem writes
for byte helpers, blocking image decode/sysinfo work dispatched via spawn_blocking,
and awaiting sampler shutdown before the pre-existing final delivery drain/end.
No verification/gateway/Oracle/Scribe hot handler was changed; no new direct SQL,
Vault, Scribe audit or object-store wait was inserted into those handlers. Existing
ordinary permission, Card upload and Bifrost ingest/query owners retain their
boundaries and principal. New PNG/JPEG/sysinfo dependencies remain in the client
owner; no forbidden SQL/cloud/server dependency is introduced.

Only Linux x86_64 was executed. Task evidence records maintainer acceptance of
portable source reuse without separate macOS/Linux arm64 runs; this report does
not claim those hosts were run. No real host limitation was induced. No benchmarks,
synthetic host load, broad aggregate, production edit, commit or push performed.

TDD is separate: TASK-004 evidence already discloses Python/TS scenario batching
after one missing-wrapper RED; TASK-004A discloses additional regression assertions
after fixes. Preserve VIOLATED history; do not demand historical RED or production
churn to repair it. Shared Rust publication/hardware task entries record their
RED/GREEN claims; this review's fresh checks establish present behavior rather
than independently reconstructing historical test-first timing.
