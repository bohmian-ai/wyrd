"""One Verifier judges through five provider paths, against native mocks or real providers.

An operator declares a Service whose ``provider-verdicts`` Verifier asks
OpenAI, Anthropic and Gemini for the named ``verdict`` format, Jev a typed
Choice, and Google Gemini Decisions a typed Choice about a counter photo, then
verifies the Service's run once. Every requirement and the final verdict pass.

Mock mode is the default: a local recording server answers each provider's
native route, so no operator key or external call is needed. Live mode runs the
same graph against the real providers and is selected only by
``WYRD_SMOKE_LIVE=1``, which ``test:gateway:smoke:live:inner`` sets; it fails
before starting a server when any credential family is missing.
``test:verification:smoke`` runs the mock mode.
"""

from __future__ import annotations

import base64
import json
import os
import threading
from collections.abc import Iterator
from dataclasses import dataclass
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest
from wyrd import verify
from wyrd.client import WyrdClient
from wyrd.prompt import Prompt
from wyrd.prompt.decisions import ChoiceQuestion
from wyrd.state import WyrdState
from wyrd.testing import WyrdTestServer
from wyrd.verify import (
    Agent,
    AgentRunConfig,
    Check,
    ChoiceTransform,
    ExecutionRoute,
    InputSlot,
    Requirement,
    Service,
    Verifier,
)

from ..integration.support import Delivery, Receiver
from .conftest import CREDENTIAL_VARIABLES, PROVIDERS, Provider, deploy, model, secret

pytestmark = pytest.mark.smoke

PHOTO = Path(__file__).with_name("breakroom-counter.jpg")
"""A small coffee spill beside a tipped mug, with a folded cloth nearby."""

REQUIREMENTS = ["openai", "anthropic", "gemini", "jev", "gemini-decisions"]

JUDGE = "You check a status report. The report must be exactly the word ready. Report: ${answer}"

READY = ChoiceQuestion(
    instructions="Is the status report exactly the word ready?",
    criteria={
        "passed": "The report is exactly the word ready.",
        "failed": "The report is anything else.",
        "inconclusive": "The report cannot be read.",
    },
)

CLEANUP = ChoiceQuestion(
    instructions="What cleanup does the counter in the photo need?",
    criteria={
        "passed": "A small spill that a cloth can wipe up.",
        "failed": "A major spill or hazard that needs professional cleanup.",
        "inconclusive": "No cleanup is needed, or the photo does not show enough.",
    },
)

NOTE = "Breakroom counter, photographed after the morning meeting: ${media:scene}"

MOCK_KEYS: dict[Provider, str] = {provider: f"mock-{provider}-key" for provider in PROVIDERS}

LIVE_MODE = "WYRD_SMOKE_LIVE"


def live_keys() -> dict[Provider, str] | None:
    """Every operator key when ``WYRD_SMOKE_LIVE=1`` selects live mode, else ``None`` for mock mode.

    Credential presence never selects live mode. In live mode a missing
    credential family raises ``RuntimeError`` naming only its variables, before any
    server starts or provider is called.
    """
    if os.environ.get(LIVE_MODE) != "1":
        return None
    keys = {provider: key for provider in PROVIDERS if (key := secret(provider))}
    missing = [" or ".join(CREDENTIAL_VARIABLES[p]) for p in PROVIDERS if p not in keys]
    if missing:
        raise RuntimeError(f"live verification smoke needs {', '.join(missing)}")
    return keys


VERDICT = {"outcome": "passed", "reason": "The report is exactly ready.", "citations": []}


def choice_answer(question: str) -> dict[str, Any]:
    """A native typed answer selecting ``passed`` for ``question``."""
    return {
        question: {
            "type": "choice",
            "choice": "passed",
            "confidence": 0.9,
            "probabilities": {"passed": 0.9, "failed": 0.05, "inconclusive": 0.05},
        }
    }


class Providers(BaseHTTPRequestHandler):
    """Each provider's native route, answering a passing judgment and recording the request.

    Any other route is refused, so a request on the wrong path fails its check.
    """

    upstream: Receiver

    def do_POST(self) -> None:
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        headers = {k.lower(): v for k, v in self.headers.items()}
        self.upstream.record(Delivery(self.path, headers, body))
        verdict = json.dumps(VERDICT)
        if self.path == "/v1/chat/completions":
            reply: dict[str, Any] = {
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "created": 1,
                "model": body["model"],
                "choices": [
                    {
                        "index": 0,
                        "message": {"role": "assistant", "content": verdict},
                        "finish_reason": "stop",
                    }
                ],
                "usage": {"prompt_tokens": 9, "completion_tokens": 9, "total_tokens": 18},
            }
        elif self.path == "/v1/messages":
            reply = {
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "model": body["model"],
                "content": [{"type": "text", "text": verdict}],
                "stop_reason": "end_turn",
                "stop_sequence": None,
                "usage": {"input_tokens": 9, "output_tokens": 9},
            }
        elif self.path.endswith(":generateContent"):
            reply = {
                "candidates": [
                    {
                        "content": {"role": "model", "parts": [{"text": verdict}]},
                        "finishReason": "STOP",
                        "index": 0,
                    }
                ],
                "usageMetadata": {
                    "promptTokenCount": 9,
                    "candidatesTokenCount": 9,
                    "totalTokenCount": 18,
                },
            }
        elif self.path == "/v1/systemone":
            reply = {"model": body["model"], "answers": choice_answer("ready")}
        elif self.path == "/v1beta/decisions":
            usage = {"total_input_tokens": 90, "total_output_tokens": 0, "total_tokens": 90}
            reply = {"answers": choice_answer("cleanup"), "usage": usage}
        else:
            self.send_error(404)
            return
        payload = json.dumps(reply).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, format: str, *args: Any) -> None:
        del format, args


def judge(name: str, deployment: str, prompt: Prompt) -> Agent:
    """The ``name`` Agent asking ``prompt`` once through ``deployment``."""
    return Agent(
        name,
        "1.0.0",
        prompt=prompt,
        execution_route=ExecutionRoute.wyrd_gateway(deployment=deployment),
        run_config=AgentRunConfig(max_iterations=1),
    )


def provider_desk() -> Service:
    """``provider-desk``, verified at its root by the five-requirement ``provider-verdicts``."""
    answer = {"answer": "inputs.answer"}
    checks = {
        "openai": Check.agent(
            judge(
                "openai-judge",
                "openai",
                Prompt.openai_chat(model("openai"), messages=JUDGE, response_format="verdict"),
            ),
            inputs=answer,
        ),
        "anthropic": Check.agent(
            judge(
                "anthropic-judge",
                "anthropic",
                Prompt.anthropic(model("anthropic"), messages=JUDGE, response_format="verdict"),
            ),
            inputs=answer,
        ),
        "gemini": Check.agent(
            judge(
                "gemini-judge",
                "gemini",
                Prompt.gemini(model("gemini"), messages=JUDGE, response_format="verdict"),
            ),
            inputs=answer,
        ),
        "jev": Check.agent(
            judge(
                "jev-judge",
                "jev",
                Prompt.jev(model("jev"), state="${answer}", questions={"ready": READY}),
            ),
            inputs=answer,
            verdict_transform=ChoiceTransform(question="ready"),
        ),
        "gemini-decisions": Check.agent(
            judge(
                "decisions-judge",
                "gemini",
                Prompt.gemini_decisions(
                    model("gemini_decisions"), input=NOTE, questions={"cleanup": CLEANUP}
                ),
            ),
            inputs={"scene": "inputs.scene"},
            verdict_transform=ChoiceTransform(question="cleanup"),
        ),
    }
    statements = {
        "openai": "OpenAI judges the status report ready.",
        "anthropic": "Anthropic judges the status report ready.",
        "gemini": "Gemini judges the status report ready.",
        "jev": "Jev judges the status report ready.",
        "gemini-decisions": "Gemini Decisions judges the counter needs only a cloth.",
    }
    verifier = Verifier(
        "provider-verdicts",
        "1.0.0",
        inputs={"answer": str, "scene": InputSlot.media(["jpeg"])},
        requirements=[Requirement(id, statements[id], checks[id]) for id in REQUIREMENTS],
        decide="all",
    )
    return Service("provider-desk", "1.0.0").verified_by([verifier])


@dataclass(frozen=True)
class Desk:
    """The declared ``provider-desk`` and, in mock mode, the recorded provider requests."""

    state: WyrdState
    upstream: Receiver | None


@pytest.fixture
def desk() -> Iterator[Desk]:
    """``provider-desk`` declared on a server whose four deployments reach mock or real providers.

    The administrator submits each key as a managed credential and declares
    one deployment per provider; Gemini's also serves Decisions.
    """
    keys = live_keys()
    upstream: ThreadingHTTPServer | None = None
    recorded: Receiver | None = None
    if keys is None:
        upstream = ThreadingHTTPServer(("127.0.0.1", 0), Providers)
        recorded = Receiver(url=f"http://127.0.0.1:{upstream.server_address[1]}")
        upstream.RequestHandlerClass = type("Recording", (Providers,), {"upstream": recorded})
        threading.Thread(target=upstream.serve_forever, daemon=True).start()
    try:
        with WyrdTestServer(
            mutate_env=False,
            verification_runtime=True,
            provider_base_url=recorded.url if recorded else None,
            live_providers=keys is not None,
        ) as server:
            admin = WyrdClient(server_url=server.base_url, credential=server.api_key)
            for provider, key in (keys or MOCK_KEYS).items():
                deploy(admin, provider, key)
            yield Desk(WyrdState.declare(provider_desk(), admin), recorded)
    finally:
        if upstream:
            upstream.shutdown()


def test_five_providers_pass_one_verifier(desk: Desk) -> None:
    """Each provider's judgment passes its requirement, and ``decide: all`` passes the Verifier.

    In mock mode each provider is reached on its own native route with its
    resolved model, the bound text or photo, and its native output request;
    only the Decisions call carries the photo, as an inline JPEG block.
    """
    result = desk.state.run().observe.verify(
        "provider-verdicts", answer="ready", scene=verify.File(PHOTO, format="jpeg")
    )

    assert [each["id"] for each in result.requirements] == REQUIREMENTS
    for each in result.requirements:
        assert each["outcome"] == "passed" and each["reason"], each
    assert result.verdict == "passed"

    if desk.upstream is None:
        return
    calls = {delivery.path: delivery for delivery in desk.upstream.deliveries}
    gemini_path = f"/v1beta/models/{model('gemini')}:generateContent"
    assert sorted(calls) == sorted(
        ["/v1/chat/completions", "/v1/messages", gemini_path, "/v1/systemone", "/v1beta/decisions"]
    ), list(calls)
    openai, anthropic, gemini = (
        calls["/v1/chat/completions"].body,
        calls["/v1/messages"].body,
        calls[gemini_path].body,
    )
    assert openai["model"] == model("openai")
    assert openai["response_format"]["json_schema"]["schema"]["title"] == "Verdict"
    assert openai["messages"][0]["content"].endswith("Report: ready")
    assert anthropic["model"] == model("anthropic")
    assert anthropic["output_config"]["format"]["schema"]["title"] == "Verdict"
    assert anthropic["messages"][0]["content"][0]["text"].endswith("Report: ready")
    assert gemini["generation_config"]["response_json_schema"]["title"] == "Verdict"
    assert gemini["contents"][0]["parts"][0]["text"].endswith("Report: ready")
    jev = calls["/v1/systemone"].body
    assert (jev["model"], jev["state"]) == (model("jev"), "ready")
    assert jev["questions"]["ready"]["type"] == "choice"
    decisions = calls["/v1beta/decisions"].body
    assert decisions["model"] == model("gemini_decisions")
    assert decisions["questions"]["cleanup"]["type"] == "choice"
    text, image = decisions["input"]
    assert text["type"] == "text" and text["text"].startswith("Breakroom counter")
    assert (image["type"], image["mime_type"]) == ("image", "image/jpeg")
    assert base64.b64decode(image["data"]) == PHOTO.read_bytes()
    photo = image["data"]
    for path, delivery in calls.items():
        if path != "/v1beta/decisions":
            assert photo not in json.dumps(delivery.body), path


@pytest.mark.parametrize("absent", PROVIDERS)
def test_live_mode_names_each_missing_credential(
    monkeypatch: pytest.MonkeyPatch, absent: Provider
) -> None:
    """Live mode with one credential family absent fails naming only its variables."""
    monkeypatch.setenv(LIVE_MODE, "1")
    for provider in PROVIDERS:
        for variable in CREDENTIAL_VARIABLES[provider]:
            monkeypatch.setenv(variable, f"set-{variable}")
    for variable in CREDENTIAL_VARIABLES[absent]:
        monkeypatch.delenv(variable)

    with pytest.raises(RuntimeError) as failed:
        live_keys()

    message = str(failed.value)
    assert message == (f"live verification smoke needs {' or '.join(CREDENTIAL_VARIABLES[absent])}")
    assert "set-" not in message


def test_operator_keys_alone_keep_mock_mode(monkeypatch: pytest.MonkeyPatch) -> None:
    """Every operator key present without ``WYRD_SMOKE_LIVE=1`` still selects mock mode."""
    monkeypatch.setenv(LIVE_MODE, "0")
    for variables in CREDENTIAL_VARIABLES.values():
        for variable in variables:
            monkeypatch.setenv(variable, f"set-{variable}")

    assert live_keys() is None
