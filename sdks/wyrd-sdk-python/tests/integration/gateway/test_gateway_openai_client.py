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
from wyrd.gateway_admin import Gateway
from wyrd.testing import WyrdTestServer

from ...upstream import (
    IMAGE_BYTES,
    IMAGE_DIGEST,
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
    if paths == ["/v1/messages"] * 2:
        assert [(d.body["model"], d.body["max_tokens"]) for d in upstream.deliveries] == [
            (model.removeprefix("anthropic/"), 16)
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


def limit_calls(server: WyrdTestServer) -> None:
    """Allow each deployment one call at a time, and count its requests and tokens.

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
                for deployment in PAYERS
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


def deepseek_chat(message: dict[str, Any], finish: str, *, stream: bool) -> Answer:
    """One DeepSeek Chat answer of ``message``; a streamed one splits each text in two."""
    head = {"id": "c", "created": 1, "model": "deepseek-flash"}
    if not stream:
        answer = {
            **head,
            "object": "chat.completion",
            "choices": [
                {"index": 0, "message": {"role": "assistant", **message}, "finish_reason": finish}
            ],
            "usage": DEEPSEEK_CHAT_USAGE,
        }
        return Answer(json.dumps(answer), content_type="application/json")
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
    # DeepSeek reports usage on the chunk that finishes, not on one of its own.
    last = {"index": 0, "delta": {"content": ""}, "finish_reason": finish}
    chunks.append({"choices": [last], "usage": DEEPSEEK_CHAT_USAGE})
    frames = [json.dumps({**head, "object": "chat.completion.chunk", **c}) for c in chunks]
    return Answer("".join(f"data: {frame}\n\n" for frame in [*frames, "[DONE]"]))


def ask_chat(client: openai.OpenAI, *, stream: bool, **request: Any) -> tuple[Any, str, Any]:
    """The assistant message, finish reason and usage of one Chat tool turn."""
    options: dict[str, Any] = {
        "model": DEEPSEEK,
        "max_completion_tokens": 64,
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


def assert_deepseek_requests(upstream: Receiver, path: str, token: str) -> None:
    """Both turns reached ``path`` stripped of the deployment and of ``store``, with only the supplier key."""
    assert [delivery.path for delivery in upstream.deliveries] == [path] * 2
    assert_upstream_credentials(upstream, "authorization", f"Bearer {DEEPSEEK_KEY}", token)
    for delivery in upstream.deliveries:
        assert delivery.body["model"] == "deepseek-flash"
        assert "store" not in delivery.body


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
    assert_deepseek_requests(upstream, "/chat/completions", token)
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
        frames = (
            f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in responses_events(answer)
        )
        upstream.script(
            "/responses",
            Answer("".join(frames))
            if stream
            else Answer(json.dumps(answer), content_type="application/json"),
        )
    token = server.access_token()
    client = openai_client(server, token)
    tools: list[Any] = [LOOKUP]

    def ask(history: list[Any], **options: Any) -> Any:
        request: dict[str, Any] = {
            "model": DEEPSEEK,
            "input": history,
            "tools": tools,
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
    assert_deepseek_requests(upstream, "/responses", token)
    assert upstream.deliveries[0].body["tools"] == tools
    assert upstream.deliveries[1].body["input"] == history
    rows = calls(server, "operation = 'responses'", "outcome, streaming, usage")
    assert [(r["outcome"], r["streaming"], usage([r])) for r in rows] == [
        ("succeeded", stream, DEEPSEEK_SETTLED)
    ] * 2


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
        upstream.script(
            "/responses", Answer(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n")
        )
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
