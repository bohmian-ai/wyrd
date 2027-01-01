"""Unmodified Anthropic and Google GenAI clients call the Wyrd gateway natively.

Each client holds a Wyrd access token, or a static Wyrd API key the gateway
exchanges for one, in its own API-key slot, the way a LiteLLM-style proxy is
used. The server's built-in adapters reach the shared
recording upstream, which proves the operator provider key, never the caller
token, travels upstream, and each call is recorded in ``bifrost.gateway.calls``.
"""

from __future__ import annotations

from typing import Any, Literal

import anthropic
import openai
import pytest
from anthropic.types import MessageParam, TextBlock
from google import genai
from google.genai import errors as genai_errors
from google.genai import types as genai_types
from wyrd.gateway_admin import Gateway
from wyrd.testing import WyrdTestServer

from ...upstream import Receiver
from ..support import client_of
from .support import (
    PROVIDER_KEY,
    access_token,
    assert_upstream_credentials,
    calls,
    capabilities,
    deploy,
    usage,
)

pytestmark = pytest.mark.integration

MESSAGES: list[MessageParam] = [{"role": "user", "content": "hi"}]


@pytest.fixture
def anthropic_gateway(
    gateway_server: tuple[WyrdTestServer, Receiver],
) -> tuple[WyrdTestServer, Receiver]:
    """A server with one Anthropic chat deployment and metadata capture."""
    server, upstream = gateway_server
    deploy(server, "anthropic")
    Gateway(client_of(server)).put_capture_policy({"mode": "metadata", "payload_fields": []})
    return server, upstream


@pytest.fixture
def gemini_gateway(
    gateway_server: tuple[WyrdTestServer, Receiver],
) -> tuple[WyrdTestServer, Receiver]:
    """A server with one Gemini chat deployment and metadata capture."""
    server, upstream = gateway_server
    deploy(server, "gemini")
    Gateway(client_of(server)).put_capture_policy({"mode": "metadata", "payload_fields": []})
    return server, upstream


def anthropic_client(
    server: WyrdTestServer, token: str, default_headers: dict[str, str] | None = None
) -> anthropic.Anthropic:
    """The official Anthropic client pointed at the gateway with ``token`` as its API key."""
    return anthropic.Anthropic(
        base_url=server.base_url, api_key=token, max_retries=0, default_headers=default_headers
    )


def gemini_client(server: WyrdTestServer, token: str, **headers: str) -> genai.Client:
    """The official Google GenAI client pointed at the gateway with ``token`` as its API key."""
    options = genai_types.HttpOptions(
        base_url=server.base_url, headers=headers or None, retry_options=None
    )
    return genai.Client(api_key=token, http_options=options)


def native_turns(server: WyrdTestServer, token: str, address: str, dialect: str) -> list[set[str]]:
    """The feature sets discovery vouches for when ``address`` is called in ``dialect``."""
    client = openai.OpenAI(base_url=f"{server.base_url}/v1", api_key=token, max_retries=0)
    items: list[dict[str, Any]] = capabilities(client, token)["items"]
    [entry] = [
        entry
        for item in items
        if item["address"] == address
        for entry in item["operations"]
        if entry["dialect"] == dialect
    ]
    assert entry["refused"] == [], "a native body is the supplier's to judge"
    return [set(verified["features"]) for verified in entry["verified"]]


TEXT_TURNS = [{"conversation"}, {"conversation", "streaming"}]
"""The turns the clients here complete in each native dialect."""

TOOL_TURN = {"conversation", "streaming", "function_tools", "tool_choice_auto"}
"""The turn Claude Code and Antigravity complete in ``test:gateway:coding-clients``."""


def test_reviewed_anthropic_model_is_discovered_for_its_native_turns(
    gateway_server: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = gateway_server
    deploy(server, "anthropic", models=["claude-sonnet-4-6", "claude-sonnet-5"])
    token = server.access_token()

    reviewed, sibling = (
        native_turns(server, token, f"anthropic/{model}", "anthropic_messages")
        for model in ("claude-sonnet-4-6", "claude-sonnet-5")
    )

    assert reviewed == [*TEXT_TURNS, TOOL_TURN]
    assert sibling == [], "only the exact reviewed model is vouched for"
    assert upstream.deliveries == [], "discovery contacts no supplier"


def test_anthropic_client_calls_and_streams_through_the_gateway(
    anthropic_gateway: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = anthropic_gateway
    token = server.access_token()
    client = anthropic_client(server, token)

    message = client.messages.create(
        model="anthropic/claude-sonnet-4-6", max_tokens=16, messages=MESSAGES
    )
    with client.messages.stream(
        model="anthropic/claude-sonnet-4-6", max_tokens=16, messages=MESSAGES
    ) as stream:
        streamed = "".join(stream.text_stream)
        final = stream.get_final_message()

    (block,) = message.content
    assert isinstance(block, TextBlock)
    assert block.text == "hi"
    assert (message.model, final.model) == ("claude-sonnet-4-6", "claude-sonnet-4-6")
    assert (message.usage.input_tokens, message.usage.output_tokens) == (5, 3)
    assert (streamed, final.stop_reason) == ("hi", "end_turn")
    assert (final.usage.input_tokens, final.usage.output_tokens) == (5, 3)
    assert [
        (delivery.path, delivery.body["model"], delivery.body["max_tokens"])
        for delivery in upstream.deliveries
    ] == [("/v1/messages", "claude-sonnet-4-6", 16)] * 2
    assert_upstream_credentials(upstream, "x-api-key", PROVIDER_KEY, token)


def test_anthropic_client_reads_the_supplier_error_unchanged(
    anthropic_gateway: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = anthropic_gateway
    client = anthropic_client(server, server.access_token())
    refusal = {
        "type": "error",
        "error": {"type": "invalid_request_error", "message": "messages: too long"},
    }
    upstream.refusal = (400, refusal)

    with pytest.raises(anthropic.BadRequestError) as buffered:
        client.messages.create(
            model="anthropic/claude-sonnet-4-6", max_tokens=16, messages=MESSAGES
        )
    with (
        pytest.raises(anthropic.BadRequestError) as streamed,
        client.messages.stream(
            model="anthropic/claude-sonnet-4-6", max_tokens=16, messages=MESSAGES
        ),
    ):
        pass

    assert (buffered.value.body, streamed.value.body) == (refusal, refusal)
    assert len(upstream.deliveries) == 2


def test_anthropic_client_authenticates_with_a_wyrd_api_key(
    anthropic_gateway: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = anthropic_gateway
    api_key = server.bootstrap_service(["workload"], name="anthropic-key-caller")
    client = anthropic.Anthropic(base_url=server.base_url, api_key=api_key, max_retries=0)

    message = client.messages.create(
        model="anthropic/claude-sonnet-5", max_tokens=16, messages=MESSAGES
    )
    with client.messages.stream(
        model="anthropic/claude-sonnet-5", max_tokens=16, messages=MESSAGES
    ) as stream:
        streamed = "".join(stream.text_stream)

    (block,) = message.content
    assert isinstance(block, TextBlock)
    assert (block.text, streamed) == ("hi", "hi")
    assert len(upstream.deliveries) == 2
    assert_upstream_credentials(upstream, "x-api-key", PROVIDER_KEY, api_key)


def test_anthropic_refusals_never_reach_the_provider(
    anthropic_gateway: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = anthropic_gateway
    token = server.access_token()
    viewer_key = server.bootstrap_service(["viewer"], name="native-reader")

    with pytest.raises(anthropic.PermissionDeniedError) as denied:
        anthropic_client(server, access_token(server, viewer_key)).messages.create(
            model="anthropic/claude-sonnet-5", max_tokens=16, messages=MESSAGES
        )
    ambiguous_client = anthropic_client(
        server, token, default_headers={"Authorization": f"Bearer {token}"}
    )
    with pytest.raises(anthropic.BadRequestError) as ambiguous:
        ambiguous_client.messages.create(
            model="anthropic/claude-sonnet-5", max_tokens=16, messages=MESSAGES
        )

    assert denied.value.response.json()["error"]["code"] == "WYRD_PERMISSION_403_DENIED_RBAC"
    assert ambiguous.value.response.json()["error"]["code"] == "WYRD_AUTH_400_BAD_TOKEN_FORMAT"
    assert upstream.deliveries == []


def test_anthropic_calls_are_recorded_with_their_usage(
    anthropic_gateway: tuple[WyrdTestServer, Receiver],
) -> None:
    server, _ = anthropic_gateway
    client = anthropic_client(server, server.access_token())
    client.messages.create(model="anthropic/claude-sonnet-5", max_tokens=16, messages=MESSAGES)
    with client.messages.stream(
        model="anthropic/claude-sonnet-5", max_tokens=16, messages=MESSAGES
    ) as stream:
        stream.get_final_message()

    rows = calls(
        server,
        "ingress_dialect = 'anthropic_messages'",
        "sub_principal_id, usage, streaming, outcome",
    )

    assert len({row["sub_principal_id"] for row in rows} - {None}) == 1
    assert sorted(row["streaming"] for row in rows) == [False, True]
    assert {row["outcome"] for row in rows} == {"succeeded"}
    assert usage(rows) == {("input_tokens", "5"), ("output_tokens", "3")}


def test_gemini_client_calls_and_streams_through_the_gateway(
    gemini_gateway: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = gemini_gateway
    token = server.access_token()
    client = gemini_client(server, token)

    answer = client.models.generate_content(model="gemini/gemini-2.5-flash", contents="hi")
    chunks = list(
        client.models.generate_content_stream(model="gemini/gemini-2.5-flash", contents="hi")
    )

    assert answer.text == "hi"
    assert answer.usage_metadata is not None
    assert answer.usage_metadata.prompt_token_count == 7
    assert "".join(chunk.text or "" for chunk in chunks) == "hi"
    final_candidates = chunks[-1].candidates
    assert final_candidates is not None
    assert final_candidates[0].finish_reason == genai_types.FinishReason.STOP
    assert [delivery.path for delivery in upstream.deliveries] == [
        "/v1beta/models/gemini-2.5-flash:generateContent",
        "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse",
    ]
    assert_upstream_credentials(upstream, "x-goog-api-key", PROVIDER_KEY, token)


GEMINI_35 = "/v1beta/models/gemini-3.5-flash"
VERTEX_35 = "/v1/projects/acme/locations/us-central1/publishers/google/models/gemini-3.5-flash"


@pytest.mark.parametrize(
    ("provider", "path", "header"),
    [
        ("gemini", GEMINI_35, ("x-goog-api-key", PROVIDER_KEY)),
        ("vertex", VERTEX_35, ("authorization", f"Bearer {PROVIDER_KEY}")),
    ],
)
def test_genai_client_reaches_gemini_3_5_flash_on_each_google_channel(
    gateway_server: tuple[WyrdTestServer, Receiver],
    provider: Literal["gemini", "vertex"],
    path: str,
    header: tuple[str, str],
) -> None:
    server, upstream = gateway_server
    deploy(
        server,
        provider,
        adapter={"vertex": {"project": "acme", "location": "us-central1"}}
        if provider == "vertex"
        else None,
        models=["gemini-3.5-flash"],
    )
    Gateway(client_of(server)).put_capture_policy({"mode": "metadata", "payload_fields": []})
    token = server.access_token()
    client = gemini_client(server, token)
    model = f"{provider}/gemini-3.5-flash"
    # Antigravity proves the tool turn on the Gemini API only.
    tools = [TOOL_TURN] if provider == "gemini" else []
    discovered = native_turns(server, token, model, "gemini_generate_content")
    assert discovered == [*TEXT_TURNS, *tools]
    config = genai_types.GenerateContentConfig(max_output_tokens=16)

    answer = client.models.generate_content(model=model, contents="hi", config=config)
    chunks = list(client.models.generate_content_stream(model=model, contents="hi", config=config))

    assert answer.text == "hi"
    assert "".join(chunk.text or "" for chunk in chunks) == "hi"
    for reported in (answer.usage_metadata, chunks[-1].usage_metadata):
        assert reported is not None
        assert (reported.prompt_token_count, reported.candidates_token_count) == (7, 2)
    assert [delivery.path for delivery in upstream.deliveries] == [
        f"{path}:generateContent",
        f"{path}:streamGenerateContent?alt=sse",
    ]
    assert [d.body["generationConfig"]["maxOutputTokens"] for d in upstream.deliveries] == [16, 16]

    upstream.refusal = (
        400,
        {"error": {"code": 400, "message": "too long", "status": "INVALID_ARGUMENT"}},
    )
    with pytest.raises(genai_errors.ClientError) as refused:
        client.models.generate_content(model=model, contents="hi", config=config)
    assert (refused.value.code, refused.value.status) == (400, "INVALID_ARGUMENT")
    assert refused.value.message == "too long"
    assert_upstream_credentials(upstream, *header, token)
    rows = calls(
        server,
        "ingress_dialect = 'gemini_generate_content' AND outcome = 'succeeded'",
        "resolved_model, usage, streaming",
    )
    assert sorted(row["streaming"] for row in rows) == [False, True]
    for row in rows:
        assert row["resolved_model"] == {"deployment": provider, "model": "gemini-3.5-flash"}
        assert usage([row]) == {("input_tokens", "7"), ("output_tokens", "2")}


def test_gemini_client_authenticates_with_a_wyrd_api_key(
    gemini_gateway: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = gemini_gateway
    api_key = server.bootstrap_service(["workload"], name="gemini-key-caller")
    client = genai.Client(
        api_key=api_key,
        http_options=genai_types.HttpOptions(base_url=server.base_url, retry_options=None),
    )

    answer = client.models.generate_content(model="gemini/gemini-2.5-flash", contents="hi")
    chunks = list(
        client.models.generate_content_stream(model="gemini/gemini-2.5-flash", contents="hi")
    )

    assert answer.text == "hi"
    assert "".join(chunk.text or "" for chunk in chunks) == "hi"
    assert len(upstream.deliveries) == 2
    assert_upstream_credentials(upstream, "x-goog-api-key", PROVIDER_KEY, api_key)


def test_gemini_refusals_never_reach_the_provider(
    gemini_gateway: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = gemini_gateway
    token = server.access_token()
    viewer_key = server.bootstrap_service(["viewer"], name="native-reader")

    reader = gemini_client(server, access_token(server, viewer_key))
    ambiguous_client = gemini_client(server, token, Authorization=f"Bearer {token}")
    caller = gemini_client(server, token)
    with pytest.raises(genai_errors.ClientError) as denied:
        reader.models.generate_content(model="gemini/gemini-2.5-flash", contents="hi")
    with pytest.raises(genai_errors.ClientError) as ambiguous:
        ambiguous_client.models.generate_content(model="gemini/gemini-2.5-flash", contents="hi")
    with pytest.raises(genai_errors.ClientError) as unaddressed:
        caller.models.generate_content(model="gemini-2.5-flash", contents="hi")

    assert (denied.value.code, denied.value.status) == (403, "PERMISSION_DENIED")
    assert (
        denied.value.details["error"]["details"][0]["reason"] == "WYRD_PERMISSION_403_DENIED_RBAC"
    )
    assert ambiguous.value.details["error"]["details"][0]["reason"] == (
        "WYRD_AUTH_400_BAD_TOKEN_FORMAT"
    )
    assert (unaddressed.value.code, unaddressed.value.status) == (400, "INVALID_ARGUMENT")
    assert unaddressed.value.details["error"]["details"][0]["reason"] == (
        "WYRD_GATEWAY_400_INVALID_REQUEST"
    )
    assert "<deployment>/<model>" in unaddressed.value.details["error"]["message"]
    assert upstream.deliveries == []


def test_gemini_calls_are_recorded_with_their_usage(
    gemini_gateway: tuple[WyrdTestServer, Receiver],
) -> None:
    server, _ = gemini_gateway
    client = gemini_client(server, server.access_token())
    client.models.generate_content(model="gemini/gemini-2.5-flash", contents="hi")
    list(client.models.generate_content_stream(model="gemini/gemini-2.5-flash", contents="hi"))

    rows = calls(
        server,
        "ingress_dialect = 'gemini_generate_content'",
        "sub_principal_id, usage, streaming, outcome",
    )

    assert len({row["sub_principal_id"] for row in rows} - {None}) == 1
    assert sorted(row["streaming"] for row in rows) == [False, True]
    assert {row["outcome"] for row in rows} == {"succeeded"}
    assert usage(rows) == {("input_tokens", "7"), ("output_tokens", "2")}
