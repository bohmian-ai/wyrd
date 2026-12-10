"""Bifrost gateway payload capture, span correlation, and telemetry helpers.

Enables the public gateway capture policy in ``payload`` mode for both
``request`` and ``response`` and restores the previous policy on exit (even on
failure). Queries ``bifrost.gateway.calls`` and ``bifrost.traces.spans`` via
public ``Bifrost`` handles after ``server.flush_bifrost(to="published")``,
correlates execution/check records to spans and gateway calls by recorded IDs,
resolves captured binary payload objects through ``/v1/gateway/payload-objects/{digest}``,
and verifies delivered media/text/cells and final answers.
"""

from __future__ import annotations

import hashlib
import io
import json
from collections.abc import Generator, Mapping
from contextlib import contextmanager
from dataclasses import dataclass
from typing import Any, Literal

import httpx
from PIL import Image
from wyrd.bifrost import Bifrost, QueryParam
from wyrd.cards import CardRef
from wyrd.client import WyrdClient
from wyrd.gateway_admin import Gateway, GatewayCapturePolicyWrite
from wyrd.testing import WyrdTestServer

from ._artifact_fixtures import ALL_DIALECTS, ArtifactFixtureSpec, Dialect, ReadKind

DIALECT_TO_INGRESS: dict[Dialect, str] = {
    "openai_chat": "openai_chat_completions",
    "openai_responses": "openai_responses",
    "anthropic_messages": "anthropic_messages",
    "gemini_generate_content": "gemini_generate_content",
}


@dataclass(frozen=True)
class CheckTelemetry:
    """Measured execution telemetry for one (format, read_kind, dialect) check."""

    fmt: str
    read_kind: ReadKind
    dialect: Dialect
    status: Literal["pass", "fail", "unperformed"]
    model: str
    requests: int
    input_tokens: int
    output_tokens: int
    reasoning_tokens: int
    elapsed_seconds: float
    coverage: Literal["full", "partial"] = "full"


@contextmanager
def payload_capture_enabled(admin: WyrdClient) -> Generator[None]:
    """Enable gateway ``payload`` capture for request+response and restore on exit."""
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


def _decode_variant(value: Any) -> Any:
    """Normalize a Bifrost Variant value returned by PyArrow into Python JSON types."""
    if value is None:
        return None
    if isinstance(value, (dict, list, int, float, bool)):
        return value
    if isinstance(value, (bytes, bytearray)):
        return json.loads(value.decode("utf-8"))
    if isinstance(value, str):
        try:
            return json.loads(value)
        except json.JSONDecodeError:
            return value
    return value


def _query_bifrost(
    admin: WyrdClient, sql: str, params: list[QueryParam] | None = None
) -> list[dict[str, Any]]:
    return Bifrost(client=admin).sql(sql, params=params).to_arrow().to_pylist()


def _fetch_payload_object(server: WyrdTestServer, admin: WyrdClient, digest: str) -> bytes:
    """Fetch captured binary bytes through the authorized payload-object read endpoint."""
    token = admin.access_token()
    response = httpx.get(
        f"{server.base_url}/v1/gateway/payload-objects/{digest}",
        headers={"authorization": f"Bearer {token}"},
        timeout=30.0,
    )
    assert response.status_code == 200, (
        f"payload object fetch failed for {digest}: {response.status_code} {response.text}"
    )
    raw = response.content
    computed = f"sha256:{hashlib.sha256(raw).hexdigest()}"
    assert computed == digest, f"payload object digest mismatch: {computed} != {digest}"
    return raw


def _sum_usage(calls: list[dict[str, Any]]) -> tuple[int, int, int]:
    """Return ``(input_tokens, output_tokens, reasoning_tokens)`` across ``calls``."""
    input_tokens = 0
    output_tokens = 0
    reasoning_tokens = 0
    for row in calls:
        for entry in row.get("usage") or []:
            dim = entry.get("dimension")
            qty = int(float(entry.get("quantity", "0")))
            if dim == "input_tokens":
                input_tokens += qty
            elif dim == "output_tokens":
                output_tokens += qty
            elif dim == "reasoning_tokens":
                reasoning_tokens += qty
    return input_tokens, output_tokens, reasoning_tokens


def _extract_open_result_from_payload(payload_text: str) -> dict[str, Any] | None:
    """Extract the parsed ``artifacts.open`` tool result JSON embedded in a gateway request."""
    # Locate JSON objects carrying `"original"` and `"content"` inside the serialized request.
    # Both nested strings (escaped JSON in OpenAI/Anthropic) and structured objects (Gemini)
    # are supported.
    decoder = json.JSONDecoder()
    # First check unescaped JSON objects.
    idx = 0
    while True:
        pos = payload_text.find('"original"', idx)
        if pos == -1:
            break
        start = payload_text.rfind("{", 0, pos)
        if start != -1:
            try:
                obj, _ = decoder.raw_decode(payload_text[start:])
                if (
                    isinstance(obj, dict)
                    and "original" in obj
                    and "content" in obj
                    and "sha256" in obj
                ):
                    return obj
            except json.JSONDecodeError:
                pass
        idx = pos + 1

    # Also inspect JSON-encoded string literals (e.g. tool message content strings).
    idx = 0
    while True:
        pos = payload_text.find('\\"original\\"', idx)
        if pos == -1:
            break
        quote_start = payload_text.rfind('"', 0, pos)
        if quote_start != -1:
            try:
                unescaped, _ = decoder.raw_decode(payload_text[quote_start:])
                if isinstance(unescaped, str):
                    parsed = json.loads(unescaped)
                    if (
                        isinstance(parsed, dict)
                        and "original" in parsed
                        and "content" in parsed
                        and "sha256" in parsed
                    ):
                        return parsed
            except json.JSONDecodeError:
                pass
        idx = pos + 1
    return None


def _assert_tool_records(
    req: Mapping[str, Any],
    artifact_ref: CardRef,
    fixture: ArtifactFixtureSpec,
    read_kind: ReadKind,
) -> str:
    """Assert successful ``artifacts.download`` and ``artifacts.open`` tool records.

    Returns the verified ``/work/...`` workspace path downloaded and opened.
    """
    dialect = req["id"]
    tool_calls = req.get("tool_calls") or []
    assert tool_calls, f"{dialect}: missing tool_calls on RequirementDetails"

    downloads = [tc for tc in tool_calls if tc.get("tool") == "artifacts.download"]
    opens = [tc for tc in tool_calls if tc.get("tool") == "artifacts.open"]
    assert downloads, f"{dialect}: no artifacts.download tool record in {tool_calls}"
    assert opens, f"{dialect}: no artifacts.open tool record in {tool_calls}"

    dl = downloads[-1]
    assert dl.get("error") is None, f"{dialect}: artifacts.download failed: {dl}"
    assert dl.get("recipient") == "model", f"{dialect}: unexpected download recipient: {dl}"
    assert dl.get("returned_bytes", 0) > 0, f"{dialect}: zero download returned_bytes: {dl}"
    assert dl.get("output_sha256"), f"{dialect}: missing download output_sha256: {dl}"
    dl_args = dl.get("arguments") or {}
    dl_card = dl_args.get("card") or {}
    assert dl_card.get("name") == artifact_ref.name, f"{dialect}: wrong downloaded card: {dl_args}"
    assert dl_card.get("version") == artifact_ref.version, (
        f"{dialect}: wrong downloaded version: {dl_args}"
    )
    assert dl_args.get("path") == fixture.filename, f"{dialect}: wrong downloaded path: {dl_args}"
    work_path = str(dl_args.get("destination", ""))
    assert work_path.startswith("/work/"), (
        f"{dialect}: download destination not in /work: {dl_args}"
    )

    op = opens[-1]
    assert op.get("error") is None, f"{dialect}: artifacts.open failed: {op}"
    assert op.get("recipient") == "model", f"{dialect}: unexpected open recipient: {op}"
    assert op.get("returned_bytes", 0) > 0, f"{dialect}: zero open returned_bytes: {op}"
    assert op.get("output_sha256"), f"{dialect}: missing open output_sha256: {op}"
    op_args = op.get("arguments") or {}
    assert op_args.get("source") == {"workspace": {"path": work_path}}, (
        f"{dialect}: artifacts.open did not open downloaded workspace path {work_path}: {op_args}"
    )
    selection = op_args.get("selection")
    assert isinstance(selection, dict) and read_kind in selection, (
        f"{dialect}: artifacts.open selection {selection!r} did not select {read_kind!r}"
    )
    return work_path


def verify_bifrost_capture_and_collect_telemetry(
    *,
    server: WyrdTestServer,
    admin: WyrdClient,
    run_id: str,
    details: Mapping[str, Any],
    artifact_ref: CardRef,
    fixture: ArtifactFixtureSpec,
    read_kind: ReadKind,
    elapsed_seconds: float,
    coverage: Literal["full", "partial"] = "full",
) -> list[CheckTelemetry]:
    """Verify Bifrost gateway capture, spans, and tool continuity for all 4 checks."""
    server.flush_bifrost(to="published")

    call_rows = _query_bifrost(
        admin,
        "SELECT call_id, ingress_dialect, requested_model, resolved_model, outcome, "
        "usage, capture_policy_version, request_payload, response_payload, "
        "payload_object_refs, started_at "
        "FROM bifrost.gateway.calls "
        "WHERE run_id = $1 "
        "ORDER BY started_at",
        params=[run_id],
    )
    assert call_rows, f"no bifrost.gateway.calls rows published for run_id={run_id}"

    span_rows = _query_bifrost(
        admin,
        "SELECT trace_id, span_id, name, attributes, gen_ai_operation_name, "
        "gen_ai_provider_name, gen_ai_request_model "
        "FROM bifrost.traces.spans "
        "WHERE run_id = $1",
        params=[run_id],
    )
    assert span_rows, f"no bifrost.traces.spans rows published for run_id={run_id}"

    # Build call_id -> matching spans correlation map strictly by recorded gateway_call_id.
    spans_by_call_id: dict[str, list[dict[str, Any]]] = {}
    for span in span_rows:
        attrs = _decode_variant(span.get("attributes")) or {}
        if isinstance(attrs, dict):
            gcid = attrs.get("gateway_call_id") or attrs.get("wyrd.gateway.call_id")
            if isinstance(gcid, str):
                spans_by_call_id.setdefault(gcid, []).append(span)

    calls_by_ingress: dict[str, list[dict[str, Any]]] = {}
    for row in call_rows:
        assert row["outcome"] == "succeeded", f"gateway call failed: {row}"
        assert row["request_payload"] is not None, (
            f"request_payload is null (metadata-only capture?): call_id={row['call_id']}"
        )
        assert row["response_payload"] is not None, (
            f"response_payload is null (metadata-only capture?): call_id={row['call_id']}"
        )
        assert row["call_id"] in spans_by_call_id, (
            f"gateway call_id={row['call_id']} has no correlated bifrost.traces.spans row"
        )
        calls_by_ingress.setdefault(row["ingress_dialect"], []).append(row)

    reqs_by_id = {req["id"]: req for req in details["outcome"]["requirements"]}
    telemetry: list[CheckTelemetry] = []

    for dialect in ALL_DIALECTS:
        req = reqs_by_id[dialect]
        work_path = _assert_tool_records(req, artifact_ref, fixture, read_kind)

        ingress = DIALECT_TO_INGRESS[dialect]
        dialect_calls = calls_by_ingress.get(ingress, [])
        assert len(dialect_calls) >= 2, (
            f"{dialect}: expected multi-turn tool+answer gateway calls, got {len(dialect_calls)}"
        )

        # Find the post-open captured request carrying the artifacts.open tool result.
        post_open_call: dict[str, Any] | None = None
        post_open_result: dict[str, Any] | None = None
        post_open_req_text = ""
        for row in dialect_calls:
            req_obj = _decode_variant(row["request_payload"])
            req_text = json.dumps(req_obj)
            if work_path in req_text and fixture.sha256 in req_text:
                parsed_open = _extract_open_result_from_payload(req_text)
                if parsed_open is not None:
                    post_open_call = row
                    post_open_result = parsed_open
                    post_open_req_text = req_text
                    break

        assert post_open_call is not None and post_open_result is not None, (
            f"{dialect}: no captured post-open gateway request carrying workspace path "
            f"{work_path!r} and original sha256 {fixture.sha256}"
        )

        # Verify exact Artifact UID/version/path continuity in the captured post-open request.
        orig = post_open_result["original"]
        assert orig["path"] == fixture.filename, f"{dialect}: unexpected original path: {orig}"
        assert orig["card"]["uid"] == str(artifact_ref.uid), (
            f"{dialect}: original UID mismatch: {orig} vs {artifact_ref.uid}"
        )
        assert orig["card"]["version"] == artifact_ref.version, (
            f"{dialect}: original version mismatch: {orig}"
        )
        assert post_open_result["source"] == {"workspace": {"path": work_path}}, (
            f"{dialect}: workspace source mismatch in captured open result: {post_open_result}"
        )

        if read_kind == "image":
            refs = post_open_call.get("payload_object_refs") or []
            assert refs, (
                f"{dialect}: image read_kind captured no payload_object_refs in "
                f"call_id={post_open_call['call_id']}"
            )
            matched_refs = [r for r in refs if r["digest"] in post_open_req_text]
            assert matched_refs, (
                f"{dialect}: payload_object_refs {refs} not referenced in request_payload"
            )
            img_meta = post_open_result["content"]["image"]
            ref = matched_refs[-1]
            assert ref["content_type"] == img_meta["mime_type"], (
                f"{dialect}: ref MIME {ref['content_type']!r} != opened {img_meta['mime_type']!r}"
            )
            delivered_bytes = _fetch_payload_object(server, admin, ref["digest"])
            assert len(delivered_bytes) == ref["size_bytes"] > 0
            with Image.open(io.BytesIO(delivered_bytes)) as img:
                assert img.size == (img_meta["width"], img_meta["height"]), (
                    f"{dialect}: captured image dims {img.size} != "
                    f"opened {(img_meta['width'], img_meta['height'])}"
                )
            # Keep original digest distinct from rendered/transcoded bytes:
            # GIF, TIFF, and PDF are rendered to PNG by artifacts.open.
            delivered_hex = hashlib.sha256(delivered_bytes).hexdigest()
            if fixture.fmt in ("gif", "tiff", "pdf"):
                assert ref["content_type"] == "image/png"
                assert delivered_hex != fixture.sha256, (
                    f"{dialect}/{fixture.fmt}: rendered PNG unexpectedly matched raw source digest"
                )
            else:
                assert delivered_hex == fixture.sha256
        else:
            assert fixture.expected_fact in post_open_req_text, (
                f"{dialect}: expected fact {fixture.expected_fact!r} not found in captured "
                f"post-open {read_kind} request payload"
            )

        # Verify the final captured response_payload carries the expected fact.
        final_resp = _decode_variant(dialect_calls[-1]["response_payload"])
        final_resp_text = json.dumps(final_resp)
        assert fixture.expected_fact in final_resp_text, (
            f"{dialect}: final captured response_payload missing expected fact "
            f"{fixture.expected_fact!r}"
        )

        # Record per-check telemetry.
        resolved = dialect_calls[-1].get("resolved_model") or dialect_calls[-1]["requested_model"]
        actual_model = resolved.get("model", "unknown")
        in_tok, out_tok, reason_tok = _sum_usage(dialect_calls)
        telemetry.append(
            CheckTelemetry(
                fmt=fixture.fmt,
                read_kind=read_kind,
                dialect=dialect,
                status="pass" if req["outcome"] == "passed" else "fail",
                model=str(actual_model),
                requests=len(dialect_calls),
                input_tokens=in_tok,
                output_tokens=out_tok,
                reasoning_tokens=reason_tok,
                elapsed_seconds=elapsed_seconds,
                coverage=coverage,
            )
        )

    return telemetry
