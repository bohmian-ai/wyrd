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
from collections.abc import Generator
from contextlib import contextmanager
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any


@dataclass
class Delivery:
    """One request a local receiver accepted."""

    path: str
    headers: dict[str, str]
    body: dict


@dataclass
class Receiver:
    """A loopback endpoint that records every request in arrival order."""

    url: str
    deliveries: list[Delivery] = field(default_factory=list)
    delivered: threading.Condition = field(default_factory=threading.Condition)
    holds: dict[str, tuple[threading.Event, threading.Event]] = field(default_factory=dict)
    """The ``(arrived, released)`` events of each held answer, by the request fragment that
    holds it."""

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

ANTHROPIC_EVENTS = [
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

DECISIONS_SPILL = {
    "has_spill": {"type": "noul", "noul": 0.97, "confidence": 0.97},
    "next_action": {
        "type": "choice",
        "choice": "wipe_with_cloth",
        "confidence": 0.9,
        "probabilities": {
            "wipe_with_cloth": 0.9,
            "dispatch_janitorial": 0.05,
            "ready_for_meeting": 0.05,
        },
    },
    "severity": {
        "type": "score",
        "score": 1.0,
        "confidence": 0.8,
        "legend": {
            "0": "Clean and ready.",
            "1": "Minor localized spill.",
            "2": "Major spill or safety hazard.",
        },
        "probabilities": {"0": 0.1, "1": 0.8, "2": 0.1},
    },
}
"""Representative answers to Google's breakroom-counter spill example questions, by key."""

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

    Each route answers its fixed greeting or Noul by default. A chat request
    whose structured output names the ``Verdict`` schema gets ``VERDICT``, and
    Jev or Gemini Decisions Choice questions are answered ``passed``; Google's
    spill example questions get ``DECISIONS_SPILL``.
    """

    upstream: Receiver

    def do_POST(self) -> None:
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        headers = {k.lower(): v for k, v in self.headers.items()}
        self.upstream.record(Delivery(self.path, headers, body))
        if self.path == "/v1/chat/completions" and body.get("stream"):
            self._send("text/event-stream", _sse([*OPENAI_CHUNKS, "[DONE]"]))
        elif self.path == "/v1/chat/completions" and _verdict(
            body.get("response_format", {}).get("json_schema", {}).get("schema")
        ):
            message = {"role": "assistant", "content": json.dumps(VERDICT)}
            choice = {**OPENAI_COMPLETION["choices"][0], "message": message}
            self._send("application/json", json.dumps({**OPENAI_COMPLETION, "choices": [choice]}))
        elif self.path == "/v1/chat/completions":
            self._send("application/json", json.dumps(OPENAI_COMPLETION))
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
            frames = [
                f"event: {name}\ndata: {json.dumps(data)}\n\n" for name, data in ANTHROPIC_EVENTS
            ]
            self._send("text/event-stream", "".join(frames))
        elif self.path == "/v1/messages" and _verdict(
            body.get("output_config", {}).get("format", {}).get("schema")
        ):
            content = [{"type": "text", "text": json.dumps(VERDICT)}]
            self._send("application/json", json.dumps({**ANTHROPIC_MESSAGE, "content": content}))
        elif self.path == "/v1/messages":
            self._send("application/json", json.dumps(ANTHROPIC_MESSAGE))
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
            asked = body.get("questions", {})
            spill = {key: value for key, value in DECISIONS_SPILL.items() if key in asked}
            answer = {"answers": {**_choices(body), **spill}, "usage": DECISIONS_USAGE}
            self._send("application/json", json.dumps(answer))
        else:
            self.send_error(404)

    def _send(self, content_type: str, text: str) -> None:
        payload = text.encode()
        self.send_response(200)
        self.send_header("content-type", content_type)
        self.send_header("content-length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, format: str, *args: Any) -> None:
        del format, args


def _verdict(schema: dict[str, Any] | None) -> bool:
    """Whether a structured-output ``schema`` is the ``Verdict`` schema."""
    return bool(schema) and schema.get("title") == "Verdict"


def _choices(body: dict[str, Any]) -> dict[str, Any]:
    """A confident ``passed`` answer to each Choice question ``body`` asks."""
    return {
        name: {
            "type": "choice",
            "choice": "passed",
            "confidence": 0.9,
            "probabilities": {"passed": 0.9},
        }
        for name, question in body.get("questions", {}).items()
        if question.get("type") == "choice"
    }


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
