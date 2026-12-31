"""The unmodified OpenAI client calls every backend through the gateway's compatible surface.

The client holds a normal Wyrd access token, or a static Wyrd API key the
gateway exchanges for one, the server's in-process gateway
reaches the shared recording upstream, and each call is recorded in
``bifrost.gateway.calls``.
"""

from __future__ import annotations

import json
import time
from typing import Any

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
)
from ..support import client_of
from .support import (
    PROVIDER_KEY,
    access_token,
    assert_upstream_credentials,
    calls,
    deploy,
    subject,
    usage,
)

pytestmark = pytest.mark.integration

MESSAGES: list[Any] = [{"role": "user", "content": "hi"}]
VERTEX = "/v1/projects/acme/locations/us-central1/publishers/google/models/gemini-2.5-pro"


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
    token = server.access_token()
    client = openai_client(server, token)
    [model] = [m.id for m in client.models.list() if m.id == TOOL_MODEL]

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
