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
from wyrd.client import WyrdClient
from wyrd.experiment import HardwareLimitation, HardwareRecording, RunRecord, get_run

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
    "recording": "complete",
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
    "table_outputs": [],
}


class _RunServer(BaseHTTPRequestHandler):
    """A local Wyrd server that grants the API-key exchange and answers
    every read with ``RECORD``."""

    requests: list[str] = []

    def do_POST(self) -> None:  # noqa: N802 - http.server's handler name
        self.rfile.read(int(self.headers.get("content-length", 0)))
        type(self).requests.append(self.path)
        self._send({"access_token": "t", "token_type": "Bearer", "expires_in": 3600})

    def do_GET(self) -> None:  # noqa: N802 - http.server's handler name
        type(self).requests.append(self.path)
        self._send(RECORD)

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
    with ThreadingHTTPServer(("127.0.0.1", 0), _RunServer) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            yield f"http://127.0.0.1:{server.server_address[1]}"
        finally:
            server.shutdown()


def test_a_run_read_returns_native_hardware_limitations(run_server: str) -> None:
    """Each limitation keeps its producer, measurement, reason and aware time."""
    record = get_run(RUN_ID, client=WyrdClient(run_server, "wyrd_sk_t_v_s"))

    assert _RunServer.requests == ["/auth/token", f"/v1/experiments/runs/{RUN_ID}"]
    assert type(record) is RunRecord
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
