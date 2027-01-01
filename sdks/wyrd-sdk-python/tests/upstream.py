"""Recording local endpoints and the native provider mock shared by every Python suite.

``Upstream`` is one stdlib HTTP handler that stands in for every built-in
provider the test server's adapters reach: OpenAI under ``/v1``, Anthropic
Messages, Gemini and Vertex ``GenerateContent``, Gemini Decisions, Jev
``systemone``, and OpenAI embeddings and images. ``upstream()`` serves it on a
loopback port and yields the ``Receiver`` recording each request.
"""

from __future__ import annotations

import base64
import json
import struct
import threading
from collections import deque
from collections.abc import Generator
from contextlib import contextmanager
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Literal


@dataclass
class Delivery:
    """One request a local receiver accepted."""

    path: str
    headers: dict[str, str]
    body: dict


@dataclass
class Answer:
    """One scripted answer replacing a route's fixed one.

    A ``"complete"`` answer sends its whole ``body``. The others announce more
    than ``body``: ``"cut"`` then drops the connection, and ``"open"`` keeps it
    until the caller hangs up, which sets ``closed``.
    """

    body: str
    status: int = 200
    content_type: str = "text/event-stream"
    ending: Literal["complete", "cut", "open"] = "complete"
    closed: threading.Event = field(default_factory=threading.Event)


@dataclass
class Receiver:
    """A loopback endpoint that records every request in arrival order."""

    url: str
    deliveries: list[Delivery] = field(default_factory=list)
    delivered: threading.Condition = field(default_factory=threading.Condition)
    holds: dict[str, tuple[threading.Event, threading.Event]] = field(default_factory=dict)
    """The ``(arrived, released)`` events of each held answer, by the request fragment that
    holds it."""
    refusal: tuple[int, dict[str, Any]] | None = None
    """Status and JSON body answered to every request instead of its mock answer."""
    answers: dict[str, deque[Answer]] = field(default_factory=dict)
    """Scripted answers by path, each used once in order before the fixed ones."""

    def script(self, path: str, *answers: Answer) -> None:
        """Answer the next requests to ``path`` with ``answers``, in order."""
        self.answers.setdefault(path, deque()).extend(answers)

    def next_answer(self, path: str) -> Answer | None:
        """Take the next scripted answer of ``path``; concurrent requests never share one."""
        try:
            return self.answers[path].popleft()
        except (KeyError, IndexError):
            return None

    def hold(self, fragment: str) -> threading.Event:
        """Hold the answer to every request carrying ``fragment``; the returned event is set
        once one arrives."""
        arrived = threading.Event()
        self.holds[fragment] = (arrived, threading.Event())
        return arrived

    def release(self, fragment: str) -> None:
        """Answer every request ``fragment`` held, and its later requests at once."""
        if held := self.holds.pop(fragment, None):
            held[1].set()

    def await_release(self, text: str) -> None:
        """Signal and wait out every hold whose fragment ``text`` carries."""
        for fragment, (arrived, released) in list(self.holds.items()):
            if fragment in text:
                arrived.set()
                released.wait(300)

    def record(self, delivery: Delivery) -> None:
        """Append ``delivery`` and wake every ``wait_for``."""
        with self.delivered:
            self.deliveries.append(delivery)
            self.delivered.notify_all()

    def to(self, path: str) -> list[Delivery]:
        """Every delivery received on ``path`` so far."""
        return [delivery for delivery in self.deliveries if delivery.path == path]

    def wait_for(self, path: str, timeout: float) -> Delivery:
        """Block until a delivery arrives on ``path`` and return the first one.

        Raises:
            TimeoutError: when nothing reaches ``path`` within ``timeout`` seconds.
        """
        with self.delivered:
            if not self.delivered.wait_for(lambda: self.to(path), timeout):
                raise TimeoutError(f"nothing was delivered to {path} in {timeout} s")
        return self.to(path)[0]


OPENAI_USAGE = {"prompt_tokens": 11, "completion_tokens": 4, "total_tokens": 15}

OPENAI_COMPLETION: dict[str, Any] = {
    "id": "chatcmpl-1",
    "object": "chat.completion",
    "created": 1,
    "model": "gpt-4o",
    "choices": [
        {
            "index": 0,
            "message": {"role": "assistant", "content": "hi"},
            "finish_reason": "stop",
            "logprobs": None,
        }
    ],
    "usage": OPENAI_USAGE,
}

OPENAI_CHUNKS = [
    {
        "id": "chatcmpl-2",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "gpt-4o",
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": "h"}}],
    },
    {
        "id": "chatcmpl-2",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "gpt-4o",
        "choices": [{"index": 0, "delta": {"content": "i"}, "finish_reason": "stop"}],
    },
    {
        "id": "chatcmpl-2",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "gpt-4o",
        "choices": [],
        "usage": OPENAI_USAGE,
    },
]

ANTHROPIC_MESSAGE = {
    "id": "msg_1",
    "type": "message",
    "role": "assistant",
    "model": "claude-sonnet-5",
    "content": [{"type": "text", "text": "hi"}],
    "stop_reason": "end_turn",
    "stop_sequence": None,
    "usage": {"input_tokens": 5, "output_tokens": 3},
}

ANTHROPIC_EVENTS: list[tuple[str, dict[str, Any]]] = [
    (
        "message_start",
        {
            "type": "message_start",
            "message": {**ANTHROPIC_MESSAGE, "content": [], "stop_reason": None},
        },
    ),
    (
        "content_block_start",
        {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
    ),
    (
        "content_block_delta",
        {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hi"}},
    ),
    ("content_block_stop", {"type": "content_block_stop", "index": 0}),
    (
        "message_delta",
        {
            "type": "message_delta",
            "delta": {"stop_reason": "end_turn", "stop_sequence": None},
            "usage": {"output_tokens": 3},
        },
    ),
    ("message_stop", {"type": "message_stop"}),
]

GEMINI_ANSWER: dict[str, Any] = {
    "candidates": [
        {
            "content": {"role": "model", "parts": [{"text": "hi"}]},
            "finishReason": "STOP",
            "index": 0,
        }
    ],
    "usageMetadata": {"promptTokenCount": 7, "candidatesTokenCount": 2, "totalTokenCount": 9},
    "modelVersion": "gemini-2.5-flash",
}

GEMINI_EVENTS = [
    {
        "candidates": [{"content": {"role": "model", "parts": [{"text": "h"}]}, "index": 0}],
        "modelVersion": "gemini-2.5-flash",
    },
    {
        "candidates": [
            {
                "content": {"role": "model", "parts": [{"text": "i"}]},
                "finishReason": "STOP",
                "index": 0,
            }
        ],
        "usageMetadata": {"promptTokenCount": 7, "candidatesTokenCount": 2, "totalTokenCount": 9},
    },
]

EMBEDDING_VECTOR = [0.25, -0.5, 0.75]

EMBEDDING = {
    "object": "list",
    "data": [{"object": "embedding", "index": 0, "embedding": EMBEDDING_VECTOR}],
    "model": "text-embedding-3-small",
    "usage": {"prompt_tokens": 6, "total_tokens": 6},
}

JEV_ANSWER = {
    "model": "jev-latest",
    "answers": {"helpful": {"type": "noul", "noul": 0.9}},
    "usage": {"input_tokens": 3, "output_tokens": 1},
}

VERDICT = {"outcome": "passed", "reason": "The evidence meets the requirement.", "citations": []}
"""The passing Verdict answered to a request whose structured output names the ``Verdict`` schema."""

DECISIONS_USAGE = {"total_input_tokens": 90, "total_output_tokens": 0, "total_tokens": 90}

IMAGE_BYTES = b"\x89PNG\r\n\x1a\nwyrd-gateway-journey-image"

IMAGE_DIGEST = "sha256:f9356b2f6c0a4aacf9c5728186a6bb26677be8b3b0dbe951b4dd886e39e21956"
"""The digest payload capture records for ``IMAGE_BYTES``."""

IMAGE = {
    "created": 1,
    "data": [{"b64_json": base64.b64encode(IMAGE_BYTES).decode()}],
    "usage": {
        "input_tokens": 9,
        "output_tokens": 13,
        "total_tokens": 22,
        "input_tokens_details": {"text_tokens": 9, "image_tokens": 0},
    },
}


class Upstream(BaseHTTPRequestHandler):
    """Mock built-in provider API recording each request into ``upstream``.

    Each route answers its fixed greeting or Noul by default; an Anthropic
    greeting names the requested model, as the provider does. A chat or
    Responses request whose structured output names the ``Verdict`` schema
    gets ``VERDICT``, unless it offers ``wyrd_tool``: then it searches and
    cites as ``_evidence_step`` describes. A Responses request declaring a
    namespace plays ``_namespace_turn``. Jev or Gemini Decisions Choice
    questions are answered ``passed``.
    """

    upstream: Receiver

    def do_GET(self) -> None:
        """Record a fetch, which no provider call makes, and serve nothing."""
        headers = {k.lower(): v for k, v in self.headers.items()}
        self.upstream.record(Delivery(self.path, headers, {}))
        self.send_error(404)

    def do_POST(self) -> None:
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        headers = {k.lower(): v for k, v in self.headers.items()}
        self.upstream.record(Delivery(self.path, headers, body))
        if scripted := self.upstream.next_answer(self.path):
            self._answer(scripted)
        elif self.upstream.refusal:
            status, refusal = self.upstream.refusal
            self._send("application/json", json.dumps(refusal), status)
        elif self.path == "/v1/chat/completions" and body.get("stream"):
            self._send("text/event-stream", _sse([*OPENAI_CHUNKS, "[DONE]"]))
        elif self.path == "/v1/chat/completions" and _verdict(
            body.get("response_format", {}).get("json_schema", {}).get("schema")
        ):
            message = _chat_evidence_turn(body) or {
                "role": "assistant",
                "content": json.dumps(VERDICT),
            }
            finish = "tool_calls" if message.get("tool_calls") else "stop"
            choice = {
                **OPENAI_COMPLETION["choices"][0],
                "message": message,
                "finish_reason": finish,
            }
            self._send("application/json", json.dumps({**OPENAI_COMPLETION, "choices": [choice]}))
        elif self.path == "/v1/chat/completions":
            self._send("application/json", json.dumps(OPENAI_COMPLETION))
        elif self.path == "/v1/responses" and _verdict(
            body.get("text", {}).get("format", {}).get("schema")
        ):
            self._send("application/json", json.dumps(_responses_verdict_turn(body)))
        elif self.path == "/v1/responses" and any(
            tool["type"] == "namespace" for tool in body.get("tools", [])
        ):
            status, answer = _namespace_turn(body)
            if status == 200 and body.get("stream"):
                events = responses_events(answer)
                frames = (f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events)
                self._send("text/event-stream", "".join(frames))
            else:
                self._send("application/json", json.dumps(answer), status)
        elif self.path == "/v1/embeddings" and body.get("encoding_format") == "base64":
            packed = base64.b64encode(struct.pack("<3f", *EMBEDDING_VECTOR)).decode()
            answer = {
                **EMBEDDING,
                "data": [{"object": "embedding", "index": 0, "embedding": packed}],
            }
            self._send("application/json", json.dumps(answer))
        elif self.path == "/v1/embeddings":
            self._send("application/json", json.dumps(EMBEDDING))
        elif self.path == "/v1/images/generations":
            self._send("application/json", json.dumps(IMAGE))
        elif self.path == "/v1/messages" and body.get("stream"):
            self._send("text/event-stream", anthropic_sse(anthropic_events(body["model"])))
        elif self.path == "/v1/messages" and _verdict(
            body.get("output_config", {}).get("format", {}).get("schema")
        ):
            content = [{"type": "text", "text": json.dumps(VERDICT)}]
            self._send("application/json", json.dumps({**ANTHROPIC_MESSAGE, "content": content}))
        elif self.path == "/v1/messages":
            self._send(
                "application/json", json.dumps({**ANTHROPIC_MESSAGE, "model": body["model"]})
            )
        elif ":streamGenerateContent" in self.path:
            self._send(
                "text/event-stream",
                "".join(f"data: {json.dumps(e)}\r\n\r\n" for e in GEMINI_EVENTS),
            )
        elif self.path.endswith(":generateContent") and _verdict(
            body.get("generation_config", {}).get("response_json_schema")
        ):
            [candidate] = GEMINI_ANSWER["candidates"]
            content = {"role": "model", "parts": [{"text": json.dumps(VERDICT)}]}
            answer = {**GEMINI_ANSWER, "candidates": [{**candidate, "content": content}]}
            self._send("application/json", json.dumps(answer))
        elif self.path.endswith(":generateContent"):
            self._send("application/json", json.dumps(GEMINI_ANSWER))
        elif self.path == "/v1/systemone" and (choices := _choices(body)):
            self._send("application/json", json.dumps({**JEV_ANSWER, "answers": choices}))
        elif self.path == "/v1/systemone":
            self._send("application/json", json.dumps(JEV_ANSWER))
        elif self.path == "/v1beta/decisions":
            answer = {"answers": _choices(body), "usage": DECISIONS_USAGE}
            self._send("application/json", json.dumps(answer))
        else:
            self.send_error(404)

    def _send(self, content_type: str, text: str, status: int = 200) -> None:
        self._answer(Answer(text, status, content_type=content_type))

    def _answer(self, answer: Answer) -> None:
        """Send ``answer`` and end the connection the way it names."""
        payload = answer.body.encode()
        self.send_response(answer.status)
        self.send_header("content-type", answer.content_type)
        self.send_header("content-length", str(len(payload) + (answer.ending != "complete")))
        self.end_headers()
        self.wfile.write(payload)
        if answer.ending == "open":
            self.connection.settimeout(60)
            try:
                self.connection.recv(1)
            except ConnectionError:
                pass  # A reset is the caller hanging up too.
            answer.closed.set()

    def log_message(self, format: str, *args: Any) -> None:
        del format, args


def _verdict(schema: dict[str, Any] | None) -> bool:
    """Whether a structured-output ``schema`` is the ``Verdict`` schema."""
    return bool(schema) and schema.get("title") == "Verdict"


def _evidence_step(tools: set[str], prompt: str, results: list[Any]) -> dict[str, Any] | None:
    """An evidence judge's next step, or ``None`` when it was offered no tools.

    Like a careful model, the judge first invokes ``fs.search`` through
    ``wyrd_tool`` over every non-empty workspace line in the evidence view
    (``{"search": arguments}``), then passes citing
    the reference of the returned passage sharing the most words with its
    ``prompt`` (``{"verdict": answer}``).
    """
    if "wyrd_tool" not in tools:
        return None
    if not results:
        return {"search": {"query": "\\S", "regex": True, "view": "evidence"}}
    best = max(
        results[-1]["matches"], key=lambda match: len(_words(match["text"]) & _words(prompt))
    )
    return {"verdict": {**VERDICT, "citations": [{"reference": best["reference"], "quote": None}]}}


def _search(step: dict[str, Any]) -> str:
    """The ``wyrd_tool`` arguments invoking ``fs.search`` with ``step``'s search."""
    return json.dumps({"tool": "fs.search", "arguments": step["search"]})


def _chat_evidence_turn(body: dict[str, Any]) -> dict[str, Any] | None:
    """A Chat Completions evidence judge's next message; see ``_evidence_step``."""
    messages = body["messages"]
    step = _evidence_step(
        {tool.get("function", {}).get("name") for tool in body.get("tools", [])},
        " ".join(str(each.get("content") or "") for each in messages if each["role"] == "user"),
        [json.loads(each["content"]) for each in messages if each.get("role") == "tool"],
    )
    if step is None:
        return None
    if "verdict" in step:
        return {"role": "assistant", "content": json.dumps(step["verdict"])}
    call = {"name": "wyrd_tool", "arguments": _search(step)}
    return {
        "role": "assistant",
        "content": None,
        "tool_calls": [{"id": "evidence-search", "type": "function", "function": call}],
    }


OPENAI_RESPONSES_USAGE = {"input_tokens": 11, "output_tokens": 4, "total_tokens": 15}


def responses_message(text: str) -> dict[str, Any]:
    """A completed Responses assistant message of ``text``."""
    part = {"type": "output_text", "text": text, "annotations": []}
    return {
        "type": "message",
        "id": "msg_1",
        "role": "assistant",
        "status": "completed",
        "content": [part],
    }


def responses_answer(
    model: str, output: list[dict[str, Any]], usage: dict[str, Any]
) -> dict[str, Any]:
    """A completed Responses answer of ``model`` carrying ``output``."""
    return {
        "id": "resp_1",
        "object": "response",
        "created_at": 1,
        "model": model,
        "status": "completed",
        "output": output,
        "parallel_tool_calls": True,
        "tool_choice": "auto",
        "tools": [],
        "usage": usage,
    }


def responses_events(answer: dict[str, Any]) -> list[dict[str, Any]]:
    """The events streaming a completed Responses ``answer``, in provider order."""
    opened = {**answer, "status": "in_progress", "output": [], "usage": None}
    events: list[dict[str, Any]] = [{"type": "response.created", "response": opened}]
    for index, item in enumerate(answer["output"]):
        at = {"output_index": index, "item_id": item["id"]}
        if item["type"] == "function_call":
            empty = {**item, "arguments": "", "status": "in_progress"}
            arguments = {"type": "response.function_call_arguments.delta", **at}
            deltas = [{**arguments, "delta": item["arguments"]}]
        elif item["type"] == "reasoning":
            empty, deltas = {**item, "encrypted_content": None}, []
        else:
            [part] = item["content"]
            at["content_index"] = 0
            empty = {**item, "content": [], "status": "in_progress"}
            deltas = [
                {"type": "response.content_part.added", **at, "part": {**part, "text": ""}},
                {"type": "response.output_text.delta", **at, "delta": part["text"], "logprobs": []},
            ]
        events += [
            {"type": "response.output_item.added", "output_index": index, "item": empty},
            *deltas,
            {"type": "response.output_item.done", "output_index": index, "item": item},
        ]
    events.append({"type": "response.completed", "response": answer})
    return [{**event, "sequence_number": number} for number, event in enumerate(events)]


def _responses_verdict_turn(body: dict[str, Any]) -> dict[str, Any]:
    """A Responses answer to a Verdict request: an evidence judge's next step, else ``VERDICT``."""
    items = body.get("input", [])
    step = _evidence_step(
        {tool.get("name") for tool in body.get("tools", [])},
        " ".join(_text(item.get("content")) for item in items if item.get("role") == "user"),
        [
            json.loads(_text(item["output"]))
            for item in items
            if item.get("type") == "function_call_output"
        ],
    ) or {"verdict": VERDICT}
    if "search" in step:
        output = {
            "type": "function_call",
            "id": "fc_evidence",
            "call_id": "evidence-search",
            "name": "wyrd_tool",
            "arguments": _search(step),
            "status": "completed",
        }
    else:
        text = {"type": "output_text", "text": json.dumps(step["verdict"]), "annotations": []}
        output = {
            "type": "message",
            "id": "msg_verdict",
            "role": "assistant",
            "status": "completed",
            "content": [text],
        }
    return {
        "id": "resp_verdict",
        "object": "response",
        "created_at": 1,
        "model": body.get("model", ""),
        "status": "completed",
        "output": [output],
        "usage": {"input_tokens": 11, "output_tokens": 4, "total_tokens": 15},
    }


NAMESPACED_CALLS = {"call_ordinary": (None, "lookup"), "call_crm": ("crm", "lookup")}
"""The namespace and name of each call ``_namespace_turn`` makes."""


def _namespace_turn(body: dict[str, Any]) -> tuple[int, dict[str, Any]]:
    """The status and answer of a provider holding one ordinary and one namespaced ``lookup``.

    It first calls both. Once their results return it answers with a JSON
    object of the output it read for each call, and like the provider refuses
    history whose calls lost or crossed their namespace, name, or result.
    """
    calls = [item for item in body["input"] if item.get("type") == "function_call"]
    outputs = {
        item["call_id"]: _text(item["output"])
        for item in body["input"]
        if item.get("type") == "function_call_output"
    }
    if not calls and not outputs:
        output: list[dict[str, Any]] = [
            {
                "type": "function_call",
                "id": f"fc_{call_id}",
                "call_id": call_id,
                "name": name,
                **({"namespace": namespace} if namespace else {}),
                "arguments": "{}",
                "status": "completed",
            }
            for call_id, (namespace, name) in NAMESPACED_CALLS.items()
        ]
    elif {
        call["call_id"]: (call.get("namespace"), call["name"]) for call in calls
    } != NAMESPACED_CALLS or outputs.keys() != NAMESPACED_CALLS.keys():
        error = {"message": "crossed call identity", "type": "invalid_request_error"}
        return 400, {"error": {**error, "param": "input", "code": "crossed_call"}}
    else:
        output = [responses_message(json.dumps(outputs))]
    return 200, responses_answer(body["model"], output, OPENAI_RESPONSES_USAGE)


def _text(content: Any) -> str:
    """The text of a Responses ``content`` or ``output``: a string, or the text of its parts."""
    if isinstance(content, str):
        return content
    return "".join(part.get("text", "") for part in content or [])


def _words(text: str) -> set[str]:
    """The lowercase words of ``text``, ignoring full stops."""
    return set(text.lower().replace(".", " ").split())


def _choices(body: dict[str, Any]) -> dict[str, Any]:
    """A confident ``passed`` answer to each Choice question ``body`` asks."""
    answers: dict[str, Any] = {}
    for name, question in body.get("questions", {}).items():
        if question.get("type") != "choice":
            continue
        answers[name] = {
            "type": "choice",
            "choice": "passed",
            "confidence": 0.9,
            "probabilities": {"passed": 0.9},
        }
    return answers


def anthropic_events(model: str) -> list[tuple[str, dict[str, Any]]]:
    """The fixed Anthropic greeting stream, answered as ``model``."""
    [(name, start), *rest] = ANTHROPIC_EVENTS
    return [(name, {**start, "message": {**start["message"], "model": model}}), *rest]


def anthropic_sse(events: list[tuple[str, dict[str, Any]]]) -> str:
    """Encode named Anthropic server-sent events."""
    return "".join(f"event: {name}\ndata: {json.dumps(data)}\n\n" for name, data in events)


def _sse(events: list[Any]) -> str:
    """Encode OpenAI server-sent events, passing the ``[DONE]`` sentinel verbatim."""
    return "".join(
        f"data: {event if isinstance(event, str) else json.dumps(event)}\n\n" for event in events
    )


@contextmanager
def upstream() -> Generator[Receiver]:
    """Serve ``Upstream`` on a loopback port until exit, yielding the ``Receiver`` it records into."""
    server = ThreadingHTTPServer(("127.0.0.1", 0), Upstream)
    recorded = Receiver(url=f"http://127.0.0.1:{server.server_address[1]}")
    server.RequestHandlerClass = type("RecordingUpstream", (Upstream,), {"upstream": recorded})
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        yield recorded
    finally:
        server.shutdown()
