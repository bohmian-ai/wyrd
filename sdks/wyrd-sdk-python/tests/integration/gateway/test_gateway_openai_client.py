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
    ANTHROPIC_MESSAGE,
    IMAGE_BYTES,
    IMAGE_DIGEST,
    Answer,
    Receiver,
    anthropic_events,
    anthropic_sse,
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
