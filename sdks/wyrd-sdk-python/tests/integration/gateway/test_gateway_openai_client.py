"""The unmodified OpenAI client calls every backend through the gateway's compatible surface.

The client holds a normal Wyrd access token, or a static Wyrd API key the
gateway exchanges for one, the server's in-process gateway
reaches the shared recording upstream, and each call is recorded in
``bifrost.gateway.calls``.
"""

from __future__ import annotations

import base64
import json
import time
from typing import Any, Literal

import httpx2
import openai
import pytest
from openai.types import CompletionUsage
from pydantic import BaseModel, ConfigDict, ValidationError
from wyrd.gateway_admin import Gateway
from wyrd.testing import WyrdTestServer

from ...upstream import (
    ANTHROPIC_MESSAGE,
    IMAGE_BYTES,
    IMAGE_DIGEST,
    OPENAI_COMPLETION,
    OPENAI_RESPONSES_USAGE,
    OPENAI_USAGE,
    Answer,
    Receiver,
    anthropic_events,
    anthropic_sse,
    responses_answer,
    responses_events,
    responses_message,
)
from ..support import client_of
from .support import (
    PROVIDER_KEY,
    access_token,
    assert_upstream_credentials,
    calls,
    capabilities,
    deploy,
    subject,
    usage,
)

pytestmark = pytest.mark.integration

MESSAGES: list[Any] = [{"role": "user", "content": "hi"}]
VERTEX = "/v1/projects/acme/locations/us-central1/publishers/google/models/gemini-2.5-pro"
GEMINI_35 = "/v1beta/models/gemini-3.5-flash"
VERTEX_35 = "/v1/projects/acme/locations/us-central1/publishers/google/models/gemini-3.5-flash"


LOOKUP: dict[str, Any] = {
    "type": "function",
    "name": "lookup",
    "description": "Find a record.",
    "parameters": {
        "type": "object",
        "properties": {"id": {"type": "string"}},
        "additionalProperties": False,
    },
    "strict": False,
}


def namespace(tools: Any) -> dict[str, Any]:
    """A ``crm`` namespace declaring ``tools``."""
    return {"type": "namespace", "name": "crm", "description": "Customer records.", "tools": tools}


def openai_client(server: WyrdTestServer, token: str) -> openai.OpenAI:
    """The official OpenAI client pointed at the server's compatible base URL."""
    return openai.OpenAI(base_url=f"{server.base_url}/v1", api_key=token, max_retries=0)


@pytest.fixture
def backends(
    gateway_server: tuple[WyrdTestServer, Receiver],
) -> tuple[WyrdTestServer, Receiver]:
    """A server with one chat model on each built-in provider and metadata capture."""
    server, upstream = gateway_server
    deploy(server, "openai")
    deploy(server, "anthropic")
    deploy(server, "gemini")
    deploy(
        server,
        "vertex",
        adapter={"vertex": {"project": "acme", "location": "us-central1"}},
    )
    Gateway(client_of(server)).put_capture_policy({"mode": "metadata", "payload_fields": []})
    return server, upstream


@pytest.mark.parametrize(
    ("model", "header", "paths", "expected_usage"),
    [
        (
            "openai/gpt-4o",
            ("authorization", f"Bearer {PROVIDER_KEY}"),
            ["/v1/chat/completions", "/v1/chat/completions"],
            {("input_tokens", "11"), ("output_tokens", "4")},
        ),
        (
            "openai/gpt-5.4",
            ("authorization", f"Bearer {PROVIDER_KEY}"),
            ["/v1/chat/completions", "/v1/chat/completions"],
            {("input_tokens", "11"), ("output_tokens", "4")},
        ),
        (
            "anthropic/claude-sonnet-5",
            ("x-api-key", PROVIDER_KEY),
            ["/v1/messages", "/v1/messages"],
            {("input_tokens", "5"), ("output_tokens", "3")},
        ),
        (
            "anthropic/claude-sonnet-4-6",
            ("x-api-key", PROVIDER_KEY),
            ["/v1/messages", "/v1/messages"],
            {("input_tokens", "5"), ("output_tokens", "3")},
        ),
        (
            "gemini/gemini-2.5-flash",
            ("x-goog-api-key", PROVIDER_KEY),
            [
                "/v1beta/models/gemini-2.5-flash:generateContent",
                "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse",
            ],
            {("input_tokens", "7"), ("output_tokens", "2")},
        ),
        (
            "vertex/gemini-2.5-pro",
            ("authorization", f"Bearer {PROVIDER_KEY}"),
            [f"{VERTEX}:generateContent", f"{VERTEX}:streamGenerateContent?alt=sse"],
            {("input_tokens", "7"), ("output_tokens", "2")},
        ),
        (
            "gemini/gemini-3.5-flash",
            ("x-goog-api-key", PROVIDER_KEY),
            [f"{GEMINI_35}:generateContent", f"{GEMINI_35}:streamGenerateContent?alt=sse"],
            {("input_tokens", "7"), ("output_tokens", "2")},
        ),
        (
            "vertex/gemini-3.5-flash",
            ("authorization", f"Bearer {PROVIDER_KEY}"),
            [f"{VERTEX_35}:generateContent", f"{VERTEX_35}:streamGenerateContent?alt=sse"],
            {("input_tokens", "7"), ("output_tokens", "2")},
        ),
    ],
)
def test_openai_client_reaches_the_backend_through_the_server(
    backends: tuple[WyrdTestServer, Receiver],
    model: str,
    header: tuple[str, str],
    paths: list[str],
    expected_usage: set[tuple[str, str]],
) -> None:
    server, upstream = backends
    token = server.access_token()
    client = openai_client(server, token)

    completion = client.chat.completions.create(
        model=model, messages=MESSAGES, max_completion_tokens=16
    )
    chunks = list(
        client.chat.completions.create(
            model=model,
            messages=MESSAGES,
            max_completion_tokens=16,
            stream=True,
            stream_options={"include_usage": True},
        )
    )
    rows = calls(
        server,
        "ingress_dialect = 'openai_chat_completions'",
        "sub_principal_id, usage, streaming, outcome",
    )

    assert (completion.choices[0].message.content, completion.choices[0].finish_reason) == (
        "hi",
        "stop",
    )
    assert "".join(c.choices[0].delta.content or "" for c in chunks if c.choices) == "hi"
    assert [c.choices[0].finish_reason for c in chunks if c.choices][-1] == "stop"
    for reported in (completion.usage, chunks[-1].usage):
        assert reported is not None
        assert {
            ("input_tokens", str(reported.prompt_tokens)),
            ("output_tokens", str(reported.completion_tokens)),
        } == expected_usage
    assert [delivery.path for delivery in upstream.deliveries] == paths
    if "generateContent" in paths[0]:
        assert [d.body["generation_config"] for d in upstream.deliveries] == [
            {"max_output_tokens": 16}
        ] * 2
    bounds = {"/v1/messages": "max_tokens", "/v1/chat/completions": "max_completion_tokens"}
    if bound := bounds.get(paths[0]):
        assert [(d.body["model"], d.body[bound]) for d in upstream.deliveries] == [
            (model.split("/", 1)[1], 16)
        ] * 2
    assert_upstream_credentials(upstream, *header, token)
    assert [row["sub_principal_id"] for row in rows] == [subject(token)] * 2
    assert sorted(row["streaming"] for row in rows) == [False, True]
    assert {row["outcome"] for row in rows} == {"succeeded"}
    assert [usage([row]) for row in rows] == [expected_usage, expected_usage]


def test_translated_tool_stream_is_refused_without_dispatch(
    backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = backends

    with pytest.raises(openai.BadRequestError) as refused:
        openai_client(server, server.access_token()).chat.completions.create(
            model="anthropic/claude-sonnet-5",
            messages=MESSAGES,
            max_completion_tokens=16,
            stream=True,
            tools=[
                {
                    "type": "function",
                    "function": {"name": "rune", "parameters": {"type": "object"}},
                }
            ],
        )

    assert refused.value.code == "WYRD_GATEWAY_400_INVALID_REQUEST"
    assert "tools" in refused.value.message
    assert upstream.deliveries == []


def test_namespaced_function_result_reaches_its_own_call(
    backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = backends
    client = openai_client(server, server.access_token())
    tools: list[Any] = [LOOKUP, namespace([LOOKUP])]
    turn: list[Any] = [{"role": "user", "content": "Look the record up in both places."}]

    with client.responses.stream(model="openai/gpt-5.4", input=turn, tools=tools) as stream:
        called = stream.get_final_response()
    calls_made = [item for item in called.output if item.type == "function_call"]
    results = [
        {
            "type": "function_call_output",
            "call_id": call.call_id,
            "output": f"{call.namespace or 'ordinary'} record",
        }
        for call in calls_made
    ]
    history: list[Any] = [
        *turn,
        *(call.model_dump(exclude_none=True) for call in calls_made),
        *reversed(results),
    ]
    answer = client.responses.create(model="openai/gpt-5.4", input=history, tools=tools)

    assert {(call.call_id, call.namespace, call.name) for call in calls_made} == {
        ("call_ordinary", None, "lookup"),
        ("call_crm", "crm", "lookup"),
    }
    assert json.loads(answer.output_text) == {
        "call_ordinary": "ordinary record",
        "call_crm": "crm record",
    }
    assert [delivery.path for delivery in upstream.deliveries] == ["/v1/responses"] * 2
    for delivery in upstream.deliveries:
        assert delivery.body["model"] == "gpt-5.4"
        assert delivery.body["tools"] == tools
    assert upstream.deliveries[1].body["input"] == history
    rows = calls(server, "operation = 'responses'", "outcome, usage")
    assert [(row["outcome"], usage([row])) for row in rows] == [
        ("succeeded", {("input_tokens", "11"), ("output_tokens", "4")})
    ] * 2

    # The provider tells crossed identities apart, so its acceptance above is evidence.
    _, ordinary, crm, *_ = history
    bare = {name: value for name, value in crm.items() if name != "namespace"}
    for label, crossed in (
        ("dropped namespace", [ordinary, bare]),
        ("swapped namespace", [{**ordinary, "namespace": "crm"}, bare]),
        ("unknown call", [ordinary, {**crm, "call_id": "call_other"}]),
    ):
        replayed: list[Any] = [*crossed, *results]
        with pytest.raises(openai.BadRequestError) as refused:
            client.responses.create(model="openai/gpt-5.4", input=replayed, tools=tools)
        assert refused.value.code == "crossed_call", label


@pytest.mark.parametrize(
    "tool",
    [
        pytest.param(namespace([{"type": "web_search"}]), id="hosted-search-in-namespace"),
        pytest.param(namespace([namespace([LOOKUP])]), id="nested-namespace"),
        pytest.param(namespace(LOOKUP), id="tools-not-a-list"),
        pytest.param(namespace([{"type": "function"}]), id="unnamed-function"),
        pytest.param({"type": "web_search"}, id="hosted-search"),
    ],
)
def test_malformed_namespace_or_hosted_search_is_refused_without_dispatch(
    backends: tuple[WyrdTestServer, Receiver], tool: Any
) -> None:
    server, upstream = backends
    tools: list[Any] = [LOOKUP, tool]

    with pytest.raises(openai.BadRequestError) as refused:
        openai_client(server, server.access_token()).responses.create(
            model="openai/gpt-5.4", input="hi", tools=tools
        )

    assert refused.value.code == "WYRD_GATEWAY_400_INVALID_REQUEST"
    assert upstream.deliveries == []


TOOL_MODEL = "anthropic/claude-sonnet-4-6"

PAYERS = {"anthropic": "sk-anthropic-payer", "openai": "sk-openai-payer"}
"""The distinct provider key each tool deployment pays with."""

WEATHER_TOOL: Any = {
    "type": "function",
    "function": {
        "name": "weather",
        "description": "Current temperature of one city.",
        "parameters": {
            "type": "object",
            "properties": {"city": {"type": "string"}},
            "required": ["city"],
        },
    },
}


TOOL_FEATURES = {"conversation", "streaming", "function_tools", "tool_choice_auto"}
"""What ``stream_tools`` asks one model to do in one call."""


def chat_interface(item: dict[str, Any]) -> dict[str, Any]:
    """What a discovered model accepts as an OpenAI Chat Completions request."""
    [chat] = [
        entry
        for entry in item["operations"]
        if (entry["dialect"], entry["operation"]) == ("openai", "chat_completions")
    ]
    return chat


def weather(city: str) -> str:
    """The local function the model calls."""
    return {"Oslo": "3 C", "Bergen": "7 C"}[city]


def tool_events(*calls: tuple[str, list[str]]) -> list[tuple[str, dict[str, Any]]]:
    """An Anthropic answer saying "Checking. ", then calling ``weather`` once per ``(id, fragments)``."""
    blocks: list[tuple[dict[str, Any], list[dict[str, Any]]]] = [
        ({"type": "text", "text": ""}, [{"type": "text_delta", "text": "Checking. "}])
    ]
    for call_id, fragments in calls:
        blocks.append(
            (
                {"type": "tool_use", "id": call_id, "name": "weather", "input": {}},
                [{"type": "input_json_delta", "partial_json": part} for part in fragments],
            )
        )
    events = anthropic_events("claude-sonnet-4-6")[:1]
    for index, (block, deltas) in enumerate(blocks):
        start = {"type": "content_block_start", "index": index, "content_block": block}
        events.append(("content_block_start", start))
        for delta in deltas:
            event = {"type": "content_block_delta", "index": index, "delta": delta}
            events.append(("content_block_delta", event))
        events.append(("content_block_stop", {"type": "content_block_stop", "index": index}))
    stop = {
        "type": "message_delta",
        "delta": {"stop_reason": "tool_use", "stop_sequence": None},
        "usage": {"output_tokens": 17},
    }
    return [*events, ("message_delta", stop), ("message_stop", {"type": "message_stop"})]


def unfinished_tool_events() -> str:
    """The start of a tool answer, ending after its first argument fragment."""
    events = tool_events(("toolu_oslo", ['{"city":', '"Oslo"}']))
    [first, _] = [i for i, (_, e) in enumerate(events) if "partial_json" in e.get("delta", {})]
    return anthropic_sse(events[: first + 1])


def assert_payers(upstream: Receiver, token: str) -> None:
    """Every delivery carried its own deployment's key as its only credential."""
    expected = {
        "/v1/messages": {"x-api-key": PAYERS["anthropic"]},
        "/v1/chat/completions": {"authorization": f"Bearer {PAYERS['openai']}"},
        "/v1/responses": {"authorization": f"Bearer {PAYERS['openai']}"},
    }
    assert upstream.deliveries
    for delivery in upstream.deliveries:
        names = {"authorization", "x-api-key", "x-goog-api-key"} & set(delivery.headers)
        assert {name: delivery.headers[name] for name in names} == expected[delivery.path]
        assert all(token not in value for value in delivery.headers.values())


def stream_tools(client: openai.OpenAI, model: str, messages: list[Any] = MESSAGES) -> Any:
    """Start one bounded, streamed Chat turn offering ``weather`` and reporting usage."""
    return client.chat.completions.create(
        model=model,
        messages=messages,
        max_completion_tokens=64,
        tools=[WEATHER_TOOL],
        stream=True,
        stream_options={"include_usage": True},
    )


@pytest.fixture
def tool_backends(
    gateway_server: tuple[WyrdTestServer, Receiver],
) -> tuple[WyrdTestServer, Receiver]:
    """A server listing its Anthropic and OpenAI models, each paid by its own key, with
    metadata capture."""
    server, upstream = gateway_server
    deploy(
        server,
        "anthropic",
        models=["claude-sonnet-4-6", "claude-sonnet-5"],
        secret=PAYERS["anthropic"],
    )
    deploy(server, "openai", models=["gpt-4o"], secret=PAYERS["openai"])
    Gateway(client_of(server)).put_capture_policy({"mode": "metadata", "payload_fields": []})
    return server, upstream


def test_openai_client_finishes_a_streamed_anthropic_tool_turn(
    tool_backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = tool_backends
    limit_calls(server)
    upstream.script(
        "/v1/messages",
        Answer(
            anthropic_sse(
                tool_events(
                    ("toolu_oslo", ['{"ci', 'ty": "Os', 'lo"}']),
                    ("toolu_bergen", ['{"city"', ': "Bergen"}']),
                )
            )
        ),
    )
    listed = {"anthropic/claude-sonnet-4-6", "anthropic/claude-sonnet-5", "openai/gpt-4o"}
    grants: list[str | dict[str, object]] = [
        model_access(*address.split("/")) for address in listed
    ]
    token = access_token(server, server.scoped_api_key("tool_builder", grants))
    client = openai_client(server, token)
    assert {m.id for m in client.models.list()} == listed
    page = capabilities(client, token)
    assert [item["address"] for item in page["items"]] == sorted(listed)
    # Only an exact verified combination qualifies, never features listed apart.
    [found] = [
        item
        for item in page["items"]
        if any(TOOL_FEATURES <= set(v["features"]) for v in chat_interface(item)["verified"])
    ]
    assert (found["supplier"], found["revision"], found["payer"], found["rates"]) == (
        "anthropic",
        "claude-sonnet-4-6",
        "workspace",
        {"basis": "unknown"},
    )
    chat = chat_interface(found)
    assert (chat["context_tokens"], chat["max_output_tokens"]) == (1_000_000, 128_000)
    assert (chat["input_modalities"], chat["cache_controls"]) == (["text", "image"], [])
    assert ["strict_tools"] in [refusal["features"] for refusal in chat["refused"]]
    assert upstream.deliveries == [], "discovery contacts no supplier"
    model = found["address"]

    chunks = list(stream_tools(client, model))

    deltas = [chunk.choices[0].delta for chunk in chunks if chunk.choices]
    fragments = [call for delta in deltas for call in delta.tool_calls or []]
    assert "".join(delta.content or "" for delta in deltas) == "Checking. "
    assert [(f.index, f.id, f.function.name) for f in fragments if f.id] == [
        (0, "toolu_oslo", "weather"),
        (1, "toolu_bergen", "weather"),
    ]
    arguments = {
        index: "".join(f.function.arguments or "" for f in fragments if f.index == index)
        for index in (0, 1)
    }
    assert {i: json.loads(text) for i, text in arguments.items()} == {
        0: {"city": "Oslo"},
        1: {"city": "Bergen"},
    }
    assert sum(bool(f.function.arguments) for f in fragments) > 2
    finishes = [c.choices[0].finish_reason for c in chunks if c.choices]
    assert [finish for finish in finishes if finish] == ["tool_calls"]
    assert (chunks[-1].usage.prompt_tokens, chunks[-1].usage.completion_tokens) == (5, 17)
    assert consumed(server, "anthropic") == (1, 5 + 17)

    tool_calls: list[Any] = [
        {
            "id": f.id,
            "type": "function",
            "function": {"name": f.function.name, "arguments": arguments[f.index]},
        }
        for f in fragments
        if f.id
    ]
    results = [
        {
            "role": "tool",
            "tool_call_id": call["id"],
            "content": weather(**json.loads(call["function"]["arguments"])),
        }
        for call in tool_calls
    ]
    turn = {"role": "assistant", "content": "Checking. ", "tool_calls": tool_calls}
    answer = list(stream_tools(client, model, [*MESSAGES, turn, *reversed(results)]))

    assert "".join(c.choices[0].delta.content or "" for c in answer if c.choices) == "hi"
    assert [c.choices[0].finish_reason for c in answer if c.choices][-1] == "stop"
    assert (answer[-1].usage.prompt_tokens, answer[-1].usage.completion_tokens) == (5, 3)
    assert consumed(server, "anthropic") == (2, 5 + 17 + 5 + 3)

    asked, replayed = upstream.to("/v1/messages")
    assert len(upstream.deliveries) == 2
    for body in (asked.body, replayed.body):
        assert (body["model"], body["max_tokens"], body["stream"]) == (
            "claude-sonnet-4-6",
            64,
            True,
        )
        [tool] = body["tools"]
        assert (tool["name"], tool["input_schema"]) == (
            "weather",
            WEATHER_TOOL["function"]["parameters"],
        )
    assert [message["role"] for message in replayed.body["messages"]] == [
        "user",
        "assistant",
        "user",
    ]
    assert replayed.body["messages"][1]["content"][0] == {"type": "text", "text": "Checking. "}
    blocks = [
        block
        for message in replayed.body["messages"]
        if isinstance(message["content"], list)
        for block in message["content"]
    ]
    assert [(b["id"], b["name"], b["input"]) for b in blocks if b["type"] == "tool_use"] == [
        ("toolu_oslo", "weather", {"city": "Oslo"}),
        ("toolu_bergen", "weather", {"city": "Bergen"}),
    ]
    assert [
        (
            b["tool_use_id"],
            b["content"] if isinstance(b["content"], str) else b["content"][0]["text"],
        )
        for b in blocks
        if b["type"] == "tool_result"
    ] == [("toolu_bergen", "7 C"), ("toolu_oslo", "3 C")]
    assert_payers(upstream, token)

    rows = calls(
        server,
        "ingress_dialect = 'openai_chat_completions'",
        "sub_principal_id, resolved_model, usage, streaming, outcome, attempt_count",
    )
    assert [usage([row]) for row in rows] == [
        {("input_tokens", "5"), ("output_tokens", "17")},
        {("input_tokens", "5"), ("output_tokens", "3")},
    ]
    for row in rows:
        assert row["sub_principal_id"] == subject(token)
        assert row["resolved_model"] == {"deployment": "anthropic", "model": "claude-sonnet-4-6"}
        assert (row["streaming"], row["outcome"], row["attempt_count"]) == (True, "succeeded", 1)


SIGNATURE = "c2lnbmVkLWZpcnN0LWNhbGw/+=="
"""The opaque signature Google attaches to the first of its parallel calls only."""


def google_call(call_id: str | None, city: str, signature: str | None = None) -> dict[str, Any]:
    """One Google ``weather`` call part, as the supplier sends it."""
    call: dict[str, Any] = {"name": "weather", "args": {"city": city}}
    part: dict[str, Any] = {"functionCall": {"id": call_id, **call} if call_id else call}
    return {**part, "thoughtSignature": signature} if signature else part


def google_answer(parts: list[dict[str, Any]], *, final: bool) -> dict[str, Any]:
    """One Google answer or stream event of ``parts``; a ``final`` one finishes with usage."""
    candidate: dict[str, Any] = {"content": {"role": "model", "parts": parts}, "index": 0}
    if not final:
        return {"candidates": [candidate]}
    return {
        "candidates": [{**candidate, "finishReason": "STOP"}],
        "usageMetadata": {
            "promptTokenCount": 10,
            "candidatesTokenCount": 9,
            "thoughtsTokenCount": 3,
            "totalTokenCount": 22,
        },
    }


def deploy_google(
    server: WyrdTestServer, provider: Literal["gemini", "vertex"], models: list[str]
) -> None:
    """Deploy ``models`` on one Google channel and capture each call with both payloads."""
    deploy(
        server,
        provider,
        adapter={"vertex": {"project": "acme", "location": "us-central1"}}
        if provider == "vertex"
        else None,
        models=models,
    )
    Gateway(client_of(server)).put_capture_policy(
        {"mode": "payload", "payload_fields": ["request", "response"]}
    )


on_each_google_channel = pytest.mark.parametrize(
    ("provider", "path", "header"),
    [
        ("gemini", GEMINI_35, ("x-goog-api-key", PROVIDER_KEY)),
        ("vertex", VERTEX_35, ("authorization", f"Bearer {PROVIDER_KEY}")),
    ],
)
"""Runs a case on Gemini and on Vertex, with each channel's path and credential header."""


@pytest.mark.parametrize("identified", [True, False], ids=["supplier_ids", "no_ids"])
@pytest.mark.parametrize("streamed", [True, False], ids=["streamed", "buffered"])
@on_each_google_channel
def test_openai_client_replays_a_signed_google_tool_turn(
    gateway_server: tuple[WyrdTestServer, Receiver],
    provider: Literal["gemini", "vertex"],
    path: str,
    header: tuple[str, str],
    streamed: bool,
    identified: bool,
) -> None:
    server, upstream = gateway_server
    deploy_google(server, provider, ["gemini-2.5-flash", "gemini-3.5-flash"])
    token = server.access_token()
    written: list[dict[str, Any]] = []
    recorder = httpx2.Client(
        event_hooks={"request": [lambda sent: written.append(json.loads(sent.content or b"{}"))]}
    )
    client = openai_client(server, token).with_options(http_client=recorder)
    page = capabilities(client, token)["items"]
    assert [item["address"] for item in page] == [
        f"{provider}/gemini-2.5-flash",
        f"{provider}/gemini-3.5-flash",
    ]
    [found] = [
        item
        for item in page
        if any(TOOL_FEATURES <= set(v["features"]) for v in chat_interface(item)["verified"])
    ]
    assert (found["address"], found["supplier"]) == (f"{provider}/gemini-3.5-flash", provider)
    refused = [refusal["features"] for refusal in chat_interface(found)["refused"]]
    assert ["function_tools", "sequential_tool_calls"] in refused
    assert upstream.deliveries == [], "discovery contacts no supplier"

    supplied = ["google-oslo", "google-bergen"] if identified else [None, None]
    signed = google_call(supplied[0], "Oslo", SIGNATURE)
    peer = google_call(supplied[1], "Bergen")
    text = {"text": "Checking. "}
    if streamed:
        route = f"{path}:streamGenerateContent?alt=sse"
        parts = ([text], [signed], [peer])
        events = [*(google_answer(p, final=False) for p in parts), google_answer([], final=True)]
        body = "".join(f"data: {json.dumps(event)}\r\n\r\n" for event in events)
        upstream.script(route, Answer(body))
    else:
        route = f"{path}:generateContent"
        body = json.dumps(google_answer([text, signed, peer], final=True))
        upstream.script(route, Answer(body, content_type="application/json"))

    def ask(messages: list[Any]) -> Any:
        """One bounded turn offering ``weather``, assembled by the SDK alone."""
        asked: dict[str, Any] = {
            "model": found["address"],
            "messages": messages,
            "max_completion_tokens": 64,
            "tools": [WEATHER_TOOL],
        }
        if not streamed:
            return client.chat.completions.create(**asked)
        with client.chat.completions.stream(
            **asked, stream_options={"include_usage": True}
        ) as stream:
            return stream.get_final_completion()

    completion = ask(MESSAGES)

    [choice] = completion.choices
    assert (choice.message.content, choice.finish_reason) == ("Checking. ", "tool_calls")
    called = choice.message.tool_calls
    assert [json.loads(call.function.arguments) for call in called] == [
        {"city": "Oslo"},
        {"city": "Bergen"},
    ]
    assert len({call.id for call in called}) == 2
    if identified:
        assert [call.id for call in called] == supplied
    assert (completion.usage.prompt_tokens, completion.usage.completion_tokens) == (10, 12)
    results = [
        {
            "role": "tool",
            "tool_call_id": call.id,
            "content": weather(**json.loads(call.function.arguments)),
        }
        for call in called
    ]

    # The message goes back exactly as the SDK assembled it.
    answer = ask([*MESSAGES, choice.message, *reversed(results)])

    assert (answer.choices[0].message.content, answer.choices[0].finish_reason) == ("hi", "stop")
    if streamed:
        [_, returned, *_] = written[-1]["messages"]
        [first, second] = returned["tool_calls"]
        assert (first["index"], second["index"]) == (0, 1)
        assert returned["annotations"] is None
        assert first["function"]["parsed_arguments"] is None
    asked, replayed = upstream.to(route)
    assert len(upstream.deliveries) == 2
    for delivery in (asked, replayed):
        assert delivery.body["generation_config"] == {"max_output_tokens": 64}
        [declared] = delivery.body["tools"][0]["function_declarations"]
        assert declared["name"] == "weather"

    def named(index: int, member: str, value: dict[str, Any]) -> dict[str, Any]:
        """The ``member`` part of call ``index``, with its identifier when the supplier gave one."""
        identity = {"id": supplied[index]} if identified else {}
        return {member: {**identity, "name": "weather", **value}}

    assert replayed.body["contents"] == [
        {"role": "user", "parts": [{"text": "hi"}]},
        {
            "role": "model",
            "parts": [
                text,
                {
                    **named(0, "function_call", {"args": {"city": "Oslo"}}),
                    "thought_signature": SIGNATURE,
                },
                named(1, "function_call", {"args": {"city": "Bergen"}}),
            ],
        },
        {
            "role": "user",
            "parts": [
                named(0, "function_response", {"response": {"content": "3 C"}}),
                named(1, "function_response", {"response": {"content": "7 C"}}),
            ],
        },
    ]
    assert_upstream_credentials(upstream, *header, token)
    rows = calls(
        server,
        "ingress_dialect = 'openai_chat_completions'",
        "resolved_model, usage, streaming, outcome, attempt_count, "
        "to_json(request_payload) AS request, to_json(response_payload) AS response",
    )
    # The signed call is answered in the first turn and asked again in the second.
    for payload in (rows[0]["response"], rows[1]["request"]):
        assert "Oslo" in payload
        assert SIGNATURE not in payload
        assert '"[REDACTED]"' in payload
    assert [usage([row]) for row in rows] == [
        {("input_tokens", "10"), ("output_tokens", "12"), ("reasoning_output_tokens", "3")},
        {("input_tokens", "7"), ("output_tokens", "2")},
    ]
    for row in rows:
        assert row["resolved_model"] == {"deployment": provider, "model": "gemini-3.5-flash"}
        assert (row["streaming"], row["outcome"], row["attempt_count"]) == (
            streamed,
            "succeeded",
            1,
        )


@pytest.mark.parametrize("streamed", [True, False], ids=["streamed", "buffered"])
@on_each_google_channel
def test_google_refusal_reaches_the_openai_client_once(
    gateway_server: tuple[WyrdTestServer, Receiver],
    provider: Literal["gemini", "vertex"],
    path: str,
    header: tuple[str, str],
    streamed: bool,
) -> None:
    server, upstream = gateway_server
    deploy_google(server, provider, ["gemini-3.5-flash"])
    token = server.access_token()
    client = openai_client(server, token)
    refusal = {"code": 400, "message": "too many tokens", "status": "INVALID_ARGUMENT"}
    upstream.refusal = (400, {"error": refusal})

    with pytest.raises(openai.BadRequestError) as refused:
        client.chat.completions.create(
            model=f"{provider}/gemini-3.5-flash",
            messages=MESSAGES,
            max_completion_tokens=64,
            tools=[WEATHER_TOOL],
            stream=streamed,
        )

    assert (refused.value.status_code, refused.value.type) == (400, "invalid_request_error")
    assert "too many tokens" in refused.value.message
    assert PROVIDER_KEY not in refused.value.response.text
    method = "streamGenerateContent?alt=sse" if streamed else "generateContent"
    assert [delivery.path for delivery in upstream.deliveries] == [f"{path}:{method}"]
    assert_upstream_credentials(upstream, *header, token)
    [row] = calls(server, "TRUE", "resolved_model, usage, streaming, outcome, attempt_count")
    assert row["outcome"] == "failed"
    assert (row["resolved_model"], row["usage"] or []) == (None, [])
    assert (row["streaming"], row["attempt_count"]) == (streamed, 1)


def test_malformed_tool_history_is_refused_without_dispatch(
    tool_backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = tool_backends
    allow_fallback(server)
    client = openai_client(server, server.access_token())
    call = {
        "id": "toolu_oslo",
        "type": "function",
        "function": {"name": "weather", "arguments": '{"city": "Oslo"}'},
    }
    turn = {"role": "assistant", "content": None, "tool_calls": [call]}
    result = {"role": "tool", "tool_call_id": "toolu_oslo", "content": "3 C"}

    truncated = {**call, "function": {"name": "weather", "arguments": '{"city":'}}
    unnamed = {**call, "function": {"arguments": "{}"}}
    unknown = {**call, "type": "procedure"}
    stray_result = {"role": "user", "content": "continue", "tool_call_id": "stray"}
    stray_call = {"role": "user", "content": "continue", "tool_calls": [{**call, "id": "stray"}]}

    image = {"type": "image_url", "image_url": {"url": "https://example.com/oslo.png"}}
    mixed = {**result, "content": [{"type": "text", "text": "3 C"}, image]}
    silent = {name: value for name, value in result.items() if name != "content"}
    pictured = [{**turn, "content": [image]}, result]

    histories: list[tuple[list[dict[str, Any]], str]] = [
        (pictured, "messages[1].content[0]"),
        ([turn, mixed], "messages[2].content[1]"),
        ([turn, silent], "messages[2].content"),
        ([turn, {**result, "content": None}], "messages[2].content"),
    ]
    for asked, replies, field in (
        (call, [{**result, "tool_call_id": "toolu_bergen"}], "messages[2].tool_call_id"),
        (call, [result, result], "messages[3].tool_call_id"),
        (truncated, [result], "messages[1].tool_calls"),
        (unnamed, [result], "name"),
        (unknown, [result], "messages[1].tool_calls"),
        (call, [result, stray_result], "messages[3].tool_call_id"),
        (call, [result, stray_call], "messages[3].tool_calls"),
    ):
        histories.append(([{**turn, "tool_calls": [asked]}, *replies], field))
    for history, field in histories:
        with pytest.raises(openai.BadRequestError) as refused:
            stream_tools(client, TOOL_MODEL, [*MESSAGES, *history])
        assert refused.value.code == "WYRD_GATEWAY_400_INVALID_REQUEST"
        assert refused.value.param == field
    assert upstream.deliveries == []

    # The same call with a valid history does reach that fallback.
    upstream.script("/v1/messages", THROTTLED)
    list(stream_tools(client, TOOL_MODEL, [*MESSAGES, turn, result]))
    assert [delivery.path for delivery in upstream.deliveries] == [
        "/v1/messages",
        "/v1/chat/completions",
    ]


def test_supplier_refusal_reaches_the_caller_once(
    tool_backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = tool_backends
    refusal = {
        "type": "error",
        "error": {"type": "invalid_request_error", "message": "max_tokens is too large"},
    }
    upstream.script(
        "/v1/messages",
        Answer(json.dumps(refusal), status=400, content_type="application/json"),
    )

    token = server.access_token()
    with pytest.raises(openai.BadRequestError) as refused:
        stream_tools(openai_client(server, token), TOOL_MODEL)

    assert "max_tokens is too large" in refused.value.message
    assert PAYERS["anthropic"] not in refused.value.response.text
    [delivery] = upstream.deliveries
    assert delivery.path == "/v1/messages"
    assert (delivery.body["model"], delivery.body["max_tokens"]) == ("claude-sonnet-4-6", 64)
    assert_payers(upstream, token)


THROTTLED = Answer(
    json.dumps({"type": "error", "error": {"type": "rate_limit_error", "message": "slow down"}}),
    status=429,
    content_type="application/json",
)
"""The supplier's answer to a call over its rate limit."""


def allow_fallback(server: WyrdTestServer) -> None:
    """Let the tool model fall back to an unverified Anthropic model, then to OpenAI."""
    Gateway(client_of(server)).put_fallback_policy(
        {
            "rules": [
                {
                    "scope": {
                        "model": {
                            "model": {"deployment": "anthropic", "model": "claude-sonnet-4-6"}
                        }
                    },
                    "candidates": [
                        {"deployment": "anthropic", "model": "claude-sonnet-5"},
                        {"deployment": "openai", "model": "gpt-4o"},
                    ],
                }
            ]
        }
    )


def test_throttled_tool_stream_moves_to_the_next_eligible_model(
    tool_backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = tool_backends
    allow_fallback(server)
    limit_calls(server)
    tries = 5
    upstream.script("/v1/messages", *[THROTTLED] * tries)
    token = server.access_token()
    client = openai_client(server, token)

    held = 0
    for call in range(1, tries + 2):
        chunks = list(stream_tools(client, TOOL_MODEL))
        assert "".join(c.choices[0].delta.content or "" for c in chunks if c.choices) == "hi"
        # Each call bills OpenAI its own reported tokens. A throttle reports no
        # usage, so Anthropic keeps that attempt's reservation.
        assert consumed(server, "openai") == (call, call * (11 + 4))
        requests, tokens = consumed(server, "anthropic")
        held = held or tokens
        assert held >= 64
        assert (requests, tokens) == (call, min(call, tries) * held)

    # The unverified model never receives the stream, and the last call skips
    # the deployment the throttles put into cooldown.
    assert [(delivery.path, delivery.body["model"]) for delivery in upstream.deliveries] == [
        ("/v1/messages", "claude-sonnet-4-6"),
        ("/v1/chat/completions", "gpt-4o"),
    ] * tries + [("/v1/chat/completions", "gpt-4o")]
    assert_payers(upstream, token)
    health = Gateway(client_of(server)).status()["deployments"]
    assert {view["deployment"]: view["cooling_down"] for view in health} == {
        "anthropic": True,
        "openai": False,
    }
    rows = calls(server, "outcome = 'succeeded'", "attempts, usage")
    billed = {("input_tokens", "11"), ("output_tokens", "4")}
    served = ("openai", "succeeded", billed)
    assert [
        [(tried["deployment"], tried["outcome"], usage([tried])) for tried in row["attempts"]]
        for row in rows
    ] == [[("anthropic", "failed", set()), served]] * tries + [[served]]
    # A call's total is known only when every attempt's usage is.
    assert [usage([row]) for row in rows] == [set()] * tries + [billed]


def limit_calls(server: WyrdTestServer, *deployments: str) -> None:
    """Allow each of ``deployments``, or every payer, one call at a time, and count its requests and tokens.

    Quota windows are clock minutes, so a test starting near the end of one
    waits for the next: its counts then never span a reset.
    """
    if (left := 60 - time.time() % 60) < 20:
        time.sleep(left)
    Gateway(client_of(server)).put_governance_policy(
        {
            "limits": [
                {
                    "subject": "tenant",
                    "target": {"deployment": {"deployment": deployment}},
                    "requests_per_minute": 100,
                    "tokens_per_minute": 1_000_000,
                    "concurrent_calls": 1,
                }
                for deployment in deployments or PAYERS
            ],
            "budgets": [],
            "pricing": [],
            "unknown_cost": "allow_unpriced",
        }
    )


def consumed(server: WyrdTestServer, deployment: str) -> tuple[int, int]:
    """Requests and tokens ``deployment``'s limit counts once no call holds its slot.

    Fails when the server never reports the consumption, rather than reading
    an unknown amount as zero.
    """
    scope = {"limit": {"subject": "tenant", "target": {"deployment": {"deployment": deployment}}}}
    deadline = time.monotonic() + 30
    while True:
        quotas = Gateway(client_of(server)).status()["quotas"]
        used: dict[str, str | None] = {
            quota["measure"]: quota["consumed"] for quota in quotas if quota["scope"] == scope
        }
        requests, tokens = used["requests_per_minute"], used["tokens_per_minute"]
        if used["concurrent_calls"] == "0" and requests is not None and tokens is not None:
            return int(requests), int(tokens)
        assert time.monotonic() < deadline, f"consumption never settled: {used}"
        time.sleep(0.05)


def assert_reservation_kept_and_slot_released(
    server: WyrdTestServer, client: openai.OpenAI
) -> None:
    """The one call so far reported no final usage: its token reservation stands in for it,
    no other deployment paid, and the next call is admitted and billed what it reports."""
    requests, held = consumed(server, "anthropic")
    assert requests == 1
    assert held >= 64
    assert consumed(server, "openai") == (1, 0)
    list(stream_tools(client, TOOL_MODEL))
    assert consumed(server, "anthropic") == (2, held + 5 + 3)
    assert consumed(server, "openai") == (2, 0)


def argument_text(chunks: list[Any]) -> str:
    """The tool-call argument text ``chunks`` delivered."""
    return "".join(
        call.function.arguments or ""
        for chunk in chunks
        for choice in chunk.choices
        for call in choice.delta.tool_calls or []
    )


def test_lost_tool_stream_fails_without_a_finish_or_a_retry(
    tool_backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = tool_backends
    allow_fallback(server)
    limit_calls(server)
    upstream.script("/v1/messages", Answer(unfinished_tool_events(), ending="cut"))
    token = server.access_token()
    client = openai_client(server, token)

    seen = []
    with pytest.raises(openai.APIError) as lost:
        for chunk in stream_tools(client, TOOL_MODEL):
            seen.append(chunk)

    assert argument_text(seen) == '{"city":'
    assert all(chunk.choices[0].finish_reason is None for chunk in seen)
    assert lost.value.code == "WYRD_GATEWAY_502_UPSTREAM_UNAVAILABLE"
    for private in (*PAYERS.values(), upstream.url):
        assert private not in str(lost.value.body)
    assert [delivery.path for delivery in upstream.deliveries] == ["/v1/messages"]
    assert_reservation_kept_and_slot_released(server, client)
    assert_payers(upstream, token)
    rows = calls(server, "streaming", "outcome, attempt_count")
    assert rows == [
        {"outcome": "failed", "attempt_count": 1},
        {"outcome": "succeeded", "attempt_count": 1},
    ]


def test_disconnecting_during_a_tool_call_closes_the_supplier_stream(
    tool_backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = tool_backends
    allow_fallback(server)
    limit_calls(server)
    held = Answer(unfinished_tool_events(), ending="open")
    upstream.script("/v1/messages", held)
    token = server.access_token()
    client = openai_client(server, token)

    seen = []
    with stream_tools(client, TOOL_MODEL) as stream:
        for chunk in stream:
            seen.append(chunk)
            if argument_text(seen):
                break
        assert argument_text(seen) == '{"city":'
        assert not held.closed.is_set()

    assert held.closed.wait(30), "the supplier connection stayed open after the caller left"
    assert [delivery.path for delivery in upstream.deliveries] == ["/v1/messages"]
    assert_reservation_kept_and_slot_released(server, client)
    assert_payers(upstream, token)
    rows = calls(server, "streaming", "outcome, attempt_count")
    assert rows == [
        {"outcome": "cancelled", "attempt_count": 1},
        {"outcome": "succeeded", "attempt_count": 1},
    ]


def test_tool_stream_without_final_usage_reports_and_settles_none(
    tool_backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = tool_backends
    allow_fallback(server)
    limit_calls(server)
    events = tool_events(("toolu_oslo", ['{"city": "Oslo"}']))
    for _, event in events:
        event.pop("usage", None)
    upstream.script("/v1/messages", Answer(anthropic_sse(events)))
    client = openai_client(server, server.access_token())

    chunks = list(stream_tools(client, TOOL_MODEL))

    assert json.loads(argument_text(chunks)) == {"city": "Oslo"}
    assert chunks[-1].choices[0].finish_reason == "tool_calls"
    assert all(chunk.usage is None for chunk in chunks)
    assert_reservation_kept_and_slot_released(server, client)
    [unreported, _] = calls(server, "streaming", "outcome, usage")
    assert unreported == {"outcome": "succeeded", "usage": None}


WEATHER_FUNCTION: Any = {"type": "function", "strict": False, **WEATHER_TOOL["function"]}

STATELESS: dict[str, Any] = {
    "model": TOOL_MODEL,
    "store": False,
    "max_output_tokens": 64,
    "instructions": "Answer briefly.",
    "tools": [WEATHER_FUNCTION],
}
"""A Responses turn the caller replays itself, offering ``weather``."""

STATELESS_FEATURES = {"conversation", "stateless_replay", "streaming", "function_tools"}
"""What ``STATELESS`` asks one model to do in one streamed call."""

QUESTION: list[Any] = [
    {
        "role": "user",
        "content": [
            {"type": "input_text", "text": "Oslo and Bergen."},
            {"type": "input_text", "text": "Which is warmer?"},
        ],
    }
]


def responses_interfaces(item: dict[str, Any]) -> list[dict[str, Any]]:
    """What a discovered model accepts as an OpenAI Responses request, if anything."""
    return [entry for entry in item["operations"] if entry["operation"] == "responses"]


def test_openai_client_replays_a_stateless_responses_tool_turn(
    tool_backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = tool_backends
    limit_calls(server)
    token = server.access_token()
    client = openai_client(server, token)
    listed = capabilities(client, token)["items"]
    [found] = [
        item
        for item in listed
        for entry in responses_interfaces(item)
        if any(STATELESS_FEATURES <= set(v["features"]) for v in entry["verified"])
    ]
    [entry] = responses_interfaces(found)
    assert found["address"] == TOOL_MODEL
    # The turn below leaves both tool settings out, which is all it proves of them.
    [turn] = entry["verified"]
    assert set(turn["features"]) == STATELESS_FEATURES | {
        "tool_choice_auto",
        "parallel_tool_calls",
    }
    assert ["stored_output"] in [refusal["features"] for refusal in entry["refused"]]
    [unreviewed] = [item for item in listed if item["address"] == "anthropic/claude-sonnet-5"]
    assert responses_interfaces(unreviewed) == []
    upstream.script(
        "/v1/messages",
        Answer(
            anthropic_sse(
                tool_events(
                    ("toolu_oslo", ['{"ci', 'ty": "Os', 'lo"}']),
                    ("toolu_bergen", ['{"city"', ': "Bergen"}']),
                )
            )
        ),
    )

    with client.responses.stream(**STATELESS, input=QUESTION) as stream:
        events: list[Any] = list(stream)
        called: Any = stream.get_final_response()

    kinds = [event.type for event in events]
    assert (kinds[0], kinds[-1]) == ("response.created", "response.completed")
    opened = [event.item for event in events if event.type == "response.output_item.added"]
    assert [(item.type, item.id) for item in opened] == [
        (item.type, item.id) for item in called.output
    ]
    message, oslo, bergen = called.output
    assert (called.status, called.store, message.type) == ("completed", False, "message")
    assert called.output_text == "Checking. "
    assert [(call.call_id, call.name) for call in (oslo, bergen)] == [
        ("toolu_oslo", "weather"),
        ("toolu_bergen", "weather"),
    ]
    assert len({message.id, oslo.id, bergen.id, oslo.call_id, bergen.call_id}) == 5
    for call, city in ((oslo, "Oslo"), (bergen, "Bergen")):
        fragments = [
            event.delta
            for event in events
            if event.type == "response.function_call_arguments.delta" and event.item_id == call.id
        ]
        assert len(fragments) > 1
        assert json.loads("".join(fragments)) == json.loads(call.arguments) == {"city": city}
    assert called.usage is not None
    assert (called.usage.input_tokens, called.usage.output_tokens) == (5, 17)
    assert consumed(server, "anthropic") == (1, 5 + 17)

    results = [
        {
            "type": "function_call_output",
            "call_id": call.call_id,
            "output": weather(**json.loads(call.arguments)),
        }
        for call in (bergen, oslo)
    ]
    history: list[Any] = [*QUESTION, *called.output, *results]
    answer = client.responses.create(**STATELESS, input=history)

    assert (answer.output_text, answer.status) == ("hi", "completed")
    assert answer.usage is not None
    assert (answer.usage.input_tokens, answer.usage.output_tokens) == (5, 3)
    assert consumed(server, "anthropic") == (2, 5 + 17 + 5 + 3)
    asked, replayed = (delivery.body for delivery in upstream.to("/v1/messages"))
    assert len(upstream.deliveries) == 2
    question = {
        "role": "user",
        "content": [{"type": "text", "text": part["text"]} for part in QUESTION[0]["content"]],
    }
    turn = {
        "model": "claude-sonnet-4-6",
        "max_tokens": 64,
        "system": "Answer briefly.",
        "tools": [
            {
                "name": "weather",
                "description": WEATHER_FUNCTION["description"],
                "input_schema": WEATHER_FUNCTION["parameters"],
            }
        ],
    }
    assert asked == {**turn, "stream": True, "messages": [question]}
    assert replayed == {
        **turn,
        "messages": [
            question,
            {
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "Checking. "},
                    {
                        "type": "tool_use",
                        "id": "toolu_oslo",
                        "name": "weather",
                        "input": {"city": "Oslo"},
                    },
                    {
                        "type": "tool_use",
                        "id": "toolu_bergen",
                        "name": "weather",
                        "input": {"city": "Bergen"},
                    },
                ],
            },
            {
                "role": "user",
                "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_bergen", "content": "7 C"},
                    {"type": "tool_result", "tool_use_id": "toolu_oslo", "content": "3 C"},
                ],
            },
        ],
    }
    assert_payers(upstream, token)
    rows = calls(
        server,
        "operation = 'responses'",
        "sub_principal_id, resolved_model, usage, streaming, outcome, attempt_count",
    )
    assert [(row["streaming"], usage([row])) for row in rows] == [
        (True, {("input_tokens", "5"), ("output_tokens", "17")}),
        (False, {("input_tokens", "5"), ("output_tokens", "3")}),
    ]
    for row in rows:
        assert row["sub_principal_id"] == subject(token)
        assert row["resolved_model"] == {"deployment": "anthropic", "model": "claude-sonnet-4-6"}
        assert (row["outcome"], row["attempt_count"]) == ("succeeded", 1)


def test_unfinished_stateless_responses_never_complete(
    tool_backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = tool_backends
    token = server.access_token()
    client = openai_client(server, token)
    bounded = anthropic_events("claude-sonnet-4-6")
    [stop] = [event for name, event in bounded if name == "message_delta"]
    bounded[bounded.index(("message_delta", stop))] = (
        "message_delta",
        {**stop, "delta": {"stop_reason": "max_tokens", "stop_sequence": None}},
    )
    refusal = {
        "type": "error",
        "error": {"type": "invalid_request_error", "message": "max_tokens is too large"},
    }
    upstream.script(
        "/v1/messages",
        Answer(anthropic_sse(bounded)),
        Answer(unfinished_tool_events(), ending="cut"),
        Answer(json.dumps(refusal), status=400, content_type="application/json"),
        *(
            Answer(
                json.dumps({**ANTHROPIC_MESSAGE, "stop_reason": reason}),
                content_type="application/json",
            )
            for reason in ("max_tokens", "refusal")
        ),
    )

    cut: list[Any] = list(client.responses.create(**STATELESS, input="hi", stream=True))
    lost: list[Any] = list(client.responses.create(**STATELESS, input="hi", stream=True))
    with pytest.raises(openai.BadRequestError) as refused:
        client.responses.create(**STATELESS, input="hi")
    whole = [client.responses.create(**STATELESS, input="hi") for _ in range(2)]

    for answer, reason in zip(whole, ("max_output_tokens", "content_filter"), strict=True):
        assert (answer.status, answer.output_text) == ("incomplete", "hi")
        assert answer.incomplete_details is not None and answer.usage is not None
        assert answer.incomplete_details.reason == reason
        assert (answer.usage.input_tokens, answer.usage.output_tokens) == (5, 3)
    assert "".join(e.delta for e in cut if e.type == "response.output_text.delta") == "hi"
    assert cut[-1].type == "response.incomplete"
    assert cut[-1].response.incomplete_details.reason == "max_output_tokens"
    assert (cut[-1].response.usage.input_tokens, cut[-1].response.usage.output_tokens) == (5, 3)
    assert (lost[-1].type, lost[-1].code) == ("error", "WYRD_GATEWAY_502_UPSTREAM_UNAVAILABLE")
    # A caller runs a call once its item is done, which the lost one never was.
    lost_items = [e.item.type for e in lost if e.type == "response.output_item.done"]
    assert "function_call" not in lost_items
    assert not any(e.type == "response.completed" for e in (*cut, *lost))
    assert "max_tokens is too large" in refused.value.message
    assert PAYERS["anthropic"] not in refused.value.response.text
    assert_payers(upstream, token)
    rows = calls(server, "operation = 'responses'", "outcome, usage, attempt_count")
    assert [(row["outcome"], usage([row]), row["attempt_count"]) for row in rows] == [
        ("failed", {("input_tokens", "5"), ("output_tokens", "3")}, 1),
        ("failed", set(), 1),
        ("failed", set(), 1),
        ("failed", {("input_tokens", "5"), ("output_tokens", "3")}, 1),
        ("failed", {("input_tokens", "5"), ("output_tokens", "3")}, 1),
    ]


def test_stateful_or_unrepresentable_responses_never_reach_anthropic(
    tool_backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = tool_backends
    client = openai_client(server, server.access_token())
    call = {
        "type": "function_call",
        "id": "fc_1",
        "call_id": "toolu_oslo",
        "name": "weather",
        "arguments": '{"city": "Oslo"}',
    }
    result = {"type": "function_call_output", "call_id": "toolu_oslo", "output": "3 C"}
    image = {"type": "input_image", "image_url": "https://example.com/oslo.png"}
    unbounded = {name: value for name, value in STATELESS.items() if name != "max_output_tokens"}
    implicit = {name: value for name, value in STATELESS.items() if name != "store"}

    turns: list[tuple[dict[str, Any], str]] = [
        ({**implicit, "input": "hi"}, "store"),
        ({**STATELESS, "input": "hi", "store": True}, "store"),
        ({**unbounded, "input": "hi"}, "max_output_tokens"),
        (
            {**STATELESS, "input": "hi", "previous_response_id": "resp_1"},
            "previous_response_id",
        ),
        ({**STATELESS, "input": "hi", "conversation": "conv_1"}, "conversation"),
        ({**STATELESS, "input": "hi", "background": True}, "background"),
        ({**STATELESS, "input": "hi", "tools": [{"type": "web_search_preview"}]}, "tools[0]"),
        ({**STATELESS, "input": [{"role": "user", "content": [image]}]}, "input[0].content[0]"),
        ({**STATELESS, "input": [*QUESTION, call]}, "input[1]"),
        ({**STATELESS, "input": [*QUESTION, result]}, "input[1].call_id"),
        (
            {**STATELESS, "input": [*QUESTION, call, {**result, "call_id": "fc_1"}]},
            "input[2].call_id",
        ),
        ({**STATELESS, "input": [*QUESTION, call, result, result]}, "input[3].call_id"),
        ({**STATELESS, "input": "hi", "model": "anthropic/claude-sonnet-5"}, "model"),
    ]
    for turn, field in turns:
        with pytest.raises(openai.BadRequestError) as refused:
            client.responses.create(**turn)
        assert refused.value.code == "WYRD_GATEWAY_400_INVALID_REQUEST"
        assert refused.value.param == field

    assert upstream.deliveries == []


def test_provider_held_response_state_never_moves_to_another_target(
    tool_backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = tool_backends
    # A second account that could serve the call, were it not tied to the first.
    deploy(server, "openai", name="spare", models=["gpt-4o"], secret="sk-spare-payer")
    Gateway(client_of(server)).put_fallback_policy(
        {
            "rules": [
                {
                    "scope": "global",
                    "candidates": [
                        {"deployment": "spare", "model": "gpt-4o"},
                        {"deployment": "anthropic", "model": "claude-sonnet-4-6"},
                    ],
                }
            ]
        }
    )
    client = openai_client(server, server.access_token())
    turn: dict[str, Any] = {**STATELESS, "model": "openai/gpt-4o", "input": "hi"}
    user = {"role": "user", "content": "hi"}
    file = {"type": "input_file", "file_id": "file_1"}
    held: list[dict[str, Any]] = [
        {"previous_response_id": "resp_1"},
        {"input": [file]},
        {"input": [{"role": "user", "content": [file]}]},
        {"tools": [{"type": "file_search", "vector_store_ids": ["vs_1"]}]},
        {"tools": [{"type": "image_generation", "input_image_mask": {"file_id": "file_1"}}]},
        # Opaque content that only the account it was issued to can read.
        {"input": [{"type": "reasoning", "summary": [], "encrypted_content": "gAAA"}, user]},
        {"input": [{"type": "compaction", "encrypted_content": "gAAA"}, user]},
    ]
    upstream.script("/v1/responses", *[THROTTLED] * (len(held) + 2))
    requested = ("/v1/responses", f"Bearer {PAYERS['openai']}", None)

    def sent_to() -> list[tuple[str, str | None, str | None]]:
        """Each delivery's path and the credentials of the account it reached."""
        return [
            (d.path, d.headers.get("authorization"), d.headers.get("x-api-key"))
            for d in upstream.deliveries
        ]

    # A turn holding its whole conversation moves from account to account.
    assert client.responses.create(**turn).output_text == "hi"
    moved = [
        requested,
        ("/v1/responses", "Bearer sk-spare-payer", None),
        ("/v1/messages", None, PAYERS["anthropic"]),
    ]
    assert sent_to() == moved

    # One tied to the first account stays there, even once that account has
    # failed often enough to be tried last.
    for count, state in enumerate(held, start=1):
        with pytest.raises(openai.RateLimitError):
            client.responses.create(**{**turn, **state})
        assert sent_to() == moved + [requested] * count
        sent = upstream.deliveries[-1].body
        assert {name: sent[name] for name in state} == state


def test_openai_client_authenticates_with_a_wyrd_api_key(
    backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = backends
    api_key = server.bootstrap_service(["workload"], name="openai-key-caller")
    client = openai.OpenAI(base_url=f"{server.base_url}/v1", api_key=api_key, max_retries=0)

    completion = client.chat.completions.create(
        model="openai/gpt-4o", messages=MESSAGES, max_completion_tokens=16
    )
    chunks = list(
        client.chat.completions.create(
            model="openai/gpt-4o",
            messages=MESSAGES,
            max_completion_tokens=16,
            stream=True,
            stream_options={"include_usage": True},
        )
    )

    assert completion.choices[0].message.content == "hi"
    assert "".join(c.choices[0].delta.content or "" for c in chunks if c.choices) == "hi"
    assert chunks[-1].usage is not None
    assert len(upstream.deliveries) == 2
    assert_upstream_credentials(upstream, "authorization", f"Bearer {PROVIDER_KEY}", api_key)


def test_openai_client_receives_stable_refusals_without_dispatch_or_leakage(
    backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = backends
    token = server.access_token()
    client = openai_client(server, token)
    reader = access_token(server, server.bootstrap_service(["viewer"], name="openai-reader"))

    with pytest.raises(openai.PermissionDeniedError) as denied:
        openai_client(server, reader).chat.completions.create(
            model="openai/gpt-4o", messages=MESSAGES, max_completion_tokens=16
        )
    with pytest.raises(openai.BadRequestError) as foreign:
        openai_client(server, "sk-not-a-wyrd-token").chat.completions.create(
            model="openai/gpt-4o", messages=MESSAGES
        )
    with pytest.raises(openai.APIStatusError) as unknown:
        client.chat.completions.create(
            model="undeployed/gpt-4o", messages=MESSAGES, max_completion_tokens=16
        )
    with pytest.raises(openai.APIStatusError) as incapable:
        client.embeddings.create(model="anthropic/claude-sonnet-5", input="hi")

    refusals = [denied.value, foreign.value, unknown.value, incapable.value]
    assert [refusal.code for refusal in refusals] == [
        "WYRD_PERMISSION_403_DENIED_RBAC",
        "WYRD_AUTH_400_BAD_TOKEN_FORMAT",
        "WYRD_GATEWAY_404_MODEL_UNAVAILABLE",
        "WYRD_GATEWAY_404_MODEL_UNAVAILABLE",
    ]
    for refusal in refusals:
        assert refusal.response.headers.get("wyrd-request-id")
        assert PROVIDER_KEY not in refusal.response.text
        assert token not in refusal.response.text
    assert upstream.deliveries == []


def test_server_keeps_serving_after_a_cancelled_stream(
    backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, _ = backends
    client = openai_client(server, server.access_token())

    with client.chat.completions.create(
        model="openai/gpt-4o", messages=MESSAGES, stream=True
    ) as stream:
        assert next(iter(stream)).choices[0].delta.content == "h"
    healthy = client.chat.completions.create(
        model="openai/gpt-4o", messages=MESSAGES, max_completion_tokens=16
    )

    assert healthy.choices[0].message.content == "hi"
    assert PROVIDER_KEY not in healthy.model_dump_json()


def model_access(deployment: str, model: str) -> dict[str, object]:
    """A permission to invoke exactly one gateway model."""
    return {
        "resource": "gateway",
        "action": "invoke",
        "scope": {"gateway": {"model": {"deployment": deployment, "model": model}}},
    }


def test_two_users_have_distinct_model_access(backends: tuple[WyrdTestServer, Receiver]) -> None:
    server, upstream = backends
    ada = access_token(
        server, server.scoped_api_key("gateway_ada", [model_access("openai", "gpt-4o")])
    )
    bea = access_token(
        server, server.scoped_api_key("gateway_bea", [model_access("anthropic", "claude-sonnet-5")])
    )

    for caller, allowed, denied in (
        (ada, "openai/gpt-4o", "anthropic/claude-sonnet-5"),
        (bea, "anthropic/claude-sonnet-5", "openai/gpt-4o"),
    ):
        answer = openai_client(server, caller).chat.completions.create(
            model=allowed, messages=MESSAGES, max_completion_tokens=16
        )
        assert answer.choices[0].message.content == "hi"
        with pytest.raises(openai.PermissionDeniedError) as refused:
            openai_client(server, caller).chat.completions.create(
                model=denied, messages=MESSAGES, max_completion_tokens=16
            )
        assert refused.value.code == "WYRD_PERMISSION_403_DENIED_RBAC"
    assert [delivery.path for delivery in upstream.deliveries] == [
        "/v1/chat/completions",
        "/v1/messages",
    ]


def test_each_users_usage_is_recorded_under_their_principal(
    backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, _ = backends
    ada = access_token(
        server, server.scoped_api_key("gateway_ada", [model_access("openai", "gpt-4o")])
    )
    bea = access_token(
        server, server.scoped_api_key("gateway_bea", [model_access("anthropic", "claude-sonnet-5")])
    )
    openai_client(server, ada).chat.completions.create(
        model="openai/gpt-4o", messages=MESSAGES, max_completion_tokens=16
    )
    openai_client(server, bea).chat.completions.create(
        model="anthropic/claude-sonnet-5", messages=MESSAGES, max_completion_tokens=16
    )

    rows = calls(server, "outcome = 'succeeded'", "sub_principal_id, requested_model, usage")

    by_subject: dict[str, list[dict[str, Any]]] = {}
    for row in rows:
        by_subject.setdefault(row["sub_principal_id"], []).append(row)
    assert sorted(
        (rows[0]["requested_model"]["deployment"], usage(rows)) for rows in by_subject.values()
    ) == [
        ("anthropic", {("input_tokens", "5"), ("output_tokens", "3")}),
        ("openai", {("input_tokens", "11"), ("output_tokens", "4")}),
    ]


def test_revoked_user_never_dispatches(backends: tuple[WyrdTestServer, Receiver]) -> None:
    server, upstream = backends
    key = server.scoped_api_key("gateway_ada", [model_access("openai", "gpt-4o")])
    server.revoke_scoped_role("gateway_ada")

    with pytest.raises(openai.PermissionDeniedError) as revoked:
        openai_client(server, access_token(server, key)).chat.completions.create(
            model="openai/gpt-4o", messages=MESSAGES, max_completion_tokens=16
        )
    assert revoked.value.code == "WYRD_PERMISSION_403_DENIED_RBAC"
    assert upstream.deliveries == []


def test_two_users_page_only_the_models_they_may_invoke(
    tool_backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = tool_backends
    grants = {
        "gateway_ada": ["anthropic/claude-sonnet-4-6", "openai/gpt-4o"],
        "gateway_bea": ["anthropic/claude-sonnet-5"],
    }
    keys = {
        role: server.scoped_api_key(role, [model_access(*a.split("/")) for a in addresses])
        for role, addresses in grants.items()
    }

    for role, addresses in grants.items():
        token = access_token(server, keys[role])
        client = openai_client(server, token)
        pages = [capabilities(client, token, limit=1)]
        while cursor := pages[-1].get("next_cursor"):
            pages.append(capabilities(client, token, limit=1, cursor=cursor))
        assert [[item["address"] for item in page["items"]] for page in pages] == [
            [address] for address in addresses
        ]

    ada = access_token(server, keys["gateway_ada"])
    client = openai_client(server, ada)
    hidden = capabilities(client, ada, model="anthropic/claude-sonnet-5")
    missing = capabilities(client, ada, model="anthropic/no-such-model")
    assert hidden == missing == {"items": []}
    for query in ({"model": "gpt-4o"}, {"cursor": "gpt-4o"}, {"limit": 101}, {"page": 2}):
        with pytest.raises(openai.BadRequestError) as malformed:
            capabilities(client, ada, **query)
        assert malformed.value.code == "WYRD_GATEWAY_400_INVALID_REQUEST"
    for raw in (keys["gateway_ada"], "sk-not-a-wyrd-token"):
        with pytest.raises((openai.BadRequestError, openai.AuthenticationError)) as refused:
            capabilities(client, raw)
        assert refused.value.code in {
            "WYRD_AUTH_400_BAD_TOKEN_FORMAT",
            "WYRD_AUTH_401_UNAUTHENTICATED",
        }

    # The grant goes between two pages: the next one no longer holds the model
    # its cursor promised, and the model already shown can no longer be called.
    first = capabilities(client, ada, limit=1)
    server.revoke_scoped_role("gateway_ada")
    revoked = access_token(server, keys["gateway_ada"])
    client = openai_client(server, revoked)
    assert capabilities(client, revoked, limit=1, cursor=first["next_cursor"]) == {"items": []}
    with pytest.raises(openai.PermissionDeniedError):
        stream_tools(client, first["items"][0]["address"])
    assert upstream.deliveries == []


def fallback_override(*addresses: str) -> dict[str, str]:
    """The header asking one call to fall back to exactly ``addresses``, in order."""
    candidates = [
        dict(zip(("deployment", "model"), address.split("/"), strict=True)) for address in addresses
    ]
    override = json.dumps({"candidates": candidates}).encode()
    return {"wyrd-gateway-fallback": base64.urlsafe_b64encode(override).decode().rstrip("=")}


def test_fallback_never_reaches_a_denied_or_incapable_model(
    tool_backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = tool_backends
    allow_fallback(server)
    held = [TOOL_MODEL, "anthropic/claude-sonnet-5"]
    grants: list[str | dict[str, object]] = [model_access(*address.split("/")) for address in held]
    token = access_token(server, server.scoped_api_key("tool_builder", grants))
    client = openai_client(server, token)
    refused = {
        item["address"]: [refusal["features"] for refusal in chat_interface(item)["refused"]]
        for item in capabilities(client, token)["items"]
    }
    assert list(refused) == held
    assert ["streaming", "function_tools"] in refused["anthropic/claude-sonnet-5"]
    assert ["streaming", "function_tools"] not in refused[TOOL_MODEL]

    # Sonnet 5 is healthy and granted but cannot stream tools; OpenAI could but
    # is not granted. The throttled primary is therefore the only delivery.
    upstream.script("/v1/messages", THROTTLED)
    with pytest.raises(openai.RateLimitError):
        stream_tools(client, TOOL_MODEL)
    assert delivered(upstream) == [("/v1/messages", "claude-sonnet-4-6")]

    # As the requested model, the incapable one is refused outright.
    with pytest.raises(openai.BadRequestError) as incapable:
        stream_tools(client, "anthropic/claude-sonnet-5")
    assert incapable.value.code == "WYRD_GATEWAY_400_INVALID_REQUEST"
    assert len(upstream.deliveries) == 1
    assert_payers(upstream, token)


def delivered(upstream: Receiver) -> list[tuple[str, str]]:
    """The path and model of every call the suppliers received, in order."""
    return [(d.path, d.body["model"]) for d in upstream.deliveries]


def test_fallback_override_replaces_the_policy_but_not_its_limits(
    tool_backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = tool_backends
    deploy(
        server,
        "openai",
        models=["gpt-4o", "gpt-4o-mini", "gpt-denied"],
        secret=PAYERS["openai"],
    )
    allow_fallback(server)
    held = [TOOL_MODEL, "anthropic/claude-sonnet-5", "openai/gpt-4o", "openai/gpt-4o-mini"]
    grants: list[str | dict[str, object]] = [model_access(*address.split("/")) for address in held]
    token = access_token(server, server.scoped_api_key("tool_builder", grants))
    client = openai_client(server, token)
    upstream.script("/v1/messages", *[THROTTLED] * 3)
    primary = ("/v1/messages", "claude-sonnet-4-6")

    def overridden(*fallbacks: str) -> openai.OpenAI:
        return client.with_options(default_headers=fallback_override(*fallbacks))

    # The same throttled call moves to the policy's model alone, and to the
    # override's once a request names one.
    list(stream_tools(client, TOOL_MODEL))
    assert delivered(upstream) == [primary, ("/v1/chat/completions", "gpt-4o")]
    list(stream_tools(overridden("openai/gpt-4o-mini"), TOOL_MODEL))
    assert delivered(upstream)[2:] == [primary, ("/v1/chat/completions", "gpt-4o-mini")]

    # An override of only an incapable and a denied model leaves the call with
    # its throttled primary: neither they nor the policy's model is reached.
    with pytest.raises(openai.RateLimitError):
        stream_tools(overridden("anthropic/claude-sonnet-5", "openai/gpt-denied"), TOOL_MODEL)
    assert delivered(upstream)[4:] == [primary]
    assert_payers(upstream, token)


def test_embedding_and_image_evidence_reaches_bifrost(
    gateway_server: tuple[WyrdTestServer, Receiver],
) -> None:
    """Payload capture records the image by digest; fetching the bytes is proven in Rust."""
    server, upstream = gateway_server
    deploy(server, "openai")
    Gateway(client_of(server)).put_capture_policy(
        {"mode": "payload", "payload_fields": ["response"]}
    )
    token = server.access_token()
    client = openai_client(server, token)

    embedding = client.embeddings.create(model="openai/text-embedding-3-small", input="hi")
    image = client.images.generate(model="openai/gpt-image-1", prompt="a rune")
    rows = calls(server, "outcome = 'succeeded'", "operation, usage, payload_object_refs")

    assert embedding.data[0].embedding == [0.25, -0.5, 0.75]
    assert embedding.usage.prompt_tokens == 6
    assert image.data is not None and image.data[0].b64_json is not None
    assert [delivery.path for delivery in upstream.deliveries] == [
        "/v1/embeddings",
        "/v1/images/generations",
    ]
    assert_upstream_credentials(upstream, "authorization", f"Bearer {PROVIDER_KEY}", token)
    by_operation = {row["operation"]: row for row in rows}
    assert usage([by_operation["embeddings"]]) == {("input_tokens", "6")}
    [ref] = by_operation["images"]["payload_object_refs"]
    assert (ref["digest"], ref["size_bytes"]) == (IMAGE_DIGEST, len(IMAGE_BYTES))


REVIEWED = "openai/gpt-5.4"

OPERATIONS = {"chat_completions": "/v1/chat/completions", "responses": "/v1/responses"}
"""The provider path of each operation ``REVIEWED`` answers."""


class Report(BaseModel):
    """The structured answer the schema journeys ask for."""

    model_config = ConfigDict(extra="forbid")

    city: str
    celsius: int
    sky: Literal["clear", "rain"]


OSLO = Report(city="Oslo", celsius=3, sky="rain")

REPORT_SCHEMA: dict[str, Any] = {
    "title": "Report",
    "description": "The structured answer the schema journeys ask for.",
    "type": "object",
    "properties": {
        "city": {"title": "City", "type": "string"},
        "celsius": {"title": "Celsius", "type": "integer"},
        "sky": {"title": "Sky", "type": "string", "enum": ["clear", "rain"]},
    },
    "required": ["city", "celsius", "sky"],
    "additionalProperties": False,
}
"""The closed object the OpenAI client derives from ``Report``."""


def json_answer(body: dict[str, Any]) -> Answer:
    """A buffered provider answer of ``body``."""
    return Answer(json.dumps(body), content_type="application/json")


def message_answer(text: str, stop_reason: str = "end_turn") -> Answer:
    """A buffered Anthropic answer saying ``text``."""
    content = [{"type": "text", "text": text}]
    return json_answer({**ANTHROPIC_MESSAGE, "content": content, "stop_reason": stop_reason})


def chat_answer(
    message: dict[str, Any],
    finish_reason: str = "stop",
    usage: dict[str, Any] = OPENAI_USAGE,
) -> Answer:
    """A buffered Chat Completions answer of ``gpt-5.4`` holding ``message``."""
    choice = {
        **OPENAI_COMPLETION["choices"][0],
        "message": {"role": "assistant", "content": None, "refusal": None, **message},
        "finish_reason": finish_reason,
    }
    return json_answer(
        {**OPENAI_COMPLETION, "model": "gpt-5.4", "choices": [choice], "usage": usage}
    )


def responses_body(*output: dict[str, Any], **members: Any) -> dict[str, Any]:
    """A buffered Responses answer of ``gpt-5.4`` holding ``output``, with ``members`` replaced."""
    return {**responses_answer("gpt-5.4", list(output), OPENAI_RESPONSES_USAGE), **members}


def events_answer(events: list[dict[str, Any]]) -> Answer:
    """A Responses event stream of ``events``."""
    return Answer("".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events))


def incomplete_answers(text: str) -> tuple[Answer, Answer]:
    """A Responses answer that ran out of output tokens after ``text``, buffered and streamed."""
    answer = responses_body(
        {**responses_message(text), "status": "incomplete"},
        status="incomplete",
        incomplete_details={"reason": "max_output_tokens"},
    )
    [*events, last] = responses_events(answer)
    return json_answer(answer), events_answer([*events, {**last, "type": "response.incomplete"}])


def schema_format(schema: dict[str, Any]) -> Any:
    """The Chat ``response_format`` asking for a strict answer under ``schema``."""
    return {"type": "json_schema", "json_schema": {"name": "r", "strict": True, "schema": schema}}


def recording_client(
    server: WyrdTestServer, token: str
) -> tuple[openai.OpenAI, list[dict[str, Any]]]:
    """The official OpenAI client and every request body it sends, in order."""
    sent: list[dict[str, Any]] = []
    client = openai.DefaultHttpxClient(
        event_hooks={"request": [lambda request: sent.append(json.loads(request.content))]}
    )
    return openai_client(server, token).with_options(http_client=client), sent


def reserved(body: dict[str, Any]) -> int:
    """Tokens a Chat or Responses call of ``body`` reserves: a token for each byte of
    its compact JSON, and the output it allows."""
    text = json.dumps(body, separators=(",", ":"), ensure_ascii=False)
    output = body.get("max_completion_tokens") or body["max_output_tokens"]
    return len(text.encode()) + output


def assert_received_as_sent(
    upstream: Receiver, sent: list[dict[str, Any]], token: str, paths: list[str]
) -> None:
    """The provider received exactly ``sent`` on ``paths``, with its own model name and key."""
    assert [delivery.path for delivery in upstream.deliveries] == paths
    assert [body["model"] for body in sent] == [REVIEWED] * len(paths)
    assert [delivery.body for delivery in upstream.deliveries] == [
        {**body, "model": "gpt-5.4"} for body in sent
    ]
    assert_upstream_credentials(upstream, "authorization", f"Bearer {PROVIDER_KEY}", token)


def test_openai_client_gets_a_schema_answer_from_a_discovered_anthropic_model(
    tool_backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = tool_backends
    token = server.access_token()
    client = openai_client(server, token)
    [model] = [
        item["address"]
        for item in capabilities(client, token)["items"]
        if any(
            {"conversation", "json_schema"} <= set(v["features"])
            for v in chat_interface(item)["verified"]
        )
    ]
    assert model == TOOL_MODEL
    upstream.script("/v1/messages", message_answer(OSLO.model_dump_json()))

    completion = client.chat.completions.parse(
        model=model, messages=MESSAGES, max_completion_tokens=64, response_format=Report
    )

    assert completion.choices[0].message.parsed == OSLO
    assert completion.choices[0].finish_reason == "stop"
    # The whole body: the schema travels as a constraint, never as a prompt.
    [delivery] = upstream.deliveries
    assert delivery.body == {
        "model": "claude-sonnet-4-6",
        "max_tokens": 64,
        "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
        "output_config": {"format": {"type": "json_schema", "schema": REPORT_SCHEMA}},
    }
    assert_payers(upstream, token)

    # An answer cut short or refused is no result, even when its text would parse.
    ended: list[tuple[str, type[Exception]]] = [
        ("max_tokens", openai.LengthFinishReasonError),
        ("refusal", openai.ContentFilterFinishReasonError),
    ]
    for stop_reason, error in ended:
        upstream.script("/v1/messages", message_answer(OSLO.model_dump_json(), stop_reason))
        with pytest.raises(error):
            client.chat.completions.parse(
                model=model, messages=MESSAGES, max_completion_tokens=64, response_format=Report
            )


def test_a_schema_no_candidate_can_keep_is_refused_without_dispatch(
    tool_backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = tool_backends
    deploy(server, "gemini", models=["gemini-3.5-flash"])
    allow_fallback(server)
    client = openai_client(server, server.access_token())
    request: dict[str, Any] = {
        "model": TOOL_MODEL,
        "messages": MESSAGES,
        "max_completion_tokens": 64,
    }

    # Both fallbacks are healthy, but Gemini ignores a string length and an
    # `anyOf` beside a `type`, and reads `oneOf` as `anyOf`.
    weaker = fallback_override("anthropic/claude-sonnet-5", "gemini/gemini-3.5-flash")
    names = [{"type": "string"}, {"enum": ["Oslo"]}]
    for keyword, city in (
        ("oneOf", {"oneOf": names}),
        ("anyOf", {"type": "string", "anyOf": names}),
        ("minLength", {"type": "string", "minLength": 2}),
    ):
        properties = {**REPORT_SCHEMA["properties"], "city": city}
        request["response_format"] = schema_format({**REPORT_SCHEMA, "properties": properties})
        with pytest.raises(openai.BadRequestError) as refused:
            client.with_options(default_headers=weaker).chat.completions.create(**request)

        assert refused.value.code == "WYRD_GATEWAY_400_INVALID_REQUEST"
        path = f"response_format.json_schema.schema.properties.city.{keyword}"
        assert refused.value.param == path
        assert upstream.deliveries == []

    # The policy's OpenAI fallback keeps the constraint, so it alone is called.
    client.chat.completions.create(**request)
    [delivery] = upstream.deliveries
    assert (delivery.path, delivery.body["model"]) == ("/v1/chat/completions", "gpt-4o")
    assert delivery.body["response_format"] == request["response_format"]


def test_openai_client_creates_and_streams_a_response(
    backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = backends
    token = server.access_token()
    client, sent = recording_client(server, token)
    answer = responses_body(responses_message("hi"))
    upstream.script("/v1/responses", json_answer(answer), events_answer(responses_events(answer)))

    created = client.responses.create(model=REVIEWED, input="hi", max_output_tokens=16)
    with client.responses.stream(model=REVIEWED, input="hi", max_output_tokens=16) as stream:
        text = "".join(e.delta for e in stream if e.type == "response.output_text.delta")
        final = stream.get_final_response()

    assert (created.output_text, text, final.output_text) == ("hi", "hi", "hi")
    for response in (created, final):
        assert response.status == "completed"
        assert response.usage is not None
        assert (response.usage.input_tokens, response.usage.output_tokens) == (11, 4)
    assert [body["max_output_tokens"] for body in sent] == [16, 16]
    assert_received_as_sent(upstream, sent, token, ["/v1/responses"] * 2)
    rows = calls(server, "operation = 'responses'", "usage, streaming, outcome")
    assert sorted(row["streaming"] for row in rows) == [False, True]
    for row in rows:
        assert row["outcome"] == "succeeded"
        assert usage([row]) == {("input_tokens", "11"), ("output_tokens", "4")}


@pytest.mark.parametrize("operation", OPERATIONS)
def test_openai_client_reads_the_supplier_error_unchanged(
    backends: tuple[WyrdTestServer, Receiver], operation: str
) -> None:
    server, upstream = backends
    token = server.access_token()
    client, sent = recording_client(server, token)
    error = {
        "message": "This model does not take that input.",
        "type": "invalid_request_error",
        "param": "messages",
        "code": "unsupported_value",
    }
    upstream.refusal = (400, {"error": error})

    for stream in (False, True):
        with pytest.raises(openai.BadRequestError) as refused:
            if operation == "responses":
                client.responses.create(model=REVIEWED, input="hi", stream=stream)
            else:
                client.chat.completions.create(model=REVIEWED, messages=MESSAGES, stream=stream)
        assert refused.value.body == error

    assert_received_as_sent(upstream, sent, token, [OPERATIONS[operation]] * 2)


def test_native_output_controls_are_discovered_and_delivered_apart(
    backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = backends
    token = server.access_token()
    client, sent = recording_client(server, token)
    [item] = capabilities(openai_client(server, token), token, model=REVIEWED)["items"]
    controls = {"json_object", "json_schema", "strict_tools"}
    for operation in OPERATIONS:
        [entry] = [e for e in item["operations"] if e["operation"] == operation]
        verified = [controls & set(v["features"]) for v in entry["verified"]]
        assert [found for found in verified if found] == [
            {"json_object"},
            {"json_schema"},
            {"strict_tools"},
        ]

    loose = '{"anything": 1}'
    arguments = '{"city": "Oslo"}'
    strict = {
        "name": "weather",
        "strict": True,
        "parameters": {
            **WEATHER_TOOL["function"]["parameters"],
            "additionalProperties": False,
        },
    }
    function = {"name": "weather", "arguments": arguments}
    call = {"id": "call_1", "type": "function", "function": function}
    upstream.script(
        "/v1/chat/completions",
        chat_answer({"content": loose}),
        chat_answer({"content": OSLO.model_dump_json()}),
        chat_answer({"tool_calls": [call]}, "tool_calls"),
    )
    item_call = {"type": "function_call", "id": "fc_1", "call_id": "call_1", "status": "completed"}
    upstream.script(
        "/v1/responses",
        json_answer(responses_body(responses_message(loose))),
        json_answer(responses_body(responses_message(OSLO.model_dump_json()))),
        json_answer(responses_body({**item_call, **function})),
    )

    chat = client.chat.completions
    any_object = chat.create(
        model=REVIEWED, messages=MESSAGES, response_format={"type": "json_object"}
    )
    report = chat.parse(model=REVIEWED, messages=MESSAGES, response_format=Report)
    chat_tool: Any = {"type": "function", "function": strict}
    called = chat.create(
        model=REVIEWED, messages=MESSAGES, tools=[chat_tool], parallel_tool_calls=False
    )
    responses = client.responses
    any_response = responses.create(
        model=REVIEWED, input="hi", text={"format": {"type": "json_object"}}
    )
    report_response = responses.parse(model=REVIEWED, input="hi", text_format=Report)
    response_tool: Any = {"type": "function", **strict}
    called_response = responses.create(
        model=REVIEWED, input="hi", tools=[response_tool], parallel_tool_calls=False
    )

    assert (any_object.choices[0].message.content, any_response.output_text) == (loose, loose)
    assert (report.choices[0].message.parsed, report_response.output_parsed) == (OSLO, OSLO)
    [tool_call] = called.choices[0].message.tool_calls or []
    assert tool_call.type == "function"
    [response_call] = called_response.output
    assert response_call.type == "function_call"
    assert (tool_call.function.arguments, response_call.arguments) == (arguments, arguments)

    paths = ["/v1/chat/completions"] * 3 + ["/v1/responses"] * 3
    assert_received_as_sent(upstream, sent, token, paths)
    bodies = [delivery.body for delivery in upstream.deliveries]
    schema = {"name": "Report", "strict": True, "schema": REPORT_SCHEMA}
    assert [body.get("response_format") for body in bodies[:3]] == [
        {"type": "json_object"},
        {"type": "json_schema", "json_schema": schema},
        None,
    ]
    assert [body.get("text") for body in bodies[3:]] == [
        {"format": {"type": "json_object"}},
        {"format": {"type": "json_schema", **schema}},
        None,
    ]
    assert (bodies[2]["tools"], bodies[5]["tools"]) == ([chat_tool], [response_tool])


def test_refused_and_truncated_native_answers_are_not_structured_results(
    backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = backends
    client = openai_client(server, server.access_token())
    declined = "I can't report that."
    whole = OSLO.model_dump_json()

    chat = client.chat.completions
    upstream.script(
        "/v1/chat/completions",
        chat_answer({"refusal": declined}),
        chat_answer({"content": whole}, "length"),
    )
    refused = chat.parse(model=REVIEWED, messages=MESSAGES, response_format=Report)
    message = refused.choices[0].message
    assert (message.parsed, message.content, message.refusal) == (None, None, declined)
    with pytest.raises(openai.LengthFinishReasonError):
        chat.parse(model=REVIEWED, messages=MESSAGES, response_format=Report)

    refusal = {**responses_message(""), "content": [{"type": "refusal", "refusal": declined}]}
    cut = whole[:-2]
    (early, early_stream), (truncated, cut_stream) = map(incomplete_answers, (whole, cut))
    upstream.script(
        "/v1/responses",
        json_answer(responses_body(refusal)),
        early,
        early_stream,
        truncated,
        truncated,
        cut_stream,
    )
    responses = client.responses
    refused_response = responses.parse(model=REVIEWED, input="hi", text_format=Report)
    assert refused_response.output_parsed is None
    assert refused_response.output[0].model_dump()["content"][0]["refusal"] == declined

    # The client parses whatever JSON is whole, so the status is what tells a
    # caller that the answer ended early. A typed stream never returns it.
    unfinished = responses.parse(model=REVIEWED, input="hi", text_format=Report)
    assert (unfinished.output_parsed, unfinished.status) == (OSLO, "incomplete")
    with (
        responses.stream(model=REVIEWED, input="hi", text_format=Report) as stream,
        pytest.raises(RuntimeError, match=r"response\.completed"),
    ):
        stream.get_final_response()
    with pytest.raises(ValidationError):
        responses.parse(model=REVIEWED, input="hi", text_format=Report)

    # The plain calls show why it ended, with the partial text as the model left it.
    form: Any = {
        "format": {
            "type": "json_schema",
            "name": "Report",
            "strict": True,
            "schema": REPORT_SCHEMA,
        }
    }
    incomplete = responses.create(model=REVIEWED, input="hi", text=form)
    streamed = list(responses.create(model=REVIEWED, input="hi", text=form, stream=True))
    ending = streamed[-1]
    assert ending.type == "response.incomplete"
    assert "response.completed" not in {event.type for event in streamed}
    for response in (incomplete, ending.response):
        assert response.status == "incomplete"
        assert response.incomplete_details is not None
        assert response.incomplete_details.reason == "max_output_tokens"
        assert response.output_text == cut
        with pytest.raises(ValidationError):
            Report.model_validate_json(response.output_text)
    asked = [d.body for d in upstream.deliveries if d.path == "/v1/responses"]
    assert [body["text"] for body in asked] == [form] * 6
    assert [body.get("stream", False) for body in asked] == [False, False, True, False, False, True]
    streamed_rows = calls(server, "operation = 'responses' AND streaming", "outcome")
    assert streamed_rows == [{"outcome": "failed"}] * 2


def test_an_image_reaches_the_native_model_as_written_and_is_never_fetched(
    backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = backends
    token = server.access_token()
    client, sent = recording_client(server, token)
    url = f"{upstream.url}/pictures/oslo.png"
    chat_parts: list[Any] = [
        {"type": "text", "text": "Where is this?"},
        {"type": "image_url", "image_url": {"url": url, "detail": "high"}},
    ]
    response_parts: list[Any] = [
        {"type": "input_text", "text": "Where is this?"},
        {"type": "input_image", "image_url": url, "detail": "high"},
    ]
    upstream.script("/v1/responses", json_answer(responses_body(responses_message("hi"))))

    seen = client.chat.completions.create(
        model=REVIEWED, messages=[{"role": "user", "content": chat_parts}]
    )
    seen_response = client.responses.create(
        model=REVIEWED, input=[{"role": "user", "content": response_parts}]
    )

    assert (seen.choices[0].message.content, seen_response.output_text) == ("hi", "hi")
    assert_received_as_sent(upstream, sent, token, list(OPERATIONS.values()))
    chat, response = [delivery.body for delivery in upstream.deliveries]
    assert chat["messages"][0]["content"] == chat_parts
    assert response["input"][0]["content"] == response_parts
    # The receiver does record a fetch, so its absence above is evidence.
    httpx2.get(url)
    assert upstream.deliveries[-1].path == "/pictures/oslo.png"


def test_reported_reasoning_is_counted_once_whatever_effort_was_asked(
    backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = backends
    limit_calls(server)
    token = server.access_token()
    client, sent = recording_client(server, token)
    private = "sealed-chain-of-thought"
    thought = {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": private}
    asked: list[tuple[Any, int]] = [("high", 0), (None, 12), ("low", 12)]

    for effort, reasoned in asked:
        upstream.script(
            "/v1/chat/completions",
            chat_answer(
                {"content": "hi"},
                usage={
                    "prompt_tokens": 11,
                    "completion_tokens": 20,
                    "total_tokens": 31,
                    "completion_tokens_details": {"reasoning_tokens": reasoned},
                },
            ),
        )
        counted = {
            "input_tokens": 11,
            "output_tokens": 20,
            "total_tokens": 31,
            "output_tokens_details": {"reasoning_tokens": reasoned},
        }
        upstream.script(
            "/v1/responses",
            json_answer(responses_body(thought, responses_message("hi"), usage=counted)),
        )
        chat_effort: dict[str, Any] = {"reasoning_effort": effort} if effort else {}
        completion = client.chat.completions.create(
            model=REVIEWED, messages=MESSAGES, max_completion_tokens=64, **chat_effort
        )
        response_effort: dict[str, Any] = {"reasoning": {"effort": effort}} if effort else {}
        response = client.responses.create(
            model=REVIEWED, input="hi", max_output_tokens=64, **response_effort
        )

        assert completion.usage is not None and response.usage is not None
        details = completion.usage.completion_tokens_details
        assert details is not None and details.reasoning_tokens == reasoned
        assert response.usage.output_tokens_details.reasoning_tokens == reasoned
        assert (completion.usage.completion_tokens, response.usage.output_tokens) == (20, 20)
        chat, answered = [delivery.body for delivery in upstream.deliveries[-2:]]
        assert (chat.get("reasoning_effort"), answered.get("reasoning")) == (
            effort,
            {"effort": effort} if effort else None,
        )

    assert_received_as_sent(upstream, sent, token, list(OPERATIONS.values()) * 3)
    # Reasoning is part of the output, so six calls count six times 11 + 20.
    assert consumed(server, "openai") == (6, 6 * (11 + 20))
    rows = calls(server, "outcome = 'succeeded'", "*")
    totals = {("input_tokens", "11"), ("output_tokens", "20")}
    expected = [
        totals | ({("reasoning_output_tokens", "12")} if reasoned else set())
        for _, reasoned in asked
        for _ in OPERATIONS
    ]
    assert [usage([row]) for row in rows] == expected
    assert private not in repr(rows)


def test_contradictory_usage_is_unknown_and_keeps_its_reservation(
    backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = backends
    limit_calls(server)
    client, sent = recording_client(server, server.access_token())
    chat_usages: list[dict[str, Any]] = [
        # More reasoning than output cannot be true.
        {
            "prompt_tokens": 11,
            "completion_tokens": 20,
            "total_tokens": 31,
            "completion_tokens_details": {"reasoning_tokens": 30},
        },
        # Without its output this reads like an embeddings report.
        {"prompt_tokens": 3, "completion_tokens": None, "total_tokens": 3},
    ]
    responses_usage = {
        "input_tokens": 11,
        "output_tokens": 20,
        "total_tokens": 31,
        "output_tokens_details": {"reasoning_tokens": 30},
    }
    answer = responses_body(responses_message("hi"), usage=responses_usage)
    upstream.script("/v1/responses", json_answer(answer))

    held = 0
    for count, chat_usage in enumerate(chat_usages, start=1):
        upstream.script("/v1/chat/completions", chat_answer({"content": "hi"}, usage=chat_usage))
        completion = client.chat.completions.create(
            model=REVIEWED, messages=MESSAGES, max_completion_tokens=64
        )
        # A native caller still reads what the supplier reported.
        assert completion.choices[0].message.content == "hi"
        assert completion.usage is not None
        assert completion.usage.completion_tokens == chat_usage["completion_tokens"]
        held += reserved(sent[-1])
        assert consumed(server, "openai") == (count, held)
    response = client.responses.create(model=REVIEWED, input="hi", max_output_tokens=64)
    assert response.output_text == "hi"
    assert consumed(server, "openai") == (3, held + reserved(sent[-1]))

    rows = calls(server, "outcome = 'succeeded'", "usage, attempts")
    assert [(row["usage"], [a["usage"] for a in row["attempts"]]) for row in rows] == [
        (None, [None])
    ] * 3


def test_google_usage_is_counted_whole_or_keeps_its_reservation(
    gateway_server: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = gateway_server
    deploy(server, "gemini", models=["gemini-3.5-flash"])
    limit_calls(server, "gemini")
    client, sent = recording_client(server, server.access_token())
    parts = {"promptTokenCount": 3, "candidatesTokenCount": 1, "thoughtsTokenCount": 2}

    def ask(**reported: int | None) -> CompletionUsage | None:
        """The chat usage of one answered call Google reports ``parts`` and ``reported`` for."""
        answer = {
            **google_answer([{"text": "hi"}], final=True),
            "usageMetadata": {**parts, **reported},
        }
        upstream.script(f"{GEMINI_35}:generateContent", json_answer(answer))
        completion = client.chat.completions.create(
            model="gemini/gemini-3.5-flash", messages=MESSAGES, max_completion_tokens=64
        )
        assert completion.choices[0].message.content == "hi"
        return completion.usage

    whole = ask(toolUsePromptTokenCount=5, totalTokenCount=11)
    assert whole is not None
    assert (whole.prompt_tokens, whole.completion_tokens, whole.total_tokens) == (8, 3, 11)
    assert consumed(server, "gemini") == (1, 11)

    # Each of these is malformed or cannot be true, so none may release its reservation.
    contradictory: list[dict[str, int | None]] = [
        {"totalTokenCount": None},
        {"totalTokenCount": 0},
        {"totalTokenCount": 11},
        {"toolUsePromptTokenCount": 5, "totalTokenCount": 6},
        {"cachedContentTokenCount": 4, "totalTokenCount": 6},
    ]
    held = 11
    for count, reported in enumerate(contradictory, start=2):
        assert ask(**reported) is None, reported
        held += reserved(sent[-1])
        assert consumed(server, "gemini") == (count, held), reported

    first, *rest = calls(server, "outcome = 'succeeded'", "usage, attempts")
    assert usage([first]) == {
        ("input_tokens", "8"),
        ("output_tokens", "3"),
        ("reasoning_output_tokens", "2"),
    }
    assert [(row["usage"], [a["usage"] for a in row["attempts"]]) for row in rest] == [
        (None, [None])
    ] * len(contradictory)


DEEPSEEK = "deepseek/deepseek-flash"
DEEPSEEK_KEY = "sk-deepseek-payer"
DEEPSEEK_CHAT_USAGE = {
    "prompt_tokens": 30,
    "completion_tokens": 12,
    "total_tokens": 42,
    "prompt_cache_hit_tokens": 20,
    "prompt_cache_miss_tokens": 10,
    "prompt_tokens_details": {"cached_tokens": 20},
    "completion_tokens_details": {"reasoning_tokens": 7},
}
"""A cached, reasoning Chat turn, as DeepSeek reports it."""
DEEPSEEK_RESPONSES_USAGE = {
    "input_tokens": 30,
    "input_tokens_details": {"cached_tokens": 20},
    "output_tokens": 12,
    "output_tokens_details": {"reasoning_tokens": 7},
    "total_tokens": 42,
}
"""The same turn, as DeepSeek reports it on Responses."""
DEEPSEEK_SETTLED = {
    ("input_tokens", "30"),
    ("cache_read_input_tokens", "20"),
    ("output_tokens", "12"),
    ("reasoning_output_tokens", "7"),
}
"""What Wyrd records for that turn on either route."""
THOUGHT = "Ask about Oslo."


@pytest.fixture
def deepseek(
    gateway_server: tuple[WyrdTestServer, Receiver],
) -> tuple[WyrdTestServer, Receiver]:
    """A server whose only model is DeepSeek's, with metadata capture."""
    server, upstream = gateway_server
    deploy(server, "deepseek", models=["deepseek-flash"], secret=DEEPSEEK_KEY)
    Gateway(client_of(server)).put_capture_policy({"mode": "metadata", "payload_fields": []})
    return server, upstream


def deepseek_chat(
    message: dict[str, Any],
    finish: str,
    *,
    stream: bool,
    usage: dict[str, Any] = DEEPSEEK_CHAT_USAGE,
    model: str = "deepseek-flash",
) -> Answer:
    """One Chat answer of ``message`` by ``model``; a streamed one splits each text in two."""
    head = {"id": "c", "created": 1, "model": model}
    if not stream:
        answer = {
            **head,
            "object": "chat.completion",
            "choices": [
                {"index": 0, "message": {"role": "assistant", **message}, "finish_reason": finish}
            ],
            "usage": usage,
        }
        return json_answer(answer)
    deltas: list[dict[str, Any]] = [{"role": "assistant", "content": ""}]
    for name in ("reasoning_content", "content"):
        if text := message.get(name):
            deltas += [{name: text[:3]}, {name: text[3:]}]
    for index, call in enumerate(message.get("tool_calls", [])):
        arguments = call["function"]["arguments"]
        opened = {**call["function"], "arguments": arguments[:4]}
        deltas += [
            {"tool_calls": [{**call, "index": index, "function": opened}]},
            {"tool_calls": [{"index": index, "function": {"arguments": arguments[4:]}}]},
        ]
    chunks: list[dict[str, Any]] = [
        {"choices": [{"index": 0, "delta": delta, "finish_reason": None}]} for delta in deltas
    ]
    # DeepSeek and Mistral report usage on the chunk that finishes, not on one of its own.
    last = {"index": 0, "delta": {"content": ""}, "finish_reason": finish}
    chunks.append({"choices": [last], "usage": usage})
    frames = [json.dumps({**head, "object": "chat.completion.chunk", **c}) for c in chunks]
    return Answer("".join(f"data: {frame}\n\n" for frame in [*frames, "[DONE]"]))


def ask_chat(
    client: openai.OpenAI, *, stream: bool, bound: str = "max_completion_tokens", **request: Any
) -> tuple[Any, str, Any]:
    """The assistant message, finish reason and usage of one Chat tool turn whose output
    limit is named ``bound``."""
    options: dict[str, Any] = {
        "model": DEEPSEEK,
        bound: 64,
        "tools": [WEATHER_TOOL],
        **request,
    }
    if not stream:
        completion = client.chat.completions.create(**options)
        [choice] = completion.choices
        return choice.message.model_dump(exclude_none=True), choice.finish_reason, completion.usage
    message: dict[str, Any] = {"role": "assistant", "content": "", "reasoning_content": ""}
    finish, reported = "", None
    for chunk in client.chat.completions.create(**options, stream=True):
        [choice] = chunk.choices
        delta = choice.delta.model_dump(exclude_none=True)
        for name in ("content", "reasoning_content"):
            message[name] += delta.get(name, "")
        for part in delta.get("tool_calls", []):
            called = message.setdefault("tool_calls", [])
            if part["index"] == len(called):
                called.append({name: part[name] for name in ("id", "type", "function")})
            else:
                called[part["index"]]["function"]["arguments"] += part["function"]["arguments"]
        finish, reported = choice.finish_reason or finish, chunk.usage or reported
    return message, finish, reported


def assert_deepseek_requests(upstream: Receiver, path: str, token: str, bound: str) -> None:
    """Both turns reached ``path`` stripped of the deployment and of ``store``, with only the
    supplier key and the caller's output limit under its own name, ``bound``."""
    assert [delivery.path for delivery in upstream.deliveries] == [path] * 2
    assert_upstream_credentials(upstream, "authorization", f"Bearer {DEEPSEEK_KEY}", token)
    for delivery in upstream.deliveries:
        assert delivery.body["model"] == "deepseek-flash"
        assert "store" not in delivery.body
        assert delivery.body[bound] == 64


@pytest.mark.parametrize("stream", [False, True], ids=["buffered", "streamed"])
def test_openai_client_finishes_a_deepseek_chat_tool_turn(
    deepseek: tuple[WyrdTestServer, Receiver], stream: bool
) -> None:
    server, upstream = deepseek
    called = [
        {
            "id": f"call_{city.lower()}",
            "type": "function",
            "function": {"name": "weather", "arguments": json.dumps({"city": city})},
        }
        for city in ("Oslo", "Bergen")
    ]
    upstream.script(
        "/chat/completions",
        deepseek_chat(
            {"content": "", "reasoning_content": THOUGHT, "tool_calls": called},
            "tool_calls",
            stream=stream,
        ),
        deepseek_chat(
            {"content": "3 C and 7 C.", "reasoning_content": "Done."}, "stop", stream=stream
        ),
    )
    token = server.access_token()
    client = openai_client(server, token)

    turn, finish, first = ask_chat(client, stream=stream, messages=MESSAGES, store=False)
    assert (turn["reasoning_content"], turn["tool_calls"], finish) == (
        THOUGHT,
        called,
        "tool_calls",
    )
    results = [
        {
            "role": "tool",
            "tool_call_id": call["id"],
            "content": weather(**json.loads(call["function"]["arguments"])),
        }
        for call in turn["tool_calls"]
    ]
    history = [*MESSAGES, turn, *results]
    answer, finish, second = ask_chat(client, stream=stream, messages=history)

    assert (answer["content"], finish) == ("3 C and 7 C.", "stop")
    for reported in (first, second):
        assert (reported.prompt_tokens, reported.completion_tokens) == (30, 12)
        assert reported.prompt_tokens_details.cached_tokens == 20
    assert_deepseek_requests(upstream, "/chat/completions", token, "max_completion_tokens")
    assert upstream.deliveries[0].body["tools"] == [WEATHER_TOOL]
    # DeepSeek refuses a replayed tool turn that lost its reasoning.
    assert upstream.deliveries[1].body["messages"] == history
    rows = calls(server, "operation = 'chat_completions'", "outcome, streaming, usage")
    assert [(r["outcome"], r["streaming"], usage([r])) for r in rows] == [
        ("succeeded", stream, DEEPSEEK_SETTLED)
    ] * 2


@pytest.mark.parametrize("stream", [False, True], ids=["buffered", "streamed"])
def test_openai_client_finishes_a_stateless_deepseek_responses_tool_turn(
    deepseek: tuple[WyrdTestServer, Receiver], stream: bool
) -> None:
    server, upstream = deepseek
    called = {
        "type": "function_call",
        "id": "fc_1",
        "call_id": "call_1",
        "name": "lookup",
        "arguments": '{"id":"7"}',
        "status": "completed",
    }
    for output in (called, responses_message("Found it.")):
        answer = responses_answer("deepseek-flash", [output], DEEPSEEK_RESPONSES_USAGE)
        # DeepSeek ends a Responses stream with its terminal event, without ``[DONE]``.
        upstream.script(
            "/responses",
            events_answer(responses_events(answer)) if stream else json_answer(answer),
        )
    token = server.access_token()
    client = openai_client(server, token)
    tools: list[Any] = [LOOKUP]

    def ask(history: list[Any], **options: Any) -> Any:
        request: dict[str, Any] = {
            "model": DEEPSEEK,
            "input": history,
            "tools": tools,
            "max_output_tokens": 64,
            **options,
        }
        if not stream:
            return client.responses.create(**request)
        with client.responses.stream(**request) as events:
            return events.get_final_response()

    first = ask(MESSAGES, store=False)
    [call] = [item for item in first.output if item.type == "function_call"]
    assert (call.call_id, call.name, json.loads(call.arguments)) == (
        "call_1",
        "lookup",
        {"id": "7"},
    )
    thought = {
        "type": "reasoning",
        "id": "rs_1",
        "summary": [],
        "content": [{"type": "reasoning_text", "text": THOUGHT}],
    }
    result = {"type": "function_call_output", "call_id": call.call_id, "output": "record 7"}
    history = [*MESSAGES, thought, called, result]
    second = ask(history)

    assert (second.status, second.output_text) == ("completed", "Found it.")
    for reported in (first.usage, second.usage):
        assert (reported.input_tokens, reported.output_tokens) == (30, 12)
        assert reported.input_tokens_details.cached_tokens == 20
    assert_deepseek_requests(upstream, "/responses", token, "max_output_tokens")
    assert upstream.deliveries[0].body["tools"] == tools
    assert upstream.deliveries[1].body["input"] == history
    rows = calls(server, "operation = 'responses'", "outcome, streaming, usage")
    assert [(r["outcome"], r["streaming"], usage([r])) for r in rows] == [
        ("succeeded", stream, DEEPSEEK_SETTLED)
    ] * 2


@pytest.mark.parametrize("stream", [False, True], ids=["buffered", "streamed"])
def test_deepseek_cache_counts_that_disagree_keep_their_reservation(
    deepseek: tuple[WyrdTestServer, Receiver], stream: bool
) -> None:
    server, upstream = deepseek
    limit_calls(server, "deepseek")
    client, sent = recording_client(server, server.access_token())

    def ask(**reported: Any) -> None:
        """One answered call whose usage carries ``reported`` beside DeepSeek's own counts."""
        counts = {**DEEPSEEK_CHAT_USAGE, **reported}
        upstream.script(
            "/chat/completions",
            deepseek_chat({"content": "hi"}, "stop", stream=stream, usage=counts),
        )
        answer, finish, _ = ask_chat(client, stream=stream, messages=MESSAGES)
        assert (answer["content"], finish) == ("hi", "stop")

    # The native cached count alone is as good as the nested one.
    ask(prompt_tokens_details=None)
    assert consumed(server, "deepseek") == (1, 42)

    # Each of these is malformed or cannot be true, so none may release its reservation.
    refused: list[dict[str, Any]] = [
        {"prompt_cache_miss_tokens": 9},
        {"prompt_cache_hit_tokens": 21, "prompt_cache_miss_tokens": 9},
        {"prompt_cache_hit_tokens": None},
        {"prompt_cache_miss_tokens": -1},
        {"prompt_cache_hit_tokens": "20"},
    ]
    held = 42
    for count, reported in enumerate(refused, start=2):
        ask(**reported)
        held += reserved(sent[-1])
        assert consumed(server, "deepseek") == (count, held), reported

    first, *rest = calls(server, "outcome = 'succeeded'", "usage, attempts")
    assert usage([first]) == DEEPSEEK_SETTLED
    assert [(row["usage"], [a["usage"] for a in row["attempts"]]) for row in rest] == [
        (None, [None])
    ] * len(refused)


def test_failed_deepseek_response_is_not_recorded_as_a_success(
    deepseek: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = deepseek
    failure = {"code": "server_error", "message": "the model stopped"}
    for status in ("failed", "incomplete"):
        answer = {
            **responses_answer("deepseek-flash", [], DEEPSEEK_RESPONSES_USAGE),
            "status": status,
            "error": failure if status == "failed" else None,
        }
        event = {"type": f"response.{status}", "response": answer, "sequence_number": 1}
        upstream.script("/responses", events_answer([event]))
    client = openai_client(server, server.access_token())

    for status in ("failed", "incomplete"):
        events = list(client.responses.create(model=DEEPSEEK, input="hi", stream=True))
        assert [event.type for event in events] == [f"response.{status}"]

    rows = calls(server, "operation = 'responses'", "outcome, attempt_count, usage")
    assert [(r["outcome"], r["attempt_count"], usage([r])) for r in rows] == [
        ("failed", 1, DEEPSEEK_SETTLED)
    ] * 2


@pytest.mark.parametrize(
    ("surface", "options", "field"),
    [
        ("chat", {"store": True}, "store"),
        ("responses", {"store": True}, "store"),
        ("responses", {"previous_response_id": "resp_1"}, "previous_response_id"),
        ("responses", {"conversation": "conv_1"}, "conversation"),
        ("responses", {"background": True}, "background"),
        ("responses", {"tools": [{"type": "web_search"}]}, "body"),
        ("responses", {"tools": [namespace([LOOKUP])]}, "tools"),
        ("embeddings", {}, ""),
    ],
)
def test_deepseek_refuses_what_it_cannot_honor_without_dispatch(
    deepseek: tuple[WyrdTestServer, Receiver],
    surface: str,
    options: dict[str, Any],
    field: str,
) -> None:
    server, upstream = deepseek
    client = openai_client(server, server.access_token())

    with pytest.raises(openai.APIStatusError) as refused:
        if surface == "chat":
            client.chat.completions.create(model=DEEPSEEK, messages=MESSAGES, **options)
        elif surface == "responses":
            client.responses.create(model=DEEPSEEK, input="hi", **options)
        else:
            client.embeddings.create(model=DEEPSEEK, input="hi")

    assert 400 <= refused.value.status_code < 500
    assert field in refused.value.message
    assert upstream.deliveries == []


@pytest.mark.parametrize("stream", [False, True], ids=["buffered", "streamed"])
def test_deepseek_calls_tied_to_stored_state_never_reach_any_supplier(
    deepseek: tuple[WyrdTestServer, Receiver], stream: bool
) -> None:
    server, upstream = deepseek
    deploy(server, "openai", models=["gpt-5.4"], secret=PAYERS["openai"])
    responses = (
        openai_client(server, server.access_token())
        .with_options(default_headers=fallback_override(REVIEWED))
        .responses
    )
    file = {"type": "input_file", "file_id": "file_1"}
    call = {"type": "function_call", "call_id": "call_1", "name": "lookup", "arguments": "{}"}
    read = {"type": "function_call_output", "call_id": "call_1", "output": [file]}
    tied: list[tuple[dict[str, Any], str]] = [
        ({"extra_body": {"prompt_cache_options": {"comparison_response_id": "resp_1"}}}, "input"),
        ({"input": [{"role": "user", "content": [file]}]}, "input"),
        ({"input": [*MESSAGES, call, read]}, "input"),
        *(
            ({"input": [*MESSAGES, item]}, "input")
            # DeepSeek ignores encrypted content, so reasoning with nothing else is lost.
            for item in (*INCOMPLETE_REASONING, {**REASONING, "encrypted_content": "gAAA"})
        ),
        ({"input": [{"type": "item_reference", "id": "msg_1"}]}, "body"),
        ({"tools": [{"type": "file_search", "vector_store_ids": ["vs_1"]}]}, "tools[0]"),
        ({"previous_response_id": "resp_1"}, "previous_response_id"),
    ]
    for state, field in tied:
        request: dict[str, Any] = {"input": "hi", "store": False, **state, "stream": stream}
        with pytest.raises(openai.BadRequestError) as refused:
            responses.create(model=DEEPSEEK, **request)
        assert refused.value.code == "WYRD_GATEWAY_400_INVALID_REQUEST", state
        assert refused.value.param == field, state
    assert upstream.deliveries == []

    # The fallback was eligible: it serves a call that names nothing stored.
    upstream.script("/responses", THROTTLED)
    answer = responses_body(responses_message("hi"))
    upstream.script(
        "/v1/responses", events_answer(responses_events(answer)) if stream else json_answer(answer)
    )
    served: Any = responses.create(model=DEEPSEEK, input="hi", store=False, stream=stream)
    if stream:
        served = list(served)[-1].response
    assert served.output_text == "hi"
    assert [delivery.path for delivery in upstream.deliveries] == ["/responses", "/v1/responses"]


@pytest.mark.parametrize("surface", ["chat", "responses"])
def test_deepseek_error_reaches_the_caller_once(
    deepseek: tuple[WyrdTestServer, Receiver], surface: str
) -> None:
    server, upstream = deepseek
    body = {"error": {"message": "reasoning_content is missing", "type": "invalid_request_error"}}
    path = {"chat": "/chat/completions", "responses": "/responses"}[surface]
    upstream.script(path, Answer(json.dumps(body), status=400, content_type="application/json"))
    client = openai_client(server, server.access_token())

    with pytest.raises(openai.BadRequestError) as refused:
        if surface == "chat":
            client.chat.completions.create(model=DEEPSEEK, messages=MESSAGES)
        else:
            client.responses.create(model=DEEPSEEK, input="hi")

    assert "reasoning_content is missing" in refused.value.message
    assert DEEPSEEK_KEY not in refused.value.response.text
    assert [delivery.path for delivery in upstream.deliveries] == [path]


GROK = "grok/grok-4.7"
GROK_KEY = "sk-grok-payer"
GROK_TURN: dict[str, Any] = {"model": GROK, "store": False, "max_output_tokens": 64}
"""What every call Grok accepts says about storage, and an output limit."""
REASONING: dict[str, Any] = {"type": "reasoning", "id": "rs_1", "summary": []}
INCOMPLETE_REASONING: list[dict[str, Any]] = [
    REASONING,
    {**REASONING, "summary": [{"type": "summary_text", "text": "Ask about Oslo."}]},
    {**REASONING, "encrypted_content": ""},
]
"""Reasoning whose content only the supplier that stored it has."""


@pytest.fixture
def grok(
    gateway_server: tuple[WyrdTestServer, Receiver],
) -> tuple[WyrdTestServer, Receiver]:
    """A server whose only model is Grok's, with metadata capture."""
    server, upstream = gateway_server
    deploy(server, "grok", models=["grok-4.7"], secret=GROK_KEY)
    Gateway(client_of(server)).put_capture_policy({"mode": "metadata", "payload_fields": []})
    return server, upstream


def test_grok_is_discovered_for_stateless_responses_alone(
    grok: tuple[WyrdTestServer, Receiver],
) -> None:
    server, _ = grok
    deploy(server, "grok", name="unlisted", models=["grok-4.7-latest"], secret=GROK_KEY)
    token = server.access_token()
    client = openai_client(server, token)

    found = {item["address"]: item for item in capabilities(client, token)["items"]}

    assert {model.id for model in client.models.list()} == set(found)
    assert found[GROK]["payer"] == "workspace"
    [entry] = found[GROK]["operations"]
    assert entry["operation"] == "responses"
    [turn] = entry["verified"]
    # What the tool turn below proves, and no other tool choice or parallel call.
    assert set(turn["features"]) == STATELESS_FEATURES | {
        "tool_choice_auto",
        "tool_choice_named",
        "sequential_tool_calls",
    }
    # Only the reviewed model is vouched for, not every name the supplier takes.
    assert not any(entry["verified"] for entry in found["unlisted/grok-4.7-latest"]["operations"])


@pytest.mark.parametrize("stream", [False, True], ids=["buffered", "streamed"])
def test_openai_client_finishes_a_grok_tool_turn_that_is_never_stored(
    grok: tuple[WyrdTestServer, Receiver], stream: bool
) -> None:
    server, upstream = grok
    thought = {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "gAAA"}
    called = {
        "type": "function_call",
        "id": "fc_1",
        "call_id": "call_1",
        "name": "lookup",
        "arguments": '{"id":"7"}',
        "status": "completed",
    }
    for output in ([thought, called], [responses_message("Found it.")]):
        answer = responses_answer("grok-4.7", output, DEEPSEEK_RESPONSES_USAGE)
        upstream.script(
            "/v1/responses",
            events_answer(responses_events(answer)) if stream else json_answer(answer),
        )
    token = server.access_token()
    client, sent = recording_client(server, token)
    turn: dict[str, Any] = {
        **GROK_TURN,
        "tools": [LOOKUP],
        "parallel_tool_calls": False,
        "prompt_cache_key": "conversation-7",
        "include": ["reasoning.encrypted_content"],
    }

    def ask(**request: Any) -> Any:
        if not stream:
            return client.responses.create(**turn, **request)
        with client.responses.stream(**turn, **request) as events:
            return events.get_final_response()

    first = ask(input=MESSAGES, tool_choice={"type": "function", "name": "lookup"})
    sealed, call = first.output
    assert (sealed.type, sealed.encrypted_content) == ("reasoning", "gAAA")
    assert (call.call_id, call.name, json.loads(call.arguments)) == (
        "call_1",
        "lookup",
        {"id": "7"},
    )
    result = {"type": "function_call_output", "call_id": call.call_id, "output": "record 7"}
    second = ask(input=[*MESSAGES, thought, called, result], tool_choice="auto")

    assert (second.status, second.output_text) == ("completed", "Found it.")
    for reported in (first.usage, second.usage):
        assert (reported.input_tokens, reported.output_tokens) == (30, 12)
    assert_upstream_credentials(upstream, "authorization", f"Bearer {GROK_KEY}", token)
    assert [delivery.path for delivery in upstream.deliveries] == ["/v1/responses"] * 2
    for delivery, body in zip(upstream.deliveries, sent, strict=True):
        assert delivery.body["store"] is False
        assert delivery.body["max_output_tokens"] == 64
        assert delivery.body.get("stream", False) is stream
        assert delivery.body == {**body, "model": "grok-4.7"}
    rows = calls(server, "operation = 'responses'", "outcome, streaming, usage")
    assert [(r["outcome"], r["streaming"], usage([r])) for r in rows] == [
        ("succeeded", stream, DEEPSEEK_SETTLED)
    ] * 2


def test_grok_refuses_what_it_cannot_honor_without_reaching_any_supplier(
    grok: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = grok
    deploy(server, "grok", name="spare", models=["grok-4.7"], secret="sk-grok-spare")
    deploy(server, "anthropic", models=["claude-sonnet-4-6"], secret=PAYERS["anthropic"])
    client = openai_client(server, server.access_token())
    responses = client.with_options(
        default_headers=fallback_override("spare/grok-4.7", TOOL_MODEL)
    ).responses
    unsaid = {name: value for name, value in GROK_TURN.items() if name != "store"}
    mcp = {"type": "mcp", "server_label": "s", "server_url": "https://s.example"}
    files = {"type": "file_search", "vector_store_ids": ["vs_1"]}
    code = {"type": "code_interpreter", "container": {"type": "auto"}}
    refused: list[tuple[dict[str, Any], str]] = [
        (unsaid, "store"),
        ({**GROK_TURN, "store": None}, "store"),
        ({**GROK_TURN, "store": True}, "store"),
        ({**GROK_TURN, "previous_response_id": "resp_1"}, "previous_response_id"),
        ({**GROK_TURN, "conversation": "conv_1"}, "conversation"),
        ({**GROK_TURN, "background": True}, "background"),
        *(({**GROK_TURN, "input": [*MESSAGES, item]}, "input") for item in INCOMPLETE_REASONING),
        ({**GROK_TURN, "input": [{"type": "item_reference", "id": "msg_1"}]}, "body"),
        ({**GROK_TURN, "tools": [{"type": "web_search"}]}, "body"),
        ({**GROK_TURN, "tools": [{"type": "x_search"}]}, "body"),
        ({**GROK_TURN, "tools": [{"type": "web_search_preview"}]}, "tools[0]"),
        ({**GROK_TURN, "tools": [code]}, "tools[0]"),
        ({**GROK_TURN, "tools": [files]}, "tools[0]"),
        ({**GROK_TURN, "tools": [LOOKUP, mcp]}, "tools[1]"),
        ({**GROK_TURN, "extra_body": {"search_parameters": {"mode": "on"}}}, "search_parameters"),
    ]
    for turn, field in refused:
        for stream in (False, True):
            request: dict[str, Any] = {"input": "hi", **turn, "stream": stream}
            with pytest.raises(openai.BadRequestError) as error:
                responses.create(**request)
            assert error.value.code == "WYRD_GATEWAY_400_INVALID_REQUEST", turn
            assert error.value.param == field, turn

    # Grok is offered on Responses alone, so its second deployment cannot help either.
    spared = client.with_options(default_headers=fallback_override("spare/grok-4.7"))
    for ask in (
        lambda: spared.chat.completions.create(model=GROK, messages=MESSAGES, store=False),
        lambda: spared.embeddings.create(model=GROK, input="hi"),
    ):
        with pytest.raises(openai.APIStatusError) as error:
            ask()
        assert 400 <= error.value.status_code < 500
        assert str(error.value.code).startswith("WYRD_GATEWAY_4")
    assert upstream.deliveries == []

    # The same fallbacks do serve a call they can carry.
    upstream.script("/v1/responses", THROTTLED, THROTTLED)
    assert responses.create(**GROK_TURN, input="hi").output_text == "hi"
    assert [delivery.path for delivery in upstream.deliveries] == [
        "/v1/responses",
        "/v1/responses",
        "/v1/messages",
    ]


@pytest.fixture
def grok_or_openai(
    grok: tuple[WyrdTestServer, Receiver],
) -> tuple[openai.OpenAI, Receiver]:
    """A client whose Grok calls may fall back to OpenAI, which could serve each of them."""
    server, upstream = grok
    deploy(server, "openai", models=["gpt-5.4"], secret=PAYERS["openai"])
    client = openai_client(server, server.access_token())
    return client.with_options(default_headers=fallback_override(REVIEWED)), upstream


def reached(upstream: Receiver) -> list[tuple[str, str, str]]:
    """Path, model and credential of every delivery, in order."""
    return [(d.path, d.body["model"], d.headers["authorization"]) for d in upstream.deliveries]


@pytest.mark.parametrize("stream", [False, True], ids=["buffered", "streamed"])
def test_grok_calls_tied_to_stored_state_never_fall_back_to_openai(
    grok_or_openai: tuple[openai.OpenAI, Receiver], stream: bool
) -> None:
    client, upstream = grok_or_openai
    file = {"type": "input_file", "file_id": "file_1"}
    files = {"type": "file_search", "vector_store_ids": ["vs_1"]}
    tied: list[dict[str, Any]] = [
        {"previous_response_id": "resp_1"},
        {"conversation": "conv_1"},
        {"prompt": {"id": "pmpt_1"}},
        {"tools": [files]},
        *(
            {"input": [*MESSAGES, item]}
            for item in (
                *INCOMPLETE_REASONING,
                {"type": "item_reference", "id": "msg_1"},
                {"id": "msg_1"},
                {"role": "user", "content": [file]},
            )
        ),
    ]
    for state in tied:
        request: dict[str, Any] = {**GROK_TURN, "input": "hi", **state, "stream": stream}
        with pytest.raises(openai.BadRequestError) as refused:
            client.responses.create(**request)
        assert refused.value.code == "WYRD_GATEWAY_400_INVALID_REQUEST", state
    assert upstream.deliveries == []

    # Reasoning that carries its content needs nothing stored, so Grok serves it.
    sealed = {**REASONING, "encrypted_content": "gAAA"}
    answer = responses_answer("grok-4.7", [responses_message("hi")], DEEPSEEK_RESPONSES_USAGE)
    upstream.script(
        "/v1/responses", events_answer(responses_events(answer)) if stream else json_answer(answer)
    )
    request = {**GROK_TURN, "input": [*MESSAGES, sealed], "stream": stream}
    served: Any = client.responses.create(**request)
    if stream:
        served = list(served)[-1].response
    assert served.output_text == "hi"
    assert reached(upstream) == [("/v1/responses", "grok-4.7", f"Bearer {GROK_KEY}")]
    assert upstream.deliveries[0].body["input"] == request["input"]


@pytest.mark.parametrize("stream", [False, True], ids=["buffered", "streamed"])
def test_openai_serves_self_contained_calls_grok_cannot(
    grok_or_openai: tuple[openai.OpenAI, Receiver], stream: bool
) -> None:
    client, upstream = grok_or_openai
    openai_key = f"Bearer {PAYERS['openai']}"
    unsaid = {name: value for name, value in GROK_TURN.items() if name != "store"}
    answer = responses_body(responses_message("hi"))
    portable: list[dict[str, Any]] = [
        unsaid,
        {**unsaid, "store": True},
        {**GROK_TURN, "tools": [{"type": "web_search_preview"}]},
        {**GROK_TURN, "tools": [{"type": "code_interpreter", "container": {"type": "auto"}}]},
    ]
    for turn in portable:
        upstream.script(
            "/v1/responses",
            events_answer(responses_events(answer)) if stream else json_answer(answer),
        )
        request: dict[str, Any] = {**turn, "input": "hi", "stream": stream}
        served: Any = client.responses.create(**request)
        if stream:
            served = list(served)[-1].response
        assert served.output_text == "hi"
        assert upstream.deliveries[-1].body == {**request, "model": "gpt-5.4"}
    assert reached(upstream) == [("/v1/responses", "gpt-5.4", openai_key)] * len(portable)

    chat: Any = client.chat.completions.create(model=GROK, messages=MESSAGES, stream=stream)
    if stream:
        list(chat)
    assert reached(upstream)[len(portable) :] == [("/v1/chat/completions", "gpt-5.4", openai_key)]


@pytest.mark.parametrize("stream", [False, True], ids=["buffered", "streamed"])
def test_grok_failures_reach_the_caller_once(
    grok: tuple[WyrdTestServer, Receiver], stream: bool
) -> None:
    server, upstream = grok
    client = openai_client(server, server.access_token())
    answer = {
        **responses_answer("grok-4.7", [], DEEPSEEK_RESPONSES_USAGE),
        "status": "incomplete",
        "incomplete_details": {"reason": "max_output_tokens"},
    }
    event = {"type": "response.incomplete", "response": answer, "sequence_number": 1}
    error = {"code": "invalid-argument", "error": "max_output_tokens is too large"}
    upstream.script(
        "/v1/responses",
        events_answer([event]) if stream else json_answer(answer),
        Answer(json.dumps(error), status=400, content_type="application/json"),
    )

    cut: Any = client.responses.create(**GROK_TURN, input="hi", stream=stream)
    ended = [event.response for event in cut] if stream else [cut]
    with pytest.raises(openai.BadRequestError) as refused:
        client.responses.create(**GROK_TURN, input="hi", stream=stream)

    assert [response.status for response in ended] == ["incomplete"]
    assert refused.value.response.json() == error
    assert len(upstream.deliveries) == 2
    rows = calls(server, "operation = 'responses'", "outcome, attempt_count, usage")
    assert [(r["attempt_count"], usage([r])) for r in rows] == [(1, DEEPSEEK_SETTLED), (1, set())]
    assert rows[1]["outcome"] == "failed"
    if stream:
        assert rows[0]["outcome"] == "failed"


def test_grok_usage_that_does_not_add_up_keeps_its_reservation(
    grok: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = grok
    limit_calls(server, "grok")
    client, sent = recording_client(server, server.access_token())
    # Reasoning reported beside the output instead of inside it, as xAI's guide shows.
    reported = {
        "input_tokens": 32,
        "output_tokens": 9,
        "output_tokens_details": {"reasoning_tokens": 110},
        "total_tokens": 151,
    }
    answer = responses_answer("grok-4.7", [responses_message("hi")], reported)
    upstream.script("/v1/responses", json_answer(answer))

    assert client.responses.create(**GROK_TURN, input="hi").output_text == "hi"

    assert consumed(server, "grok") == (1, reserved(sent[0]))
    [row] = calls(server, "operation = 'responses'", "outcome, usage")
    assert (row["outcome"], row["usage"]) == ("succeeded", None)


def test_openai_storage_choices_still_reach_openai_as_written(
    backends: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = backends
    token = server.access_token()
    client, sent = recording_client(server, token)
    choices: list[dict[str, Any]] = [{}, {"store": True}, {"store": False}]
    answer = responses_body(responses_message("hi"))

    for choice in [*choices, {"previous_response_id": "resp_1"}]:
        upstream.script(
            "/v1/responses", json_answer(answer), events_answer(responses_events(answer))
        )
        request: dict[str, Any] = {"model": REVIEWED, "input": "hi", **choice}
        client.responses.create(**request)
        list(client.responses.create(**request, stream=True))
    for choice in choices:
        client.chat.completions.create(model=REVIEWED, messages=MESSAGES, **choice)

    stored = [None, None, True, True, False, False, None, None, None, True, False]
    assert [body.get("store") for body in sent] == stored
    paths = ["/v1/responses"] * 8 + ["/v1/chat/completions"] * 3
    assert_received_as_sent(upstream, sent, token, paths)


MISTRAL = "mistral/mistral-large-4-0"
META = "meta/muse-spark-1.3"
SUPPLIER_KEYS = {MISTRAL: "sk-mistral-payer", META: "sk-meta-payer"}
"""The distinct key the tenant pays each supplier with."""
CACHED_USAGE = {
    "prompt_tokens": 30,
    "completion_tokens": 12,
    "total_tokens": 42,
    "prompt_tokens_details": {"cached_tokens": 20},
}
"""A turn with a cached prompt, as both suppliers report it."""
OBFUSCATED = {"stream": True, "stream_options": {"include_obfuscation": True}}
"""A streamed request for padding Mistral does not send."""
CACHED_SETTLED = {
    ("input_tokens", "30"),
    ("cache_read_input_tokens", "20"),
    ("output_tokens", "12"),
}
"""What Wyrd records for that turn."""


@pytest.fixture
def chat_suppliers(
    gateway_server: tuple[WyrdTestServer, Receiver],
) -> tuple[WyrdTestServer, Receiver]:
    """A server offering Mistral's and Meta's qualified models, with metadata capture."""
    server, upstream = gateway_server
    deploy(server, "mistral", models=["mistral-large-4-0"], secret=SUPPLIER_KEYS[MISTRAL])
    deploy(server, "meta", models=["muse-spark-1.3"], secret=SUPPLIER_KEYS[META])
    Gateway(client_of(server)).put_capture_policy({"mode": "metadata", "payload_fields": []})
    return server, upstream


def assert_supplier_received(
    upstream: Receiver, model: str, token: str, *bodies: dict[str, Any]
) -> None:
    """``model``'s supplier received exactly ``bodies``, naming its own model, with its key alone."""
    assert [delivery.path for delivery in upstream.deliveries] == ["/v1/chat/completions"] * len(
        bodies
    )
    key = f"Bearer {SUPPLIER_KEYS[model]}"
    assert_upstream_credentials(upstream, "authorization", key, token)
    native = model.partition("/")[2]
    assert [delivery.body for delivery in upstream.deliveries] == [
        {**body, "model": native} for body in bodies
    ]


@pytest.mark.parametrize("stream", [False, True], ids=["buffered", "streamed"])
def test_openai_client_finishes_a_mistral_tool_turn(
    chat_suppliers: tuple[WyrdTestServer, Receiver], stream: bool
) -> None:
    server, upstream = chat_suppliers
    called = [
        {
            "id": call_id,
            "type": "function",
            "function": {"name": "weather", "arguments": json.dumps({"city": city})},
        }
        for call_id, city in (("D681PevKs", "Oslo"), ("x7Kq2LmZ9", "Bergen"))
    ]
    for message, finish in (
        ({"content": "", "tool_calls": called}, "tool_calls"),
        ({"content": "3 C and 7 C."}, "stop"),
    ):
        upstream.script(
            "/v1/chat/completions",
            deepseek_chat(
                message, finish, stream=stream, usage=CACHED_USAGE, model="mistral-large-4-0"
            ),
        )
    token = server.access_token()
    client = openai_client(server, token)
    [item] = capabilities(client, token, model=MISTRAL)["items"]
    assert any(
        TOOL_FEATURES <= set(entry["features"]) for entry in chat_interface(item)["verified"]
    )
    options: dict[str, Any] = {"bound": "max_tokens", "model": item["address"], "stop": ["END"]}
    asked = {"stream_options": {"include_usage": True}} if stream else {}

    turn, finish, first = ask_chat(client, stream=stream, messages=MESSAGES, **options, **asked)
    assert (turn["tool_calls"], finish) == (called, "tool_calls")
    turn.pop("reasoning_content", None)
    results = [
        {
            "role": "tool",
            "tool_call_id": call["id"],
            "content": weather(**json.loads(call["function"]["arguments"])),
        }
        for call in reversed(turn["tool_calls"])
    ]
    history = [*MESSAGES, turn, *results]
    answer, finish, second = ask_chat(client, stream=stream, messages=history, **options, **asked)

    assert (answer["content"], finish) == ("3 C and 7 C.", "stop")
    for reported in (first, second):
        assert (reported.prompt_tokens, reported.completion_tokens) == (30, 12)
        assert reported.prompt_tokens_details.cached_tokens == 20
    # Mistral's request schema is closed and has no ``stream_options``.
    sent: dict[str, Any] = {"max_tokens": 64, "stop": ["END"], "tools": [WEATHER_TOOL]}
    if stream:
        sent["stream"] = True
    assert_supplier_received(
        upstream, MISTRAL, token, {**sent, "messages": MESSAGES}, {**sent, "messages": history}
    )
    rows = calls(server, "operation = 'chat_completions'", "outcome, streaming, usage")
    assert [(r["outcome"], r["streaming"], usage([r])) for r in rows] == [
        ("succeeded", stream, CACHED_SETTLED)
    ] * 2


@pytest.mark.parametrize("stream", [False, True], ids=["buffered", "streamed"])
def test_openai_client_reads_bounded_meta_text(
    chat_suppliers: tuple[WyrdTestServer, Receiver], stream: bool
) -> None:
    server, upstream = chat_suppliers
    head = {"id": "c", "created": 1, "model": "muse-spark-1.3"}
    counts = {**CACHED_USAGE, "completion_tokens_details": {"reasoning_tokens": 7}}
    request: dict[str, Any] = {"messages": MESSAGES, "max_completion_tokens": 64}
    token = server.access_token()
    client = openai_client(server, token)
    if stream:
        request |= {"stream": True, "stream_options": {"include_usage": True}}
        chunks: list[dict[str, Any]] = [
            {"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
            for delta, finish in (
                ({"role": "assistant", "content": "Hel"}, None),
                ({"content": "lo."}, None),
                ({}, "stop"),
            )
        ]
        # Meta reports usage on a last chunk of its own, when asked.
        chunks.append({"choices": [], "usage": counts})
        frames = [json.dumps({**head, "object": "chat.completion.chunk", **c}) for c in chunks]
        answer = Answer("".join(f"data: {frame}\n\n" for frame in [*frames, "[DONE]"]))
        upstream.script("/v1/chat/completions", answer)
        received = list(client.chat.completions.create(model=META, **request))
        choices = [choice for chunk in received for choice in chunk.choices]
        text = "".join(choice.delta.content or "" for choice in choices)
        finish, reported = choices[-1].finish_reason, received[-1].usage
    else:
        message = {"role": "assistant", "content": "Hello."}
        body = {
            **head,
            "object": "chat.completion",
            "choices": [{"index": 0, "message": message, "finish_reason": "stop"}],
            "usage": counts,
        }
        upstream.script("/v1/chat/completions", json_answer(body))
        completion = client.chat.completions.create(model=META, **request)
        [choice] = completion.choices
        text, finish, reported = choice.message.content, choice.finish_reason, completion.usage

    assert (text, finish) == ("Hello.", "stop")
    assert isinstance(reported, CompletionUsage)
    assert (reported.prompt_tokens, reported.completion_tokens) == (30, 12)
    assert_supplier_received(upstream, META, token, request)
    [row] = calls(server, "operation = 'chat_completions'", "outcome, streaming, usage")
    assert (row["outcome"], row["streaming"]) == ("succeeded", stream)
    assert usage([row]) == CACHED_SETTLED | {("reasoning_output_tokens", "7")}


@pytest.mark.parametrize(
    ("model", "surface", "options", "field"),
    [
        (MISTRAL, "chat", OBFUSCATED, "stream_options"),
        (META, "responses", {}, ""),
        (MISTRAL, "responses", {}, ""),
        (META, "embeddings", {}, ""),
        (MISTRAL, "embeddings", {}, ""),
    ],
)
def test_chat_suppliers_refuse_what_they_cannot_honor_without_dispatch(
    chat_suppliers: tuple[WyrdTestServer, Receiver],
    model: str,
    surface: str,
    options: dict[str, Any],
    field: str,
) -> None:
    server, upstream = chat_suppliers
    client = openai_client(server, server.access_token())

    with pytest.raises(openai.APIStatusError) as refused:
        if surface == "chat":
            client.chat.completions.create(model=model, messages=MESSAGES, **options)
        elif surface == "responses":
            client.responses.create(model=model, input="hi", store=False, max_output_tokens=64)
        else:
            client.embeddings.create(model=model, input="hi")

    assert 400 <= refused.value.status_code < 500
    assert str(refused.value.code).startswith("WYRD_GATEWAY_4")
    assert field in refused.value.message
    assert upstream.deliveries == []


@pytest.mark.parametrize(
    "options",
    [{"stop": "END"}, {"stop": ["END"], "stream": True}],
    ids=["buffered", "streamed"],
)
def test_meta_refuses_stop_without_dispatch(
    chat_suppliers: tuple[WyrdTestServer, Receiver], options: dict[str, Any]
) -> None:
    server, upstream = chat_suppliers
    client = openai_client(server, server.access_token())

    with pytest.raises(openai.BadRequestError) as refused:
        client.chat.completions.create(model=META, messages=MESSAGES, **options)

    assert refused.value.status_code == 400
    assert refused.value.code == "WYRD_GATEWAY_400_INVALID_REQUEST"
    assert refused.value.param == "stop"
    assert upstream.deliveries == []


def test_a_mistral_stream_that_finishes_with_error_is_recorded_as_failed(
    chat_suppliers: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = chat_suppliers
    # Another model is ready to take over, so only the stream's own rules keep it unused.
    Gateway(client_of(server)).put_fallback_policy(
        {
            "rules": [
                {
                    "scope": {
                        "model": {"model": {"deployment": "mistral", "model": "mistral-large-4-0"}}
                    },
                    "candidates": [{"deployment": "meta", "model": "muse-spark-1.3"}],
                }
            ]
        }
    )
    upstream.script(
        "/v1/chat/completions",
        deepseek_chat(
            {"content": "3 C and"},
            "error",
            stream=True,
            usage=CACHED_USAGE,
            model="mistral-large-4-0",
        ),
    )
    token = server.access_token()
    request: dict[str, Any] = {"messages": MESSAGES, "max_tokens": 64, "stream": True}

    chunks = list(openai_client(server, token).chat.completions.create(model=MISTRAL, **request))

    choices = [choice for chunk in chunks for choice in chunk.choices]
    assert "".join(choice.delta.content or "" for choice in choices) == "3 C and"
    assert choices[-1].finish_reason == "error"
    assert_supplier_received(upstream, MISTRAL, token, request)
    [row] = calls(
        server, "operation = 'chat_completions'", "outcome, attempt_count, attempts, usage"
    )
    assert (row["outcome"], row["attempt_count"]) == ("failed", 1)
    assert usage([row]) == CACHED_SETTLED
    [attempt] = row["attempts"]
    assert (attempt["deployment"], attempt["outcome"]) == ("mistral", "failed")
    assert usage([attempt]) == CACHED_SETTLED


@pytest.mark.parametrize("model", [MISTRAL, META])
@pytest.mark.parametrize("stream", [False, True], ids=["buffered", "streamed"])
def test_a_chat_suppliers_error_reaches_the_caller_once(
    chat_suppliers: tuple[WyrdTestServer, Receiver], model: str, stream: bool
) -> None:
    server, upstream = chat_suppliers
    body = {"error": {"message": "max_tokens is too large", "type": "invalid_request_error"}}
    answer = Answer(json.dumps(body), status=400, content_type="application/json")
    upstream.script("/v1/chat/completions", answer)
    client = openai_client(server, server.access_token())

    with pytest.raises(openai.BadRequestError) as refused:
        client.chat.completions.create(model=model, messages=MESSAGES, stream=stream)

    assert "max_tokens is too large" in refused.value.message
    assert SUPPLIER_KEYS[model] not in refused.value.response.text
    assert [delivery.path for delivery in upstream.deliveries] == ["/v1/chat/completions"]
