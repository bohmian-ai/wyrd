"""Shared fixtures, mode selection, and native Responses mock for Experiment review smoke tests.

Provides:
- Checked-in plot PNG and CSV table fixtures under ``fixtures/experiment/`` for an older
  decoy Run and a latest target Run at identical logical paths.
- Explicit, narrow mode selection (``WYRD_SMOKE_EXPERIMENT_LIVE=1``) isolated from
  ``WYRD_SMOKE_LIVE`` and pinned to OpenAI ``gpt-6-luna``.
- A self-contained loopback OpenAI Responses mock that drives the compact hosted tool
  discovery path (``wyrd_search_tools`` -> ``wyrd_describe_tool`` -> ``wyrd_tool``) and
  inspects real delivered PNG bytes/dimensions/digest and table cells before returning a
  structured Verdict.
- The shared public SDK journey runner (record -> flush -> ``observe.submit`` -> wait ->
  verify citations, tool records, Bifrost artifacts/objects agreement, and gateway usage).
"""

from __future__ import annotations

import base64
import hashlib
import json
import os
import re
import struct
import threading
import time
from collections.abc import Callable, Generator, Mapping, Sequence
from contextlib import contextmanager, nullcontext
from dataclasses import dataclass, field
from datetime import datetime
from decimal import Decimal
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Literal, TypeVar

from pydantic import BaseModel, ConfigDict
from wyrd import WyrdError
from wyrd.bifrost import Bifrost
from wyrd.cards import CardRef
from wyrd.client import WyrdClient
from wyrd.experiment import get_run, list_artifacts, search_runs, start_run
from wyrd.gateway_admin import Gateway, GatewayCapturePolicyWrite, ProviderDeployment
from wyrd.prompt import Prompt, ResponseFormat
from wyrd.state import WyrdState
from wyrd.testing import WyrdTestServer, cli
from wyrd.verify import (
    Agent,
    AgentRunConfig,
    Check,
    Execution,
    ExecutionRoute,
    Requirement,
    Service,
    Verifier,
)

from ..upstream import Delivery

EXPERIMENT_LIVE_MODE = "WYRD_SMOKE_EXPERIMENT_LIVE"
"""Set to ``1`` to run the Experiment review journey against live OpenAI ``gpt-6-luna``."""

EXPERIMENT_LIVE_MODEL = "gpt-6-luna"
"""The only model permitted for the Experiment review live smoke."""

MODEL_OVERRIDE_VARS: tuple[str, ...] = (
    "WYRD_SMOKE_OPENAI_MODEL",
    "WYRD_SMOKE_EXPERIMENT_MODEL",
)
"""Environment variables checked for disallowed model overrides in Experiment live mode."""

COMPACT_DISCOVERY_CONTROLS: tuple[str, ...] = (
    "wyrd_describe_tool",
    "wyrd_search_tools",
    "wyrd_tool",
)
"""The exact three compact hosted tool controls expected in initial provider requests."""

REQUIRED_REVIEW_TOOLS: tuple[str, ...] = (
    "code.run",
    "experiments.search_runs",
    "experiments.list_artifacts",
    "cards.list",
    "artifacts.list_files",
    "artifacts.download",
    "artifacts.open",
)
"""The minimal read-only Experiment and Artifact tools bound to the review Agent."""

FIXTURES_DIR = Path(__file__).parent / "fixtures" / "experiment"
PLOT_LOGICAL_PATH = "plots/region_bars.png"
TABLE_LOGICAL_PATH = "tables/segment_counts.csv"
TABLE_TARGET_SEGMENT = "pine"
WORK_PLOT_DESTINATION = "/work/plot.png"

WAIT_SECONDS = 120.0
VISIBLE_SECONDS = 30.0


@dataclass(frozen=True)
class TrialExpectation:
    """Independent expected answers for one checked-in Experiment trial fixture."""

    plot_file: str
    table_file: str
    plot_max_category: str
    plot_max_value: int
    table_selected_count: int
    table_total: int

    @property
    def plot_path(self) -> Path:
        return FIXTURES_DIR / self.plot_file

    @property
    def table_path(self) -> Path:
        return FIXTURES_DIR / self.table_file

    def plot_sha256(self) -> str:
        return hashlib.sha256(self.plot_path.read_bytes()).hexdigest()

    def table_sha256(self) -> str:
        return hashlib.sha256(self.table_path.read_bytes()).hexdigest()


OLDER_TRIAL = TrialExpectation(
    plot_file="older_plot.png",
    table_file="older_table.csv",
    plot_max_category="east",
    plot_max_value=39,
    table_selected_count=11,
    table_total=24,
)

LATEST_TRIAL = TrialExpectation(
    plot_file="latest_plot.png",
    table_file="latest_table.csv",
    plot_max_category="south",
    plot_max_value=43,
    table_selected_count=7,
    table_total=38,
)


class ExperimentReviewReport(BaseModel):
    """Compact structured report returned in Verdict ``data`` by the review Agent."""

    model_config = ConfigDict(extra="forbid")

    selected_run_id: str
    plot_max_category: str
    plot_max_value: int
    table_selected_count: int
    table_total: int
    plot_artifact_uid: str
    plot_artifact_version: str
    table_artifact_uid: str
    table_artifact_version: str


@dataclass(frozen=True)
class ExperimentReviewConfig:
    """Resolved execution mode, pinned model, and provider credential."""

    live: bool
    model: str
    api_key: str = field(repr=False)


def resolve_experiment_review_config(
    env: Mapping[str, str] | None = None,
) -> ExperimentReviewConfig:
    """Resolve offline vs. explicit live configuration for the Experiment review smoke.

    Default mode always selects the local mock even when provider keys or
    ``WYRD_SMOKE_LIVE=1`` are set. Explicit live selection requires
    ``WYRD_SMOKE_EXPERIMENT_LIVE=1`` and ``OPENAI_API_KEY`` only, pins
    ``gpt-6-luna``, and rejects any overriding model name.
    """
    source = os.environ if env is None else env
    live = source.get(EXPERIMENT_LIVE_MODE) == "1"
    if not live:
        return ExperimentReviewConfig(
            live=False,
            model=EXPERIMENT_LIVE_MODEL,
            api_key="mock-openai-experiment-key",
        )

    for var in MODEL_OVERRIDE_VARS:
        override = source.get(var, "").strip()
        if override and override != EXPERIMENT_LIVE_MODEL:
            raise ValueError(
                f"experiment review live smoke pins OpenAI model {EXPERIMENT_LIVE_MODEL!r}; "
                f"disallowed override in {var}"
            )

    openai_key = source.get("OPENAI_API_KEY", "").strip()
    if not openai_key:
        raise RuntimeError(
            f"experiment review live smoke ({EXPERIMENT_LIVE_MODE}=1) requires OPENAI_API_KEY"
        )

    return ExperimentReviewConfig(
        live=True,
        model=EXPERIMENT_LIVE_MODEL,
        api_key=openai_key,
    )


def parse_png_dimensions(data: bytes) -> tuple[int, int]:
    """Verify PNG signature and return ``(width, height)`` from the IHDR chunk."""
    if len(data) < 24 or data[:8] != b"\x89PNG\r\n\x1a\n" or data[12:16] != b"IHDR":
        raise ValueError("delivered bytes are not a valid PNG image")
    width, height = struct.unpack(">II", data[16:24])
    if width <= 0 or height <= 0:
        raise ValueError(f"invalid PNG dimensions: {width}x{height}")
    return width, height


@dataclass
class ExperimentMockRecorder:
    """Recorded requests and inspected evidence from the local Responses mock."""

    url: str
    deliveries: list[Delivery] = field(default_factory=list)
    initial_offered_tools: list[str] | None = None
    initial_had_prebound_media: bool = False
    discovered_tools: list[str] = field(default_factory=list)
    described_tools: list[str] = field(default_factory=list)
    selected_run_id: str | None = None
    downloaded_workspace_path: str | None = None
    delivered_image_sha256: str | None = None
    delivered_image_dimensions: tuple[int, int] | None = None
    delivered_table_rows: list[dict[str, Any]] = field(default_factory=list)
    refusal_reason: str | None = None
    _lock: threading.Lock = field(default_factory=threading.Lock)

    def record(self, delivery: Delivery) -> None:
        with self._lock:
            self.deliveries.append(delivery)


def _extract_responses_text(content: Any) -> str:
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return "".join(
            str(part.get("text", ""))
            for part in content
            if isinstance(part, dict) and part.get("type") in ("input_text", "text", "output_text")
        )
    return ""


def _extract_tool_outputs(items: list[dict[str, Any]]) -> dict[str, dict[str, Any]]:
    """Map ``call_id`` -> parsed JSON tool output from OpenAI Responses input items."""
    outputs: dict[str, dict[str, Any]] = {}
    for item in items:
        if item.get("type") != "function_call_output":
            continue
        call_id = item.get("call_id")
        if not isinstance(call_id, str):
            continue
        raw_output = item.get("output")
        text = _extract_responses_text(raw_output)
        if text:
            try:
                parsed = json.loads(text)
            except json.JSONDecodeError:
                continue
            if isinstance(parsed, dict):
                outputs[call_id] = parsed
    return outputs


def _extract_input_images(items: list[dict[str, Any]]) -> list[tuple[str | None, bytes]]:
    """Return ``(call_id_or_none, raw_bytes)`` for every ``input_image`` part in ``items``."""
    images: list[tuple[str | None, bytes]] = []
    for item in items:
        call_id = item.get("call_id") if item.get("type") == "function_call_output" else None
        parts = (
            item.get("output")
            if item.get("type") == "function_call_output"
            else item.get("content")
        )
        if not isinstance(parts, list):
            continue
        for part in parts:
            if not isinstance(part, dict) or part.get("type") != "input_image":
                continue
            url = part.get("image_url", "")
            if isinstance(url, dict):
                url = url.get("url", "")
            if isinstance(url, str) and url.startswith("data:") and ";base64," in url:
                b64_payload = url.split(";base64,", 1)[1]
                images.append(
                    (call_id if isinstance(call_id, str) else None, base64.b64decode(b64_payload))
                )
    return images


def _responses_envelope(
    model_name: str,
    output: list[dict[str, Any]],
    *,
    response_id: str,
    input_tokens: int = 120,
    output_tokens: int = 45,
    reasoning_tokens: int = 8,
) -> dict[str, Any]:
    return {
        "id": response_id,
        "object": "response",
        "created_at": 1,
        "model": model_name,
        "status": "completed",
        "output": output,
        "usage": {
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
            "total_tokens": input_tokens + output_tokens,
            "output_tokens_details": {"reasoning_tokens": reasoning_tokens},
        },
    }


def _function_call_item(call_id: str, name: str, arguments: dict[str, Any]) -> dict[str, Any]:
    return {
        "type": "function_call",
        "id": f"fc_{call_id}",
        "call_id": call_id,
        "name": name,
        "arguments": json.dumps(arguments),
        "status": "completed",
    }


def _verdict_message_item(verdict: dict[str, Any]) -> dict[str, Any]:
    return {
        "type": "message",
        "id": "msg_review_verdict",
        "role": "assistant",
        "status": "completed",
        "content": [
            {
                "type": "output_text",
                "text": json.dumps(verdict),
                "annotations": [],
            }
        ],
    }


def _failure_verdict(reason: str) -> dict[str, Any]:
    return {
        "outcome": "failed",
        "reason": reason,
        "citations": [],
        "data": {
            "selected_run_id": "",
            "plot_max_category": "",
            "plot_max_value": 0,
            "table_selected_count": 0,
            "table_total": 0,
            "plot_artifact_uid": "",
            "plot_artifact_version": "",
            "table_artifact_uid": "",
            "table_artifact_version": "",
        },
    }


def _build_plot_answer_map() -> dict[str, tuple[str, int]]:
    return {
        OLDER_TRIAL.plot_sha256(): (OLDER_TRIAL.plot_max_category, OLDER_TRIAL.plot_max_value),
        LATEST_TRIAL.plot_sha256(): (LATEST_TRIAL.plot_max_category, LATEST_TRIAL.plot_max_value),
    }


def _card_ref_from_list_item(item: dict[str, Any]) -> dict[str, Any]:
    return {
        "kind": "Artifact",
        "name": item["name"],
        "version": item["version"],
        "uid": item.get("card_uid") or item["uid"],
    }


def _drive_experiment_review_turn(
    body: dict[str, Any],
    recorder: ExperimentMockRecorder,
    plot_answers_by_sha256: Mapping[str, tuple[str, int]],
) -> dict[str, Any]:
    """Compute the next OpenAI Responses turn by inspecting real tool outputs and media."""
    model_name = str(body.get("model", EXPERIMENT_LIVE_MODEL))
    items: list[dict[str, Any]] = body.get("input", [])
    offered_tools = sorted(
        str(tool.get("name", "")) for tool in body.get("tools", []) if isinstance(tool, dict)
    )
    tool_outputs = _extract_tool_outputs(items)
    images = _extract_input_images(items)

    # Turn 1: no tool outputs yet. Verify compact discovery controls only and no prebound media.
    if not tool_outputs:
        recorder.initial_offered_tools = offered_tools
        recorder.initial_had_prebound_media = bool(images)
        if offered_tools != list(COMPACT_DISCOVERY_CONTROLS):
            recorder.refusal_reason = (
                f"expected only compact discovery controls {list(COMPACT_DISCOVERY_CONTROLS)}, "
                f"got {offered_tools}"
            )
            return _responses_envelope(
                model_name,
                [_verdict_message_item(_failure_verdict(recorder.refusal_reason))],
                response_id="resp_refuse_tools",
            )
        if images:
            recorder.refusal_reason = "initial request prebound image media before tool discovery"
            return _responses_envelope(
                model_name,
                [_verdict_message_item(_failure_verdict(recorder.refusal_reason))],
                response_id="resp_refuse_prebound",
            )
        return _responses_envelope(
            model_name,
            [_function_call_item("search_tools", "wyrd_search_tools", {"limit": 20})],
            response_id="resp_1_search",
        )

    # Turn 2: after wyrd_search_tools -> describe the required tools.
    if "search_tools" in tool_outputs and "desc_search_runs" not in tool_outputs:
        search_out = tool_outputs["search_tools"]
        discovered = [
            str(entry.get("tool") or entry.get("name", ""))
            for entry in search_out.get("tools", [])
            if isinstance(entry, dict)
        ]
        recorder.discovered_tools = discovered
        missing = [tool for tool in REQUIRED_REVIEW_TOOLS if tool not in discovered]
        if missing:
            recorder.refusal_reason = f"wyrd_search_tools did not expose required tools: {missing}"
            return _responses_envelope(
                model_name,
                [_verdict_message_item(_failure_verdict(recorder.refusal_reason))],
                response_id="resp_refuse_missing_tools",
            )
        describe_calls = [
            _function_call_item("desc_code_run", "wyrd_describe_tool", {"tool": "code.run"}),
            _function_call_item(
                "desc_search_runs", "wyrd_describe_tool", {"tool": "experiments.search_runs"}
            ),
            _function_call_item(
                "desc_list_artifacts", "wyrd_describe_tool", {"tool": "experiments.list_artifacts"}
            ),
            _function_call_item("desc_cards_list", "wyrd_describe_tool", {"tool": "cards.list"}),
            _function_call_item(
                "desc_list_files", "wyrd_describe_tool", {"tool": "artifacts.list_files"}
            ),
            _function_call_item(
                "desc_download", "wyrd_describe_tool", {"tool": "artifacts.download"}
            ),
            _function_call_item("desc_open", "wyrd_describe_tool", {"tool": "artifacts.open"}),
        ]
        return _responses_envelope(model_name, describe_calls, response_id="resp_2_describe")

    # Turn 3: after wyrd_describe_tool -> call experiments.search_runs for finished Runs.
    if "desc_search_runs" in tool_outputs and "search_runs" not in tool_outputs:
        desc_ids = (
            "desc_code_run",
            "desc_search_runs",
            "desc_list_artifacts",
            "desc_cards_list",
            "desc_list_files",
            "desc_download",
            "desc_open",
        )
        recorder.described_tools = [
            str(tool_outputs[cid].get("tool") or tool_outputs[cid].get("name", ""))
            for cid in desc_ids
            if cid in tool_outputs
        ]
        user_text = " ".join(
            _extract_responses_text(item.get("content"))
            for item in items
            if item.get("role") == "user"
        )
        match = re.search(r"Experiment:\s*([A-Za-z0-9._-]+)", user_text)
        if not match:
            recorder.refusal_reason = "could not find Experiment name in user prompt"
            return _responses_envelope(
                model_name,
                [_verdict_message_item(_failure_verdict(recorder.refusal_reason))],
                response_id="resp_refuse_prompt",
            )
        experiment_name = match.group(1)
        return _responses_envelope(
            model_name,
            [
                _function_call_item(
                    "search_runs",
                    "wyrd_tool",
                    {
                        "tool": "experiments.search_runs",
                        "arguments": {
                            "experiment": experiment_name,
                            "statuses": ["finished"],
                            "limit": 10,
                        },
                    },
                )
            ],
            response_id="resp_3_search_runs",
        )

    # Turn 4: after experiments.search_runs -> list artifacts for latest Run and list Artifact cards.
    if "search_runs" in tool_outputs and "list_run_artifacts" not in tool_outputs:
        runs = tool_outputs["search_runs"].get("items", [])
        if not isinstance(runs, list) or not runs:
            recorder.refusal_reason = "experiments.search_runs returned no finished Runs"
            return _responses_envelope(
                model_name,
                [_verdict_message_item(_failure_verdict(recorder.refusal_reason))],
                response_id="resp_refuse_no_runs",
            )
        latest_run = runs[0]
        selected_run_id = str(latest_run["run_id"])
        recorder.selected_run_id = selected_run_id
        return _responses_envelope(
            model_name,
            [
                _function_call_item(
                    "list_run_artifacts",
                    "wyrd_tool",
                    {
                        "tool": "experiments.list_artifacts",
                        "arguments": {"run_id": selected_run_id},
                    },
                ),
                _function_call_item(
                    "list_artifact_cards",
                    "wyrd_tool",
                    {
                        "tool": "cards.list",
                        "arguments": {"kind": "Artifact"},
                    },
                ),
            ],
            response_id="resp_4_list_artifacts",
        )

    # Turn 5: after experiments.list_artifacts + cards.list -> call artifacts.list_files on both Artifacts.
    if "list_run_artifacts" in tool_outputs and "list_plot_files" not in tool_outputs:
        run_artifacts = tool_outputs["list_run_artifacts"].get("items", [])
        artifact_cards = tool_outputs.get("list_artifact_cards", {}).get("items", [])
        by_path = {
            str(entry["path"]): entry
            for entry in run_artifacts
            if isinstance(entry, dict) and entry.get("kind") == "file"
        }
        plot_entry = by_path.get(PLOT_LOGICAL_PATH)
        table_entry = by_path.get(TABLE_LOGICAL_PATH)
        if not plot_entry or not table_entry:
            recorder.refusal_reason = (
                f"selected Run missing expected file outputs; found {sorted(by_path)}"
            )
            return _responses_envelope(
                model_name,
                [_verdict_message_item(_failure_verdict(recorder.refusal_reason))],
                response_id="resp_refuse_missing_outputs",
            )

        def match_card(storage_path: str) -> dict[str, Any] | None:
            for card in artifact_cards:
                if not isinstance(card, dict):
                    continue
                uid = str(card.get("card_uid") or card.get("uid") or "")
                if uid and uid in storage_path:
                    return _card_ref_from_list_item(card)
            return None

        plot_card = match_card(str(plot_entry.get("storage_path", "")))
        table_card = match_card(str(table_entry.get("storage_path", "")))
        if not plot_card or not table_card:
            recorder.refusal_reason = "could not match Run artifacts to registered Artifact Cards"
            return _responses_envelope(
                model_name,
                [_verdict_message_item(_failure_verdict(recorder.refusal_reason))],
                response_id="resp_refuse_unmatched_cards",
            )
        return _responses_envelope(
            model_name,
            [
                _function_call_item(
                    "list_plot_files",
                    "wyrd_tool",
                    {"tool": "artifacts.list_files", "arguments": {"card": plot_card}},
                ),
                _function_call_item(
                    "list_table_files",
                    "wyrd_tool",
                    {"tool": "artifacts.list_files", "arguments": {"card": table_card}},
                ),
            ],
            response_id="resp_5_list_files",
        )

    # Turn 6: after artifacts.list_files -> download plot to /work and open table directly.
    if "list_plot_files" in tool_outputs and "download_plot" not in tool_outputs:
        plot_files = tool_outputs["list_plot_files"].get("files", [])
        table_files = tool_outputs.get("list_table_files", {}).get("files", [])
        if not plot_files or not table_files:
            recorder.refusal_reason = "artifacts.list_files returned empty file lists"
            return _responses_envelope(
                model_name,
                [_verdict_message_item(_failure_verdict(recorder.refusal_reason))],
                response_id="resp_refuse_empty_files",
            )
        # Recover exact CardRefs from prior function_call arguments in items.
        prior_args: dict[str, dict[str, Any]] = {}
        for item in items:
            if item.get("type") == "function_call" and isinstance(item.get("call_id"), str):
                try:
                    prior_args[item["call_id"]] = json.loads(str(item.get("arguments", "{}")))
                except json.JSONDecodeError:
                    pass
        plot_card = prior_args["list_plot_files"]["arguments"]["card"]
        table_card = prior_args["list_table_files"]["arguments"]["card"]
        plot_rel_path = str(plot_files[0]["path"])
        table_rel_path = str(table_files[0]["path"])
        return _responses_envelope(
            model_name,
            [
                _function_call_item(
                    "download_plot",
                    "wyrd_tool",
                    {
                        "tool": "artifacts.download",
                        "arguments": {
                            "card": plot_card,
                            "path": plot_rel_path,
                            "destination": WORK_PLOT_DESTINATION,
                        },
                    },
                ),
                _function_call_item(
                    "open_table",
                    "wyrd_tool",
                    {
                        "tool": "artifacts.open",
                        "arguments": {
                            "source": {"artifact": {"card": table_card, "path": table_rel_path}},
                            "selection": {"table": {"limit": 50}},
                        },
                    },
                ),
            ],
            response_id="resp_6_download_and_open_table",
        )

    # Turn 7: after artifacts.download -> open the downloaded workspace path as image.
    if "download_plot" in tool_outputs and "open_plot" not in tool_outputs:
        downloaded = tool_outputs["download_plot"]
        workspace_path = downloaded.get("path")
        if not isinstance(workspace_path, str) or not workspace_path.startswith("/work/"):
            recorder.refusal_reason = (
                f"artifacts.download returned invalid path: {workspace_path!r}"
            )
            return _responses_envelope(
                model_name,
                [_verdict_message_item(_failure_verdict(recorder.refusal_reason))],
                response_id="resp_refuse_download_path",
            )
        recorder.downloaded_workspace_path = workspace_path
        return _responses_envelope(
            model_name,
            [
                _function_call_item(
                    "open_plot",
                    "wyrd_tool",
                    {
                        "tool": "artifacts.open",
                        "arguments": {
                            "source": {"workspace": {"path": workspace_path}},
                            "selection": {"image": {}},
                        },
                    },
                )
            ],
            response_id="resp_7_open_plot",
        )

    # Turn 8: validate real delivered image bytes/dimensions/digest + real table cells + continuity.
    open_plot = tool_outputs.get("open_plot")
    open_table = tool_outputs.get("open_table")
    downloaded = tool_outputs.get("download_plot")
    if not open_plot or not open_table or not downloaded:
        recorder.refusal_reason = "missing open_plot, open_table, or download_plot tool outputs"
        return _responses_envelope(
            model_name,
            [_verdict_message_item(_failure_verdict(recorder.refusal_reason))],
            response_id="resp_refuse_incomplete",
        )

    # 1. Inspect real delivered PNG image bytes from the Responses request.
    plot_images = [raw for cid, raw in images if cid == "open_plot"] or [raw for _, raw in images]
    if not plot_images:
        recorder.refusal_reason = "no input_image media was delivered to the model"
        return _responses_envelope(
            model_name,
            [_verdict_message_item(_failure_verdict(recorder.refusal_reason))],
            response_id="resp_refuse_no_image",
        )
    image_bytes = plot_images[-1]
    try:
        width, height = parse_png_dimensions(image_bytes)
    except ValueError as error:
        recorder.refusal_reason = str(error)
        return _responses_envelope(
            model_name,
            [_verdict_message_item(_failure_verdict(recorder.refusal_reason))],
            response_id="resp_refuse_bad_png",
        )
    image_sha256 = hashlib.sha256(image_bytes).hexdigest()
    recorder.delivered_image_sha256 = image_sha256
    recorder.delivered_image_dimensions = (width, height)

    plot_content = open_plot.get("content", {}).get("image", {})
    if plot_content.get("width") != width or plot_content.get("height") != height:
        recorder.refusal_reason = (
            f"PNG header dimensions {(width, height)} disagreed with open_plot metadata "
            f"{(plot_content.get('width'), plot_content.get('height'))}"
        )
        return _responses_envelope(
            model_name,
            [_verdict_message_item(_failure_verdict(recorder.refusal_reason))],
            response_id="resp_refuse_dims",
        )
    if open_plot.get("sha256") != image_sha256 or downloaded.get("sha256") != image_sha256:
        recorder.refusal_reason = (
            f"delivered image digest {image_sha256} disagreed with download/open metadata"
        )
        return _responses_envelope(
            model_name,
            [_verdict_message_item(_failure_verdict(recorder.refusal_reason))],
            response_id="resp_refuse_digest",
        )

    plot_answer = plot_answers_by_sha256.get(image_sha256)
    if plot_answer is None:
        recorder.refusal_reason = f"unrecognized delivered PNG digest {image_sha256}"
        return _responses_envelope(
            model_name,
            [_verdict_message_item(_failure_verdict(recorder.refusal_reason))],
            response_id="resp_refuse_unknown_png",
        )
    plot_max_category, plot_max_value = plot_answer

    plot_original = open_plot.get("original") or {}
    plot_card_orig = plot_original.get("card") or {}
    if plot_card_orig.get("uid") != downloaded.get("card", {}).get("uid"):
        recorder.refusal_reason = "workspace open_plot lost original Artifact card continuity"
        return _responses_envelope(
            model_name,
            [_verdict_message_item(_failure_verdict(recorder.refusal_reason))],
            response_id="resp_refuse_continuity",
        )

    # 2. Inspect real delivered table cells and compute pine count + total.
    table_content = open_table.get("content", {}).get("table", {})
    columns = table_content.get("columns", [])
    rows = table_content.get("rows", [])
    recorder.delivered_table_rows = rows
    if "segment" not in columns or "count" not in columns or not rows:
        recorder.refusal_reason = f"open_table missing segment/count cells: columns={columns}"
        return _responses_envelope(
            model_name,
            [_verdict_message_item(_failure_verdict(recorder.refusal_reason))],
            response_id="resp_refuse_table",
        )
    seg_idx = columns.index("segment")
    cnt_idx = columns.index("count")
    pine_count: int | None = None
    total_count = 0
    table_citations: list[dict[str, Any]] = []
    for row in rows:
        cells = row.get("cells", [])
        seg_val = str(cells[seg_idx]).strip()
        cnt_val = int(str(cells[cnt_idx]).strip())
        total_count += cnt_val
        if seg_val == TABLE_TARGET_SEGMENT:
            pine_count = cnt_val
        if row.get("reference"):
            table_citations.append({"reference": row["reference"], "quote": None})
    if pine_count is None:
        recorder.refusal_reason = f"table cells did not contain segment {TABLE_TARGET_SEGMENT!r}"
        return _responses_envelope(
            model_name,
            [_verdict_message_item(_failure_verdict(recorder.refusal_reason))],
            response_id="resp_refuse_missing_segment",
        )

    table_original = open_table.get("original") or {}
    table_card_orig = table_original.get("card") or {}
    citations: list[dict[str, Any]] = []
    if plot_content.get("reference"):
        citations.append({"reference": plot_content["reference"], "quote": None})
    citations.extend(table_citations)

    verdict = {
        "outcome": "passed",
        "reason": (
            f"Inspected latest finished Run {recorder.selected_run_id}: plot max is "
            f"{plot_max_category}={plot_max_value}, table {TABLE_TARGET_SEGMENT}={pine_count}, "
            f"total={total_count}."
        ),
        "citations": citations,
        "data": {
            "selected_run_id": recorder.selected_run_id or "",
            "plot_max_category": plot_max_category,
            "plot_max_value": plot_max_value,
            "table_selected_count": pine_count,
            "table_total": total_count,
            "plot_artifact_uid": str(plot_card_orig.get("uid", "")),
            "plot_artifact_version": str(plot_card_orig.get("version", "")),
            "table_artifact_uid": str(table_card_orig.get("uid", "")),
            "table_artifact_version": str(table_card_orig.get("version", "")),
        },
    }
    return _responses_envelope(
        model_name,
        [_verdict_message_item(verdict)],
        response_id="resp_8_verdict",
    )


class _ExperimentResponsesHandler(BaseHTTPRequestHandler):
    recorder: ExperimentMockRecorder
    plot_answers: Mapping[str, tuple[str, int]]

    def do_POST(self) -> None:
        length = int(self.headers.get("content-length", "0"))
        body = json.loads(self.rfile.read(length))
        headers = {k.lower(): v for k, v in self.headers.items()}
        self.recorder.record(Delivery(self.path, headers, body))
        if self.path == "/v1/responses":
            response = _drive_experiment_review_turn(body, self.recorder, self.plot_answers)
            payload = json.dumps(response).encode("utf-8")
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
        else:
            self.send_error(404)

    def log_message(self, format: str, *args: Any) -> None:
        del format, args


@contextmanager
def experiment_review_mock() -> Generator[ExperimentMockRecorder]:
    """Serve the local native OpenAI Responses mock on loopback until exit."""
    plot_answers = _build_plot_answer_map()
    server = ThreadingHTTPServer(("127.0.0.1", 0), _ExperimentResponsesHandler)
    recorder = ExperimentMockRecorder(url=f"http://127.0.0.1:{server.server_address[1]}")
    server.RequestHandlerClass = type(
        "BoundExperimentResponsesHandler",
        (_ExperimentResponsesHandler,),
        {"recorder": recorder, "plot_answers": plot_answers},
    )
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        yield recorder
    finally:
        server.shutdown()
        server.server_close()


_T = TypeVar("_T")


def _wait_until(predicate: Callable[[], _T | None], description: str) -> _T:
    """Bounded public read poll for test setup visibility after ``flush_bifrost``."""
    deadline = time.monotonic() + VISIBLE_SECONDS
    while True:
        value = predicate()
        if value is not None:
            return value
        assert time.monotonic() < deadline, f"timed out waiting for {description}"
        time.sleep(0.1)


def _record_trial(
    admin: WyrdClient,
    server: WyrdTestServer,
    experiment_name: str,
    run_name: str,
    trial: TrialExpectation,
) -> tuple[str, CardRef, CardRef]:
    """Record one completed, read-visible Experiment Run with plot PNG and CSV table."""
    with start_run(experiment_name, run_name=run_name, client=admin) as run:
        plot_ref = run.log_plot(trial.plot_path, path=PLOT_LOGICAL_PATH)
        table_ref = run.log_artifact(trial.table_path, path=TABLE_LOGICAL_PATH)
        run_id = run.run_id

    server.flush_bifrost(to="published")

    def run_ready() -> str | None:
        try:
            record = get_run(run_id, client=admin)
        except WyrdError as error:
            if error.code == "WYRD_EXPERIMENT_404_RUN_NOT_FOUND":
                return None
            raise
        if record.status != "finished":
            return None
        artifacts = list_artifacts(run_id, client=admin).items
        paths = {item.path for item in artifacts if item.kind == "file" and item.current}
        if {PLOT_LOGICAL_PATH, TABLE_LOGICAL_PATH} <= paths:
            return run_id
        return None

    _wait_until(run_ready, f"finished read-visible Run {run_name} ({run_id})")
    return run_id, plot_ref, table_ref


def _deploy_openai_for_review(admin: WyrdClient, config: ExperimentReviewConfig) -> None:
    """Register the OpenAI managed credential and deployment for ``config.model``."""
    cred_name = "openai-experiment-review"
    view = cli.put_provider_credential(
        {
            "name": cred_name,
            "provider": "openai",
            "source": {"managed_secret": {"secret": config.api_key}},
        },
        client=admin,
    )
    redacted = config.api_key not in str(view)
    assert redacted, "credential view echoed the submitted OpenAI secret"
    deployment: ProviderDeployment = {
        "name": "openai",
        "adapter": "openai",
        "auth": {"bearer": {"credential": cred_name}},
        "models": [config.model],
        "capabilities": ["responses"],
    }
    Gateway(admin).put_deployment(deployment)


# Pinned minimal outcome-only prompt (held constant across plumbing optimizations).
# States ONLY what must be verified and returned — no hand-holding of tool batching
# or code-mode mechanics, so turns/tokens measure Wyrd's own tool/execution plumbing.
REVIEW_INSTRUCTIONS = (
    "You are an experiment review verifier. Inspect the latest finished Run of the named "
    "Experiment, locate its plot PNG and CSV table outputs, and inspect both the plot image "
    "and CSV table. "
    "Return a passing Verdict whose data holds: selected_run_id, plot_max_category (largest bar "
    "label from the plot), plot_max_value (its integer value from the plot), table_selected_count "
    f"(integer count for segment '{TABLE_TARGET_SEGMENT}' from the table), table_total (integer "
    "sum of all count values in the table), plot_artifact_uid, plot_artifact_version, "
    "table_artifact_uid, table_artifact_version. Cite the exact opened evidence references for "
    "both the plot and the table."
)
REVIEW_USER_TEMPLATE = (
    "Review the latest finished Run for Experiment: ${experiment_name}\n"
    f"Inspect {PLOT_LOGICAL_PATH} (report which category bar is largest and its integer value) "
    f"and {TABLE_LOGICAL_PATH} (report the count for segment '{TABLE_TARGET_SEGMENT}' "
    "and the total count across all segments)."
)
REVIEW_REASONING_EFFORT = "low"
REVIEW_PROMPT_SHA256 = hashlib.sha256(
    f"{REVIEW_INSTRUCTIONS}\n---\n{REVIEW_USER_TEMPLATE}".encode()
).hexdigest()[:16]
"""Short SHA-256 of the pinned review prompt so benchmark runs verify prompt constancy."""


def _build_review_service(model_name: str) -> Service:
    """Author the single-Agent Experiment review Service and Verifier."""
    reviewer = Agent(
        "experiment-reviewer",
        prompt=Prompt.openai_responses(
            model_name,
            instructions=REVIEW_INSTRUCTIONS,
            messages=REVIEW_USER_TEMPLATE,
            response_format=ResponseFormat.verdict(ExperimentReviewReport),
            model_settings={
                "max_output_tokens": 1024,
                "reasoning": {"effort": REVIEW_REASONING_EFFORT},
            },
        ),
        tool_names=list(REQUIRED_REVIEW_TOOLS),
        execution_route=ExecutionRoute.wyrd_gateway(deployment="openai"),
        run_config=AgentRunConfig(max_iterations=20, timeout_ms=120_000),
    )
    verifier = Verifier(
        "experiment-review",
        inputs={"experiment_name": str},
        requirements=[
            Requirement(
                "latest-trial-review",
                "Report exact plot and table facts from the latest finished Experiment Run with valid citations.",
                Check.agent(reviewer, inputs={"experiment_name": "inputs.experiment_name"}),
            )
        ],
        decide="all",
    )
    return Service("experiment-review-service").verified_by([verifier])


class _ReviewGatewayCallRow(BaseModel):
    """Typed ``bifrost.gateway.calls`` row decoding Variant request/response payloads."""

    model_config = ConfigDict(extra="allow")

    started_at: datetime | None = None
    terminal_at: datetime | None = None
    usage: list[dict[str, Any]] | None = None
    cost: str | float | Decimal | None = None
    currency: str | None = None
    pricing_versions: list[str] | None = None
    request_payload: Any = None
    response_payload: Any = None


@dataclass(frozen=True)
class TurnTelemetry:
    """Per-turn token growth, cache/cost accounting, latency, and tool activity."""

    turn: int
    input_tokens: int
    cached_input_tokens: int | None
    uncached_input_tokens: int | None
    delta_input_tokens: int
    output_tokens: int
    reasoning_tokens: int
    cost: str | None
    llm_seconds: float
    calls: tuple[str, ...]
    has_image_input: bool


@dataclass(frozen=True)
class ExperimentReviewScorecard:
    """Constant-prompt benchmark scorecard for Experiment review plumbing optimization."""

    model: str
    reasoning_effort: str
    prompt_sha256: str
    outcome: Literal["pass", "fail"]
    turns: int
    input_tokens: int
    cached_input_tokens: int | None
    uncached_input_tokens: int | None
    output_tokens: int
    reasoning_tokens: int
    cost: str | None
    currency: str | None
    pricing_versions: tuple[str, ...]
    initial_input_tokens: int
    peak_input_tokens: int
    discovery_input_delta: int
    execution_input_delta: int
    image_turn_input_delta: int
    elapsed_seconds: float
    llm_seconds: float
    tool_and_overhead_seconds: float
    call_counts: dict[str, int]
    per_turn: tuple[TurnTelemetry, ...]


@dataclass(frozen=True)
class ExperimentReviewUsage:
    """Aggregate gateway usage, cost, and elapsed time measured for one review execution."""

    requests: int
    input_tokens: int
    output_tokens: int
    reasoning_tokens: int
    elapsed_seconds: float
    cached_input_tokens: int | None = None
    uncached_input_tokens: int | None = None
    cost: str | None = None
    currency: str | None = None


class ExperimentReviewFailure(AssertionError):
    """Assertion failure carrying the trial's measured usage and scorecard."""

    def __init__(
        self,
        message: str,
        *,
        usage: ExperimentReviewUsage,
        scorecard: ExperimentReviewScorecard,
    ) -> None:
        super().__init__(message)
        self.usage = usage
        self.scorecard = scorecard


@dataclass(frozen=True)
class ExperimentReviewOutcome:
    """Artifacts, execution result, usage, scorecard, and optional mock recorder."""

    older_run_id: str
    latest_run_id: str
    latest_plot_ref: CardRef
    latest_table_ref: CardRef
    execution_id: str
    report: ExperimentReviewReport
    usage: ExperimentReviewUsage
    recorder: ExperimentMockRecorder | None
    scorecard: ExperimentReviewScorecard | None = None


@contextmanager
def _review_payload_capture(admin: WyrdClient) -> Generator[None]:
    """Enable gateway request+response payload capture for one run and restore on exit."""
    gateway = Gateway(admin)
    previous = gateway.capture_policy()
    restore: GatewayCapturePolicyWrite = {
        "mode": previous["mode"],
        "payload_fields": list(previous.get("payload_fields", [])),
    }
    gateway.put_capture_policy({"mode": "payload", "payload_fields": ["request", "response"]})
    try:
        yield
    finally:
        gateway.put_capture_policy(restore)


def _extract_response_calls(response_payload: Any) -> tuple[str, ...]:
    """Extract compact tool call labels from a Responses API ``response_payload``."""
    if not isinstance(response_payload, Mapping):
        return ()
    labels: list[str] = []
    for item in response_payload.get("output") or []:
        if not isinstance(item, Mapping) or item.get("type") != "function_call":
            continue
        name = str(item.get("name") or "")
        raw_args = item.get("arguments")
        if isinstance(raw_args, str) and raw_args:
            try:
                args = json.loads(raw_args)
            except json.JSONDecodeError:
                labels.append(f"{name}(invalid_json)" if name else "invalid_json")
                continue
        else:
            args = {}
        if name == "wyrd_describe_tool" and isinstance(args, Mapping):
            if isinstance(args.get("tools"), list):
                joined = ", ".join(str(t) for t in args["tools"])
                labels.append(f"wyrd_describe_tool([{joined}])")
            elif args.get("tool"):
                labels.append(f"wyrd_describe_tool({args['tool']})")
            else:
                labels.append(name)
        elif name == "wyrd_tool" and isinstance(args, Mapping) and args.get("tool"):
            labels.append(f"wyrd_tool({args['tool']})")
        elif name:
            labels.append(name)
    return tuple(labels) if labels else ("final_verdict",)


def _request_has_image_input(request_payload: Any) -> bool:
    """Return True when a Responses ``request_payload`` carries an ``input_image`` block."""
    if not isinstance(request_payload, Mapping):
        return False
    for item in request_payload.get("input") or []:
        if not isinstance(item, Mapping):
            continue
        content = (
            item.get("content")
            if item.get("type") != "function_call_output"
            else item.get("output")
        )
        if isinstance(content, list):
            for part in content:
                if isinstance(part, Mapping) and part.get("type") == "input_image":
                    return True
    return False


def build_benchmark_scorecard(
    rows: Sequence[_ReviewGatewayCallRow],
    *,
    model: str,
    elapsed_seconds: float,
    outcome: Literal["pass", "fail"],
    prompt_sha256: str = REVIEW_PROMPT_SHA256,
    reasoning_effort: str = REVIEW_REASONING_EFFORT,
) -> tuple[ExperimentReviewUsage, ExperimentReviewScorecard]:
    """Compute aggregate usage and per-turn context-bloat/latency scorecard from gateway calls."""
    per_turn: list[TurnTelemetry] = []
    total_in = 0
    total_cached = 0
    any_cached_reported = False
    total_out = 0
    total_reasoning = 0
    total_cost = Decimal(0)
    all_rows_priced = bool(rows)
    currencies: set[str] = set()
    pricing_versions: set[str] = set()
    total_llm_seconds = 0.0
    prev_in: int | None = None
    discovery_delta = 0
    execution_delta = 0
    image_delta = 0
    call_counts = {"search": 0, "describe": 0, "code_run": 0, "direct_tool": 0}
    prev_calls: tuple[str, ...] = ()
    had_image_before = False

    for idx, row in enumerate(rows, start=1):
        turn_in = 0
        turn_cached: int | None = None
        turn_out = 0
        turn_reasoning = 0
        for entry in row.usage or []:
            dim = entry.get("dimension")
            qty = int(float(entry.get("quantity", 0)))
            if dim == "input_tokens":
                turn_in += qty
            elif dim == "cache_read_input_tokens":
                turn_cached = (turn_cached or 0) + qty
                any_cached_reported = True
            elif dim == "output_tokens":
                turn_out += qty
            elif dim in ("reasoning_output_tokens", "reasoning_tokens"):
                turn_reasoning += qty
        total_in += turn_in
        if turn_cached is not None:
            total_cached += turn_cached
        total_out += turn_out
        total_reasoning += turn_reasoning

        turn_cost_str: str | None = None
        if row.cost is not None:
            turn_cost = Decimal(str(row.cost))
            total_cost += turn_cost
            turn_cost_str = format(turn_cost.normalize(), "f")
            if row.currency:
                currencies.add(row.currency)
        else:
            all_rows_priced = False
        for pv in row.pricing_versions or []:
            pricing_versions.add(str(pv))

        delta_in = 0 if prev_in is None else turn_in - prev_in
        has_image = _request_has_image_input(row.request_payload)
        if prev_in is not None:
            if has_image and not had_image_before:
                image_delta += max(delta_in, 0)
            elif prev_calls and all(
                c.startswith("wyrd_search_tools") or c.startswith("wyrd_describe_tool")
                for c in prev_calls
            ):
                discovery_delta += max(delta_in, 0)
            else:
                execution_delta += max(delta_in, 0)
        had_image_before = had_image_before or has_image
        prev_in = turn_in

        llm_sec = 0.0
        if row.started_at is not None and row.terminal_at is not None:
            llm_sec = max((row.terminal_at - row.started_at).total_seconds(), 0.0)
        total_llm_seconds += llm_sec

        calls = _extract_response_calls(row.response_payload)
        for call in calls:
            if call.startswith("wyrd_search_tools"):
                call_counts["search"] += 1
            elif call.startswith("wyrd_describe_tool"):
                call_counts["describe"] += 1
            elif call == "wyrd_tool(code.run)":
                call_counts["code_run"] += 1
            elif call.startswith("wyrd_tool("):
                call_counts["direct_tool"] += 1
        prev_calls = calls

        turn_uncached = max(turn_in - turn_cached, 0) if turn_cached is not None else None
        per_turn.append(
            TurnTelemetry(
                turn=idx,
                input_tokens=turn_in,
                cached_input_tokens=turn_cached,
                uncached_input_tokens=turn_uncached,
                delta_input_tokens=delta_in,
                output_tokens=turn_out,
                reasoning_tokens=turn_reasoning,
                cost=turn_cost_str,
                llm_seconds=round(llm_sec, 3),
                calls=calls,
                has_image_input=has_image,
            )
        )

    agg_cached = total_cached if any_cached_reported else None
    agg_uncached = max(total_in - total_cached, 0) if any_cached_reported else None
    agg_currency = next(iter(currencies)) if len(currencies) == 1 else None
    agg_cost = (
        format(total_cost.normalize(), "f")
        if all_rows_priced and (agg_currency is not None or not currencies)
        else None
    )

    usage = ExperimentReviewUsage(
        requests=len(rows),
        input_tokens=total_in,
        cached_input_tokens=agg_cached,
        uncached_input_tokens=agg_uncached,
        output_tokens=total_out,
        reasoning_tokens=total_reasoning,
        elapsed_seconds=elapsed_seconds,
        cost=agg_cost,
        currency=agg_currency,
    )
    scorecard = ExperimentReviewScorecard(
        model=model,
        reasoning_effort=reasoning_effort,
        prompt_sha256=prompt_sha256,
        outcome=outcome,
        turns=len(per_turn),
        input_tokens=total_in,
        cached_input_tokens=agg_cached,
        uncached_input_tokens=agg_uncached,
        output_tokens=total_out,
        reasoning_tokens=total_reasoning,
        cost=agg_cost,
        currency=agg_currency,
        pricing_versions=tuple(sorted(pricing_versions)),
        initial_input_tokens=per_turn[0].input_tokens if per_turn else 0,
        peak_input_tokens=max((t.input_tokens for t in per_turn), default=0),
        discovery_input_delta=discovery_delta,
        execution_input_delta=execution_delta,
        image_turn_input_delta=image_delta,
        elapsed_seconds=round(elapsed_seconds, 3),
        llm_seconds=round(total_llm_seconds, 3),
        tool_and_overhead_seconds=round(max(elapsed_seconds - total_llm_seconds, 0.0), 3),
        call_counts=call_counts,
        per_turn=tuple(per_turn),
    )
    return usage, scorecard


def format_benchmark_scorecard(scorecard: ExperimentReviewScorecard) -> str:
    """Format a compact per-turn context-bloat table and JSON scorecard line."""
    cache_part = (
        f"cached={scorecard.cached_input_tokens} uncached={scorecard.uncached_input_tokens}"
        if scorecard.cached_input_tokens is not None
        else "cached=unknown"
    )
    cost_part = (
        f"cost={scorecard.cost} {scorecard.currency or ''}".strip()
        if scorecard.cost is not None
        else "cost=unknown"
    )
    lines = [
        f"experiment_review_benchmark outcome={scorecard.outcome} model={scorecard.model} "
        f"effort={scorecard.reasoning_effort} prompt_sha={scorecard.prompt_sha256} "
        f"turns={scorecard.turns} in={scorecard.input_tokens} ({cache_part}) "
        f"out={scorecard.output_tokens} reasoning={scorecard.reasoning_tokens} {cost_part} "
        f"elapsed={scorecard.elapsed_seconds:.2f}s "
        f"(llm={scorecard.llm_seconds:.2f}s, overhead={scorecard.tool_and_overhead_seconds:.2f}s) "
        f"bloat=(init={scorecard.initial_input_tokens}, peak={scorecard.peak_input_tokens}, "
        f"disc_delta={scorecard.discovery_input_delta}, exec_delta={scorecard.execution_input_delta}, "
        f"img_delta={scorecard.image_turn_input_delta}) calls={scorecard.call_counts}"
    ]
    for turn in scorecard.per_turn:
        img_tag = " [img]" if turn.has_image_input else ""
        cached_tag = (
            f" cached={turn.cached_input_tokens}" if turn.cached_input_tokens is not None else ""
        )
        lines.append(
            f"  turn={turn.turn:02d} in={turn.input_tokens} ({turn.delta_input_tokens:+d}){cached_tag} "
            f"out={turn.output_tokens} rsn={turn.reasoning_tokens} llm={turn.llm_seconds:.2f}s{img_tag} "
            f"-> {', '.join(turn.calls)}"
        )
    payload = {
        "event": "experiment_review_scorecard",
        "outcome": scorecard.outcome,
        "model": scorecard.model,
        "reasoning_effort": scorecard.reasoning_effort,
        "prompt_sha256": scorecard.prompt_sha256,
        "turns": scorecard.turns,
        "input_tokens": scorecard.input_tokens,
        "cached_input_tokens": scorecard.cached_input_tokens,
        "uncached_input_tokens": scorecard.uncached_input_tokens,
        "output_tokens": scorecard.output_tokens,
        "reasoning_tokens": scorecard.reasoning_tokens,
        "cost": scorecard.cost,
        "currency": scorecard.currency,
        "pricing_versions": list(scorecard.pricing_versions),
        "initial_input_tokens": scorecard.initial_input_tokens,
        "peak_input_tokens": scorecard.peak_input_tokens,
        "discovery_input_delta": scorecard.discovery_input_delta,
        "execution_input_delta": scorecard.execution_input_delta,
        "image_turn_input_delta": scorecard.image_turn_input_delta,
        "elapsed_seconds": scorecard.elapsed_seconds,
        "llm_seconds": scorecard.llm_seconds,
        "tool_and_overhead_seconds": scorecard.tool_and_overhead_seconds,
        "call_counts": scorecard.call_counts,
        "per_turn": [
            {
                "turn": t.turn,
                "input_tokens": t.input_tokens,
                "cached_input_tokens": t.cached_input_tokens,
                "uncached_input_tokens": t.uncached_input_tokens,
                "delta_input_tokens": t.delta_input_tokens,
                "output_tokens": t.output_tokens,
                "reasoning_tokens": t.reasoning_tokens,
                "cost": t.cost,
                "llm_seconds": t.llm_seconds,
                "calls": list(t.calls),
                "has_image_input": t.has_image_input,
            }
            for t in scorecard.per_turn
        ],
    }
    lines.append(json.dumps(payload, sort_keys=True))
    return "\n".join(lines)


def _measure_gateway_usage_and_scorecard(
    admin: WyrdClient,
    subject_run_id: str,
    *,
    model: str,
    elapsed_seconds: float,
    outcome: Literal["pass", "fail"],
) -> tuple[ExperimentReviewUsage, ExperimentReviewScorecard]:
    """Query ``bifrost.gateway.calls`` for per-turn context bloat, cache/cost, and latency."""
    rows: list[_ReviewGatewayCallRow] = Bifrost(client=admin).sql(
        "SELECT started_at, terminal_at, usage, cost, currency, pricing_versions, "
        "request_payload, response_payload "
        "FROM bifrost.gateway.calls WHERE run_id = $1 ORDER BY started_at",
        [subject_run_id],
        model=_ReviewGatewayCallRow,
    )
    return build_benchmark_scorecard(
        rows,
        model=model,
        elapsed_seconds=elapsed_seconds,
        outcome=outcome,
    )


def _format_review_diagnostics(
    *,
    stage: str,
    detail: str,
    older_run_id: str,
    latest_run_id: str,
    report: ExperimentReviewReport | None,
    tool_calls: Sequence[Mapping[str, Any]],
    usage: ExperimentReviewUsage,
) -> str:
    """Build compact selection/delivery/interpretation diagnostics without secrets."""
    tools_summary = [
        f"{call.get('tool')}({call.get('returned_bytes', 0)}B"
        + (f", err={call['error']}" if call.get("error") else "")
        + ")"
        for call in tool_calls
    ]
    return (
        f"[{stage}] {detail} | expected_run={latest_run_id} decoy_run={older_run_id} "
        f"reported_run={report.selected_run_id if report else None} "
        f"report={report.model_dump() if report else None} "
        f"tools={tools_summary} "
        f"usage=(reqs={usage.requests}, in={usage.input_tokens}, out={usage.output_tokens}, "
        f"reasoning={usage.reasoning_tokens}, elapsed={usage.elapsed_seconds:.2f}s)"
    )


def _assert_bifrost_artifact_agreement(
    admin: WyrdClient,
    latest_run_id: str,
    latest_plot_ref: CardRef,
    latest_table_ref: CardRef,
) -> None:
    """Assert ``bifrost.experiments.artifacts`` and ``bifrost.storage.objects`` agree."""
    bifrost = Bifrost(client=admin)
    art_rows = (
        bifrost.sql(
            "SELECT path, kind, storage_path FROM bifrost.experiments.artifacts "
            "WHERE run_id = $1 AND kind = 'file'",
            [latest_run_id],
        )
        .to_arrow()
        .to_pylist()
    )
    by_path = {row["path"]: row["storage_path"] for row in art_rows}
    assert {PLOT_LOGICAL_PATH, TABLE_LOGICAL_PATH} <= set(by_path), by_path
    assert latest_plot_ref.uid is not None and latest_table_ref.uid is not None
    assert latest_plot_ref.uid in by_path[PLOT_LOGICAL_PATH], by_path
    assert latest_table_ref.uid in by_path[TABLE_LOGICAL_PATH], by_path

    expected_by_storage_path = {
        by_path[PLOT_LOGICAL_PATH]: (
            latest_plot_ref.uid,
            LATEST_TRIAL.plot_sha256(),
            LATEST_TRIAL.plot_path.stat().st_size,
        ),
        by_path[TABLE_LOGICAL_PATH]: (
            latest_table_ref.uid,
            LATEST_TRIAL.table_sha256(),
            LATEST_TRIAL.table_path.stat().st_size,
        ),
    }
    obj_rows = (
        bifrost.sql(
            "SELECT storage_path, subject_card_uid, sha256, size_bytes "
            "FROM bifrost.storage.objects "
            "WHERE storage_path IN ($1, $2) AND state = 'completed'",
            [by_path[PLOT_LOGICAL_PATH], by_path[TABLE_LOGICAL_PATH]],
        )
        .to_arrow()
        .to_pylist()
    )
    seen: dict[str, dict[str, Any]] = {row["storage_path"]: row for row in obj_rows}
    for storage_path, (card_uid, expected_hex, expected_size) in expected_by_storage_path.items():
        assert storage_path in seen, f"missing bifrost.storage.objects row for {storage_path}"
        row = seen[storage_path]
        assert row["subject_card_uid"] == card_uid, row
        assert int(row["size_bytes"]) == expected_size, row
        stored_sha = str(row["sha256"])
        expected_b64 = base64.b64encode(bytes.fromhex(expected_hex)).decode("ascii")
        assert stored_sha in (expected_hex, expected_b64), (
            f"storage object sha256 {stored_sha!r} matched neither hex nor base64 for {storage_path}"
        )


def _is_work_download(call: Mapping[str, Any]) -> bool:
    args = call.get("arguments")
    return (
        isinstance(args, dict)
        and str(args.get("destination", "")).startswith("/work/")
        and int(call.get("returned_bytes", 0)) > 0
    )


def _is_work_open(call: Mapping[str, Any]) -> bool:
    args = call.get("arguments")
    if not isinstance(args, dict):
        return False
    source = args.get("source")
    if not isinstance(source, dict):
        return False
    workspace = source.get("workspace")
    return (
        isinstance(workspace, dict)
        and str(workspace.get("path", "")).startswith("/work/")
        and int(call.get("returned_bytes", 0)) > 0
    )


def run_experiment_review_journey(
    config: ExperimentReviewConfig,
    *,
    require_work_download: bool | None = None,
) -> ExperimentReviewOutcome:
    """Execute the full public Python Experiment review journey in offline or live mode."""
    enforce_work_download = (
        (not config.live) if require_work_download is None else require_work_download
    )
    experiment_name = "region-segment-review"
    outcome: ExperimentReviewOutcome | None = None
    with (
        nullcontext(None) if config.live else experiment_review_mock() as recorder,
        WyrdTestServer(
            mutate_env=False,
            verification_runtime=True,
            live_providers=config.live,
            provider_base_url=recorder.url if recorder is not None else None,
        ) as server,
    ):
        admin = WyrdClient(
            server_url=server.base_url,
            credential=server.api_key,
            grpc_url=server.grpc_url,
        )
        _deploy_openai_for_review(admin, config)
        state = WyrdState.declare(_build_review_service(config.model), client=admin)

        older_run_id, _older_plot_ref, _older_table_ref = _record_trial(
            admin, server, experiment_name, "trial-older", OLDER_TRIAL
        )
        latest_run_id, latest_plot_ref, latest_table_ref = _record_trial(
            admin, server, experiment_name, "trial-latest", LATEST_TRIAL
        )
        assert latest_run_id != older_run_id

        # Verify public search_runs orders latest finished Run first before submitting.
        def latest_first() -> str | None:
            page = search_runs(
                {
                    "experiment": experiment_name,
                    "statuses": ["finished"],
                    "limit": 10,
                },
                client=admin,
            )
            if len(page.items) >= 2 and page.items[0].run_id == latest_run_id:
                return page.items[0].run_id
            return None

        _wait_until(latest_first, "latest finished Run ordering in search_runs")

        # Submit through the public queued execution interface on an observed subject Run.
        started_monotonic = time.monotonic()
        with _review_payload_capture(admin):
            observed = state.run()
            assert observed.run_id != latest_run_id
            assert observed.run_id != older_run_id
            execution = observed.observe.submit(
                "experiment-review", experiment_name=experiment_name
            )
            assert isinstance(execution, Execution)
            result = execution.wait_typed(WAIT_SECONDS, ExperimentReviewReport)
        elapsed_seconds = time.monotonic() - started_monotonic

        status = execution.status()
        details = execution.details_typed(ExperimentReviewReport)
        server.flush_bifrost(to="published")
        passed_flag: Literal["pass", "fail"] = (
            "pass" if status["status"] == "completed" and result.verdict == "passed" else "fail"
        )
        usage, scorecard = _measure_gateway_usage_and_scorecard(
            admin,
            observed.run_id,
            model=config.model,
            elapsed_seconds=elapsed_seconds,
            outcome=passed_flag,
        )
        print(format_benchmark_scorecard(scorecard))

        [req_result] = result.requirements
        [req_details] = details["outcome"]["requirements"]
        tool_calls: Sequence[Mapping[str, Any]] = list(req_details.get("tool_calls") or [])
        report = req_result.get("data")

        try:
            assert status["status"] == "completed", _format_review_diagnostics(
                stage="delivery",
                detail=f"execution status was {status['status']!r}",
                older_run_id=older_run_id,
                latest_run_id=latest_run_id,
                report=report,
                tool_calls=tool_calls,
                usage=usage,
            )
            assert result.verdict == "passed", _format_review_diagnostics(
                stage="interpretation",
                detail=f"verdict was {result.verdict!r}: {req_result.get('reason')}",
                older_run_id=older_run_id,
                latest_run_id=latest_run_id,
                report=report,
                tool_calls=tool_calls,
                usage=usage,
            )
            assert report is not None, _format_review_diagnostics(
                stage="interpretation",
                detail="missing structured report data",
                older_run_id=older_run_id,
                latest_run_id=latest_run_id,
                report=None,
                tool_calls=tool_calls,
                usage=usage,
            )

            # Selection assertions.
            assert report.selected_run_id == latest_run_id, _format_review_diagnostics(
                stage="selection",
                detail=f"selected Run {report.selected_run_id!r} != latest {latest_run_id!r}",
                older_run_id=older_run_id,
                latest_run_id=latest_run_id,
                report=report,
                tool_calls=tool_calls,
                usage=usage,
            )
            assert report.selected_run_id != older_run_id
            assert (report.plot_artifact_uid, report.plot_artifact_version) == (
                latest_plot_ref.uid,
                latest_plot_ref.version,
            ), _format_review_diagnostics(
                stage="selection",
                detail="reported plot Artifact version/UID disagreed with latest Run plot",
                older_run_id=older_run_id,
                latest_run_id=latest_run_id,
                report=report,
                tool_calls=tool_calls,
                usage=usage,
            )
            assert (report.table_artifact_uid, report.table_artifact_version) == (
                latest_table_ref.uid,
                latest_table_ref.version,
            ), _format_review_diagnostics(
                stage="selection",
                detail="reported table Artifact version/UID disagreed with latest Run table",
                older_run_id=older_run_id,
                latest_run_id=latest_run_id,
                report=report,
                tool_calls=tool_calls,
                usage=usage,
            )

            # Delivery assertions: required tools ran (and /work download+open when enforced).
            called_tools = {str(call["tool"]) for call in tool_calls if not call.get("error")}
            required_tools = (
                "experiments.search_runs",
                "experiments.list_artifacts",
                "artifacts.open",
            ) + (("artifacts.download",) if enforce_work_download else ())
            for required_tool in required_tools:
                assert required_tool in called_tools, _format_review_diagnostics(
                    stage="delivery",
                    detail=f"required tool {required_tool!r} did not succeed",
                    older_run_id=older_run_id,
                    latest_run_id=latest_run_id,
                    report=report,
                    tool_calls=tool_calls,
                    usage=usage,
                )
            if enforce_work_download:
                download_calls = [
                    call
                    for call in tool_calls
                    if call["tool"] == "artifacts.download" and not call.get("error")
                ]
                assert any(_is_work_download(call) for call in download_calls), (
                    _format_review_diagnostics(
                        stage="delivery",
                        detail="no successful artifacts.download to /work recorded",
                        older_run_id=older_run_id,
                        latest_run_id=latest_run_id,
                        report=report,
                        tool_calls=tool_calls,
                        usage=usage,
                    )
                )
                open_calls = [
                    call
                    for call in tool_calls
                    if call["tool"] == "artifacts.open" and not call.get("error")
                ]
                assert any(_is_work_open(call) for call in open_calls), _format_review_diagnostics(
                    stage="delivery",
                    detail="no successful artifacts.open of a downloaded /work path recorded",
                    older_run_id=older_run_id,
                    latest_run_id=latest_run_id,
                    report=report,
                    tool_calls=tool_calls,
                    usage=usage,
                )

            # Interpretation assertions: exact plot-only and table-only facts + valid citations.
            assert (report.plot_max_category.strip().lower(), report.plot_max_value) == (
                LATEST_TRIAL.plot_max_category,
                LATEST_TRIAL.plot_max_value,
            ), _format_review_diagnostics(
                stage="interpretation",
                detail="plot max category/value did not match latest plot",
                older_run_id=older_run_id,
                latest_run_id=latest_run_id,
                report=report,
                tool_calls=tool_calls,
                usage=usage,
            )
            assert (report.table_selected_count, report.table_total) == (
                LATEST_TRIAL.table_selected_count,
                LATEST_TRIAL.table_total,
            ), _format_review_diagnostics(
                stage="interpretation",
                detail="table selected count / total did not match latest table",
                older_run_id=older_run_id,
                latest_run_id=latest_run_id,
                report=report,
                tool_calls=tool_calls,
                usage=usage,
            )
            citations = req_result.get("citations") or []
            rejected_citations = req_result.get("rejected_citations") or []
            assert citations and not rejected_citations, _format_review_diagnostics(
                stage="interpretation",
                detail=f"citations={citations} rejected={rejected_citations}",
                older_run_id=older_run_id,
                latest_run_id=latest_run_id,
                report=report,
                tool_calls=tool_calls,
                usage=usage,
            )
            evidence_slots = details["outcome"]["evidence"]
            cited_uids: set[str] = set()
            for citation in citations:
                ev = evidence_slots.get(citation["slot"])
                if ev is not None and ev["kind"] == "artifact":
                    uid = ev["artifact"].get("uid")
                    if uid is not None:
                        cited_uids.add(uid)
            assert latest_plot_ref.uid in cited_uids and latest_table_ref.uid in cited_uids, (
                _format_review_diagnostics(
                    stage="interpretation",
                    detail=f"citations did not cover both latest plot and table Artifacts; cited_uids={cited_uids}",
                    older_run_id=older_run_id,
                    latest_run_id=latest_run_id,
                    report=report,
                    tool_calls=tool_calls,
                    usage=usage,
                )
            )
        except AssertionError as exc:
            raise ExperimentReviewFailure(str(exc), usage=usage, scorecard=scorecard) from exc

        # Agreement with Bifrost experiment artifacts and storage objects.
        _assert_bifrost_artifact_agreement(admin, latest_run_id, latest_plot_ref, latest_table_ref)

        outcome = ExperimentReviewOutcome(
            older_run_id=older_run_id,
            latest_run_id=latest_run_id,
            latest_plot_ref=latest_plot_ref,
            latest_table_ref=latest_table_ref,
            execution_id=execution.id,
            report=report,
            usage=usage,
            recorder=recorder,
            scorecard=scorecard,
        )
    assert outcome is not None
    return outcome
