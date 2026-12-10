"""Isolated MLflow external-MCP live smoke and offline isolation/setup/teardown tests.

This module MUST NOT import ``mlflow`` at collection time. Unselected collection
runs only the offline isolation, capability-probe, model-pin, and teardown unit
tests, without importing MLflow, starting services, demanding credentials, or
making paid provider calls.

Live execution requires ``WYRD_SMOKE_MLFLOW_LIVE=1`` in addition to
``OPENAI_API_KEY`` and either user-supplied ``WYRD_SMOKE_MLFLOW_TRACKING_URI`` +
``WYRD_SMOKE_MLFLOW_MCP_URL`` or ``WYRD_SMOKE_MLFLOW_PROVISION=1``. Only OpenAI
``gpt-6-luna`` is permitted.
"""

from __future__ import annotations

import json
import struct
import sys
import threading
import time
from collections.abc import Generator, Mapping, Sequence
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest
from pydantic import BaseModel
from wyrd import verify
from wyrd.bifrost import Bifrost
from wyrd.cards import CardRef, Cards
from wyrd.client import WyrdClient
from wyrd.gateway_admin import Gateway, ProviderDeployment
from wyrd.prompt import Prompt, ResponseFormat
from wyrd.state import WyrdState
from wyrd.testing import WyrdTestServer, cli

from ._mlflow_lifecycle import (
    MLFLOW_LIVE_FLAG,
    MLFLOW_MCP_CARD_NAME,
    MLFLOW_MCP_CARD_VERSION,
    MLFLOW_MCP_URL_ENV,
    MLFLOW_PROVISION_ENV,
    MLFLOW_TRACKING_URI_ENV,
    OPENAI_API_KEY_ENV,
    OPENAI_MODEL_OVERRIDE_ENV,
    OPENAI_MODEL_PIN,
    TRIAL_EXPECTED_METRICS,
    MlflowServiceLifecycle,
    MlflowSmokeConfig,
    MlflowSmokeSetupError,
    build_trial_plot_png,
    is_mlflow_live_enabled,
    load_mlflow_smoke_config,
    probe_streamable_http_capabilities,
    record_mlflow_trial,
    resolve_openai_model,
    summarize_gateway_usage,
)


class MlflowReviewReport(BaseModel):
    """Structured report returned by the MLflow external-MCP review Agent."""

    experiment_name: str
    run_id: str
    validation_loss: float
    accuracy: float
    tallest_bar_position: str
    tallest_bar_color: str
    analysis: str
    external_source: str


class _FakeManagedProcess:
    """In-memory ``ManagedProcess`` double for offline lifecycle teardown tests."""

    def __init__(self, *, exit_code: int | None = None) -> None:
        self._exit_code = exit_code
        self.terminated = False
        self.killed = False
        self.waited = False

    def poll(self) -> int | None:
        return self._exit_code

    def terminate(self) -> None:
        self.terminated = True
        self._exit_code = 0

    def kill(self) -> None:
        self.killed = True
        self._exit_code = -9

    def wait(self, timeout: float | None = None) -> int:
        self.waited = True
        return 0 if self._exit_code is None else self._exit_code


@contextmanager
def _local_http_server(handler_cls: type[BaseHTTPRequestHandler]) -> Generator[str]:
    """Run a tiny loopback HTTP server on an ephemeral port and close it cleanly."""
    server = ThreadingHTTPServer(("127.0.0.1", 0), handler_cls)
    host, port = server.server_address[:2]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield f"http://{host}:{port}"
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5.0)


def _make_mcp_probe_handler(
    tools: list[dict[str, Any]],
    *,
    use_sse: bool = False,
) -> type[BaseHTTPRequestHandler]:
    """Build a minimal Streamable HTTP JSON-RPC handler for offline probe tests."""

    class _Handler(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:
            return

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length)
            body = json.loads(raw.decode("utf-8"))
            method = body.get("method")
            req_id = body.get("id")

            if method == "notifications/initialized":
                self.send_response(202)
                self.end_headers()
                return

            if method == "initialize":
                payload = {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "probe-fixture", "version": "1.0.0"},
                    },
                }
            elif method == "tools/list":
                payload = {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {"tools": tools},
                }
            else:
                payload = {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32601, "message": f"unknown method {method}"},
                }

            encoded = json.dumps(payload).encode("utf-8")
            self.send_response(200)
            self.send_header("Mcp-Session-Id", "probe-session-1")
            if use_sse:
                sse = b"event: message\ndata: " + encoded + b"\n\n"
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(sse)))
                self.end_headers()
                self.wfile.write(sse)
            else:
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(encoded)))
                self.end_headers()
                self.wfile.write(encoded)

    return _Handler


def _deploy_openai_luna(admin: WyrdClient, api_key: str) -> None:
    """Register the operator's OpenAI credential and deploy ``gpt-6-luna`` only."""
    credential_name = "openai-mlflow-smoke"
    view = cli.put_provider_credential(
        {
            "name": credential_name,
            "provider": "openai",
            "source": {"managed_secret": {"secret": api_key}},
        },
        client=admin,
    )
    assert api_key not in str(view), "provider credential view echoed the submitted secret"
    deployment: ProviderDeployment = {
        "name": "openai",
        "adapter": "openai",
        "auth": {"bearer": {"credential": credential_name}},
        "models": [OPENAI_MODEL_PIN],
        "capabilities": ["responses", "chat_completions"],
    }
    Gateway(admin).put_deployment(deployment)


def _request_carries_image_media(row: Mapping[str, Any]) -> bool:
    """True when a captured Bifrost gateway call carries actual image media to the model."""
    refs = row.get("payload_object_refs") or []
    for ref in refs:
        if isinstance(ref, Mapping):
            mime = str(ref.get("mime_type") or ref.get("content_type") or "").lower()
            if mime.startswith("image/") or int(ref.get("size_bytes") or 0) > 0:
                return True
    payload = row.get("request_payload")
    if payload is None:
        return False
    serialized = payload if isinstance(payload, str) else json.dumps(payload)
    return any(
        marker in serialized
        for marker in ("data:image/", '"input_image"', '"image_url"', "wyrd_binary_ref")
    )


# ---------------------------------------------------------------------------
# Offline collection, isolation, setup-failure & teardown unit tests
# ---------------------------------------------------------------------------


def test_mlflow_module_does_not_import_mlflow_on_collection() -> None:
    """Unselected collection must never import ``mlflow``."""
    assert "mlflow" not in sys.modules


def test_mlflow_live_gate_stays_inactive_under_generic_live_flag_and_openai_key(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """Neither ``OPENAI_API_KEY`` nor ``WYRD_SMOKE_LIVE=1`` activates the MLflow live lane."""
    monkeypatch.setenv(OPENAI_API_KEY_ENV, "sk-not-used-without-mlflow-flag")
    monkeypatch.setenv("WYRD_SMOKE_LIVE", "1")
    monkeypatch.delenv(MLFLOW_LIVE_FLAG, raising=False)

    assert is_mlflow_live_enabled() is False
    with pytest.raises(pytest.skip.Exception, match=MLFLOW_LIVE_FLAG):
        test_mlflow_external_mcp_review_live(tmp_path)
    assert "mlflow" not in sys.modules


def test_mlflow_live_setup_fails_without_openai_api_key_and_redacts_secrets(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Explicit MLflow-live selection without ``OPENAI_API_KEY`` fails setup clearly."""
    monkeypatch.setenv(MLFLOW_LIVE_FLAG, "1")
    monkeypatch.setenv(MLFLOW_PROVISION_ENV, "1")
    monkeypatch.delenv(OPENAI_API_KEY_ENV, raising=False)
    monkeypatch.delenv(OPENAI_MODEL_OVERRIDE_ENV, raising=False)

    with pytest.raises(MlflowSmokeSetupError, match=OPENAI_API_KEY_ENV):
        load_mlflow_smoke_config()

    secret_value = "sk-super-secret-mlflow-smoke-token"
    cfg = MlflowSmokeConfig(
        openai_api_key=secret_value,
        openai_model=OPENAI_MODEL_PIN,
        tracking_uri=None,
        mcp_url=None,
        provision_local=True,
    )
    assert secret_value not in repr(cfg)


def test_mlflow_live_setup_fails_without_endpoints_or_provisioning(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Missing MLflow/MCP endpoints without provisioning fails clearly and leaks no secret."""
    secret_value = "sk-do-not-leak-in-setup-error"
    monkeypatch.setenv(MLFLOW_LIVE_FLAG, "1")
    monkeypatch.setenv(OPENAI_API_KEY_ENV, secret_value)
    monkeypatch.delenv(OPENAI_MODEL_OVERRIDE_ENV, raising=False)
    monkeypatch.delenv(MLFLOW_TRACKING_URI_ENV, raising=False)
    monkeypatch.delenv(MLFLOW_MCP_URL_ENV, raising=False)
    monkeypatch.delenv(MLFLOW_PROVISION_ENV, raising=False)

    with pytest.raises(MlflowSmokeSetupError) as missing_all:
        load_mlflow_smoke_config()
    assert secret_value not in str(missing_all.value)
    assert MLFLOW_MCP_URL_ENV in str(missing_all.value)

    monkeypatch.setenv(MLFLOW_TRACKING_URI_ENV, "http://127.0.0.1:5000")
    with pytest.raises(MlflowSmokeSetupError) as missing_mcp:
        load_mlflow_smoke_config()
    assert secret_value not in str(missing_mcp.value)
    assert MLFLOW_MCP_URL_ENV in str(missing_mcp.value)


@pytest.mark.parametrize("override", ["gpt-5", "gpt-4o", "o3", "claude-opus-4"])
def test_mlflow_live_setup_rejects_expensive_model_override(
    monkeypatch: pytest.MonkeyPatch, override: str
) -> None:
    """Model overrides other than ``gpt-6-luna`` are rejected before any call."""
    monkeypatch.setenv(OPENAI_MODEL_OVERRIDE_ENV, override)
    monkeypatch.setenv(OPENAI_API_KEY_ENV, "sk-dummy")
    monkeypatch.setenv(MLFLOW_PROVISION_ENV, "1")

    with pytest.raises(MlflowSmokeSetupError, match=OPENAI_MODEL_PIN):
        resolve_openai_model()
    with pytest.raises(MlflowSmokeSetupError, match=OPENAI_MODEL_PIN):
        load_mlflow_smoke_config()

    monkeypatch.setenv(OPENAI_MODEL_OVERRIDE_ENV, OPENAI_MODEL_PIN)
    assert resolve_openai_model() == OPENAI_MODEL_PIN


def test_streamable_http_probe_rejects_incompatible_transport_and_html_ui() -> None:
    """Stdio schemes and non-MCP HTTP endpoints (like the tracking UI) fail setup clearly."""
    with pytest.raises(MlflowSmokeSetupError, match="Streamable HTTP"):
        probe_streamable_http_capabilities("stdio://mlflow-mcp")

    class _HtmlUiHandler(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:
            return

        def do_POST(self) -> None:
            body = b"<html><body>MLflow Tracking UI</body></html>"
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with _local_http_server(_HtmlUiHandler) as base_url:
        with pytest.raises(MlflowSmokeSetupError, match="Incompatible MCP transport"):
            probe_streamable_http_capabilities(f"{base_url}/mcp")


def test_streamable_http_probe_checks_experiment_metric_and_plot_capabilities() -> None:
    """Capability probe rejects missing plot or metric tools and accepts full Streamable HTTP."""
    metadata_only = [
        {"name": "search_experiments", "description": "Search MLflow experiments"},
        {"name": "search_runs", "description": "Search MLflow runs and metrics"},
        {"name": "list_artifacts", "description": "List artifact paths for a run"},
    ]
    with _local_http_server(_make_mcp_probe_handler(metadata_only)) as base_url:
        with pytest.raises(MlflowSmokeSetupError, match="plot/artifact content"):
            probe_streamable_http_capabilities(f"{base_url}/mcp")

    plot_only = [
        {"name": "get_artifact", "description": "Download artifact image content"},
    ]
    with _local_http_server(_make_mcp_probe_handler(plot_only)) as base_url:
        with pytest.raises(MlflowSmokeSetupError, match="experiment/Run"):
            probe_streamable_http_capabilities(f"{base_url}/mcp")

    full_tools = [
        {"name": "search_runs", "description": "Search MLflow runs and metrics"},
        {"name": "get_metric_history", "description": "Fetch metric history for a run"},
        {"name": "download_artifact", "description": "Retrieve run plot or artifact bytes"},
    ]
    for use_sse in (False, True):
        with _local_http_server(_make_mcp_probe_handler(full_tools, use_sse=use_sse)) as base_url:
            caps = probe_streamable_http_capabilities(f"{base_url}/mcp")
            assert caps.server_name == "probe-fixture"
            assert "search_runs" in caps.experiment_run_tools
            assert "get_metric_history" in caps.metric_tools
            assert "download_artifact" in caps.plot_artifact_tools


def test_managed_lifecycle_tears_down_processes_and_storage_on_error(tmp_path: Path) -> None:
    """Managed provisioning stops every spawned process and deletes temp storage on error."""
    spawned_cmds: list[list[str]] = []
    spawned_procs: list[_FakeManagedProcess] = []

    def fake_spawner(cmd: Sequence[str], env: Mapping[str, str]) -> _FakeManagedProcess:
        spawned_cmds.append(list(cmd))
        proc = _FakeManagedProcess()
        spawned_procs.append(proc)
        return proc

    def fake_ready(url: str, proc: Any, timeout: float) -> None:
        return None

    cfg = MlflowSmokeConfig(
        openai_api_key="sk-dummy",
        openai_model=OPENAI_MODEL_PIN,
        tracking_uri=None,
        mcp_url=None,
        provision_local=True,
    )
    storage_dir: Path | None = None
    with pytest.raises(RuntimeError, match="simulated failure"):
        with MlflowServiceLifecycle(
            cfg,
            spawner=fake_spawner,
            readiness_check=fake_ready,
            temp_root=tmp_path,
        ) as endpoints:
            assert endpoints.managed is True
            assert endpoints.storage_dir is not None and endpoints.storage_dir.exists()
            storage_dir = endpoints.storage_dir
            raise RuntimeError("simulated failure")

    assert len(spawned_procs) == 2
    assert all(proc.terminated and proc.waited for proc in spawned_procs)
    assert storage_dir is not None and not storage_dir.exists()
    assert any("mlflow" in arg for arg in spawned_cmds[0])
    assert any("mcp-proxy" in arg for arg in spawned_cmds[1])


def test_external_lifecycle_preserves_user_supplied_services(tmp_path: Path) -> None:
    """User-supplied external endpoints spawn nothing and remain untouched on teardown."""
    spawn_called = False

    def fail_if_spawned(cmd: Sequence[str], env: Mapping[str, str]) -> _FakeManagedProcess:
        nonlocal spawn_called
        spawn_called = True
        return _FakeManagedProcess()

    cfg = MlflowSmokeConfig(
        openai_api_key="sk-dummy",
        openai_model=OPENAI_MODEL_PIN,
        tracking_uri="http://127.0.0.1:5000",
        mcp_url="http://127.0.0.1:8080/mcp",
        provision_local=False,
    )
    with pytest.raises(RuntimeError, match="preserve external"):
        with MlflowServiceLifecycle(cfg, spawner=fail_if_spawned, temp_root=tmp_path) as endpoints:
            assert endpoints.managed is False
            assert endpoints.tracking_uri == "http://127.0.0.1:5000"
            assert endpoints.mcp_url == "http://127.0.0.1:8080/mcp"
            assert endpoints.storage_dir is None
            raise RuntimeError("preserve external")

    assert spawn_called is False
    assert list(tmp_path.iterdir()) == []


def test_trial_plot_png_is_valid_and_contains_no_leaked_text() -> None:
    """Generated trial plot is a valid PNG carrying no text metadata leaking the visual fact."""
    png = build_trial_plot_png()
    assert png.startswith(b"\x89PNG\r\n\x1a\n")
    width, height = struct.unpack(">II", png[16:24])
    assert (width, height) == (240, 160)
    assert b"tEXt" not in png and b"iTXt" not in png
    assert b"red" not in png.lower() and b"middle" not in png.lower()


def test_managed_lifecycle_cleans_up_on_partial_startup_failure(tmp_path: Path) -> None:
    """If proxy startup fails after tracking starts, tracking and tempdir are still cleaned up."""
    spawned_procs: list[_FakeManagedProcess] = []

    def fake_spawner(cmd: Sequence[str], env: Mapping[str, str]) -> _FakeManagedProcess:
        proc = _FakeManagedProcess()
        spawned_procs.append(proc)
        return proc

    def fail_on_second(url: str, proc: Any, timeout: float) -> None:
        if len(spawned_procs) == 2:
            raise MlflowSmokeSetupError("proxy failed readiness")

    cfg = MlflowSmokeConfig(
        openai_api_key="sk-dummy",
        openai_model=OPENAI_MODEL_PIN,
        tracking_uri=None,
        mcp_url=None,
        provision_local=True,
    )
    with pytest.raises(MlflowSmokeSetupError, match="proxy failed readiness"):
        with MlflowServiceLifecycle(
            cfg,
            spawner=fake_spawner,
            readiness_check=fail_on_second,
            temp_root=tmp_path,
        ):
            pass

    assert len(spawned_procs) == 2
    assert all(proc.terminated and proc.waited for proc in spawned_procs)
    assert list(tmp_path.iterdir()) == []


def test_usage_report_aggregates_gateway_tokens_and_reasoning() -> None:
    """Usage summary aggregates requests, input/output/reasoning tokens, and elapsed time."""
    rows = [
        {
            "usage": [
                {"dimension": "input_tokens", "quantity": "420"},
                {"dimension": "output_tokens", "quantity": "95"},
                {"dimension": "reasoning_tokens", "quantity": "30"},
            ]
        },
        {
            "usage": [
                {"dimension": "input_tokens", "quantity": "610"},
                {"dimension": "output_tokens", "quantity": "140"},
                {"dimension": "reasoning_tokens", "quantity": "45"},
            ]
        },
    ]
    report = summarize_gateway_usage(rows, model=OPENAI_MODEL_PIN, elapsed_seconds=4.25)
    assert (
        report.requests,
        report.input_tokens,
        report.output_tokens,
        report.reasoning_tokens,
    ) == (2, 1030, 235, 75)
    line = report.format_line()
    assert "model=gpt-6-luna" in line
    assert "requests=2" in line
    assert "reasoning_tokens=75" in line


# ---------------------------------------------------------------------------
# Isolated MLflow + Streamable HTTP MCP live journey (Scenario 5)
# ---------------------------------------------------------------------------


@pytest.mark.smoke
def test_mlflow_external_mcp_review_live(tmp_path: Path) -> None:
    """Record a real MLflow trial and review its metrics and plot via registered external MCP.

    Requires explicit ``WYRD_SMOKE_MLFLOW_LIVE=1`` plus ``OPENAI_API_KEY`` and either
    user-supplied external endpoints or ``WYRD_SMOKE_MLFLOW_PROVISION=1``.
    """
    if not is_mlflow_live_enabled():
        # ty does not yet read pytest.skip's signature through its exception decorator.
        pytest.skip(f"MLflow live smoke skipped: set {MLFLOW_LIVE_FLAG}=1 to opt in")  # ty: ignore[too-many-positional-arguments]

    config = load_mlflow_smoke_config()
    started = time.monotonic()

    with MlflowServiceLifecycle(config) as endpoints:
        # Verify Streamable HTTP transport and required capabilities BEFORE spending any call.
        capabilities = probe_streamable_http_capabilities(endpoints.mcp_url)

        # Lazily import MLflow SDK and record one deterministic completed Run + real PNG plot.
        trial = record_mlflow_trial(endpoints.tracking_uri)

        with WyrdTestServer(
            mutate_env=False,
            verification_runtime=True,
            live_providers=True,
        ) as server:
            admin = WyrdClient(
                server_url=server.base_url,
                credential=server.api_key,
                grpc_url=server.grpc_url,
            )
            _deploy_openai_luna(admin, config.openai_api_key)

            gateway = Gateway(admin)
            previous_capture = gateway.capture_policy()
            gateway.put_capture_policy(
                {"mode": "payload", "payload_fields": ["request", "response"]}
            )
            try:
                cards = Cards(admin)
                registered_mcp = cards.declare(
                    verify.Mcp(
                        MLFLOW_MCP_CARD_NAME,
                        MLFLOW_MCP_CARD_VERSION,
                        transport="http",
                        url=endpoints.mcp_url,
                    )
                ).root
                mcp_uid = str(registered_mcp.uid)

                reviewer = verify.Agent(
                    "mlflow-external-reviewer",
                    prompt=Prompt.openai_responses(
                        config.openai_model,
                        instructions=(
                            "You are verifying an external MLflow experiment Run through the "
                            "registered `mlflow` MCP server. Use the discovered `mlflow` MCP "
                            "tools to query the experiment/Run metrics and retrieve the plot "
                            "artifact. If an MCP tool returns an external file handle, inspect "
                            "the image with `artifacts.open`. Do not guess any metric or visual "
                            "detail. Return a structured verdict with exact metric values, which "
                            "bar (left, middle, or right) is tallest in the plot, that tallest "
                            "bar's color, a brief analysis connecting the metrics and plot, and "
                            "external source provenance/citations."
                        ),
                        messages=(
                            "Review MLflow experiment `${experiment_name}` Run `${run_id}` and "
                            "inspect its logged plot at `${artifact_path}`."
                        ),
                        response_format=ResponseFormat.verdict(MlflowReviewReport),
                        model_settings={
                            "max_output_tokens": 800,
                            "reasoning": {"effort": "low"},
                        },
                    ),
                    execution_route=verify.ExecutionRoute.wyrd_gateway(deployment="openai"),
                    tool_sources=[
                        verify.ToolSource.mcp(
                            MLFLOW_MCP_CARD_NAME,
                            version=MLFLOW_MCP_CARD_VERSION,
                        ),
                        verify.ToolSource.wyrd(only=["artifacts.open"]),
                    ],
                    run_config=verify.AgentRunConfig(
                        max_iterations=8,
                        timeout_ms=90_000,
                    ),
                )

                verifier = verify.Verifier(
                    "mlflow-external-review",
                    inputs={
                        "experiment_name": str,
                        "run_id": str,
                        "artifact_path": str,
                    },
                    requirements=[
                        verify.Requirement(
                            "mlflow_trial_reviewed",
                            (
                                "The MLflow Run's metrics and logged plot were inspected via "
                                "the registered external MCP server and analyzed accurately."
                            ),
                            verify.Check.agent(
                                reviewer,
                                inputs={
                                    "experiment_name": "inputs.experiment_name",
                                    "run_id": "inputs.run_id",
                                    "artifact_path": "inputs.artifact_path",
                                },
                            ),
                        )
                    ],
                )
                service = verify.Service("mlflow-review-service", "1.0.0").verified_by([verifier])
                cards.declare(service)
                bundle = cards.pull(
                    CardRef("Service", "mlflow-review-service", "1.0.0"),
                    tmp_path / "bundle",
                ).destination

                grants: list[str | dict[str, Any]] = [
                    {"resource": "verifier", "action": "run", "scope": "all"},
                    {"resource": "verifier", "action": "read", "scope": "all"},
                    {
                        "resource": "gateway",
                        "action": "invoke",
                        "scope": {
                            "gateway": {
                                "model": {
                                    "deployment": "openai",
                                    "model": config.openai_model,
                                }
                            }
                        },
                    },
                    {"resource": "cards", "action": "read", "scope": "all"},
                    {
                        "resource": "tool",
                        "action": "invoke",
                        "scope": {"tool": "artifacts.open"},
                    },
                    *[
                        {
                            "resource": "tool",
                            "action": "invoke",
                            "scope": {"tool": {"mcp_card_uid": mcp_uid, "tool": tool_name}},
                        }
                        for tool_name in capabilities.tool_names
                    ],
                ]
                caller_key = server.scoped_api_key("mlflow_smoke_reviewer", grants)
                caller_client = WyrdClient(
                    server_url=server.base_url,
                    credential=caller_key,
                    grpc_url=server.grpc_url,
                )
                state = WyrdState.from_path(bundle, caller_client)

                execution = state.run().observe.submit(
                    "mlflow-external-review",
                    experiment_name=trial.experiment_name,
                    run_id=trial.run_id,
                    artifact_path=trial.artifact_path,
                )
                assert isinstance(execution, verify.Execution), execution
                result = execution.wait(120.0)
                details = execution.details()

                assert result.verdict == "passed", details
                [req_result] = result.requirements
                assert req_result["outcome"] == "passed", req_result
                report = MlflowReviewReport.model_validate(req_result["data"])

                assert report.experiment_name == trial.experiment_name, report
                assert report.run_id == trial.run_id, report
                assert report.validation_loss == pytest.approx(
                    TRIAL_EXPECTED_METRICS["validation_loss"], abs=1e-3
                ), report
                assert report.accuracy == pytest.approx(
                    TRIAL_EXPECTED_METRICS["accuracy"], abs=1e-3
                ), report
                assert (
                    report.tallest_bar_position.strip().lower()
                    == trial.expected_tallest_bar_position
                ), report
                assert (
                    report.tallest_bar_color.strip().lower() == trial.expected_tallest_bar_color
                ), report
                assert len(report.analysis.strip()) >= 12, report
                assert report.external_source.strip(), report
                assert req_result.get("citations"), req_result

                # Prove registered external MCP tools actually executed with provenance.
                [req_details] = details["outcome"]["requirements"]
                tool_calls = req_details.get("tool_calls", [])
                expected_card = {
                    "kind": "Mcp",
                    "name": MLFLOW_MCP_CARD_NAME,
                    "version": MLFLOW_MCP_CARD_VERSION,
                    "uid": mcp_uid,
                }
                mcp_calls = [
                    call
                    for call in tool_calls
                    if call.get("mcp_card") == expected_card and "error" not in call
                ]
                assert mcp_calls, f"no successful registered MLflow MCP tool calls: {tool_calls}"
                assert any(call["returned_bytes"] > 0 for call in mcp_calls), mcp_calls

                # Prove actual plot media reached the model via Bifrost gateway call capture.
                server.flush_bifrost()
                bifrost = Bifrost(client=admin)
                call_rows = (
                    bifrost.sql(
                        "SELECT call_id, model, outcome, usage, request_payload, "
                        "payload_object_refs FROM bifrost.gateway.calls ORDER BY started_at"
                    )
                    .to_arrow()
                    .to_pylist()
                )
                assert call_rows, "expected captured Bifrost gateway calls"
                assert all(
                    config.openai_model in str(row.get("model") or "") for row in call_rows
                ), [row.get("model") for row in call_rows]
                assert any(_request_carries_image_media(row) for row in call_rows), (
                    "no captured gateway request carried actual plot image media to the model"
                )

                usage_report = summarize_gateway_usage(
                    call_rows,
                    model=config.openai_model,
                    elapsed_seconds=time.monotonic() - started,
                )
                print(usage_report.format_line())
            finally:
                gateway.put_capture_policy(
                    {
                        "mode": previous_capture["mode"],
                        "payload_fields": list(previous_capture.get("payload_fields", [])),
                    }
                )
