"""Isolated lifecycle, capability probing, and trial recording for the MLflow MCP smoke.

This module MUST NOT import ``mlflow`` at import/collection time. Unselected test
collection never installs or imports MLflow, starts subprocesses, reads provider
credentials, or makes paid provider calls.

Pinned external component versions used by managed local provisioning:
- MLflow tracking server + official MCP server: ``mlflow[mcp]==3.5.1``
- External stdio-to-Streamable-HTTP transport proxy: ``mcp-proxy==0.15.0``

Wyrd connects strictly to a Streamable HTTP MCP endpoint and never spawns stdio
MCP processes. When provisioning locally, ``mcp-proxy`` bridges MLflow's stdio
``mlflow mcp run`` server to a local Streamable HTTP endpoint.
"""

from __future__ import annotations

import base64
import hashlib
import importlib
import io
import json
import os
import re
import shutil
import socket
import struct
import subprocess
import tempfile
import time
import zlib
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from types import TracebackType
from typing import Any, Literal, Protocol
from urllib.parse import urlparse

import httpx
from PIL import Image, UnidentifiedImageError

MLFLOW_LIVE_FLAG = "WYRD_SMOKE_MLFLOW_LIVE"
"""Explicit opt-in required to run the live MLflow external-MCP smoke (must be ``"1"``)."""

MLFLOW_TRACKING_URI_ENV = "WYRD_SMOKE_MLFLOW_TRACKING_URI"
"""Optional user-supplied MLflow tracking server URI (preserved untouched on teardown)."""

MLFLOW_MCP_URL_ENV = "WYRD_SMOKE_MLFLOW_MCP_URL"
"""Optional user-supplied Streamable HTTP MCP endpoint URL (preserved untouched on teardown)."""

MLFLOW_PROVISION_ENV = "WYRD_SMOKE_MLFLOW_PROVISION"
"""Set to ``"1"`` to provision pinned local MLflow tracking + Streamable HTTP proxy services."""

OPENAI_API_KEY_ENV = "OPENAI_API_KEY"
"""Operator OpenAI API key environment variable."""

OPENAI_MODEL_OVERRIDE_ENV = "WYRD_SMOKE_OPENAI_MODEL"
"""Optional OpenAI model override; only ``gpt-6-luna`` is accepted for this smoke."""

OPENAI_MODEL_PIN = "gpt-6-luna"
"""Pinned OpenAI model for the MLflow external-MCP live smoke."""

PINNED_MLFLOW_VERSION = "3.5.1"
"""Pinned MLflow version for managed local provisioning."""

PINNED_MLFLOW_SPEC = f"mlflow[mcp]=={PINNED_MLFLOW_VERSION}"
"""Pinned ``uvx`` requirement for MLflow tracking and official MCP server."""

PINNED_MCP_PROXY_VERSION = "0.15.0"
"""Pinned external stdio-to-Streamable-HTTP proxy version."""

PINNED_MCP_PROXY_SPEC = f"mcp-proxy=={PINNED_MCP_PROXY_VERSION}"
"""Pinned ``uvx`` requirement for ``mcp-proxy``."""

MLFLOW_MCP_CARD_NAME = "mlflow"
"""Registered Wyrd ``Mcp`` Card name."""

MLFLOW_MCP_CARD_VERSION = "1.0.0"
"""Registered Wyrd ``Mcp`` Card version."""

MCP_PROTOCOL_VERSION = "2025-03-26"
"""MCP Streamable HTTP protocol version negotiated during capability probing."""

TRIAL_PLOT_FILENAME = "trial_figure.png"
"""Neutral filename for the independent visual-only plot artifact."""

TRIAL_PLOT_ARTIFACT_DIR = "plots"
"""Artifact directory under the MLflow Run where the trial figure is logged."""

TRIAL_PLOT_ARTIFACT_PATH = f"{TRIAL_PLOT_ARTIFACT_DIR}/{TRIAL_PLOT_FILENAME}"
"""Logical artifact path of the trial figure inside the MLflow Run."""

TRIAL_EXPECTED_METRICS: dict[str, float] = {
    "validation_loss": 0.184,
    "accuracy": 0.935,
}
"""Deterministic metrics logged to the MLflow Run and asserted independently."""

TRIAL_EXPECTED_PARAMS: dict[str, str] = {
    "learning_rate": "0.025",
    "batch_size": "32",
}
"""Deterministic parameters logged to the MLflow Run."""

TRIAL_EXPECTED_TALLEST_BAR_POSITION: Literal["middle"] = "middle"
"""Independent visual-only fact: bar 2 (middle) is the tallest bar in the plot."""

TRIAL_EXPECTED_TALLEST_BAR_COLOR: Literal["red"] = "red"
"""Independent visual-only fact: the tallest bar is solid red while flanking bars are blue."""

_EXPERIMENT_RUN_TOKENS = ("experiment", "run", "runs")
_METRIC_TOKENS = ("metric", "metrics", "get_run", "search_run", "search_runs")
_ARTIFACT_FETCH_VERBS = ("get", "read", "download", "fetch", "open", "load", "view")
_ARTIFACT_NOUNS = ("artifact", "plot", "image", "file", "figure", "media")


class MlflowSmokeSetupError(RuntimeError):
    """Raised when live MLflow smoke prerequisites, transport, or capabilities are missing.

    Never includes secret values such as ``OPENAI_API_KEY``.
    """


@dataclass(frozen=True)
class ExternalMlflowTarget:
    """User-supplied MLflow tracking URI and Streamable HTTP MCP endpoint."""

    tracking_uri: str
    mcp_url: str


@dataclass(frozen=True)
class LocalMlflowProvisioning:
    """Marker selecting managed local provisioning of pinned MLflow + MCP proxy."""


MlflowServiceTarget = ExternalMlflowTarget | LocalMlflowProvisioning


@dataclass(frozen=True)
class MlflowSmokeConfig:
    """Validated live configuration for the MLflow external-MCP smoke."""

    openai_api_key: str
    openai_model: str
    target: MlflowServiceTarget

    def __repr__(self) -> str:
        """Redact the OpenAI API key so it never appears in diagnostics or tracebacks."""
        return (
            "MlflowSmokeConfig("
            f"openai_api_key='<redacted>', "
            f"openai_model={self.openai_model!r}, "
            f"target={self.target!r})"
        )


@dataclass(frozen=True)
class MlflowEndpoints:
    """Active MLflow tracking URI and Streamable HTTP MCP URL for one smoke run."""

    tracking_uri: str
    mcp_url: str
    managed: bool
    storage_dir: Path | None = None


@dataclass(frozen=True)
class McpCapabilities:
    """Capabilities verified via Streamable HTTP before spending any provider call."""

    endpoint_url: str
    server_name: str | None
    server_version: str | None
    tool_names: tuple[str, ...]
    experiment_run_tools: tuple[str, ...]
    metric_tools: tuple[str, ...]
    plot_artifact_tools: tuple[str, ...]
    tool_schemas: Mapping[str, Mapping[str, Any]] = field(default_factory=dict)


@dataclass(frozen=True)
class RecordedMlflowTrial:
    """Metadata and independent expected facts for one recorded MLflow Run."""

    experiment_id: str
    experiment_name: str
    run_id: str
    run_name: str
    params: dict[str, str]
    metrics: dict[str, float]
    artifact_path: str
    plot_sha256: str
    expected_tallest_bar_position: Literal["middle"] = TRIAL_EXPECTED_TALLEST_BAR_POSITION
    expected_tallest_bar_color: Literal["red"] = TRIAL_EXPECTED_TALLEST_BAR_COLOR


@dataclass(frozen=True)
class UsageReport:
    """Bounded provider usage and elapsed time emitted by the live MLflow smoke."""

    model: str
    requests: int
    input_tokens: int
    output_tokens: int
    reasoning_tokens: int
    elapsed_seconds: float

    def format_line(self) -> str:
        """Format one compact single-line usage summary."""
        return (
            f"mlflow-smoke usage: model={self.model} requests={self.requests} "
            f"input_tokens={self.input_tokens} output_tokens={self.output_tokens} "
            f"reasoning_tokens={self.reasoning_tokens} elapsed={self.elapsed_seconds:.2f}s"
        )


class ManagedProcess(Protocol):
    """Minimal subprocess protocol used by ``MlflowServiceLifecycle`` for clean teardown."""

    def poll(self) -> int | None: ...
    def terminate(self) -> None: ...
    def kill(self) -> None: ...
    def wait(self, timeout: float | None = None) -> int: ...


ProcessSpawner = Callable[[Sequence[str], Mapping[str, str]], ManagedProcess]
ReadinessCheck = Callable[[str, ManagedProcess, float], None]


def is_mlflow_live_enabled(env: Mapping[str, str] | None = None) -> bool:
    """Return ``True`` only when the dedicated MLflow-live opt-in flag is ``"1"``.

    Neither ``WYRD_SMOKE_LIVE=1`` nor ``OPENAI_API_KEY`` activates this lane.
    """
    source = os.environ if env is None else env
    return source.get(MLFLOW_LIVE_FLAG) == "1"


def resolve_openai_model(env: Mapping[str, str] | None = None) -> str:
    """Return ``gpt-6-luna`` or fail setup if a more expensive or different model is requested."""
    source = os.environ if env is None else env
    override = (source.get(OPENAI_MODEL_OVERRIDE_ENV) or "").strip()
    if not override or override == OPENAI_MODEL_PIN:
        return OPENAI_MODEL_PIN
    raise MlflowSmokeSetupError(
        f"MLflow live smoke pins {OPENAI_MODEL_PIN!r} only; "
        f"refusing {OPENAI_MODEL_OVERRIDE_ENV}={override!r}"
    )


def resolve_openai_api_key(env: Mapping[str, str] | None = None) -> str:
    """Return the operator's ``OPENAI_API_KEY`` or raise ``MlflowSmokeSetupError``."""
    source = os.environ if env is None else env
    key = (source.get(OPENAI_API_KEY_ENV) or "").strip()
    if not key:
        raise MlflowSmokeSetupError(
            f"MLflow live smoke requires {OPENAI_API_KEY_ENV} to be set when {MLFLOW_LIVE_FLAG}=1"
        )
    return key


def validate_streamable_http_url(url: str) -> str:
    """Validate that ``url`` is an ``http://`` or ``https://`` Streamable HTTP endpoint."""
    cleaned = url.strip()
    parsed = urlparse(cleaned)
    if parsed.scheme not in {"http", "https"} or not parsed.netloc:
        raise MlflowSmokeSetupError(
            f"Incompatible MCP transport {url!r}: Wyrd connects only to Streamable HTTP "
            "(http:// or https://) endpoints and never spawns stdio MCP processes."
        )
    return cleaned


def load_mlflow_smoke_config(env: Mapping[str, str] | None = None) -> MlflowSmokeConfig:
    """Validate all environment settings for the live MLflow external-MCP smoke."""
    source = os.environ if env is None else env
    api_key = resolve_openai_api_key(source)
    model = resolve_openai_model(source)
    tracking_uri = (source.get(MLFLOW_TRACKING_URI_ENV) or "").strip() or None
    mcp_url_raw = (source.get(MLFLOW_MCP_URL_ENV) or "").strip() or None
    provision_local = source.get(MLFLOW_PROVISION_ENV) == "1"

    if tracking_uri and mcp_url_raw:
        mcp_url = validate_streamable_http_url(mcp_url_raw)
        return MlflowSmokeConfig(
            openai_api_key=api_key,
            openai_model=model,
            target=ExternalMlflowTarget(tracking_uri=tracking_uri, mcp_url=mcp_url),
        )

    if tracking_uri or mcp_url_raw:
        missing = MLFLOW_MCP_URL_ENV if tracking_uri else MLFLOW_TRACKING_URI_ENV
        raise MlflowSmokeSetupError(
            f"Incomplete external MLflow configuration: set both {MLFLOW_TRACKING_URI_ENV} "
            f"and {MLFLOW_MCP_URL_ENV} (missing {missing}), or unset both and set "
            f"{MLFLOW_PROVISION_ENV}=1 for managed local provisioning."
        )

    if provision_local:
        return MlflowSmokeConfig(
            openai_api_key=api_key,
            openai_model=model,
            target=LocalMlflowProvisioning(),
        )

    raise MlflowSmokeSetupError(
        f"MLflow live smoke requires either user-supplied {MLFLOW_TRACKING_URI_ENV} + "
        f"{MLFLOW_MCP_URL_ENV}, or {MLFLOW_PROVISION_ENV}=1 to start pinned local services "
        f"({PINNED_MLFLOW_SPEC} + {PINNED_MCP_PROXY_SPEC})."
    )


def _decode_jsonrpc_response(
    response: httpx.Response, endpoint_url: str, method: str
) -> dict[str, Any]:
    """Decode one JSON-RPC response from either ``application/json`` or ``text/event-stream``."""
    content_type = response.headers.get("content-type", "").lower()
    if "application/json" in content_type:
        try:
            payload = response.json()
        except ValueError as exc:
            raise MlflowSmokeSetupError(
                f"Streamable HTTP MCP endpoint {endpoint_url} returned invalid JSON for {method}"
            ) from exc
        if not isinstance(payload, dict):
            raise MlflowSmokeSetupError(
                f"Streamable HTTP MCP endpoint {endpoint_url} returned non-object JSON for {method}"
            )
        return payload

    if "text/event-stream" in content_type:
        for line in response.text.splitlines():
            stripped = line.strip()
            if not stripped.startswith("data:"):
                continue
            raw = stripped[5:].strip()
            if not raw:
                continue
            try:
                candidate = json.loads(raw)
            except ValueError:
                continue
            if isinstance(candidate, dict) and ("result" in candidate or "error" in candidate):
                return candidate
        raise MlflowSmokeSetupError(
            f"Streamable HTTP MCP endpoint {endpoint_url} returned an SSE stream without a "
            f"JSON-RPC result for {method}"
        )

    raise MlflowSmokeSetupError(
        f"Incompatible MCP transport at {endpoint_url}: expected application/json or "
        f"text/event-stream for {method}, got {content_type or 'unknown content-type'!r} "
        f"(HTTP {response.status_code}). Do not point {MLFLOW_MCP_URL_ENV} at the MLflow "
        "tracking UI."
    )


def _tool_text(tool: Mapping[str, Any]) -> str:
    """Lower-cased name + description text used to classify discovered MCP tools."""
    name = str(tool.get("name") or "").lower()
    description = str(tool.get("description") or "").lower()
    return f"{name} {description}"


def _is_plot_artifact_content_tool(tool: Mapping[str, Any]) -> bool:
    """True when an MCP tool retrieves artifact/plot content rather than only listing metadata."""
    name = str(tool.get("name") or "").lower()
    text = _tool_text(tool)
    if name.startswith("list_") or name.endswith("_list"):
        return False
    has_noun = any(noun in text for noun in _ARTIFACT_NOUNS)
    has_verb = any(verb in name for verb in _ARTIFACT_FETCH_VERBS) or any(
        verb in text for verb in ("download", "retrieve", "read artifact", "get artifact", "image")
    )
    return has_noun and has_verb


_DATA_IMAGE_RE = re.compile(r"data:image/[a-zA-Z0-9.+-]+;base64,([A-Za-z0-9+/=\s]+)")


def _open_mcp_session(
    client: httpx.Client,
    endpoint_url: str,
) -> tuple[dict[str, str], dict[str, Any]]:
    """Perform Streamable HTTP ``initialize`` and ``notifications/initialized`` handshake."""
    headers = {
        "Content-Type": "application/json",
        "Accept": "application/json, text/event-stream",
    }
    init_body = {
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "wyrd-mlflow-smoke-probe", "version": "1.0.0"},
        },
    }
    init_resp = client.post(endpoint_url, headers=headers, json=init_body)
    if init_resp.status_code < 200 or init_resp.status_code >= 300:
        raise MlflowSmokeSetupError(
            f"Streamable HTTP MCP initialize failed at {endpoint_url}: HTTP {init_resp.status_code}"
        )
    init_payload = _decode_jsonrpc_response(init_resp, endpoint_url, "initialize")
    if "error" in init_payload:
        raise MlflowSmokeSetupError(
            f"Streamable HTTP MCP initialize returned error at {endpoint_url}: "
            f"{init_payload['error']}"
        )
    session_id = init_resp.headers.get("mcp-session-id")
    session_headers = dict(headers)
    if session_id:
        session_headers["Mcp-Session-Id"] = session_id

    # Best-effort MCP initialized notification (202/204/200 are all valid).
    client.post(
        endpoint_url,
        headers=session_headers,
        json={"jsonrpc": "2.0", "method": "notifications/initialized"},
    )
    return session_headers, init_payload


def _call_mcp_tool(
    client: httpx.Client,
    endpoint_url: str,
    session_headers: Mapping[str, str],
    *,
    req_id: int,
    tool_name: str,
    arguments: Mapping[str, Any],
) -> dict[str, Any]:
    """Invoke one MCP tool via Streamable HTTP ``tools/call`` and return its JSON-RPC payload."""
    resp = client.post(
        endpoint_url,
        headers=dict(session_headers),
        json={
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "tools/call",
            "params": {"name": tool_name, "arguments": dict(arguments)},
        },
    )
    if resp.status_code < 200 or resp.status_code >= 300:
        raise MlflowSmokeSetupError(
            f"Streamable HTTP MCP tools/call({tool_name}) failed at {endpoint_url}: "
            f"HTTP {resp.status_code}"
        )
    return _decode_jsonrpc_response(resp, endpoint_url, f"tools/call({tool_name})")


def probe_streamable_http_capabilities(
    mcp_url: str,
    *,
    timeout_seconds: float = 15.0,
) -> McpCapabilities:
    """Verify Streamable HTTP transport and required MLflow experiment/metric/plot tools.

    Runs strictly over HTTP (``initialize`` -> ``notifications/initialized`` -> ``tools/list``)
    before any provider call is made. Raises ``MlflowSmokeSetupError`` on unreachable
    endpoints, non-MCP responses, or missing required capabilities.
    """
    endpoint_url = validate_streamable_http_url(mcp_url)

    try:
        with httpx.Client(timeout=timeout_seconds) as client:
            session_headers, init_payload = _open_mcp_session(client, endpoint_url)

            list_resp = client.post(
                endpoint_url,
                headers=session_headers,
                json={"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
            )
            if list_resp.status_code < 200 or list_resp.status_code >= 300:
                raise MlflowSmokeSetupError(
                    f"Streamable HTTP MCP tools/list failed at {endpoint_url}: "
                    f"HTTP {list_resp.status_code}"
                )
            list_payload = _decode_jsonrpc_response(list_resp, endpoint_url, "tools/list")
            if "error" in list_payload:
                raise MlflowSmokeSetupError(
                    f"Streamable HTTP MCP tools/list returned error at {endpoint_url}: "
                    f"{list_payload['error']}"
                )
    except httpx.HTTPError as exc:
        raise MlflowSmokeSetupError(
            f"Unable to reach Streamable HTTP MCP endpoint {endpoint_url}: {exc}"
        ) from exc

    init_result = init_payload.get("result")
    server_info = init_result.get("serverInfo", {}) if isinstance(init_result, dict) else {}
    server_name = server_info.get("name") if isinstance(server_info, dict) else None
    server_version = server_info.get("version") if isinstance(server_info, dict) else None

    list_result = list_payload.get("result")
    raw_tools = list_result.get("tools") if isinstance(list_result, dict) else None
    if not isinstance(raw_tools, list) or not raw_tools:
        raise MlflowSmokeSetupError(
            f"Streamable HTTP MCP endpoint {endpoint_url} exposed no tools from tools/list."
        )

    tools = [
        item for item in raw_tools if isinstance(item, dict) and isinstance(item.get("name"), str)
    ]
    tool_names = tuple(str(tool["name"]) for tool in tools)
    tool_schemas: dict[str, Mapping[str, Any]] = {
        str(tool["name"]): tool["inputSchema"]
        for tool in tools
        if isinstance(tool.get("inputSchema"), Mapping)
    }
    experiment_run_tools = tuple(
        str(tool["name"])
        for tool in tools
        if any(token in _tool_text(tool) for token in _EXPERIMENT_RUN_TOKENS)
    )
    metric_tools = tuple(
        str(tool["name"])
        for tool in tools
        if any(token in _tool_text(tool) for token in _METRIC_TOKENS)
    )
    plot_artifact_tools = tuple(
        str(tool["name"]) for tool in tools if _is_plot_artifact_content_tool(tool)
    )

    missing: list[str] = []
    if not experiment_run_tools:
        missing.append("experiment/Run query tools")
    if not metric_tools:
        missing.append("metric query tools")
    if not plot_artifact_tools:
        missing.append(
            "usable plot/artifact content retrieval tools (metadata listing alone is insufficient)"
        )

    if missing:
        raise MlflowSmokeSetupError(
            f"Streamable HTTP MCP endpoint {endpoint_url} is missing required MLflow smoke "
            f"capabilities: {', '.join(missing)}. Discovered tools: {list(tool_names)}"
        )

    return McpCapabilities(
        endpoint_url=endpoint_url,
        server_name=str(server_name) if server_name is not None else None,
        server_version=str(server_version) if server_version is not None else None,
        tool_names=tool_names,
        experiment_run_tools=experiment_run_tools,
        metric_tools=metric_tools,
        plot_artifact_tools=plot_artifact_tools,
        tool_schemas=tool_schemas,
    )


def _validate_image_bytes(raw: bytes) -> bool:
    """Return ``True`` when ``raw`` decodes as a valid image with positive dimensions."""
    if not raw:
        return False
    try:
        with Image.open(io.BytesIO(raw)) as img:
            img.load()
            return img.width > 0 and img.height > 0
    except (UnidentifiedImageError, OSError, ValueError):
        return False


def _decode_base64_image(encoded: str) -> bytes | None:
    """Decode base64 image data and return the bytes only when they form a valid image."""
    try:
        raw = base64.b64decode(encoded.strip(), validate=False)
    except ValueError:
        return None
    return raw if _validate_image_bytes(raw) else None


def _try_fetch_image_reference(ref: str, *, client: httpx.Client) -> bytes | None:
    """Resolve a data URI, local file path, or HTTP(S) URL to valid image bytes if possible."""
    text = ref.strip()
    if not text:
        return None

    data_match = _DATA_IMAGE_RE.search(text)
    if data_match is not None:
        return _decode_base64_image(data_match.group(1))

    parsed = urlparse(text)
    if parsed.scheme in {"http", "https"} and parsed.netloc:
        try:
            resp = client.get(text)
        except httpx.HTTPError:
            return None
        if 200 <= resp.status_code < 300 and _validate_image_bytes(resp.content):
            return resp.content
        return None

    if parsed.scheme == "file" and parsed.path:
        candidate_path = Path(parsed.path)
    elif "\n" not in text and len(text) <= 512 and ("/" in text or "\\" in text):
        candidate_path = Path(text)
    else:
        return None

    try:
        if candidate_path.is_file():
            raw = candidate_path.read_bytes()
            if _validate_image_bytes(raw):
                return raw
    except OSError:
        return None
    return None


def _extract_image_from_mapping(obj: Mapping[str, Any], *, client: httpx.Client) -> bytes | None:
    """Inspect a JSON object for inline image bytes or a fetchable image path/URL."""
    for b64_key in ("data", "blob", "image_base64", "content_base64"):
        raw_val = obj.get(b64_key)
        if isinstance(raw_val, str):
            mime = str(obj.get("mimeType") or obj.get("mime_type") or "").lower()
            if not mime or mime.startswith("image/"):
                decoded = _decode_base64_image(raw_val)
                if decoded is not None:
                    return decoded
    for ref_key in ("download_url", "url", "uri", "local_path", "file_path", "path"):
        ref_val = obj.get(ref_key)
        if isinstance(ref_val, str):
            fetched = _try_fetch_image_reference(ref_val, client=client)
            if fetched is not None:
                return fetched
    return None


def _extract_usable_plot_bytes(result: Mapping[str, Any], *, client: httpx.Client) -> bytes | None:
    """Extract valid plot/image bytes from an MCP ``tools/call`` result, rejecting metadata-only."""
    content = result.get("content")
    if isinstance(content, list):
        for block in content:
            if not isinstance(block, Mapping):
                continue
            block_type = str(block.get("type") or "").lower()
            if block_type == "image":
                mime = str(block.get("mimeType") or block.get("mime_type") or "").lower()
                data = block.get("data")
                if mime.startswith("image/") and isinstance(data, str):
                    decoded = _decode_base64_image(data)
                    if decoded is not None:
                        return decoded
            elif block_type == "resource":
                resource = block.get("resource")
                if isinstance(resource, Mapping):
                    extracted = _extract_image_from_mapping(resource, client=client)
                    if extracted is not None:
                        return extracted
            elif block_type == "text":
                text = block.get("text")
                if not isinstance(text, str):
                    continue
                direct = _try_fetch_image_reference(text, client=client)
                if direct is not None:
                    return direct
                stripped = text.strip()
                if stripped.startswith("{") and stripped.endswith("}"):
                    try:
                        parsed = json.loads(stripped)
                    except ValueError:
                        parsed = None
                    if isinstance(parsed, Mapping):
                        extracted = _extract_image_from_mapping(parsed, client=client)
                        if extracted is not None:
                            return extracted

    structured = result.get("structuredContent")
    if isinstance(structured, Mapping):
        return _extract_image_from_mapping(structured, client=client)
    return None


def _build_experiment_run_tool_args(
    tool_name: str,
    schema: Mapping[str, Any],
    trial: RecordedMlflowTrial,
) -> dict[str, Any]:
    """Build ``tools/call`` arguments for an experiment/run MCP tool using its schema."""
    props = schema.get("properties") if isinstance(schema.get("properties"), Mapping) else {}
    if props:
        args: dict[str, Any] = {}
        for key in props:
            lower = str(key).lower()
            if lower in {"run_id", "run_uuid"}:
                args[str(key)] = trial.run_id
            elif lower == "experiment_id":
                args[str(key)] = trial.experiment_id
            elif lower == "experiment_ids":
                args[str(key)] = [trial.experiment_id]
            elif lower in {"experiment_name", "name"}:
                args[str(key)] = trial.experiment_name
            elif lower in {"filter", "filter_string"}:
                args[str(key)] = ""
        if args:
            return args

    lower_name = tool_name.lower()
    if "search_run" in lower_name:
        return {"experiment_ids": [trial.experiment_id]}
    if "experiment" in lower_name and "run" not in lower_name:
        return {"experiment_id": trial.experiment_id}
    return {"run_id": trial.run_id}


def _build_plot_artifact_tool_args(
    schema: Mapping[str, Any],
    trial: RecordedMlflowTrial,
) -> dict[str, Any]:
    """Build ``tools/call`` arguments for a plot/artifact retrieval MCP tool using its schema."""
    props = schema.get("properties") if isinstance(schema.get("properties"), Mapping) else {}
    if props:
        args: dict[str, Any] = {}
        for key in props:
            lower = str(key).lower()
            if lower in {"run_id", "run_uuid"}:
                args[str(key)] = trial.run_id
            elif lower in {"path", "artifact_path", "file_path", "filename"}:
                args[str(key)] = trial.artifact_path
            elif lower in {"artifact_uri", "uri"}:
                args[str(key)] = f"runs:/{trial.run_id}/{trial.artifact_path}"
            elif lower == "experiment_id":
                args[str(key)] = trial.experiment_id
        if args:
            return args
    return {"run_id": trial.run_id, "path": trial.artifact_path}


def verify_streamable_http_trial_retrieval(
    capabilities: McpCapabilities,
    trial: RecordedMlflowTrial,
    *,
    timeout_seconds: float = 15.0,
) -> bytes:
    """Verify live MCP retrieval of the recorded trial run and usable plot bytes.

    Runs over Streamable HTTP ``tools/call`` after recording the trial and BEFORE any
    Wyrd ``observe.submit`` or provider call. Raises ``MlflowSmokeSetupError`` if the
    discovered experiment/run tool cannot inspect the recorded trial or if the discovered
    plot/artifact tool returns metadata-only, an error, or unusable non-image content.
    """
    endpoint_url = validate_streamable_http_url(capabilities.endpoint_url)
    req_id = 10

    try:
        with httpx.Client(timeout=timeout_seconds) as client:
            session_headers, _ = _open_mcp_session(client, endpoint_url)

            # 1. Verify at least one experiment/run tool can retrieve the recorded trial.
            ordered_run_tools = sorted(
                capabilities.experiment_run_tools,
                key=lambda name: (0 if "get_run" in name.lower() else 1, name),
            )
            run_errors: list[str] = []
            run_verified = False
            for tool_name in ordered_run_tools:
                req_id += 1
                schema = capabilities.tool_schemas.get(tool_name, {})
                args = _build_experiment_run_tool_args(tool_name, schema, trial)
                payload = _call_mcp_tool(
                    client,
                    endpoint_url,
                    session_headers,
                    req_id=req_id,
                    tool_name=tool_name,
                    arguments=args,
                )
                if "error" in payload:
                    run_errors.append(f"{tool_name}: JSON-RPC error {payload['error']}")
                    continue
                result = payload.get("result")
                if not isinstance(result, Mapping) or result.get("isError") is True:
                    run_errors.append(f"{tool_name}: tool returned error {result!r}")
                    continue
                serialized = json.dumps(result)
                if (
                    trial.run_id in serialized
                    or trial.experiment_id in serialized
                    or trial.experiment_name in serialized
                ):
                    run_verified = True
                    break
                run_errors.append(
                    f"{tool_name}: response did not reference recorded run {trial.run_id!r} "
                    f"or experiment {trial.experiment_id!r}"
                )

            if not run_verified:
                raise MlflowSmokeSetupError(
                    f"Streamable HTTP MCP endpoint {endpoint_url} failed live experiment/run "
                    f"retrieval preflight for recorded run {trial.run_id!r}: "
                    + "; ".join(run_errors)
                )

            # 2. Verify at least one plot/artifact tool returns usable image/plot bytes.
            plot_errors: list[str] = []
            for tool_name in capabilities.plot_artifact_tools:
                req_id += 1
                schema = capabilities.tool_schemas.get(tool_name, {})
                args = _build_plot_artifact_tool_args(schema, trial)
                payload = _call_mcp_tool(
                    client,
                    endpoint_url,
                    session_headers,
                    req_id=req_id,
                    tool_name=tool_name,
                    arguments=args,
                )
                if "error" in payload:
                    plot_errors.append(f"{tool_name}: JSON-RPC error {payload['error']}")
                    continue
                result = payload.get("result")
                if not isinstance(result, Mapping) or result.get("isError") is True:
                    plot_errors.append(f"{tool_name}: tool returned error {result!r}")
                    continue
                plot_bytes = _extract_usable_plot_bytes(result, client=client)
                if plot_bytes is not None:
                    return plot_bytes
                plot_errors.append(
                    f"{tool_name}: returned metadata-only or non-image content without usable "
                    "plot bytes"
                )

            raise MlflowSmokeSetupError(
                f"Streamable HTTP MCP endpoint {endpoint_url} failed live plot/artifact "
                f"retrieval preflight for {trial.artifact_path!r} (run {trial.run_id!r}): "
                + "; ".join(plot_errors)
            )
    except httpx.HTTPError as exc:
        raise MlflowSmokeSetupError(
            f"Streamable HTTP MCP endpoint {endpoint_url} failed during live trial retrieval "
            f"preflight: {exc}"
        ) from exc


def _reserve_loopback_port() -> int:
    """Allocate one free ephemeral TCP port on ``127.0.0.1``."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def _default_spawner(command: Sequence[str], env: Mapping[str, str]) -> ManagedProcess:
    """Spawn one isolated background child process with piped output."""
    return subprocess.Popen(
        list(command),
        env=dict(env),
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )


def _wait_http_ready(url: str, process: ManagedProcess, timeout_seconds: float) -> None:
    """Poll ``url`` until it responds or fail early if ``process`` exits."""
    deadline = time.monotonic() + timeout_seconds
    last_error: str = "no response"
    while time.monotonic() < deadline:
        exit_code = process.poll()
        if exit_code is not None:
            raise MlflowSmokeSetupError(
                f"Managed service exited early (code {exit_code}) before {url} became ready"
            )
        try:
            response = httpx.get(url, timeout=2.0)
            if response.status_code < 500:
                return
            last_error = f"HTTP {response.status_code}"
        except httpx.HTTPError as exc:
            last_error = str(exc)
        time.sleep(0.25)
    raise MlflowSmokeSetupError(
        f"Timed out after {timeout_seconds:.1f}s waiting for managed service at {url} ({last_error})"
    )


def _stop_process(process: ManagedProcess) -> None:
    """Terminate and reap one managed process, closing any attached pipes."""
    try:
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=5.0)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5.0)
    finally:
        for stream_name in ("stdin", "stdout", "stderr"):
            stream = getattr(process, stream_name, None)
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass


class MlflowServiceLifecycle:
    """Context manager for either user-supplied or managed local MLflow + MCP services.

    - External mode: yields user-supplied ``tracking_uri`` and ``mcp_url`` and leaves
      external services untouched on exit.
    - Managed mode: creates an isolated temp directory for SQLite metadata and artifacts,
      launches pinned ``mlflow server`` and pinned ``mcp-proxy`` wrapping ``mlflow mcp run``,
      and tears down every spawned process and temp directory in ``__exit__`` even on error.
    """

    def __init__(
        self,
        config: MlflowSmokeConfig,
        *,
        startup_timeout_seconds: float = 45.0,
        spawner: ProcessSpawner | None = None,
        readiness_check: ReadinessCheck | None = None,
        temp_root: Path | None = None,
    ) -> None:
        self._config = config
        self._startup_timeout_seconds = startup_timeout_seconds
        self._spawner = spawner or _default_spawner
        self._readiness_check = readiness_check or _wait_http_ready
        self._temp_root = temp_root
        self._processes: list[ManagedProcess] = []
        self._storage_dir: Path | None = None

    def __enter__(self) -> MlflowEndpoints:
        if isinstance(self._config.target, ExternalMlflowTarget):
            return MlflowEndpoints(
                tracking_uri=self._config.target.tracking_uri,
                mcp_url=self._config.target.mcp_url,
                managed=False,
                storage_dir=None,
            )

        if self._spawner is _default_spawner and shutil.which("uvx") is None:
            raise MlflowSmokeSetupError(
                "Managed local MLflow provisioning requires `uvx` on PATH "
                f"to launch {PINNED_MLFLOW_SPEC} and {PINNED_MCP_PROXY_SPEC}."
            )

        storage_dir = Path(
            tempfile.mkdtemp(
                prefix="wyrd-mlflow-smoke-",
                dir=str(self._temp_root) if self._temp_root is not None else None,
            )
        )
        self._storage_dir = storage_dir
        try:
            artifact_root = storage_dir / "artifacts"
            artifact_root.mkdir(parents=True, exist_ok=True)
            db_path = storage_dir / "mlflow.db"

            tracking_port = _reserve_loopback_port()
            mcp_port = _reserve_loopback_port()
            tracking_uri = f"http://127.0.0.1:{tracking_port}"
            mcp_url = f"http://127.0.0.1:{mcp_port}/mcp"

            base_env = dict(os.environ)
            tracking_cmd = [
                "uvx",
                "--from",
                PINNED_MLFLOW_SPEC,
                "mlflow",
                "server",
                "--host",
                "127.0.0.1",
                "--port",
                str(tracking_port),
                "--backend-store-uri",
                f"sqlite:///{db_path}",
                "--default-artifact-root",
                str(artifact_root),
            ]
            tracking_proc = self._spawner(tracking_cmd, base_env)
            self._processes.append(tracking_proc)
            self._readiness_check(
                f"{tracking_uri}/health",
                tracking_proc,
                self._startup_timeout_seconds,
            )

            proxy_env = dict(base_env)
            proxy_env["MLFLOW_TRACKING_URI"] = tracking_uri
            proxy_cmd = [
                "uvx",
                "--from",
                PINNED_MCP_PROXY_SPEC,
                "mcp-proxy",
                "--transport",
                "streamable-http",
                "--host",
                "127.0.0.1",
                "--port",
                str(mcp_port),
                "--pass-environment",
                "--",
                "uvx",
                "--from",
                PINNED_MLFLOW_SPEC,
                "mlflow",
                "mcp",
                "run",
            ]
            proxy_proc = self._spawner(proxy_cmd, proxy_env)
            self._processes.append(proxy_proc)
            self._readiness_check(
                mcp_url,
                proxy_proc,
                self._startup_timeout_seconds,
            )

            return MlflowEndpoints(
                tracking_uri=tracking_uri,
                mcp_url=mcp_url,
                managed=True,
                storage_dir=storage_dir,
            )
        except BaseException:
            self.close()
            raise

    def close(self) -> None:
        """Stop every managed process and delete the isolated storage directory."""
        while self._processes:
            proc = self._processes.pop()
            _stop_process(proc)
        if self._storage_dir is not None:
            shutil.rmtree(self._storage_dir, ignore_errors=True)
            self._storage_dir = None

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        self.close()


def _png_chunk(chunk_type: bytes, data: bytes) -> bytes:
    """Encode one PNG chunk with length and CRC32."""
    body = chunk_type + data
    return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body) & 0xFFFFFFFF)


def build_trial_plot_png(width: int = 240, height: int = 160) -> bytes:
    """Build a crisp RGB PNG bar chart carrying an independent visual-only fact.

    Draws three vertical bars on a white background with a black baseline:
    - Left bar (bar 1): short blue bar
    - Middle bar (bar 2): tall red bar (unmistakably the tallest)
    - Right bar (bar 3): short blue bar

    Contains no text chunks or metadata leaking the answer.
    """
    white = (255, 255, 255)
    black = (20, 20, 20)
    blue = (30, 90, 220)
    red = (220, 35, 35)
    grid = (225, 225, 225)

    baseline_y = height - 20
    # (x_start, x_end, bar_height, rgb_color)
    bars = [
        (30, 70, 35, blue),
        (100, 140, 115, red),
        (170, 210, 48, blue),
    ]

    rows: list[bytes] = []
    for y in range(height):
        row = bytearray([0])  # PNG filter type 0 (None)
        for x in range(width):
            color = white
            if y == baseline_y and 16 <= x <= width - 16:
                color = black
            elif (
                y in (baseline_y - 40, baseline_y - 80, baseline_y - 120) and 16 <= x <= width - 16
            ):
                color = grid
            for x0, x1, bar_h, bar_rgb in bars:
                if x0 <= x <= x1 and (baseline_y - bar_h) <= y < baseline_y:
                    color = bar_rgb
                    break
            row.extend(color)
        rows.append(bytes(row))

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    idat = zlib.compress(b"".join(rows), level=9)
    return (
        b"\x89PNG\r\n\x1a\n"
        + _png_chunk(b"IHDR", ihdr)
        + _png_chunk(b"IDAT", idat)
        + _png_chunk(b"IEND", b"")
    )


def record_mlflow_trial(
    tracking_uri: str,
    *,
    experiment_name: str | None = None,
    run_name: str = "trial-alpha-01",
) -> RecordedMlflowTrial:
    """Lazily import MLflow's Python SDK and record one completed experiment Run with a plot.

    Imports ``mlflow`` strictly inside this function so unselected test collection never
    requires or imports MLflow.
    """
    try:
        mlflow = importlib.import_module("mlflow")
    except ImportError as exc:
        raise MlflowSmokeSetupError(
            f"MLflow live smoke requires the `mlflow` Python package ({PINNED_MLFLOW_SPEC}) "
            "in the test environment to record the trial Run."
        ) from exc

    exp_name = experiment_name or f"wyrd-smoke-mlflow-{int(time.time())}"
    plot_bytes = build_trial_plot_png()
    plot_sha256 = hashlib.sha256(plot_bytes).hexdigest()

    mlflow.set_tracking_uri(tracking_uri)
    experiment_id = str(mlflow.set_experiment(exp_name).experiment_id)

    tmp_dir = Path(tempfile.mkdtemp(prefix="wyrd-mlflow-plot-"))
    try:
        plot_file = tmp_dir / TRIAL_PLOT_FILENAME
        plot_file.write_bytes(plot_bytes)

        with mlflow.start_run(run_name=run_name) as active_run:
            run_id = str(active_run.info.run_id)
            mlflow.log_params(dict(TRIAL_EXPECTED_PARAMS))
            for metric_name, metric_value in TRIAL_EXPECTED_METRICS.items():
                mlflow.log_metric(metric_name, metric_value, step=1)
            mlflow.log_artifact(str(plot_file), artifact_path=TRIAL_PLOT_ARTIFACT_DIR)
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)

    return RecordedMlflowTrial(
        experiment_id=experiment_id,
        experiment_name=exp_name,
        run_id=run_id,
        run_name=run_name,
        params=dict(TRIAL_EXPECTED_PARAMS),
        metrics=dict(TRIAL_EXPECTED_METRICS),
        artifact_path=TRIAL_PLOT_ARTIFACT_PATH,
        plot_sha256=plot_sha256,
    )


def summarize_gateway_usage(
    call_rows: Sequence[Mapping[str, Any]],
    *,
    model: str,
    elapsed_seconds: float,
) -> UsageReport:
    """Aggregate requests, input/output/reasoning tokens, and elapsed time from Bifrost calls."""
    input_tokens = 0
    output_tokens = 0
    reasoning_tokens = 0
    for row in call_rows:
        for entry in row.get("usage") or []:
            dimension = str(entry.get("dimension") or "")
            raw_qty = entry.get("quantity")
            if raw_qty is None:
                continue
            try:
                qty = int(float(str(raw_qty)))
            except ValueError:
                continue
            if dimension == "input_tokens":
                input_tokens += qty
            elif dimension == "output_tokens":
                output_tokens += qty
            elif dimension == "reasoning_tokens":
                reasoning_tokens += qty
    return UsageReport(
        model=model,
        requests=len(call_rows),
        input_tokens=input_tokens,
        output_tokens=output_tokens,
        reasoning_tokens=reasoning_tokens,
        elapsed_seconds=elapsed_seconds,
    )
