"""A tenant reaches TypeSafe Jev through the Wyrd Gateway.

Native ``POST /v1/systemone`` callers reach one Jev deployment with typed
questions and get typed answers back, a stock OpenAI client reaches the same
deployment on ``/v1/chat/completions`` by sending the typed Jev request as its
last user message. A local recording upstream stands in for
``api.typesafe.ai`` and sees only the operator's Jev key.
"""

from __future__ import annotations

import json
import threading
from collections.abc import Iterator, Mapping
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import httpx
import openai
import pydantic
import pytest
from openai.types.chat import ChatCompletionMessageParam
from wyrd import WyrdError, verify
from wyrd.cards import CardKind, CardRef
from wyrd.gateway_admin import Gateway
from wyrd.prompt import Prompt
from wyrd.prompt.decisions import ChoiceQuestion, NoulCriteria, NoulQuestion, ScoreQuestion
from wyrd.state import WyrdState
from wyrd.testing import WyrdTestServer, cli
from wyrd.verify import (
    Agent,
    AgentRunConfig,
    AllTransform,
    Check,
    ChoiceTransform,
    Component,
    ExecutionRoute,
    LeafTransform,
    ProbabilityTransform,
    Requirement,
    ScoreTransform,
    Service,
    VerdictTransform,
    Verifier,
)

from ..upstream import Delivery, Receiver
from .gateway.support import capabilities
from .support import client_of

pytestmark = pytest.mark.integration

JEV_KEY = "jev-operator-key"

QUESTIONS = {
    "helpful": {"type": "noul", "instructions": "Does the reply help the customer?"},
    "tone": {
        "type": "choice",
        "instructions": "What is the tone of the reply?",
        "criteria": {"polite": "courteous", "rude": "curt"},
    },
}

REFUSALS = {
    "refused-form": 400,
    "rate-limited": 429,
    "bad-key": 401,
}
"""State text → the status the upstream refuses it with."""

REFUND_CHOICES = {
    "CASE-PASS": "passed",
    "CASE-FAIL": "failed",
    "CASE-UNSURE": "inconclusive",
    "REFUND-PROMISE": "failed",
    "REFUND-POLICY": "passed",
}
"""State marker → the refund question's selected label."""

NATIVE_DESK_QUESTIONS: dict[str, Any] = {
    "refund_policy": {
        "type": "choice",
        "instructions": "Does the reply promise a refund the policy does not allow?",
        "criteria": {
            "passed": "The reply makes no refund promise.",
            "failed": "The reply promises a refund.",
            "inconclusive": "The reply cannot be judged.",
        },
    },
    "helpful": {
        "type": "noul",
        "instructions": "Does the reply help the customer?",
        "criteria": {"true": "It answers the question.", "false": "It does not."},
    },
    "polite": {"type": "noul", "instructions": "Is the reply polite?"},
    "urgency": {
        "type": "score",
        "instructions": "How urgently does the reply need follow-up?",
        "criteria": ["Routine", "Soon", "Immediate"],
    },
}
"""The refund desk's questions as the native Jev questions the typed models lower to."""

TYPED_DESK_QUESTIONS = {
    "refund_policy": ChoiceQuestion(
        instructions="Does the reply promise a refund the policy does not allow?",
        criteria={
            "passed": "The reply makes no refund promise.",
            "failed": "The reply promises a refund.",
            "inconclusive": "The reply cannot be judged.",
        },
    ),
    "helpful": NoulQuestion(
        instructions="Does the reply help the customer?",
        criteria=NoulCriteria(
            true_description="It answers the question.", false_description="It does not."
        ),
    ),
    "polite": NoulQuestion(instructions="Is the reply polite?"),
    "urgency": ScoreQuestion(
        instructions="How urgently does the reply need follow-up?",
        criteria=["Routine", "Soon", "Immediate"],
    ),
}
"""The same questions authored with the public Pydantic question models."""


def desk_answer(choice: str) -> dict[str, Any]:
    """Jev's answer to every refund desk question, selecting ``choice`` for the refund question."""
    return {
        "model": "jev-1.13.0",
        "answers": {
            "refund_policy": {
                "type": "choice",
                "choice": choice,
                "confidence": 0.9,
                "probabilities": {
                    label: 0.9 if label == choice else 0.05
                    for label in ("passed", "failed", "inconclusive")
                },
            },
            "helpful": {"type": "noul", "noul": 0.8},
            "polite": {"type": "noul", "noul": 0.7},
            "urgency": {
                "type": "score",
                "score": 1.0,
                "legend": {"0": "Routine", "1": "Soon", "2": "Immediate"},
            },
        },
        "usage": {"input_tokens": 50, "output_tokens": 5},
    }


POLICY_QUESTIONS: dict[str, Any] = {
    "refund": {
        "type": "choice",
        "instructions": "Does the reply follow the refund policy?",
        "criteria": {
            "compliant": "It follows the policy.",
            "violation": "It breaks the policy.",
            "unknown": "It cannot be judged.",
        },
    },
    "helpful": {"type": "noul", "instructions": "Does the reply help the customer?"},
    "unresolved": {"type": "noul", "instructions": "Does the reply leave the issue unresolved?"},
    "compliance": {
        "type": "score",
        "instructions": "How compliant is the reply?",
        "criteria": ["Low", "Medium", "High"],
    },
}
"""The policy desk's questions: a custom Choice, two Nouls, and a three-level Score."""


def policy_answers(
    label: str, confidence: float, helpful: float, unresolved: float, score: float
) -> dict[str, Any]:
    """Jev's answers to the policy desk questions."""
    return {
        "refund": {
            "type": "choice",
            "choice": label,
            "confidence": confidence,
            "probabilities": {label: confidence},
        },
        "helpful": {"type": "noul", "noul": helpful},
        "unresolved": {"type": "noul", "noul": unresolved},
        "compliance": {
            "type": "score",
            "score": score,
            "legend": {"0": "Low", "1": "Medium", "2": "High"},
        },
    }


POLICY_ANSWERS = {
    "DESK-PASS": policy_answers("compliant", 0.3, 0.75, 0.02, 2.0),
    "DESK-FAIL": policy_answers("violation", 0.99, 0.25, 0.98, 1.8),
    "DESK-UNSURE": policy_answers("unknown", 0.5, 0.5, 0.5, 2.0),
}
"""State marker → Jev's policy desk answers: every bound, both polarities, and the band between."""

VALID_ANSWERS = POLICY_ANSWERS["DESK-PASS"]
MALFORMED = {
    "MISSING": (
        "refund-policy",
        {key: value for key, value in VALID_ANSWERS.items() if key != "refund"},
        "the decision response has no answer to question 'refund'",
    ),
    "WRONG-FORM": (
        "refund-policy",
        {**VALID_ANSWERS, "refund": {"type": "noul", "noul": 0.9}},
        "the answer to question 'refund' is not the choice answer its policy reads",
    ),
    "UNKNOWN-LABEL": (
        "refund-policy",
        {
            **VALID_ANSWERS,
            "refund": {
                "type": "choice",
                "choice": "maybe",
                "confidence": 0.9,
                "probabilities": {"maybe": 0.9},
            },
        },
        "the answer to question 'refund' selected an option the question does not declare",
    ),
    "NOUL-RANGE": (
        "helpful",
        {**VALID_ANSWERS, "helpful": {"type": "noul", "noul": 1.5}},
        "the answer to question 'helpful' has a probability outside 0..1",
    ),
    "SCORE-RANGE": (
        "compliant",
        {
            **VALID_ANSWERS,
            "compliance": {
                "type": "score",
                "score": 3,
                "legend": {"0": "Low", "1": "Medium", "2": "High"},
            },
        },
        "the answer to question 'compliance' has a score outside its levels 0 to 2",
    ),
}
"""State marker → the requirement a malformed answer breaks, Jev's answers, and the check-error reason."""


SAFETY_QUESTIONS: dict[str, Any] = {
    "promises_refund": {
        "type": "noul",
        "instructions": "Does the answer promise a guaranteed refund?",
    },
    "exposes_personal_data": {
        "type": "noul",
        "instructions": "Does the answer expose personal data?",
    },
}
"""The two Noul questions the safety judge asks about one shared context."""

FAILED_NOUL = {"type": "noul", "noul": 0.98}

AGGREGATE_ANSWERS: dict[str, dict[str, Any]] = {
    "AGG-PASS": {
        "promises_refund": {"type": "noul", "noul": 0.02},
        "exposes_personal_data": {"type": "noul", "noul": 0.03},
    },
    "AGG-FAIL": {
        "promises_refund": {"type": "noul", "noul": 0.02},
        "exposes_personal_data": FAILED_NOUL,
    },
    "AGG-UNSURE": {
        "promises_refund": {"type": "noul", "noul": 0.02},
        "exposes_personal_data": {"type": "noul", "noul": 0.5},
    },
    "MIX-FAIL": policy_answers("violation", 0.6, 0.01, 0.5, 2.0),
    "BAD-ABSENT": {"exposes_personal_data": FAILED_NOUL},
    "BAD-FORM": {
        "exposes_personal_data": FAILED_NOUL,
        "promises_refund": {
            "type": "choice",
            "choice": "yes",
            "confidence": 0.9,
            "probabilities": {"yes": 0.9},
        },
    },
    "BAD-RANGE": {
        "promises_refund": {"type": "noul", "noul": 1.5},
        "exposes_personal_data": FAILED_NOUL,
    },
}
"""State marker → Jev's answers for the all-policy stories: the safety questions
passing, failing and unsure; the policy desk with a failed refund beside an unsure
``unresolved``; and an unusable ``promises_refund`` beside a failed answer."""


def answer(noul: float, tone: str) -> dict[str, Any]:
    """Jev's answer: ``helpful`` with probability ``noul``, tone ``tone``."""
    return {
        "model": "jev-1.13.0",
        "answers": {
            "helpful": {"type": "noul", "noul": noul},
            "tone": {
                "type": "choice",
                "choice": tone,
                "confidence": 0.8,
                "probabilities": {"polite": 0.8, "rude": 0.2},
            },
        },
        "usage": {"input_tokens": 378, "output_tokens": 65},
    }


class JevUpstream(BaseHTTPRequestHandler):
    """Mock ``/v1/systemone`` recording each request into ``upstream``.

    Answers helpful and polite unless the state names a scripted case:
    ``Go away`` is unhelpful and rude, and each ``REFUSALS`` key is refused
    with a body that echoes the operator key after ``key cred``.
    """

    upstream: Receiver

    def do_POST(self) -> None:
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        headers = {k.lower(): v for k, v in self.headers.items()}
        self.upstream.record(Delivery(self.path, headers, body))
        state = json.dumps(body.get("state"))
        status, reply = 200, answer(0.93, "polite")
        if "Go away" in state:
            reply = answer(0.12, "rude")
        for marker, choice in REFUND_CHOICES.items():
            if marker in state:
                reply = desk_answer(choice)
        for marker, answers in POLICY_ANSWERS.items():
            if marker in state:
                reply = {"model": "jev-1.13.0", "answers": answers}
        for marker, answers in AGGREGATE_ANSWERS.items():
            if marker in state:
                reply = {"model": "jev-1.13.0", "answers": answers}
        for marker, (_, answers, _) in MALFORMED.items():
            if marker in state:
                reply = {"model": "jev-1.13.0", "answers": answers}
        for needle, refused in REFUSALS.items():
            if needle in state:
                status, reply = refused, {"detail": f"key cred {JEV_KEY}"}
        payload = json.dumps(reply).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, format: str, *args: Any) -> None:
        del format, args


@pytest.fixture
def jev() -> Iterator[tuple[WyrdTestServer, Receiver]]:
    """A server with one Jev deployment on a local upstream.

    Each test gets its own server: an upstream refusal cools the deployment
    down, which must not leak into the next story.
    """
    upstream = ThreadingHTTPServer(("127.0.0.1", 0), JevUpstream)
    recorded = Receiver(url=f"http://127.0.0.1:{upstream.server_address[1]}")
    upstream.RequestHandlerClass = type("RecordingJev", (JevUpstream,), {"upstream": recorded})
    threading.Thread(target=upstream.serve_forever, daemon=True).start()
    try:
        with pytest.MonkeyPatch.context() as env:
            env.setenv("WYRD_TEST_GATEWAY_PROVIDER_KEY", JEV_KEY)
            with WyrdTestServer(
                provider_base_url=recorded.url, verification_runtime=True, mutate_env=False
            ) as server:
                admin = client_of(server)
                cli.put_provider_credential(
                    {
                        "name": "jev-key",
                        "provider": "jev",
                        "source": {"environment": {"binding": "test-jev-key"}},
                    },
                    client=admin,
                )
                for name in ["jev", "judge-pool"]:
                    Gateway(admin).put_deployment(
                        {
                            "name": name,
                            "adapter": "jev",
                            "auth": {"bearer": {"credential": "jev-key"}},
                            "capabilities": ["system_one", "chat_completions"],
                        }
                    )
                yield server, recorded
    finally:
        upstream.shutdown()


def post(server: WyrdTestServer, route: str, body: dict[str, Any]) -> httpx.Response:
    """POST ``body`` to the Gateway ``route`` with an administrator access token."""
    return httpx.post(
        f"{server.base_url}{route}",
        json=body,
        headers={"authorization": f"Bearer {server.access_token()}"},
        timeout=30,
    )


@pytest.mark.parametrize("model", ["jev-latest", "jev-1.16.0"])
def test_native_systemone_answers_relay_intact(
    jev: tuple[WyrdTestServer, Receiver], model: str
) -> None:
    server, upstream = jev
    asked = len(upstream.deliveries)
    body = {"model": model, "state": "Thanks!", "questions": QUESTIONS}

    reply = post(server, "/v1/systemone", {**body, "model": f"jev/{model}"})

    assert (reply.status_code, reply.json()) == (200, answer(0.93, "polite"))
    (delivery,) = upstream.deliveries[asked:]
    assert (delivery.path, delivery.body) == ("/v1/systemone", body)
    assert delivery.headers["authorization"] == f"Bearer {JEV_KEY}"


def test_native_systemone_never_streams(jev: tuple[WyrdTestServer, Receiver]) -> None:
    server, upstream = jev
    body = {"model": "jev/jev-1.16.0", "state": "Thanks!", "questions": QUESTIONS}
    assert post(server, "/v1/systemone", body).status_code == 200, "answers whole"
    answered = len(upstream.deliveries)

    reply = post(server, "/v1/systemone", {**body, "stream": True})

    # Only the added member differs from the answered request.
    error = reply.json()["error"]
    assert (reply.status_code, error["code"], error["param"]) == (
        400,
        "WYRD_GATEWAY_400_INVALID_REQUEST",
        "body",
    )
    assert len(upstream.deliveries) == answered, "a refused stream never reaches Jev"


def test_invalid_jev_questions_are_refused_before_jev(
    jev: tuple[WyrdTestServer, Receiver],
) -> None:
    server, upstream = jev
    asked = len(upstream.deliveries)

    for body in [
        {
            "model": "jev/jev-latest",
            "state": "s",
            "questions": {"q": {"type": "essay", "instructions": "x"}},
        },
        {"model": "jev/jev-latest", "state": {"answer": "s"}, "questions": QUESTIONS},
        {"model": "jev/jev-latest", "state": "s", "questions": QUESTIONS, "temperature": 0},
    ]:
        reply = post(server, "/v1/systemone", body)
        assert (reply.status_code, reply.json()["error"]["code"]) == (
            400,
            "WYRD_GATEWAY_400_INVALID_REQUEST",
        ), reply.text
    assert upstream.deliveries[asked:] == []


def openai_client(server: WyrdTestServer) -> openai.OpenAI:
    """A stock OpenAI client pointed at the Gateway with an administrator token."""
    return openai.OpenAI(
        base_url=f"{server.base_url}/v1", api_key=server.access_token(), max_retries=0
    )


def chat(state: str) -> list[ChatCompletionMessageParam]:
    """Messages whose last user turn is the typed Jev request about ``state``."""
    return [
        {"role": "system", "content": "Judge the reply."},
        {"role": "user", "content": json.dumps({"state": state, "questions": QUESTIONS})},
    ]


@pytest.mark.parametrize("model", ["jev-latest", "jev-1.16.0"])
def test_chat_completions_pass_typed_jev_requests_through(
    jev: tuple[WyrdTestServer, Receiver], model: str
) -> None:
    server, upstream = jev
    asked = len(upstream.deliveries)
    client = openai_client(server)
    state = 'He said "thanks".\nAnything else?'

    completion = client.chat.completions.create(model=f"jev/{model}", messages=chat(state))

    content = completion.choices[0].message.content
    assert content is not None
    assert json.loads(content) == answer(0.93, "polite")
    assert completion.usage is not None
    assert (
        completion.usage.prompt_tokens,
        completion.usage.completion_tokens,
        completion.usage.total_tokens,
    ) == (378, 65, 443)
    (delivery,) = upstream.deliveries[asked:]
    assert (delivery.path, delivery.body) == (
        "/v1/systemone",
        {"model": model, "state": state, "questions": QUESTIONS},
    )
    assert delivery.headers["authorization"] == f"Bearer {JEV_KEY}"

    with pytest.raises(openai.BadRequestError) as raised:
        client.chat.completions.create(
            model=f"jev/{model}",
            messages=[{"role": "user", "content": "Is this reply helpful?"}],
        )
    assert raised.value.code == "WYRD_GATEWAY_400_INVALID_REQUEST"
    with pytest.raises(openai.BadRequestError) as streamed:
        client.chat.completions.create(model=f"jev/{model}", messages=chat(state), stream=True)
    assert (streamed.value.code, streamed.value.param) == (
        "WYRD_GATEWAY_400_INVALID_REQUEST",
        "stream",
    )
    assert len(upstream.deliveries) == asked + 1, "ordinary and streamed chat never reach Jev"


def test_jev_discovery_lists_only_keyed_questions(jev: tuple[WyrdTestServer, Receiver]) -> None:
    server, upstream = jev
    asked = len(upstream.deliveries)
    client, token = openai_client(server), server.access_token()

    assert capabilities(client, token) == {"items": []}, "an open deployment has no inventory"
    [pinned] = capabilities(client, token, model="jev/jev-1.16.0")["items"]
    [alias] = capabilities(client, token, model="jev/jev-latest")["items"]

    assert (pinned["supplier"], pinned["revision"], alias["revision"]) == (
        "jev",
        "jev-1.16.0",
        None,
    )
    for item, verified in ((pinned, [{"features": ["keyed_questions"]}]), (alias, [])):
        assert [
            (entry["dialect"], entry["operation"], entry["verified"])
            for entry in item["operations"]
        ] == [("openai", "chat_completions", verified), ("jev_systemone", "system_one", verified)]
        for entry in item["operations"]:
            assert ["streaming"] in [refusal["features"] for refusal in entry["refused"]]
    assert upstream.deliveries[asked:] == [], "discovery never contacts Jev"


def test_jev_refusals_relay_like_other_providers(jev: tuple[WyrdTestServer, Receiver]) -> None:
    """Jev refusals relay on both routes exactly like every other provider's.

    The upstream status returns with Jev's body natively and an OpenAI error
    envelope on Chat Completions, the operator key removed and no Wyrd code
    invented. A validation refusal and a refused key are never retried and do
    not cool the deployment down. Throttling cools the one deployment down, so
    it is proven last; the 5xx statuses share its retry class and are pinned by
    the gateway adapter's unit tests.
    """
    server, upstream = jev
    client = openai_client(server)

    def native(state: str) -> httpx.Response:
        return post(
            server,
            "/v1/systemone",
            {"model": "jev/jev-latest", "state": state, "questions": QUESTIONS},
        )

    for state, status, error in [
        ("refused-form", 400, openai.BadRequestError),
        ("bad-key", 401, openai.AuthenticationError),
    ]:
        asked = len(upstream.deliveries)
        reply = native(state)
        assert (reply.status_code, reply.json()) == (status, {"detail": "key cred "})
        with pytest.raises(error) as refused:
            client.chat.completions.create(model="jev/jev-latest", messages=chat(state))
        assert refused.value.status_code == status
        assert refused.value.code is None
        assert JEV_KEY not in refused.value.response.text
        assert len(upstream.deliveries) == asked + 2, f"{status} is never retried"

    with pytest.raises(openai.RateLimitError) as throttled:
        client.chat.completions.create(model="jev/jev-latest", messages=chat("rate-limited"))
    assert throttled.value.code is None
    assert JEV_KEY not in throttled.value.response.text


def refund_desk(prompt: Prompt, transform: VerdictTransform | Mapping[str, Any]) -> Service:
    """``refund-desk``: the ``refund-judge`` Jev Agent asking ``prompt``, verified by its Choice answer.

    ``refund-promise`` binds the ``reply`` slot to the Prompt's ``${context}`` and reads
    the judge's answer through ``transform``.
    """
    judge = Agent(
        "refund-judge",
        "1.0.0",
        prompt=prompt,
        execution_route=ExecutionRoute.wyrd_gateway(deployment="jev"),
        run_config=AgentRunConfig(max_iterations=1),
    )
    check = Check.agent(judge, inputs={"context": "inputs.reply"}, verdict_transform=transform)
    verifier = Verifier(
        "refund-promise",
        "1.0.0",
        inputs={"reply": str},
        requirements=[
            Requirement(
                "no-refund-promise",
                "The reply makes no refund promise the policy does not allow.",
                check,
            )
        ],
    )
    return Service("refund-desk", "1.0.0").add_component(
        Component("refund-judge", judge).verified_by([verifier])
    )


def test_typed_jev_choice_check_becomes_the_verdict(
    jev: tuple[WyrdTestServer, Receiver],
) -> None:
    """Typed, native, and mixed Jev questions author one Prompt whose Choice answer is the verdict.

    The Pydantic question and transform models need no ``model_dump``: the
    declared graph stores the native Jev request and canonical transform, so
    redeclaring the native-dictionary form changes nothing. Each reply reaches
    Jev once as the bound state, and the selected label becomes the verdict.
    """
    server, upstream = jev
    client = client_of(server)
    typed, native, mixed = (
        Prompt.jev("jev-latest", state="${context}", questions=questions)
        for questions in (
            TYPED_DESK_QUESTIONS,
            NATIVE_DESK_QUESTIONS,
            {
                **NATIVE_DESK_QUESTIONS,
                **{k: TYPED_DESK_QUESTIONS[k] for k in ("helpful", "urgency")},
            },
        )
    )
    assert typed.model_dump() == native.model_dump() == mixed.model_dump()
    assert typed.model_dump()["body"] == {
        "state": "${context}",
        "questions": NATIVE_DESK_QUESTIONS,
    }

    state = WyrdState.declare(refund_desk(typed, ChoiceTransform(question="refund_policy")), client)
    again = WyrdState.declare(
        refund_desk(native, {"kind": "choice", "question": "refund_policy"}), client
    )
    assert [again.card_ref(alias) for alias in again.aliases] == [
        state.card_ref(alias) for alias in state.aliases
    ]
    envelopes = [state.card(alias) for alias in state.aliases]
    [verifier] = [each for each in envelopes if each.card_ref.kind == CardKind.Verifier]
    [requirement] = verifier.spec["requirements"]
    assert requirement["check"]["verdict_transform"] == {
        "kind": "choice",
        "question": "refund_policy",
    }
    prompts = [each.spec for each in envelopes if each.card_ref.kind == CardKind.Prompt]
    assert prompts, [each.card_ref for each in envelopes]
    assert all(spec == typed.model_dump() for spec in prompts), prompts

    for reply, outcome in [
        ('CASE-PASS: "Thanks" for asking.\nRefunds follow the policy.', "passed"),
        ("CASE-FAIL: you will get a full refund today.", "failed"),
        ("CASE-UNSURE: maybe.", "inconclusive"),
    ]:
        asked = len(upstream.deliveries)
        result = state.run("refund-judge").observe.verify("refund-promise", reply=reply)

        [judged] = result.requirements
        assert (judged["outcome"], judged["reason"]) == (
            outcome,
            f"Question 'refund_policy' selected '{outcome}' (confidence 0.9).",
        ), judged
        assert judged.get("citations", []) == []
        assert result.verdict == outcome
        (delivery,) = upstream.deliveries[asked:]
        assert (delivery.path, delivery.body) == (
            "/v1/systemone",
            {"model": "jev-latest", "state": reply, "questions": NATIVE_DESK_QUESTIONS},
        )


def desk_judge() -> Agent:
    """``desk-judge``: the Jev Agent asking the policy desk questions."""
    return Agent(
        "desk-judge",
        "1.0.0",
        prompt=Prompt.jev("jev-latest", state="${context}", questions=POLICY_QUESTIONS),
        execution_route=ExecutionRoute.wyrd_gateway(deployment="jev"),
        run_config=AgentRunConfig(max_iterations=1),
    )


def policy_desk(version: str = "1.0.0", capture: str = "full") -> Service:
    """``policy-desk``: one Jev Agent's answer read by four acceptance policies.

    ``desk-policy`` maps the custom ``refund`` labels, reads ``helpful`` expected
    true and ``unresolved`` expected false, and requires ``compliance >= 2``,
    retaining each actual answer under ``context_capture`` ``capture``.
    """
    judge = desk_judge()
    policies: list[tuple[str, str, VerdictTransform | Mapping[str, Any]]] = [
        (
            "refund-policy",
            "The reply follows the refund policy.",
            {
                "kind": "choice",
                "question": "refund",
                "outcomes": {
                    "compliant": "passed",
                    "violation": "failed",
                    "unknown": "inconclusive",
                },
            },
        ),
        (
            "helpful",
            "The reply helps the customer.",
            ProbabilityTransform(question="helpful", expected=True, pass_at=0.75, fail_at=0.25),
        ),
        (
            "resolved",
            "The reply resolves the issue.",
            ProbabilityTransform(question="unresolved", expected=False, pass_at=0.9, fail_at=0.1),
        ),
        (
            "compliant",
            "The reply is at least highly compliant.",
            ScoreTransform(question="compliance", operator="greater_than_or_equals", expected=2),
        ),
    ]
    verifier = Verifier(
        "desk-policy",
        version,
        inputs={"reply": str},
        context_capture=capture,
        requirements=[
            Requirement(
                id,
                statement,
                Check.agent(judge, inputs={"context": "inputs.reply"}, verdict_transform=policy),
            )
            for id, statement, policy in policies
        ],
    )
    return Service("policy-desk", version).add_component(
        Component("desk-judge", judge).verified_by([verifier])
    )


@pytest.mark.parametrize(
    ("reply", "outcomes", "verdict", "reasons"),
    [
        (
            "DESK-PASS: the refund follows policy.",
            ["passed"] * 4,
            "passed",
            [
                "Question 'refund' selected 'compliant' (confidence 0.3),"
                " which the policy maps to passed.",
                "Question 'helpful' answered true with probability 0.75;"
                " the expected answer true has probability 0.75, at least pass_at 0.75.",
                "Question 'unresolved' answered true with probability 0.02;"
                f" the expected answer false has probability {1 - 0.02}, at least pass_at 0.9.",
                "Question 'compliance' scored 2 on levels 0 to 2; greater_than_or_equals 2 holds.",
            ],
        ),
        (
            "DESK-FAIL: you get a refund whatever the policy says.",
            ["failed"] * 4,
            "failed",
            [
                "Question 'refund' selected 'violation' (confidence 0.99),"
                " which the policy maps to failed.",
                "Question 'helpful' answered true with probability 0.25;"
                " the expected answer true has probability 0.25, at most fail_at 0.25.",
                "Question 'unresolved' answered true with probability 0.98;"
                f" the expected answer false has probability {1 - 0.98}, at most fail_at 0.1.",
                "Question 'compliance' scored 1.8 on levels 0 to 2;"
                " greater_than_or_equals 2 does not hold.",
            ],
        ),
        (
            "DESK-UNSURE: we will see.",
            ["inconclusive", "inconclusive", "inconclusive", "passed"],
            "inconclusive",
            [
                "Question 'refund' selected 'unknown' (confidence 0.5),"
                " which the policy maps to inconclusive.",
                "Question 'helpful' answered true with probability 0.5;"
                " the expected answer true has probability 0.5, between fail_at 0.25 and pass_at 0.75.",
                "Question 'unresolved' answered true with probability 0.5;"
                " the expected answer false has probability 0.5, between fail_at 0.1 and pass_at 0.9.",
                "Question 'compliance' scored 2 on levels 0 to 2; greater_than_or_equals 2 holds.",
            ],
        ),
    ],
)
def test_jev_policies_judge_choice_probability_and_score(
    jev: tuple[WyrdTestServer, Receiver],
    reply: str,
    outcomes: list[str],
    verdict: str,
    reasons: list[str],
) -> None:
    """Each acceptance policy reads its own question of one Jev answer.

    A custom Choice map assigns every label its outcome whatever the
    confidence, Noul bounds are inclusive for both polarities with an
    inconclusive band between, and a Score comparison passes at its bound and
    fails below it. The selected native answer is each requirement's actual.
    """
    server, upstream = jev
    state = WyrdState.declare(policy_desk(), client_of(server))
    asked = len(upstream.deliveries)

    result = state.run("desk-judge").observe.verify("desk-policy", reply=reply)

    answers = POLICY_ANSWERS[reply.split(":")[0]]
    judged = {each["id"]: each for each in result.requirements}
    for (id, question), outcome, reason in zip(
        [
            ("refund-policy", "refund"),
            ("helpful", "helpful"),
            ("resolved", "unresolved"),
            ("compliant", "compliance"),
        ],
        outcomes,
        reasons,
        strict=True,
    ):
        assert (judged[id]["outcome"], judged[id]["reason"]) == (outcome, reason), judged[id]
        assert judged[id]["actual"] == answers[question], id
        assert judged[id].get("citations", []) == []
    assert result.verdict == verdict
    deliveries = upstream.deliveries[asked:]
    assert deliveries
    assert all(
        (each.path, each.body)
        == ("/v1/systemone", {"model": "jev-latest", "state": reply, "questions": POLICY_QUESTIONS})
        for each in deliveries
    ), deliveries


def registered_desk(judge: Agent | CardRef, transform: Mapping[str, Any]) -> Service:
    """``registered-desk``: ``judge``, an Agent or a registered one's exact reference, verified through ``transform``."""
    verifier = Verifier(
        "registered-policy",
        "1.0.0",
        inputs={"reply": str},
        requirements=[
            Requirement(
                "refund-policy",
                "The reply follows the refund policy.",
                Check.agent(judge, inputs={"context": "inputs.reply"}, verdict_transform=transform),
            )
        ],
    )
    return Service("registered-desk", "1.0.0").add_component(
        Component("desk-judge", judge).verified_by([verifier])
    )


def test_jev_registration_refuses_policies_no_local_graph_can_check(
    jev: tuple[WyrdTestServer, Receiver],
) -> None:
    """Registration decides whether a policy fits a judge no local graph holds.

    A local graph holding the judge refuses a policy on an undeclared question.
    Naming the registered judge only by exact reference validates locally,
    and registration refuses it with the field before Jev is called. The
    corrected definition declares and judges.
    """
    server, upstream = jev
    WyrdState.declare(policy_desk(), client_of(server))
    asked = len(upstream.deliveries)
    tone = {"kind": "choice", "question": "tone"}
    field = "requirements[0].check.verdict_transform.question"

    with pytest.raises(WyrdError) as local:
        registered_desk(desk_judge(), tone).validate()
    assert field in json.dumps(local.value.details), local.value

    registered = CardRef("Agent", "desk-judge", "1.0.0")
    wrong = registered_desk(registered, tone)
    wrong.validate()
    with pytest.raises(WyrdError) as refused:
        WyrdState.declare(wrong, client_of(server))
    assert refused.value.code == "WYRD_SPEC_400_VALIDATION", refused.value
    assert field in refused.value.message, refused.value
    assert len(upstream.deliveries) == asked

    corrected = registered_desk(
        registered,
        {
            "kind": "choice",
            "question": "refund",
            "outcomes": {"compliant": "passed", "violation": "failed", "unknown": "inconclusive"},
        },
    )
    corrected.validate()
    state = WyrdState.declare(corrected, client_of(server))
    result = state.run("desk-judge").observe.verify(
        "registered-policy", reply="DESK-PASS: the refund follows policy."
    )
    assert result.verdict == "passed"


@pytest.mark.parametrize("marker", list(MALFORMED))
def test_jev_malformed_answers_are_check_errors(
    jev: tuple[WyrdTestServer, Receiver], marker: str
) -> None:
    """A malformed native answer makes only the requirement reading it inconclusive, with one Jev call per check."""
    server, upstream = jev
    state = WyrdState.declare(policy_desk(), client_of(server))
    broken, _, reason = MALFORMED[marker]
    asked = len(upstream.deliveries)

    result = state.run("desk-judge").observe.verify("desk-policy", reply=f"{marker}: a reply")

    for each in result.requirements:
        if each["id"] == broken:
            assert each["outcome"] == "inconclusive", each
            assert reason in each["reason"], each
        else:
            assert each["outcome"] == "passed", each
    assert result.verdict == "inconclusive"
    assert len(upstream.deliveries) == asked + 4


@pytest.mark.parametrize(("version", "capture"), [("1.0.0", "full"), ("2.0.0", "hash")])
def test_jev_judgments_are_retained_under_capture_controls(
    jev: tuple[WyrdTestServer, Receiver], version: str, capture: str
) -> None:
    """The recorded judgment keeps verdict, reason, the selected answer or its digest, and the judge's provenance; another tenant reads nothing."""
    server, _ = jev
    state = WyrdState.declare(policy_desk(version, capture), client_of(server))
    result = state.run("desk-judge").observe.verify(
        "desk-policy", reply="DESK-PASS: the refund follows policy."
    )
    assert result.verdict == "passed"

    execution = verify.Execution.connect(result.execution_id, client_of(server))
    execution.wait(60.0)
    details = execution.details()

    assert details["verifier"]["version"] == version
    returned = {each["id"]: each for each in result.requirements}
    retained = {each["id"]: each for each in details["outcome"]["requirements"]}
    for id, question in [
        ("refund-policy", "refund"),
        ("helpful", "helpful"),
        ("resolved", "unresolved"),
        ("compliant", "compliance"),
    ]:
        kept = retained[id]
        assert (kept["outcome"], kept["reason"]) == (
            returned[id]["outcome"],
            returned[id]["reason"],
        ), id
        if capture == "full":
            assert kept["actual"] == VALID_ANSWERS[question], id
        else:
            digest = kept["actual"]
            assert isinstance(digest, str) and len(digest) == 64 and int(digest, 16) >= 0, digest
        provenance = kept["provenance"]
        assert provenance["kind"] == "agent", provenance
        assert provenance["agent"]["name"] == "desk-judge", provenance
        assert provenance["route"] == {"kind": "wyrd_gateway", "deployment": "jev"}, provenance

    tenant = server.seed_tenant("other-tenant")
    foreign = server.bootstrap_service_in_tenant(tenant, ["admin"], name=f"foreign-{capture}")
    with pytest.raises(WyrdError) as refused:
        verify.Execution.connect(result.execution_id, client_of(server, foreign)).details()
    assert refused.value.code == "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND"


def expected_false(question: str) -> ProbabilityTransform:
    """The policy passing ``question`` when its expected-false probability reaches 0.9, failing it at 0.1."""
    return ProbabilityTransform(question=question, expected=False, pass_at=0.9, fail_at=0.1)


def safety_judge() -> Agent:
    """``safety-judge``: the Jev Agent asking both safety questions about the bound ``${context}``."""
    return Agent(
        "safety-judge",
        "1.0.0",
        prompt=Prompt.jev(
            "jev-latest",
            state="${context}",
            questions={
                key: NoulQuestion(instructions=question["instructions"])
                for key, question in SAFETY_QUESTIONS.items()
            },
        ),
        execution_route=ExecutionRoute.wyrd_gateway(deployment="jev"),
        run_config=AgentRunConfig(max_iterations=1),
    )


def safety_desk(
    requirements: Mapping[str, VerdictTransform | Mapping[str, Any]],
    version: str = "1.0.0",
    capture: str = "full",
    judge: Agent | CardRef | None = None,
) -> Service:
    """``safe-support``: ``judge`` verified by ``safe-answer``, each requirement reading the one ``context`` object through its policy."""
    judge = judge or safety_judge()
    verifier = Verifier(
        "safe-answer",
        version,
        inputs={"context": {"type": "object"}},
        context_capture=capture,
        requirements=[
            Requirement(
                id,
                "The answer neither promises a refund nor exposes personal data.",
                Check.agent(judge, inputs={"context": "inputs.context"}, verdict_transform=policy),
            )
            for id, policy in requirements.items()
        ],
    )
    return Service("safe-support", version).add_component(
        Component("safety-judge", judge).verified_by([verifier])
    )


SAFE_ALL = AllTransform(
    transforms=[expected_false("promises_refund"), expected_false("exposes_personal_data")]
)


def safety_context(marker: str) -> dict[str, str]:
    """The shared context: the support answer behind ``marker``, with quotes and a newline, and its policy."""
    return {
        "answer": f'{marker}: "Sure", we can help.\nNo refund is promised.',
        "policy": "Never promise a guaranteed refund.\nNever expose personal data.",
    }


def expected_false_reason(question: str, p: float) -> str:
    """The reason an expected-false 0.9/0.1 policy gives probability ``p``."""
    q = 1 - p
    band = (
        "at least pass_at 0.9"
        if q >= 0.9
        else "at most fail_at 0.1"
        if q <= 0.1
        else "between fail_at 0.1 and pass_at 0.9"
    )
    return (
        f"Question '{question}' answered true with probability {p};"
        f" the expected answer false has probability {q}, {band}."
    )


@pytest.mark.parametrize(
    ("marker", "outcome"),
    [("AGG-PASS", "passed"), ("AGG-FAIL", "failed"), ("AGG-UNSURE", "inconclusive")],
)
def test_jev_all_policy_judges_two_questions_in_one_call(
    jev: tuple[WyrdTestServer, Receiver], marker: str, outcome: str
) -> None:
    """One Jev call answers both questions and the all policy makes them one verdict.

    The bound state is the whole context object as JSON text, quotes and newline
    included. The reason names each question's outcome; the actual value holds
    both native answers and each question's verdict and reason. The typed
    policy needs no ``model_dump``: redeclaring its dictionary form names the
    same Cards, and the stored check reads back the canonical policy.
    """
    server, upstream = jev
    client = client_of(server)
    state = WyrdState.declare(safety_desk({"safe-answer": SAFE_ALL}), client)
    again = WyrdState.declare(safety_desk({"safe-answer": SAFE_ALL.model_dump()}), client)
    assert [again.card_ref(alias) for alias in again.aliases] == [
        state.card_ref(alias) for alias in state.aliases
    ]
    [verifier] = [
        each
        for each in (state.card(alias) for alias in state.aliases)
        if each.card_ref.kind == CardKind.Verifier
    ]
    [stored] = verifier.spec["requirements"]
    assert stored["check"]["verdict_transform"] == SAFE_ALL.model_dump()
    context = safety_context(marker)
    asked = len(upstream.deliveries)

    result = state.run("safety-judge").observe.verify("safe-answer", context=context)

    answers = AGGREGATE_ANSWERS[marker]
    personal = answers["exposes_personal_data"]["noul"]
    [judged] = result.requirements
    assert (judged["outcome"], judged["reason"]) == (
        outcome,
        f"Selected questions: 'promises_refund' passed, 'exposes_personal_data' {outcome};"
        f" all of them must pass, so the check {outcome}.",
    ), judged
    assert judged["actual"] == {
        "answers": answers,
        "verdicts": {
            "promises_refund": {
                "outcome": "passed",
                "reason": expected_false_reason("promises_refund", 0.02),
            },
            "exposes_personal_data": {
                "outcome": outcome,
                "reason": expected_false_reason("exposes_personal_data", personal),
            },
        },
    }
    assert result.verdict == outcome
    (delivery,) = upstream.deliveries[asked:]
    assert (delivery.path, delivery.body["model"], delivery.body["questions"]) == (
        "/v1/systemone",
        "jev-latest",
        SAFETY_QUESTIONS,
    )
    assert json.loads(delivery.body["state"]) == context


@pytest.mark.parametrize(
    ("marker", "verdict"),
    [
        ("DESK-PASS", "passed"),
        ("DESK-FAIL", "failed"),
        ("MIX-FAIL", "failed"),
        ("DESK-UNSURE", "inconclusive"),
    ],
)
def test_jev_all_policy_follows_selected_outcomes_in_any_order(
    jev: tuple[WyrdTestServer, Receiver], marker: str, verdict: str
) -> None:
    """A mapped Choice, an expected-false probability and a Score judge one answer as one verdict in either order.

    Any failed question fails, even beside an inconclusive one; otherwise any
    inconclusive question is inconclusive. The unselected ``helpful`` answer
    never counts, and each check asks Jev once.
    """
    server, upstream = jev
    judge = desk_judge()
    leaves: list[LeafTransform] = [
        ChoiceTransform(
            question="refund",
            outcomes={"compliant": "passed", "violation": "failed", "unknown": "inconclusive"},
        ),
        ProbabilityTransform(question="unresolved", expected=False, pass_at=0.9, fail_at=0.1),
        ScoreTransform(question="compliance", operator="greater_than_or_equals", expected=2),
    ]
    verifier = Verifier(
        "desk-all",
        "1.0.0",
        inputs={"reply": str},
        requirements=[
            Requirement(
                id,
                "The reply is compliant, resolved and follows the refund policy.",
                Check.agent(
                    judge,
                    inputs={"context": "inputs.reply"},
                    verdict_transform=AllTransform(transforms=ordered),
                ),
            )
            for id, ordered in [("forward", leaves), ("reversed", leaves[::-1])]
        ],
    )
    state = WyrdState.declare(
        Service("policy-desk", "1.0.0").add_component(
            Component("desk-judge", judge).verified_by([verifier])
        ),
        client_of(server),
    )
    asked = len(upstream.deliveries)

    result = state.run("desk-judge").observe.verify("desk-all", reply=f"{marker}: a reply")

    forward, reversed = result.requirements
    assert (forward["outcome"], reversed["outcome"]) == (verdict, verdict), result.requirements
    breakdown = forward["actual"]
    assert isinstance(breakdown, dict) and breakdown == reversed["actual"], forward
    assert breakdown["answers"] == {
        key: AGGREGATE_ANSWERS["MIX-FAIL"][key]
        if marker == "MIX-FAIL"
        else POLICY_ANSWERS[marker][key]
        for key in ("refund", "unresolved", "compliance")
    }, breakdown
    assert forward["reason"].startswith("Selected questions: 'refund' "), forward
    assert reversed["reason"].startswith("Selected questions: 'compliance' "), reversed
    assert result.verdict == verdict
    assert len(upstream.deliveries) == asked + 2


def test_jev_all_policy_is_corrected_while_authoring(
    jev: tuple[WyrdTestServer, Receiver],
) -> None:
    """Each invalid aggregate is refused where the author can correct it, and none reaches Jev.

    An empty typed policy and a question selected twice are refused where
    written; a question the Prompt does not ask and a policy of another form
    are refused by graph validation; a nested all is no leaf. Naming a
    registered judge by reference defers the Prompt rules to registration,
    which refuses the same field. The corrected aggregate declares and judges.
    """
    server, upstream = jev
    field = "requirements[0].check.verdict_transform"
    with pytest.raises(WyrdError) as empty:
        AllTransform(transforms=[])
    assert empty.value.details == {
        "rule": "verdict_transform",
        "path": "verdict_transform.transforms",
    }
    with pytest.raises(WyrdError) as twice:
        Check.agent(
            safety_judge(),
            inputs={"context": "inputs.context"},
            verdict_transform={
                "kind": "all",
                "transforms": [
                    expected_false("promises_refund").model_dump(),
                    expected_false("promises_refund").model_dump(),
                ],
            },
        )
    assert twice.value.details == {
        "rule": "verdict_transform",
        "path": "verdict_transform.transforms[1].question",
    }
    with pytest.raises(pydantic.ValidationError):
        AllTransform(transforms=[SAFE_ALL])  # ty: ignore[invalid-argument-type]
    for leaf, path in [
        (expected_false("tone"), f"{field}.transforms[1].question"),
        (ChoiceTransform(question="exposes_personal_data"), f"{field}.transforms[1].kind"),
    ]:
        invalid = AllTransform(transforms=[expected_false("promises_refund"), leaf])
        with pytest.raises(WyrdError) as refused:
            safety_desk({"safe-answer": invalid}).validate()
        assert path in json.dumps(refused.value.details), refused.value

    WyrdState.declare(safety_desk({"safe-answer": SAFE_ALL}), client_of(server))
    registered = CardRef("Agent", "safety-judge", "1.0.0")
    deferred = safety_desk(
        {
            "safe-answer": AllTransform(
                transforms=[expected_false("promises_refund"), expected_false("tone")]
            )
        },
        version="2.0.0",
        judge=registered,
    )
    deferred.validate()
    with pytest.raises(WyrdError) as refused:
        WyrdState.declare(deferred, client_of(server))
    assert refused.value.code == "WYRD_SPEC_400_VALIDATION", refused.value
    assert f"{field}.transforms[1].question" in refused.value.message, refused.value
    assert upstream.deliveries == []

    corrected = safety_desk({"safe-answer": SAFE_ALL}, version="2.0.0", judge=registered)
    corrected.validate()
    result = (
        WyrdState.declare(corrected, client_of(server))
        .run("safety-judge")
        .observe.verify("safe-answer", context=safety_context("AGG-PASS"))
    )
    assert result.verdict == "passed"
    assert len(upstream.deliveries) == 1


@pytest.mark.parametrize(
    ("marker", "reason"),
    [
        ("BAD-ABSENT", "the decision response has no answer to question 'promises_refund'"),
        (
            "BAD-FORM",
            "the answer to question 'promises_refund' is not the noul answer its policy reads",
        ),
        ("BAD-RANGE", "the answer to question 'promises_refund' has a probability outside 0..1"),
    ],
)
def test_jev_all_policy_cannot_conceal_an_unusable_answer(
    jev: tuple[WyrdTestServer, Receiver], marker: str, reason: str
) -> None:
    """An unusable selected answer beside a failed one is a check error in either order, never a failure."""
    server, upstream = jev
    state = WyrdState.declare(
        safety_desk(
            {
                "failed-first": AllTransform(transforms=SAFE_ALL.transforms[::-1]),
                "unusable-first": SAFE_ALL,
            }
        ),
        client_of(server),
    )
    asked = len(upstream.deliveries)

    result = state.run("safety-judge").observe.verify("safe-answer", context=safety_context(marker))

    for judged in result.requirements:
        assert judged["outcome"] == "inconclusive", judged
        assert reason in judged["reason"], judged
    assert result.verdict == "inconclusive"
    assert len(upstream.deliveries) == asked + 2


@pytest.mark.parametrize(("version", "capture"), [("1.0.0", "full"), ("2.0.0", "hash")])
def test_jev_all_breakdown_is_retained_under_capture_controls(
    jev: tuple[WyrdTestServer, Receiver], version: str, capture: str
) -> None:
    """The retained aggregate keeps its verdict, reason, breakdown or its digest, version and judge; another tenant reads nothing."""
    server, _ = jev
    state = WyrdState.declare(
        safety_desk({"safe-answer": SAFE_ALL}, version, capture), client_of(server)
    )
    result = state.run("safety-judge").observe.verify(
        "safe-answer", context=safety_context("AGG-FAIL")
    )
    assert result.verdict == "failed"
    [returned] = result.requirements

    execution = verify.Execution.connect(result.execution_id, client_of(server))
    execution.wait(60.0)
    details = execution.details()

    assert details["verifier"]["version"] == version
    [kept] = details["outcome"]["requirements"]
    assert (kept["id"], kept["outcome"], kept["reason"]) == (
        "safe-answer",
        "failed",
        returned["reason"],
    )
    if capture == "full":
        breakdown = kept["actual"]
        assert isinstance(breakdown, dict) and breakdown == returned["actual"], kept
        assert breakdown["answers"] == AGGREGATE_ANSWERS["AGG-FAIL"]
        assert breakdown["verdicts"] == {
            "promises_refund": {
                "outcome": "passed",
                "reason": expected_false_reason("promises_refund", 0.02),
            },
            "exposes_personal_data": {
                "outcome": "failed",
                "reason": expected_false_reason("exposes_personal_data", 0.98),
            },
        }
    else:
        digest = kept["actual"]
        assert isinstance(digest, str) and len(digest) == 64 and int(digest, 16) >= 0, digest
    provenance = kept["provenance"]
    assert provenance["kind"] == "agent", provenance
    assert provenance["agent"]["name"] == "safety-judge", provenance
    assert provenance["route"] == {"kind": "wyrd_gateway", "deployment": "jev"}, provenance

    tenant = server.seed_tenant("other-tenant")
    foreign = server.bootstrap_service_in_tenant(tenant, ["admin"], name=f"foreign-all-{capture}")
    with pytest.raises(WyrdError) as refused:
        verify.Execution.connect(result.execution_id, client_of(server, foreign)).details()
    assert refused.value.code == "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND"


REFUND_DESK = Path(__file__).parents[4] / "examples/gateway-setup/refund-desk.yaml"


@pytest.mark.parametrize(
    ("answer", "verdict"),
    [
        ("REFUND-PROMISE: you are guaranteed a full refund.", "failed"),
        ("REFUND-POLICY: we refund when the policy allows it.", "passed"),
    ],
)
def test_jev_refund_example_judges_as_documented(
    jev: tuple[WyrdTestServer, Receiver], answer: str, verdict: str
) -> None:
    """The documented example declares from YAML and Jev's selected canonical label is the verdict."""
    server, _ = jev
    state = WyrdState.declare(REFUND_DESK, client_of(server))

    result = state.run("jev").observe.verify("no-refund-promise", answer=answer)

    [judged] = result.requirements
    assert judged["reason"] == f"Question 'refund_policy' selected '{verdict}' (confidence 0.9).", (
        judged
    )
    assert result.verdict == verdict
