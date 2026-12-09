"""A Run read projects its recorded hardware limitations as native records.

A local server answers the API-key exchange and one canonical Run read, so
the public ``get_run`` drives the real client and native projection without
a Wyrd server or a host that fails to measure.
"""

import json
import threading
from collections.abc import Iterator, Mapping
from datetime import UTC, datetime
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest
from wyrd import WyrdError
from wyrd.client import WyrdClient
from wyrd.experiment import (
    HardwareLimitation,
    HardwareRecording,
    Parameter,
    RunArtifact,
    RunRecord,
    get_run,
    list_artifacts,
    resume_run,
    start_run,
)

RUN_ID = "01a20b4a-0000-7000-8000-000000000001"
OBSERVED_AT = datetime(2026, 11, 23, 12, 30, 15, 250000, tzinfo=UTC)
RECORD = {
    "run_id": RUN_ID,
    "experiment_ref": {"kind": "Experiment", "name": "churn", "version": "1.0.0"},
    "status": "finished",
    "started_at": "2026-11-23T12:00:00Z",
    "ended_at": "2026-11-23T13:00:00Z",
    "labels": {},
    "parameters": {},
    "metrics": [],
    "cards": [],
    "hardware": {
        "enabled": True,
        "measurements": ["cpu.utilization"],
        "limitations": [
            {
                "producer_id": "trainer-1",
                "measurement": "gpu.utilization",
                "reason": "no supported GPU",
                "observed_at": "2026-11-23T12:30:15.250Z",
            },
            {
                "measurement": "memory.process_rss",
                "reason": "process memory is unavailable",
                "observed_at": "2026-11-23T12:30:15.250Z",
            },
        ],
    },
}
ARTIFACTS_PAGE = {
    "items": [
        {
            "kind": "file",
            "path": "plots/roc.png",
            "storage_path": "tenant-1/cards/01a20b4a-0000-7000-8000-000000000002/roc.png",
            "recorded_at": "2026-11-23T12:30:15.250Z",
            "current": True,
        },
        {
            "kind": "table",
            "path": "predictions",
            "table_uid": "01a20b4a-0000-7000-8000-000000000003",
            "table_name": "bifrost.datasets.churn_predictions_12345678",
            "recorded_at": "2026-11-23T12:30:15.250Z",
            "current": True,
        },
    ],
    "next_cursor": None,
}
RUNNING_SUMMARY = {
    "run_id": RUN_ID,
    "experiment_ref": {"kind": "Experiment", "name": "churn", "version": "1.0.0"},
    "status": "running",
    "started_at": "2026-11-23T12:00:00Z",
    "labels": {},
    "parameters": {"seed": {"type": "int", "value": 42}},
    "metrics": [],
}
RUNNING_RECORD = {
    **RUNNING_SUMMARY,
    "cards": [],
    "hardware": {"enabled": False, "measurements": [], "limitations": []},
}


class _RunServer(BaseHTTPRequestHandler):
    """A local Wyrd server that grants the API-key exchange and serves canned
    Experiment tracking responses while capturing every request."""

    requests: list[tuple[str, str, dict[str, object] | None]] = []
    sequence: int = 0

    def do_POST(self) -> None:  # noqa: N802 - http.server's handler name
        raw = self.rfile.read(int(self.headers.get("content-length", 0)))
        is_json = self.headers.get("content-type", "").startswith("application/json")
        body = json.loads(raw) if raw and is_json else None
        type(self).requests.append(("POST", self.path, body))
        if self.path == "/auth/token":
            self._send({"access_token": "t", "token_type": "Bearer", "expires_in": 3600})
        elif self.path == "/v1/experiments/runs":
            self._send({**RUNNING_SUMMARY, "parameters": {}})
        elif self.path == f"/v1/experiments/runs/{RUN_ID}/resume":
            self._send(RUNNING_SUMMARY)
        elif self.path == f"/v1/experiments/runs/{RUN_ID}/records":
            type(self).sequence += 1
            self._send({"run_id": RUN_ID, "sequence": type(self).sequence})
        elif self.path == f"/v1/experiments/runs/{RUN_ID}/end":
            self._send(
                {**RUNNING_SUMMARY, "status": "finished", "ended_at": "2026-11-23T13:00:00Z"}
            )
        else:
            self.send_error(404)

    def do_GET(self) -> None:  # noqa: N802 - http.server's handler name
        type(self).requests.append(("GET", self.path, None))
        if self.path.startswith(f"/v1/experiments/runs/{RUN_ID}/artifacts"):
            self._send(ARTIFACTS_PAGE)
        elif self.path.startswith(f"/v1/experiments/runs/{RUN_ID}/files"):
            self._send({"items": [], "next_cursor": None})
        elif self.path == f"/v1/experiments/runs/{RUN_ID}":
            self._send(RECORD if type(self).sequence == 0 else RUNNING_RECORD)
        else:
            self.send_error(404)

    def _send(self, body: Mapping[str, object]) -> None:
        payload = json.dumps(body).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, format: str, *args: object) -> None:
        """Keep the test output quiet."""


@pytest.fixture
def run_server() -> Iterator[str]:
    """Serve ``_RunServer`` on a free port."""
    _RunServer.requests = []
    _RunServer.sequence = 0
    with ThreadingHTTPServer(("127.0.0.1", 0), _RunServer) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            yield f"http://127.0.0.1:{server.server_address[1]}"
        finally:
            server.shutdown()


def test_a_run_read_returns_native_hardware_limitations(run_server: str) -> None:
    """Each limitation keeps its producer, measurement, reason and aware time."""
    record = get_run(RUN_ID, client=WyrdClient(run_server, "wyrd_sk_t_v_s"))

    assert [path for _, path, _ in _RunServer.requests] == [
        "/auth/token",
        f"/v1/experiments/runs/{RUN_ID}",
    ]
    assert type(record) is RunRecord
    assert not hasattr(record, "recording")
    assert not hasattr(record, "table_outputs")
    assert type(record.hardware) is HardwareRecording
    assert record.hardware.enabled is True
    assert record.hardware.measurements == ["cpu.utilization"]
    gpu, memory = record.hardware.limitations
    assert [type(gpu), type(memory)] == [HardwareLimitation, HardwareLimitation]
    assert (gpu.producer_id, gpu.measurement, gpu.reason) == (
        "trainer-1",
        "gpu.utilization",
        "no supported GPU",
    )
    assert memory.producer_id is None
    assert (memory.measurement, memory.reason) == (
        "memory.process_rss",
        "process memory is unavailable",
    )
    assert gpu.observed_at == OBSERVED_AT
    assert memory.observed_at == OBSERVED_AT
    assert gpu.observed_at.utcoffset() is not None


def test_list_artifacts_projects_file_and_table_variants(run_server: str) -> None:
    """RunArtifact projects kind, path, storage_path, table_uid, table_name, recorded_at, current."""
    page = list_artifacts(RUN_ID, client=WyrdClient(run_server, "wyrd_sk_t_v_s"))

    assert not hasattr(page, "recording")
    file_item, table_item = page.items
    assert [type(file_item), type(table_item)] == [RunArtifact, RunArtifact]
    assert not hasattr(file_item, "card")
    assert (
        file_item.kind,
        file_item.path,
        file_item.storage_path,
        file_item.table_uid,
        file_item.table_name,
        file_item.recorded_at,
        file_item.current,
    ) == (
        "file",
        "plots/roc.png",
        "tenant-1/cards/01a20b4a-0000-7000-8000-000000000002/roc.png",
        None,
        None,
        OBSERVED_AT,
        True,
    )
    assert (
        table_item.kind,
        table_item.path,
        table_item.storage_path,
        table_item.table_uid,
        table_item.table_name,
        table_item.recorded_at,
        table_item.current,
    ) == (
        "table",
        "predictions",
        None,
        "01a20b4a-0000-7000-8000-000000000003",
        "bifrost.datasets.churn_predictions_12345678",
        OBSERVED_AT,
        True,
    )


def test_parameter_cache_and_resume_request_capture(run_server: str) -> None:
    """Refused parameter changes are never sent and no per-log server lookup occurs."""
    client = WyrdClient(run_server, "wyrd_sk_t_v_s")
    with start_run("churn", client=client) as run:
        run.log_parameter(Parameter("seed", 42))
        run.log_parameter(Parameter("seed", 42))
        with pytest.raises(WyrdError) as conflict:
            run.log_parameter(Parameter("seed", 99))
        assert conflict.value.code == "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT"
        with pytest.raises(WyrdError) as plural_conflict:
            run.log_parameters({"lr": 0.1, "seed": 99})
        assert plural_conflict.value.code == "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT"
        run.log_parameter(Parameter("lr", 0.2))

    # No GET lookups occurred during start_run logging, and refused values were never sent.
    assert not any(method == "GET" for method, _, _ in _RunServer.requests)
    record_bodies = [
        body
        for method, path, body in _RunServer.requests
        if method == "POST" and path == f"/v1/experiments/runs/{RUN_ID}/records" and body
    ]
    sent_params = [
        (param["name"], param["value"])
        for body in record_bodies
        for param in body.get("parameters", [])  # ty: ignore[not-iterable]
    ]
    assert sent_params == [
        ("seed", {"type": "int", "value": 42}),
        ("lr", {"type": "float", "value": 0.2}),
    ]

    # On resume, the client seeds its parameter cache from existing reads; identical repeats
    # enqueue nothing and conflicts fail locally without sending /records or extra GETs.
    _RunServer.requests.clear()
    with resume_run(RUN_ID, client=client) as resumed:
        before_logs = len(_RunServer.requests)
        resumed.log_parameter(Parameter("seed", 42))
        with pytest.raises(WyrdError) as resumed_conflict:
            resumed.log_parameter(Parameter("seed", 100))
        assert resumed_conflict.value.code == "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT"
        assert len(_RunServer.requests) == before_logs

    resumed_records = [
        body
        for method, path, body in _RunServer.requests
        if method == "POST" and path == f"/v1/experiments/runs/{RUN_ID}/records"
    ]
    assert resumed_records == []
