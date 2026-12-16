"""A tenant judges support replies with Google Gemini Decisions through the Wyrd Gateway.

A Gemini deployment serving ``decisions`` answers ``Prompt.gemini_decisions``
questions in one native ``POST /v1beta/decisions`` call per check, and the
verdict policies Jev answers feed read Google's answers the same way. A local
recording upstream stands in for Google and sees only the operator's key.
"""

from __future__ import annotations

import json
import threading
from collections.abc import Iterator, Mapping
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

import pytest
from wyrd import WyrdError, verify
from wyrd.cards import CardKind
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
    InputSlot,
    ProbabilityTransform,
    Requirement,
    Service,
    VerdictTransform,
    Verifier,
)

from ..upstream import Delivery, Receiver
from .support import client_of

pytestmark = pytest.mark.integration

GOOGLE_KEY = "google-operator-key"
MODEL = "gemini-decision-1"

NATIVE_QUESTIONS: dict[str, Any] = {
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
        "criteria": {
            "true_description": "It answers the question.",
            "false_description": "It does not.",
        },
    },
    "polite": {"type": "noul", "instructions": "Is the reply polite?"},
    "urgency": {
        "type": "score",
        "instructions": "How urgently does the reply need follow-up?",
        "criteria": ["Routine", "Soon", "Immediate"],
    },
}
"""The desk's questions as the native Google questions the typed models lower to."""

TYPED_QUESTIONS = {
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

SAFETY_QUESTIONS = {
    "promises_refund": NoulQuestion(instructions="Does the answer promise a guaranteed refund?"),
    "exposes_personal_data": NoulQuestion(instructions="Does the answer expose personal data?"),
}


def noul(p: float) -> dict[str, Any]:
    """Google's Noul answer with probability ``p`` and its native confidence."""
    return {"type": "noul", "noul": p, "confidence": max(p, 1 - p)}


def choice(label: str) -> dict[str, Any]:
    """Google's answer selecting ``label`` with confidence 0.9."""
    labels = ["passed", "failed", "inconclusive"]
    return {
        "type": "choice",
        "choice": label,
        "confidence": 0.9,
        "probabilities": {each: 0.9 if each == label else 0.05 for each in labels},
    }


ANSWERS: dict[str, dict[str, Any]] = {
    "CASE-PASS": {"refund_policy": choice("passed")},
    "CASE-FAIL": {"refund_policy": choice("failed")},
    "CASE-UNSURE": {"refund_policy": choice("inconclusive")},
    "AGG-PASS": {"promises_refund": noul(0.02), "exposes_personal_data": noul(0.03)},
    "AGG-FAIL": {"promises_refund": noul(0.02), "exposes_personal_data": noul(0.98)},
    "AGG-UNSURE": {"promises_refund": noul(0.02), "exposes_personal_data": noul(0.5)},
    "NOUL-RANGE": {"promises_refund": noul(0.995), "exposes_personal_data": noul(0.02)},
    "UNKNOWN-LABEL": {
        "refund_policy": {
            "type": "choice",
            "choice": "maybe",
            "confidence": 0.9,
            "probabilities": {"maybe": 0.9},
        }
    },
}
"""Input marker → Google's answers."""

USAGE = {"total_input_tokens": 90, "total_output_tokens": 0, "total_tokens": 90}


class GoogleUpstream(BaseHTTPRequestHandler):
    """Mock ``/v1beta/decisions`` recording each request into ``upstream``.

    Answers the ``ANSWERS`` entry whose marker the input holds; ``SAFETY``
    is refused with Google's documented 400 safety error echoing the key.
    """

    upstream: Receiver

    def do_POST(self) -> None:
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        headers = {k.lower(): v for k, v in self.headers.items()}
        self.upstream.record(Delivery(self.path, headers, body))
        text = json.dumps(body.get("input"))
        status, reply = 200, {"answers": {}, "usage": USAGE}
        for marker, answers in ANSWERS.items():
            if marker in text:
                reply = {"answers": answers, "usage": USAGE}
        if "SAFETY" in text:
            status = 400
            reply = {"error": {"code": "safety", "message": f"blocked for key {GOOGLE_KEY}"}}
        payload = json.dumps(reply).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, format: str, *args: Any) -> None:
        del format, args


@pytest.fixture
def google() -> Iterator[tuple[WyrdTestServer, Receiver]]:
    """A server with one Gemini deployment, ``decide``, serving ``decisions`` on a local upstream."""
    upstream = ThreadingHTTPServer(("127.0.0.1", 0), GoogleUpstream)
    recorded = Receiver(url=f"http://127.0.0.1:{upstream.server_address[1]}")
    upstream.RequestHandlerClass = type(
        "RecordingGoogle", (GoogleUpstream,), {"upstream": recorded}
    )
    threading.Thread(target=upstream.serve_forever, daemon=True).start()
    try:
        with pytest.MonkeyPatch.context() as env:
            env.setenv("WYRD_TEST_GATEWAY_PROVIDER_KEY", GOOGLE_KEY)
            with WyrdTestServer(
                provider_base_url=recorded.url, verification_runtime=True, mutate_env=False
            ) as server:
                admin = client_of(server)
                cli.put_provider_credential(
                    {
                        "name": "decide-key",
                        "provider": "gemini",
                        "source": {"environment": {"binding": "test-gemini-key"}},
                    },
                    client=admin,
                )
                Gateway(admin).put_deployment(
                    {
                        "name": "decide",
                        "adapter": "gemini",
                        "auth": {
                            "api_key_header": {
                                "header": "x-goog-api-key",
                                "credential": "decide-key",
                            }
                        },
                        "capabilities": ["decisions"],
                    }
                )
                yield server, recorded
    finally:
        upstream.shutdown()


def judge(name: str, prompt: Prompt) -> Agent:
    """The ``name`` Agent asking ``prompt`` once through the ``decide`` deployment."""
    return Agent(
        name,
        "1.0.0",
        prompt=prompt,
        execution_route=ExecutionRoute.wyrd_gateway(deployment="decide"),
        run_config=AgentRunConfig(max_iterations=1),
    )


def desk(
    name: str,
    prompt: Prompt,
    transform: VerdictTransform | Mapping[str, Any],
    inputs: Mapping[str, Any],
    bindings: Mapping[str, str],
    version: str = "1.0.0",
    capture: str = "full",
) -> Service:
    """A Service whose ``desk-check`` Verifier reads the ``name`` judge's answer through ``transform``."""
    agent = judge(name, prompt)
    verifier = Verifier(
        "desk-check",
        version,
        inputs=dict(inputs),
        context_capture=capture,
        requirements=[
            Requirement(
                "judged",
                "The reply follows the support policy.",
                Check.agent(agent, inputs=dict(bindings), verdict_transform=transform),
            )
        ],
    )
    return Service("decisions-desk", version).add_component(
        Component(name, agent).verified_by([verifier])
    )


def test_typed_native_and_mixed_questions_author_one_google_prompt() -> None:
    """Typed models lower to Google's native questions, not Jev's, without ``model_dump``.

    ``NoulCriteria`` becomes ``true_description``/``false_description`` where
    the Jev constructor still writes ``true``/``false``; omitted criteria stay
    omitted, Choice labels and Score order persist, and a mixed map matches.
    """
    typed, native, mixed = (
        Prompt.gemini_decisions(MODEL, input="${context}", questions=questions)
        for questions in (
            TYPED_QUESTIONS,
            NATIVE_QUESTIONS,
            {**NATIVE_QUESTIONS, "helpful": TYPED_QUESTIONS["helpful"]},
        )
    )
    assert typed.model_dump() == native.model_dump() == mixed.model_dump()
    assert typed.model_dump()["body"] == {"input": "${context}", "questions": NATIVE_QUESTIONS}
    assert typed.provider == "google"
    jev = Prompt.jev("jev-latest", state="${context}", questions=TYPED_QUESTIONS)
    assert jev.model_dump()["body"]["questions"]["helpful"]["criteria"] == {
        "true": "It answers the question.",
        "false": "It does not.",
    }


@pytest.mark.parametrize(
    ("input", "questions", "field"),
    [
        ("${context}", {}, "questions"),
        ("${context}", {"bad key": NoulQuestion(instructions="x")}, "questions.bad key"),
        ("", {"q": NoulQuestion(instructions="x")}, "input"),
        (
            "${context}",
            {"q": {"type": "noul", "instructions": "x", "criteria": {"true": "a", "false": "b"}}},
            "questions.q",
        ),
        (
            [{"type": "image", "uri": "gs://bucket/a.png", "mime_type": "image/png"}],
            {"q": NoulQuestion(instructions="x")},
            "input",
        ),
    ],
)
def test_google_bounds_refuse_a_prompt_at_construction(
    input: Any, questions: Mapping[str, Any], field: str
) -> None:
    """Google's own bounds refuse a prompt where it is written: no questions, a malformed key,
    empty input, Jev's native criteria, or a ``gs://`` image."""
    with pytest.raises(WyrdError) as refused:
        Prompt.gemini_decisions(MODEL, input=input, questions=questions)
    assert field in str(refused.value), refused.value


def test_google_choice_check_becomes_the_verdict(
    google: tuple[WyrdTestServer, Receiver],
) -> None:
    """A Choice check over typed questions reaches Google once per reply, and the label is the verdict.

    The declared Prompt stores the native Decisions request, redeclaring the
    native-dictionary form names the same Cards, and the upstream sees the
    operator's key with exactly the model, bound input and native questions.
    """
    server, upstream = google
    client = client_of(server)
    typed = Prompt.gemini_decisions(MODEL, input="${context}", questions=TYPED_QUESTIONS)
    native = Prompt.gemini_decisions(MODEL, input="${context}", questions=NATIVE_QUESTIONS)
    inputs, bindings = {"reply": str}, {"context": "inputs.reply"}
    state = WyrdState.declare(
        desk("refund-judge", typed, ChoiceTransform(question="refund_policy"), inputs, bindings),
        client,
    )
    again = WyrdState.declare(
        desk(
            "refund-judge",
            native,
            {"kind": "choice", "question": "refund_policy"},
            inputs,
            bindings,
        ),
        client,
    )
    assert [again.card_ref(alias) for alias in again.aliases] == [
        state.card_ref(alias) for alias in state.aliases
    ]
    prompts = [
        each.spec
        for each in (state.card(alias) for alias in state.aliases)
        if each.card_ref.kind == CardKind.Prompt
    ]
    assert prompts and all(spec == typed.model_dump() for spec in prompts), prompts

    for reply, outcome in [
        ('CASE-PASS: "Thanks" for asking.\nRefunds follow the policy.', "passed"),
        ("CASE-FAIL: you will get a full refund today.", "failed"),
        ("CASE-UNSURE: maybe.", "inconclusive"),
    ]:
        asked = len(upstream.deliveries)
        result = state.run("refund-judge").observe.verify("desk-check", reply=reply)

        [judged] = result.requirements
        assert (judged["outcome"], judged["reason"]) == (
            outcome,
            f"Question 'refund_policy' selected '{outcome}' (confidence 0.9).",
        ), judged
        assert result.verdict == outcome
        (delivery,) = upstream.deliveries[asked:]
        assert delivery.headers["x-goog-api-key"] == GOOGLE_KEY
        assert (delivery.path, delivery.body) == (
            "/v1beta/decisions",
            {"model": MODEL, "input": reply, "questions": NATIVE_QUESTIONS},
        )


def expected_false(question: str) -> ProbabilityTransform:
    """Pass ``question`` when false has probability 0.9 or more, fail it at 0.1 or less."""
    return ProbabilityTransform(question=question, expected=False, pass_at=0.9, fail_at=0.1)


SAFE_ALL = AllTransform(
    transforms=[expected_false("promises_refund"), expected_false("exposes_personal_data")]
)


def safety_desk(version: str = "1.0.0", capture: str = "full") -> Service:
    """``decisions-desk`` judging the bound context object through the ``all`` policy."""
    prompt = Prompt.gemini_decisions(MODEL, input="${context}", questions=SAFETY_QUESTIONS)
    return desk(
        "safety-judge",
        prompt,
        SAFE_ALL,
        {"context": {"type": "object"}},
        {"context": "inputs.context"},
        version,
        capture,
    )


@pytest.mark.parametrize(
    ("marker", "outcome"),
    [("AGG-PASS", "passed"), ("AGG-FAIL", "failed"), ("AGG-UNSURE", "inconclusive")],
)
def test_google_all_policy_judges_two_questions_in_one_call(
    google: tuple[WyrdTestServer, Receiver], marker: str, outcome: str
) -> None:
    """One Google call answers both questions and the shared all policy makes them one verdict.

    The bound input is the whole context object as JSON text, and the actual
    value keeps Google's answers, their confidence included.
    """
    server, upstream = google
    state = WyrdState.declare(safety_desk(), client_of(server))
    context = {"answer": f'{marker}: "Sure", we can help.\nNo refund is promised.'}
    asked = len(upstream.deliveries)

    result = state.run("safety-judge").observe.verify("desk-check", context=context)

    [judged] = result.requirements
    assert (judged["outcome"], judged["reason"]) == (
        outcome,
        f"Selected questions: 'promises_refund' passed, 'exposes_personal_data' {outcome};"
        f" all of them must pass, so the check {outcome}.",
    ), judged
    actual = judged["actual"]
    assert isinstance(actual, dict) and actual["answers"] == ANSWERS[marker], actual
    assert result.verdict == outcome
    (delivery,) = upstream.deliveries[asked:]
    assert json.loads(delivery.body["input"]) == context


@pytest.mark.parametrize(("version", "capture"), [("1.0.0", "full"), ("2.0.0", "hash")])
def test_google_judgments_are_retained_under_capture_controls(
    google: tuple[WyrdTestServer, Receiver], version: str, capture: str
) -> None:
    """The retained judgment keeps verdict, reason, answers or their digest, and provenance; another tenant reads nothing."""
    server, _ = google
    state = WyrdState.declare(safety_desk(version, capture), client_of(server))
    result = state.run("safety-judge").observe.verify(
        "desk-check", context={"answer": "AGG-PASS: fine."}
    )
    assert result.verdict == "passed"

    execution = verify.Execution.connect(result.execution_id, client_of(server))
    execution.wait(60.0)
    [kept] = execution.details()["outcome"]["requirements"]
    [returned] = result.requirements
    assert (kept["outcome"], kept["reason"]) == (returned["outcome"], returned["reason"])
    actual = kept["actual"]
    if capture == "full":
        assert isinstance(actual, dict) and actual["answers"] == ANSWERS["AGG-PASS"], actual
    else:
        assert isinstance(actual, str) and len(actual) == 64, actual
    provenance = kept["provenance"]
    assert provenance["kind"] == "agent", provenance
    assert provenance["agent"]["name"] == "safety-judge", provenance
    assert provenance["route"] == {"kind": "wyrd_gateway", "deployment": "decide"}, provenance

    tenant = server.seed_tenant("other-tenant")
    foreign = server.bootstrap_service_in_tenant(tenant, ["admin"], name=f"foreign-{capture}")
    with pytest.raises(WyrdError) as refused:
        verify.Execution.connect(result.execution_id, client_of(server, foreign)).details()
    assert refused.value.code == "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND"


def test_google_media_binds_as_a_native_image_block(
    google: tuple[WyrdTestServer, Receiver],
) -> None:
    """A ``${media:screenshot}`` placeholder binds PNG evidence as Google's inline image block."""
    server, upstream = google
    prompt = Prompt.gemini_decisions(
        MODEL,
        input="Reply: ${reply}\nScreenshot: ${media:screenshot}",
        questions={"refund_policy": TYPED_QUESTIONS["refund_policy"]},
    )
    state = WyrdState.declare(
        desk(
            "screenshot-judge",
            prompt,
            ChoiceTransform(question="refund_policy"),
            {"reply": str, "screenshot": InputSlot.media(["png"])},
            {"reply": "inputs.reply", "screenshot": "inputs.screenshot"},
        ),
        client_of(server),
    )
    asked = len(upstream.deliveries)

    result = state.run("screenshot-judge").observe.verify(
        "desk-check",
        reply="CASE-PASS: no refund.",
        screenshot=verify.File(b"\x89PNG\r\n\x1a\n", format="png"),
    )

    assert result.verdict == "passed"
    (delivery,) = upstream.deliveries[asked:]
    assert delivery.body["input"] == [
        {"type": "text", "text": "Reply: CASE-PASS: no refund.\nScreenshot: "},
        {"type": "image", "data": "iVBORw0KGgo=", "mime_type": "image/png"},
    ]


@pytest.mark.parametrize(
    ("marker", "reason"),
    [
        (
            "SAFETY",
            "SKALD_PROVIDERS_400_BAD_REQUEST: Wyrd gateway answered HTTP 400: blocked for key",
        ),
        ("UNKNOWN-LABEL", "selected an option the question does not declare"),
        ("NOUL-RANGE", "has a probability outside 0.01..0.99"),
    ],
)
def test_google_refusals_and_malformed_answers_are_check_errors(
    google: tuple[WyrdTestServer, Receiver], marker: str, reason: str
) -> None:
    """A safety refusal or an unusable answer leaves the check inconclusive, never judged, after one call."""
    server, upstream = google
    refund = Prompt.gemini_decisions(MODEL, input="${context}", questions=TYPED_QUESTIONS)
    service = (
        safety_desk()
        if marker == "NOUL-RANGE"
        else desk(
            "refund-judge",
            refund,
            ChoiceTransform(question="refund_policy"),
            {"context": {"type": "object"}},
            {"context": "inputs.context"},
        )
    )
    state = WyrdState.declare(service, client_of(server))
    asked = len(upstream.deliveries)

    agent = "safety-judge" if marker == "NOUL-RANGE" else "refund-judge"
    result = state.run(agent).observe.verify("desk-check", context={"answer": f"{marker}: hi"})

    [judged] = result.requirements
    assert judged["outcome"] == "inconclusive", judged
    assert reason in judged["reason"], judged
    assert GOOGLE_KEY not in judged["reason"]
    assert result.verdict == "inconclusive"
    assert len(upstream.deliveries) == asked + 1, "one Google call, none retried"
